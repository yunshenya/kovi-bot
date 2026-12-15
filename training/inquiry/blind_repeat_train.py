"""Calibrate the price of tied-up funds and recently purchased evidence."""
import argparse
from hashlib import sha256
from itertools import product
import json
from pathlib import Path

import torch

from blind_data import CONDITIONS, FIT, ROOT, population
from blind_features import augment
from blind_replay import premium
from confirm_train import restore
from drift_evaluate import head
from drift_replay import weights
from plan_train import quoted
from replay import mask
from train import encode, setup

SEED, STREAMS = 40139, 160
SCALES = (0, 25, 50, 75, 100)
FEES = (0, 5, 10, 20, 35, 50, 75, 100, 150)


def simulate(events, budget, scale, fee):
    prices, cash = CONDITIONS["costly"]
    prices = list(prices)
    last = {}
    net = repeats = wasted = 0
    for tick, signature, gains, hits in events:
        rate = premium(budget, prices, 179-tick, cash)*scale//100
        recent = [tick-last.get((signature, k), -10) <= 5 for k in range(3)]
        path = []
        for _ in range(2):
            values = gains[mask(path)]
            high, choice = 0., None
            for k, price in enumerate(prices):
                utility = values[k]-price*(100+rate)/10000-fee*recent[k]/100
                if k not in path and price <= cash and utility > high+1e-12:
                    high, choice = utility, k
            if choice is None:
                break
            path.append(choice)
            cash -= prices[choice]
        m = mask(path)
        for k in path:
            if recent[k]:
                repeats += 1
                wasted += 100*(hits[m]-hits[m ^ (1 << k)]) <= prices[k]
            last[signature, k] = tick
        net += 100*(hits[m]-hits[0])-sum(prices[k] for k in path)
    return net, repeats, wasted


def select(streams, budget):
    grid = []
    for scale, fee in product(SCALES, FEES):
        values = [simulate(s, budget, scale, fee) for s in streams]
        net, repeats, wasted = map(sum, zip(*values, strict=True))
        grid.append(dict(scale=scale, fee=fee, net_cents=net, repeats=repeats, wasted=wasted,
                         objective=net-15*wasted))
    return max(grid, key=lambda row: row["objective"]), grid


@torch.no_grad()
def prepare(streams, model):
    observer = restore(model["observer"]["context"], 22, 3)
    rows = augment(streams, observer, False)
    x = encode(rows)
    prices, _ = CONDITIONS["costly"]
    scores = head(model, "gain", 3)(x)
    option = head(model, "option", 3)(quoted(x, torch.tensor(prices)/100))
    scores[:, 0] += option.clamp_min(0.)-model["reserve"]
    predictions = iter(scores.tolist())
    return [[(r["tick"], tuple(r["x"][0][3:6]), next(predictions), [b["hits"] for b in r["branches"]])
             for r in s if not r["passed"]] for s in streams]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    model, meta = weights(ROOT, FIT)
    streams, audit = population(args.exe, SEED, STREAMS)
    chosen, grid = select(prepare(streams, model), model["observer"]["budget"])
    config = dict(format="yunxi-repeat/1", model=meta["model"], dataset=audit["sha256"],
                  scale=chosen["scale"], fee=chosen["fee"])
    raw = (json.dumps(config, separators=(",", ":"))+"\n").encode()
    digest = sha256(raw).hexdigest()
    report = dict(audit=audit, source=meta["model"], model=digest, grid=grid, selected=chosen)
    args.dest.mkdir(exist_ok=False)
    (args.dest/"repeat.json").write_bytes(raw)
    (args.dest/"repeat.sha256").write_text(digest+"\n")
    (args.dest/"repeat_fit.json").write_text(json.dumps(report, indent=2, sort_keys=True)+"\n")
    print(digest, chosen, audit)


if __name__ == "__main__":
    main()
