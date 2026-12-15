"""Learn the return and follow-up value of evidence from executed lab branches."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch

from audit import check, PRICES
from balance_train import curve
from blind_budget import PREMIUM
from blind_data import CONDITIONS
from drift_train import packed
from metrics import verify_outcomes
from tempo_data import FIT, population
from tempo_filter import fit as fit_filter, predict_all
from train import PREFIX, RUNS, fit, setup

WEIGHTS = (0, 15, 35, 65, 100)
SCALES = (0, 25, 50, 75, 100, 125, 150, 200)
BITS = (1, 2, 4)


def tensors(streams, observer):
    return examples(streams, predict_all(streams, observer))


def examples(streams, forecasts):
    failed = [(r, s) for stream, states in zip(streams, forecasts, strict=True)
              for r, s in zip(stream, states, strict=True) if not r["passed"]]
    rows, states = zip(*failed, strict=True)
    current = torch.tensor([[r["x"][i] for i in PREFIX] for r in rows])
    p = torch.tensor([s["p"] for s in states])
    history = torch.cat((p, torch.tensor([s["mode"] for s in states]),
                         torch.tensor([[s["rate"]] for s in states]), 1-p.square().sum(1, keepdim=True)), 1)
    x = torch.cat((current, history[:, None].expand(-1, len(PREFIX), -1)), -1)
    hits = torch.tensor([verify_outcomes(r) for r in rows])
    order = np.array([(r["stream"], r["tick"]) for r in rows])
    return x, hits, order


def targets(hits):
    """Compare each affordable evidence prefix with one additional reading."""
    child = torch.tensor([[m | bit for bit in BITS] for m in PREFIX])
    delta = hits[:, child]-hits[:, PREFIX, None]
    total = delta.sum(-1)
    future = delta[..., 1]
    major = (future >= 2) & (total > 0)
    return torch.cat((total, future, major), -1).double()


def loss(net, x, y):
    available = x[:, :3] == 0
    parts = (net(x)-y).square().reshape(-1, 3, 3)
    return parts.mean(1)[available].mean()


def train(streams, observer):
    x, hits, order = tensors(streams, observer)
    y = targets(hits)
    train_part = order[:, 0] < 320
    data = [(x[a].flatten(0, 1), y[a].flatten(0, 1)) for a in (train_part, ~train_part)]
    runs = [fit(*data, s, width=9, objective=loss) for s in RUNS]
    # Average independent fits to reduce noise when selecting a small number of high bids.
    return [net for net, _ in runs], [log for _, log in runs]


def utility(values, weight):
    total, future, major = values.split(3, dim=-1)
    return total + weight/100*(future + .5*major.clamp(0, 1))


def simulate(scores, hits, order, demand, condition):
    """Replay all reserve scales on separate accounts, including gaps between failures."""
    prices, limit = CONDITIONS[condition]
    costs = np.array(prices)
    scales = np.array(SCALES)
    n = len(scales)
    balance = np.zeros(n, dtype=int)
    stats = np.zeros((n, 5), dtype=int)
    grid = np.array(PREMIUM)
    bits = np.array(BITS)
    current = None
    for (stream, tick), bids, results in zip(order, scores, hits, strict=True):
        if stream != current:
            balance.fill(limit)
            current = stream
        feasible = demand[None, :]*(179-tick) <= balance[:, None]*(96*180)
        rate = grid[np.where(feasible.any(1), feasible.argmax(1), -1)]*scales//100
        threshold = costs*(100+rate[:, None])/10000
        prefix = np.zeros(n, dtype=int)
        mask = np.zeros(n, dtype=int)
        spent = np.zeros(n, dtype=int)
        for step in range(2):
            values = bids[prefix]-threshold
            valid = (costs <= balance[:, None]) & ((mask[:, None] & bits) == 0)
            if step:
                valid &= prefix[:, None] != 0
            high = np.zeros(n)
            chosen = np.zeros(n, dtype=int)
            for i in range(3):
                take = valid[:, i] & (values[:, i] > high+1e-12)
                high[take], chosen[take] = values[take, i], i+1
            prefix = chosen
            selected = chosen != 0
            bill = costs[chosen-1]*selected
            balance -= bill
            spent += bill
            mask |= bits[chosen-1]*selected
        diff = results[mask]-results[0]
        net = diff.sum(-1)*100-spent
        stats[:, 0] += net
        stats[:, 1] += diff[:, 1]
        stats[:, 2] += (diff[:, 1] >= 2) & (net > 0)
        stats[:, 3] += spent
        stats[:, 4] += mask != 0
    return [dict(zip(("net_cents", "future", "major", "spent", "paid"), row, strict=True))
            for row in stats.tolist()]


@torch.no_grad()
def calibrate(streams, observer, heads):
    x, hits, order = tensors(streams, observer)
    values = torch.stack([net(x) for net in heads]).mean(0)
    # 96 streams measure expected future demand; only the remaining 192
    # select prices. All sweeps debit the full quoted cost on each purchase.
    n = int((order[:, 0] < 96).sum())
    check(0 < n < len(x) and len(streams) == 288, "wrong calibration split")
    ledger, chosen = {}, {}
    for quote, conditions in (("costly", ("costly", "larger")), ("standard", ("standard",))):
        trials, curves = [], {}
        for weight in WEIGHTS:
            scores = utility(values, weight)
            # The physical masks for the four prefixes are 0,1,2,4.
            expanded = scores[:n, [0, 1, 2, 0, 3]]
            demand = curve(expanded, torch.zeros(n, 3), torch.tensor(PRICES[quote]))
            curves[weight] = demand
            results = [simulate(scores[n:].numpy(), hits[n:].numpy(), order[n:], np.array(demand), k)
                       for k in conditions]
            for i, scale in enumerate(SCALES):
                cases = {k: r[i] for k, r in zip(conditions, results, strict=True)}
                net = sum(v["net_cents"] for v in cases.values())
                objective = net+sum(50*v["future"]+25*v["major"] for v in cases.values())
                trials.append(dict(scale=scale, weight=weight, net_cents=net, objective=objective, cases=cases))
        chosen[quote] = {}
        for mode in ("tempo", "net_only"):
            if mode == "tempo":
                winner = max((r for r in trials if r["weight"]), key=lambda r: r["objective"])
            else:
                winner = max((r for r in trials if not r["weight"]), key=lambda r: r["net_cents"])
            chosen[quote][mode] = winner
            print(quote, mode, winner, flush=True)
        ledger[quote] = dict(curves=curves, trials=trials)

    def policy(mode):
        budget = dict(events=96*180, premium=PREMIUM)
        result = dict(budget=budget)
        for quote, picks in chosen.items():
            r = picks[mode]
            result[quote] = dict(scale=r["scale"], weight=r["weight"])
            budget[quote] = ledger[quote]["curves"][r["weight"]]
        return result
    return {mode: policy(mode) for mode in ("tempo", "net_only")}, dict(choices=chosen, ledger=ledger)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    audit = []

    def batch(seed):
        streams, log = population(args.exe, seed, FIT[seed])
        print(log, flush=True)
        audit.append(log)
        return streams

    observer, stats = fit_filter(batch(60101))
    print(observer, flush=True)
    heads, runs = train(batch(60107), observer)
    print(runs, flush=True)
    policies, grid = calibrate(batch(60133), observer, heads)
    digest = sha256("".join(a["sha256"] for a in audit).encode()).hexdigest()
    model = dict(format="yunxi-tempo/1", domain="synthetic", dataset=digest,
                 speed=observer, heads=[packed(h) for h in heads], **policies)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    result = dict(model=sha256(raw).hexdigest(), prices=PRICES, audit=audit, observer=stats,
                  runs=runs, calibration=grid, torch=str(torch.__version__))
    args.dest.mkdir(exist_ok=False)
    (args.dest/"model.json").write_bytes(raw)
    (args.dest/"model.sha256").write_text(result["model"]+"\n")
    (args.dest/"fit.json").write_text(json.dumps(result, indent=2, sort_keys=True, allow_nan=False)+"\n")
    print(result["model"])


if __name__ == "__main__":
    main()
