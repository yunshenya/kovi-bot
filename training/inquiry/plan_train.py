"""Learn first-probe option value from independent execution of a frozen second policy."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch
from torch.nn import functional as F

from audit import PRICES, V2, check, population
from plan_replay import FIT
from replay import load
from train import Head, PREFIX, encode, export, select, setup


def restore(layer, width):
    head = Head(width)
    head.load_state_dict({f"{k}.{p}": torch.tensor(v) for k, params in layer.items()
                          for p, v in params.items()})
    return head.eval()


def frozen():
    v2, meta = load(V2)
    cause = restore(v2["cause"], 15)
    return lambda x: (cause(x)/v2["temperature"]).softmax(-1), meta["model"]


def hits(rows):
    return torch.tensor([[b["hits"] for b in r["branches"]] for r in rows], dtype=torch.float64)


def marginal(rows):
    x, h = encode(rows)[:, PREFIX], hits(rows)
    child = torch.tensor([[m | (1 << i) for i in range(3)] for m in PREFIX])
    return x.flatten(0, 1), (h[:, child]-h[:, PREFIX, None]).flatten(0, 1)


def buy(net):
    """Return a bit, zero when stopping. Match the Rust tie rule."""
    best = torch.zeros_like(net[..., 0])
    chosen = torch.zeros_like(best, dtype=torch.long)
    for j in range(3):
        better = net[..., j] > best+1e-12
        chosen[better] = 1 << j
        best = torch.where(better, net[..., j], best)
    return chosen


def second(gain, x, price):
    # One hypothetical first acquisition per row and channel.
    prefix = x[:, (1, 2, 4)]
    net = gain(prefix)-price
    return buy(net.masked_fill(prefix[..., :3] != 0, -torch.inf))


def quoted(x, price):
    root = x[:, 0].clone()
    root[:, :3] = price
    return root


@torch.no_grad()
def opportunities(rows, gain):
    x, h = encode(rows), hits(rows)
    xs, ys = [], []
    first = torch.tensor([1, 2, 4])
    for prices in PRICES.values():
        price = torch.tensor(prices)/100
        follow = second(gain, x, price)
        cost = (price*(follow[..., None] == first)).sum(-1)
        # Use realized returns, including harmful second probes. Looking at
        # the best realized branch here would train a clairvoyant policy.
        delta = h.gather(1, first | follow) - h[:, first] - cost
        xs.append(quoted(x, price))
        ys.append(delta)
    return torch.cat(xs), torch.cat(ys)


@torch.no_grad()
def reliability(rows, cause):
    x = encode(rows)
    p = cause(x)
    y = p.argmax(-1)+1 == torch.tensor([r["causes"] for r in rows])[:, None]
    return torch.cat([x[..., :17], p], -1).flatten(0, 1), y.double().reshape(-1, 1)


def platt(logits, labels):
    # Fit the two scalar parameters on a dedicated calibration split.
    x, y = logits.detach().flatten(), labels.flatten()
    theta = torch.tensor([1., 0.], requires_grad=True)
    opt = torch.optim.LBFGS([theta], max_iter=60, line_search_fn="strong_wolfe")

    def closure():
        opt.zero_grad()
        loss = F.binary_cross_entropy_with_logits(theta[0]*x+theta[1], y)
        loss.backward()
        return loss

    opt.step(closure)
    a, b = theta.detach().tolist()
    check(0 <= a <= 4 and -6 <= b <= 6, "unstable confidence calibration")
    return a, b


@torch.no_grad()
def choices(rows, gain, option, cause, trust, slope, intercept):
    x, h = encode(rows), hits(rows)
    inputs, correct = reliability(rows, cause)
    confidence = (trust(inputs)*slope+intercept).sigmoid().reshape(-1, 7)
    correct = correct.reshape(-1, 7)
    idx, bits = torch.arange(len(rows)), torch.tensor([1, 2, 4])
    for cents in PRICES.values():
        price = torch.tensor(cents)/100
        net = gain(x[:, 0])+option(quoted(x, price)).clamp_min(0)-price
        follow = second(gain, x, price)
        first = buy(net)
        mask = first | (follow*(first[:, None] == bits)).sum(-1)
        cost = (price*((mask[:, None] & bits) != 0)).sum(-1)
        yield (net.max(-1).values, confidence[:, 0], h[idx, mask]-h[:, 0]-cost,
               confidence[idx, mask], correct[idx, mask], correct[:, 0])


def guard(batch):
    candidates = {}
    for j in (0, 2, 5, 10, 15, 20, 30, 50):
        margins = [torch.where(score > (1-p)*j/100+1e-12, outcome, 0.) for score, p, outcome, *_ in batch]
        candidates[j] = torch.stack(margins).mean().item()
    return max(candidates, key=candidates.get)/100, candidates


def cutoff(batch, reserve):
    # One held-out path per world, cycling prices independently of labels.
    probs, labels = [], []
    for i, (score, initial, _, final, y, y0) in enumerate(batch):
        buy_first = score > (1-initial)*reserve+1e-12
        probs.append(torch.where(buy_first, final, initial)[i::len(batch)])
        labels.append(torch.where(buy_first, y, y0)[i::len(batch)])
    p, correct = torch.cat(probs), torch.cat(labels)
    for j in range(50, 100):
        active = p >= j/100
        n = int(active.sum())
        right = int(correct[active].sum())
        if n >= 100 and right*5 >= n*4:
            return j/100, dict(worlds=len(p), accepted=n, correct=right)
    return 1., dict(worlds=len(p), accepted=0, correct=0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    setup()
    args.out.mkdir(exist_ok=False)
    cause, source = frozen()
    parts, a = population(args.executable, FIT[0], False, planning=True)
    gain, ga = select(parts, marginal)
    for_reserve = parts["calibration"]
    del parts
    parts, b = population(args.executable, FIT[1], False, planning=True)
    option, op = select(parts, lambda rows: opportunities(rows, gain),
                        objective=lambda net, x, y: F.mse_loss(net(x), y))
    for_cutoff = parts["calibration"]
    del parts
    parts, c = population(args.executable, FIT[2], False, planning=True)
    trust, tr = select(parts, lambda rows: reliability(rows, cause), width=1,
                       objective=lambda net, x, y: F.binary_cross_entropy_with_logits(net(x), y))
    x, labels = reliability(parts["calibration"], cause)
    slope, intercept = platt(trust(x), labels)
    models = (gain, option, cause, trust, slope, intercept)
    reserve, grid = guard(list(choices(for_reserve, *models)))
    threshold, counts = cutoff(list(choices(for_cutoff, *models)), reserve)
    audit = [a, b, c]
    digest = sha256((source+"".join(k["sha256"] for k in audit)).encode()).hexdigest()
    data = dict(format="yunxi-planning/1", domain="synthetic", dataset=digest, gain=export(gain),
                option=export(option), trust=export(trust), slope=slope, intercept=intercept,
                reserve=reserve, threshold=threshold)
    raw = (json.dumps(data, separators=(",", ":"), allow_nan=False)+"\n").encode()
    model = sha256(raw).hexdigest()
    meta = dict(model=model, source=source, gain=ga, option=op, trust=tr, audit=audit, prices=PRICES,
                grid=grid, calibration=counts, torch=str(torch.__version__), dataset=digest)
    (args.out/"model.json").write_bytes(raw)
    (args.out/"model.sha256").write_text(model+"\n")
    (args.out/"fit.json").write_text(json.dumps(meta, indent=2, sort_keys=True)+"\n")
    print(model, slope, intercept, reserve, threshold, counts, flush=True)


if __name__ == "__main__":
    main()
