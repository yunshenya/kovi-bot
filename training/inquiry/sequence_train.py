"""Fit marginal gains, direct success, complementarity and redundant second tests."""
import argparse
from pathlib import Path

import torch

from audit import PRICES, check
from drift_train import packed
from realize_replay import load
from realize_train import save
from regret_train import augment
from scarcity_train import batch
from sequence_data import CALIBRATE, DEMAND, DEV, FIT, TRAIN, population
from train import PREFIX, RUNS, fit, setup

WIDTH = 18


def targets(hits):
    """High-price qualification is the common training target for both tariffs."""
    child = torch.tensor([[m | bit for bit in PREFIX[1:]] for m in PREFIX])
    cost = torch.tensor([sum(v for j, v in enumerate(PRICES["costly"]) if m & (1 << j))
                         for m in range(7)])
    total = hits.sum(-1)
    ok = ((hits[..., 1]-hits[:, :1, 1] >= 2) & (100*(total-total[:, :1]) > cost))
    direct = ok[:, PREFIX[1:]]
    pair = ok[:, child] & ((child & (child-1)) != 0)
    required = pair & ~direct.any(1)[:, None, None]
    redundant = pair & direct[:, None]
    advantage = (total[:, child]-total[:, PREFIX].amax(1)[:, None, None]).clamp_min(0)
    increment = hits[:, child]-hits[:, PREFIX, None]
    return torch.cat((increment.sum(-1), increment[..., 1], advantage,
                      direct[:, None].expand_as(pair), required, redundant), -1).double()


def loss(net, x, y):
    # Train standalone success at the root. Pair-specific fields are defined
    # only after paying for one reading. Never supervise a repeated channel.
    error = (net(x)-y).square().reshape(-1, 6, 3)
    available = x[:, :3] == 0
    root = available.all(1, keepdim=True)
    def mean(values, mask):
        return (values*mask).sum()/mask.sum().clamp_min(1)

    common = mean(error[:, 0]+error[:, 1], available)
    direct = mean(error[:, 3], root & available)
    extra = mean(error[:, 2]+error[:, 4]+error[:, 5], ~root & available)
    return (common+direct+extra)/6


def examples(data):
    inputs, labels = [], []
    for contexts, (x, hits, _, _) in data:
        inputs.append(augment(x, contexts))
        labels.append(targets(hits))
    return torch.cat(inputs).flatten(0, 1), torch.cat(labels).flatten(0, 1)


def train(training, dev):
    heads, runs = [], []
    for seed in RUNS:
        net, log = fit(training, dev, seed, width=WIDTH, objective=loss)
        heads.append(packed(net))
        runs.append(log)
        print(log, flush=True)
    return heads, runs


def read(exe, seed, count, models, joint):
    streams, audit = population(exe, seed, count)
    contexts = [r["context"] for stream in streams for r in stream if not r["passed"]]
    return audit, (contexts, batch(streams, models, joint))


def main(exe, dest):
    from sequence_budget import calibrate

    setup()
    models, joint, scarcity, outlook, _, realize, source, *_ = load()
    audits = []

    def split(seeds):
        for seed, count in seeds.items():
            audit, data = read(exe, seed, count, models, joint)
            audits.append(audit)
            print(audit, flush=True)
            yield data

    heads, runs = train(examples(split(TRAIN)), examples(split(DEV)))
    demand = list(split(DEMAND))
    valid, = split(CALIBRATE)
    check([a["seed"] for a in audits] == list(FIT), "missing sequence practice streams")
    curves, record = calibrate(scarcity, outlook, realize, heads, demand, valid)
    save(dest, audits, source, heads, runs, curves, record, schema="yunxi-sequence/1")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    main(args.exe, args.dest)
