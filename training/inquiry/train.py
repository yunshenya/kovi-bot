"""Train calibrated cause sets and conditional returns for acquiring one more observation."""
import argparse
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path

import torch
from torch import nn
from torch.nn import functional as F

from audit import FIT, PRICES, check, population

RUNS = (17, 43, 97)
PREFIX = (0, 1, 2, 4)
LR, BATCH, EPOCHS, PATIENCE = .004, 256, 48, 7


class Head(nn.Module):
    def __init__(self, width, inputs=32, hidden=32):
        super().__init__()
        self.hidden = nn.Linear(inputs, hidden)
        self.output = nn.Linear(hidden, width)

    def forward(self, x):
        return self.output(self.hidden(x).tanh())


def setup():
    torch.set_num_threads(1)
    torch.set_default_dtype(torch.float64)
    torch.use_deterministic_algorithms(True)


def encode(rows):
    return torch.tensor([r["x"] for r in rows])


def diagnosis(rows):
    return encode(rows).flatten(0, 1), torch.tensor([r["causes"]-1 for r in rows]).repeat_interleave(7)


@torch.no_grad()
def value_inputs(x, cause, temperature):
    return torch.cat([x[..., :17], (cause(x)/temperature).softmax(-1)], -1)


def gains(rows, cause, temperature):
    # Adjacent sets differ by exactly one paid reading. An unavailable cell
    # is excluded from the loss, never labelled as a zero-value observation.
    x = encode(rows)[:, PREFIX]
    hits = torch.tensor([[b["hits"] for b in r["branches"]] for r in rows], dtype=x.dtype)
    child = torch.tensor([[m | (1 << i) for i in range(3)] for m in PREFIX])
    reward = hits[:, child] - hits[:, PREFIX, None]
    return value_inputs(x, cause, temperature).flatten(0, 1), reward.flatten(0, 1)


def loss(model, x, y):
    if y.ndim == 1:
        return F.cross_entropy(model(x), y)
    available = x[:, :3] == 0
    return (model(x)-y).square()[available].mean()


def fit(train, valid, seed, *, width=None, objective=loss, hidden=32):
    torch.manual_seed(seed)
    x, y = train
    model = Head(width if width is not None else (15 if y.ndim == 1 else 3), x.shape[-1], hidden)
    opt = torch.optim.AdamW(model.parameters(), lr=LR, weight_decay=.001)
    best, chosen = float("inf"), 0
    for epoch in range(1, EPOCHS+1):
        for idx in torch.randperm(len(x)).split(BATCH):
            opt.zero_grad(set_to_none=True)
            objective(model, x[idx], y[idx]).backward()
            nn.utils.clip_grad_norm_(model.parameters(), 1., error_if_nonfinite=True)
            opt.step()
        with torch.no_grad():
            score = objective(model, *valid).item()
        if score < best:
            best, chosen, state = score, epoch, deepcopy(model.state_dict())
        if epoch-chosen >= PATIENCE:
            break
    check(chosen > 0, "no finite validation run")
    model.load_state_dict(state)
    return model.eval(), dict(seed=seed, epoch=chosen, epochs=epoch, validation=best)


def select(parts, transform, **kwargs):
    train, valid = (transform(parts[k]) for k in ("train", "validation"))
    runs = [fit(train, valid, seed, **kwargs) for seed in RUNS]
    model, selected = min(runs, key=lambda pair: pair[1]["validation"])
    print(selected, flush=True)
    return model, dict(selected=selected, runs=[s for _, s in runs])


@torch.no_grad()
def temperature_for(cause, rows):
    x, y = diagnosis(rows)
    logits = cause(x)
    return min((j/20 for j in range(10, 61)), key=lambda t: F.cross_entropy(logits/t, y).item())


@torch.no_grad()
def abstention(cause, gain, temperature, rows):
    # Estimate the acceptance threshold on the final evidence actually chosen
    # by the frozen policy at standard prices, one vote per calibration world.
    x = encode(rows)
    posterior = (cause(x)/temperature).softmax(-1)
    values = gain(value_inputs(x, cause, temperature))
    idx = torch.arange(len(rows))
    mask = torch.zeros_like(idx)
    active = torch.ones_like(idx, dtype=torch.bool)
    for _ in range(2):
        net = values[idx, mask] - torch.tensor(PRICES["standard"])/100
        net[x[idx, mask, :3] != 0] = -torch.inf
        peak, probe = net.max(-1)
        active &= peak > 1e-12
        mask |= (1 << probe)*active
    confidence, predicted = posterior[idx, mask].max(-1)
    right = predicted+1 == torch.tensor([r["causes"] for r in rows])
    for j in range(50, 101):
        accepted = confidence >= j/100
        n = int(accepted.sum())
        if n >= 100 and int(right[accepted].sum())*5 >= 4*n:
            return j/100, dict(accepted=n, correct=int(right[accepted].sum()), worlds=len(rows))
    return 1., dict(accepted=0, correct=0, worlds=len(rows))


def export(model):
    return {k: dict(weight=v.weight.detach().tolist(), bias=v.bias.detach().tolist())
            for k, v in model.named_children()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--diverse", action="store_true", help="include four-cycles in fitting worlds")
    args = parser.parse_args()
    setup()
    args.output.mkdir(exist_ok=False)
    parts, ca = population(args.executable, FIT[0], False, diverse=args.diverse)
    cause, cmeta = select(parts, diagnosis)
    temp = temperature_for(cause, parts["calibration"])
    del parts
    parts, ga = population(args.executable, FIT[1], False, diverse=args.diverse)
    gain, gmeta = select(parts, lambda rs: gains(rs, cause, temp))
    threshold, coverage = abstention(cause, gain, temp, parts["calibration"])
    counts = [sum(r["branches"][m]["hits"] for r in parts["train"]) for m in range(7)]
    dataset = sha256((ca["sha256"]+ga["sha256"]).encode()).hexdigest()
    data = dict(format="yunxi-inquiry/1", domain="synthetic", dataset=dataset,
                cause=export(cause), gain=export(gain), temperature=temp, threshold=threshold)
    raw = (json.dumps(data, separators=(",", ":"), allow_nan=False)+"\n").encode()
    digest = sha256(raw).hexdigest()
    meta = dict(model=digest, cause=cmeta, gain=gmeta, audit=[ca, ga], dataset=dataset, threshold=threshold,
                temperature=temp, calibration=coverage, train_hits=counts, torch=str(torch.__version__),
                optimizer="AdamW", lr=LR, weight_decay=.001, clip=1., batch=BATCH, epochs=EPOCHS, patience=PATIENCE)
    (args.output/"model.json").write_bytes(raw)
    (args.output/"model.sha256").write_text(digest+"\n")
    (args.output/"fit.json").write_text(json.dumps(meta, sort_keys=True, indent=2)+"\n")
    print(temp, threshold, coverage, digest, flush=True)


if __name__ == "__main__":
    main()
