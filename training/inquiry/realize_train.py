"""Fit conditional channel gains and the incremental value of combining evidence."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch

from audit import PRICES, check
from drift_train import packed
from realize_data import CALIBRATE, DEMAND, DEV, TRAIN, population
from regret_replay import load
from regret_train import augment
from scarcity_train import batch
from train import PREFIX, RUNS, fit, setup


def targets(hits):
    # The last head tests whether two readings beat stopping AND every direct
    # reading. The root has no pair, so it cannot claim any synergy.
    child = torch.tensor([[m | (1 << i) for i in range(3)] for m in PREFIX])
    total = hits.sum(-1)
    baseline = total[:, PREFIX].amax(1)
    delta = hits[:, child]-hits[:, PREFIX, None]
    gain = delta.sum(-1)
    synergy = total[:, child] > baseline[:, None, None]
    return torch.cat((gain, delta[..., 1], gain > 0, synergy), -1).double()


def loss(net, x, y):
    # Equal weight per available next channel. Already bought readings have
    # no further intervention, even if a branch target happens to be nonzero.
    errors = (net(x)-y).square().reshape(-1, 4, 3)
    return errors.mean(1)[x[:, :3] == 0].mean()


def examples(data):
    xs, ys = [], []
    for contexts, (x, hits, _, _) in data:
        xs.append(augment(x, contexts))
        ys.append(targets(hits))
    return torch.cat(xs).flatten(0, 1), torch.cat(ys).flatten(0, 1)


def train(training, dev):
    heads, runs = [], []
    for seed in RUNS:
        net, log = fit(training, dev, seed, width=12, objective=loss)
        heads.append(packed(net))
        runs.append(log)
        print(log, flush=True)
    return heads, runs


def read(exe, seed, count, models, joint):
    streams, audit = population(exe, seed, count)
    contexts = [r["context"] for stream in streams for r in stream if not r["passed"]]
    return audit, (contexts, batch(streams, models, joint))


def save(dest, audits, source, heads, runs, curves, record, *, schema="yunxi-realize/1"):
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format=schema, domain="synthetic", dataset=digest,
                 source=source["model"], heads=heads, **curves)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(audit=audits, prices=PRICES, torch=str(torch.__version__), runs=runs,
                model=sha256(raw).hexdigest(), **record)
    dest.mkdir(exist_ok=False)
    (dest/"model.json").write_bytes(raw)
    (dest/"model.sha256").write_text(info["model"]+"\n")
    (dest/"fit.json").write_text(json.dumps(info, sort_keys=True, separators=(",", ":"), allow_nan=False)+"\n")
    print(info["model"], {k: {p: v for p, v in c.items() if p != "losses"} for k, c in curves.items()})


def main(exe, dest):
    from realize_budget import calibrate

    setup()
    models, joint, scarcity, outlook, regret, source, *_ = load()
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
    check(len(audits) == len(TRAIN)+len(DEV)+len(DEMAND)+len(CALIBRATE), "missing practice stream")
    curves, record = calibrate(scarcity, outlook, regret, heads, demand, valid)
    save(dest, audits, source, heads, runs, curves, record)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    main(args.exe, args.dest)
