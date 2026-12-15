"""Learn distributions of paid readings from strictly pre-purchase evidence."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch
from torch.nn import functional as F

from audit import PRICES, check
from drift_train import packed
from outlook_data import CALIBRATE, DEMAND, DEV, TRAIN, flags, population, symbols
from scarcity_replay import load
from scarcity_train import batch
from train import RUNS, fit, setup


def examples(streams, x):
    rows = [r for s in streams for r in s if not r["passed"]]
    inputs = x[:, 0].clone()
    check(not inputs[:, :3].any() and len(inputs) == len(rows), "expected empty evidence")
    inputs[:, :3] = torch.tensor([flags(r["context"]) for r in rows])
    labels = [[order.index(lamp) for order, lamp in zip(symbols(r["context"]), r["readings"], strict=True)]
              for r in rows]
    return inputs, torch.tensor(labels, dtype=torch.long)


def loss(net, x, y):
    return F.cross_entropy(net(x).reshape(-1, 4), y.reshape(-1))


def prepare(exe):
    setup()
    models, joint, scarcity, _, source = load()
    audits = []

    def read(seed, count):
        streams, audit = population(exe, seed, count)
        audits.append(audit)
        print(audit, flush=True)
        return streams, batch(streams, models, joint)

    def split(seeds):
        parts = []
        for seed, count in seeds.items():
            streams, data = read(seed, count)
            parts.append(examples(streams, data[0]))
            del streams, data
        return tuple(torch.cat(v) for v in zip(*parts, strict=True))

    training, dev = split(TRAIN), split(DEV)
    heads, runs = [], []
    for seed in RUNS:
        net, run = fit(training, dev, seed, width=12, objective=loss)
        heads.append(net)
        runs.append(run)
        print(run, flush=True)
    logits = torch.stack([net(dev[0]).detach() for net in heads]).mean(0).reshape(-1, 3, 4)
    base = torch.stack([torch.bincount(y, minlength=4) for y in training[1].T]).double()+1
    reference = base.log().expand_as(logits)
    validation = {name: dict(loss=F.cross_entropy(z.flatten(0, 1), dev[1].flatten()).item(),
                             accuracy=(z.argmax(-1) == dev[1]).double().mean().item())
                  for name, z in (("learned", logits), ("frequency", reference))}
    print(validation, flush=True)
    streams, (_, hits, order, states) = read(*next(iter(DEMAND.items())))
    del streams
    valid, data = read(*next(iter(CALIBRATE.items())))
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-outlook/1", domain="synthetic", dataset=digest,
                 source=source["model"], heads=[packed(h) for h in heads])
    info = dict(audit=audits, prices=PRICES, runs=runs, torch=str(torch.__version__), validation=validation)
    return model, info, scarcity, (hits.numpy(), order, states), [r["context"] for s in valid
                                                               for r in s if not r["passed"]], data


def save(model, info, scarcity, demand, contexts, data, dest):
    from outlook_budget import calibrate

    policy, record = calibrate(model, scarcity, demand, contexts, data)
    model.update(policy)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info.update(model=sha256(raw).hexdigest(), **record)
    dest.mkdir(exist_ok=False)
    (dest/"model.json").write_bytes(raw)
    (dest/"model.sha256").write_text(info["model"]+"\n")
    (dest/"fit.json").write_text(json.dumps(info, sort_keys=True, indent=2, allow_nan=False)+"\n")
    print(info["model"], {k: {p: v for p, v in curve.items() if p != "tables"}
                          for k, curve in policy.items()}, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    save(*prepare(args.exe), args.dest)
