"""Fit the online observer, two-stage values and diagnosis on separate device streams."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch
from torch.nn import functional as F

from audit import PRICES, check
from drift_data import FIT, population, start, symbol, update
from drift_filter import fit
from plan_train import buy, hits, marginal, opportunities, quoted, second
from train import diagnosis, encode, export, select, setup, temperature_for


def augment(streams, observer, training):
    rows = []
    prior = start(observer)
    for stream in streams:
        state = prior
        for r in stream:
            if not r["passed"]:
                b, local = state["belief"], state["local"]
                histories = [b+local]
                # Expose the matched controls during training, including an
                # occasional reset to the no-history prior on a changed device.
                if training and r["tick"] % 4 == 0:
                    histories.append(prior["belief"]+prior["local"])
                if training and r["tick"] % 4 == 2:
                    histories.append(b+prior["local"])
                for history in histories:
                    rows.append(dict(x=[x+history for x in r["x"]],
                                     branches=r["branches"], causes=r["causes"]))
            state = update(observer, state, symbol(r))
    return rows


def split(streams, observer):
    check(len(streams) == 320, "expected 256 training and 64 validation streams")
    return dict(train=augment(streams[:256], observer, True),
                validation=augment(streams[256:], observer, False))


@torch.no_grad()
def calibrate(rows, gain, option, cause):
    temperature = temperature_for(cause, rows)
    x, h = encode(rows), hits(rows)
    index, bits = torch.arange(len(rows)), torch.tensor([1, 2, 4])
    net_values, outcomes, ends = [], [], []
    for cents in PRICES.values():
        price = torch.tensor(cents)/100
        net = gain(x[:, 0])+option(quoted(x, price)).clamp_min(0.)-price
        first = buy(net)
        follow = second(gain, x, price)
        mask = first | (follow*(first[:, None] == bits)).sum(-1)
        cost = (price*((mask[:, None] & bits) != 0)).sum(-1)
        net_values.append(net.max(-1).values)
        outcomes.append(h[index, mask]-h[:, 0]-cost)
        ends.append(mask)

    margins = torch.stack(net_values)
    actual = torch.stack(outcomes)
    grid = {k: torch.where(margins > k/100+1e-12, actual, 0.).mean().item()
            for k in (0, 1, 2, 3, 5, 8, 12, 16, 24)}
    reserve = max(grid, key=grid.get)/100
    # One schedule per failure, never count the same label four times.
    quote = index % len(ends)
    chosen = torch.where(margins > reserve+1e-12, torch.stack(ends), 0)[quote, index]
    p = (cause(x[index, chosen])/temperature).softmax(-1)
    peak, label = p.max(-1)
    right = label+1 == torch.tensor([r["causes"] for r in rows])
    for j in range(50, 100):
        n = int((peak >= j/100).sum())
        correct = int(((peak >= j/100) & right).sum())
        if n >= 100 and 5*correct >= 4*n:
            return temperature, reserve, j/100, dict(grid=grid, n=n, correct=correct)
    return temperature, reserve, 1., dict(grid=grid, n=0, correct=0)


def packed(net):
    # Split input weights for Rust's two fixed-width arrays.
    data = export(net)
    weights = data["hidden"]["weight"]
    data["history"] = [row[32:] for row in weights]
    data["hidden"]["weight"] = [row[:32] for row in weights]
    return data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    args.dest.mkdir(exist_ok=False)
    audit = []

    def batch(seed):
        streams, info = population(args.exe, seed, FIT[seed])
        audit.append(info)
        print(info, flush=True)
        return streams

    observer = fit([[symbol(r) for r in s] for s in batch(20101)])
    print(observer, flush=True)
    parts = split(batch(20107), observer)
    gain, ga = select(parts, marginal)
    cause, ca = select(parts, diagnosis)
    del parts
    parts = split(batch(20113), observer)
    option, op = select(parts, lambda rows: opportunities(rows, gain),
                        objective=lambda net, x, y: F.mse_loss(net(x), y))
    del parts
    rows = augment(batch(20117), observer, False)
    temp, reserve, threshold, cal = calibrate(rows, gain, option, cause)
    dataset = sha256("".join(a["sha256"] for a in audit).encode()).hexdigest()
    model = dict(format="yunxi-drift/1", domain="synthetic", dataset=dataset, observer=observer,
                 gain=packed(gain), option=packed(option), cause=packed(cause),
                 temperature=temp, reserve=reserve, threshold=threshold)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    digest = sha256(raw).hexdigest()
    meta = dict(audit=audit, model=digest, prices=PRICES, gain=ga, option=op, cause=ca,
                torch=str(torch.__version__), calibration=cal)
    (args.dest/"model.json").write_bytes(raw)
    (args.dest/"model.sha256").write_text(digest+"\n")
    (args.dest/"fit.json").write_text(json.dumps(meta, indent=2, sort_keys=True)+"\n")
    print(digest, temp, reserve, threshold, cal, flush=True)


if __name__ == "__main__":
    main()
