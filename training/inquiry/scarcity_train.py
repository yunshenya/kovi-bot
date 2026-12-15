"""Learn probe returns, then the cost of losing access to future offers."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch

from audit import PRICES, check
from drift_train import packed
from joint_replay import load
from joint_train import histories
from revise_train import frozen, receipts_for
from scarcity_data import CALIBRATE, DEMAND, DEV, TRAIN, population, state
from tempo_train import examples, loss, targets
from train import RUNS, fit, setup


@torch.no_grad()
def batch(streams, models, joint):
    z = histories(models, receipts_for(streams))
    current, later = frozen(joint["joint"]["observer"], 6)(z).chunk(2, -1)
    base = z[..., :3].log()
    p = .8*(base+current).softmax(-1)+.2*(base+later).softmax(-1)
    predictions = [[dict(p=v, mode=m, rate=a) for v, m, a in zip(*s, strict=True)]
                   for s in zip(p.tolist(), z[..., 12:15].tolist(), z[..., 16].tolist(), strict=True)]
    labels = np.array([[state(r["p"], r["mode"]) for r in s] for s in predictions])
    return (*examples(streams, predictions), labels)


def estimators(train, dev):
    def flatten(parts):
        x, hits = zip(*[(v[0], v[1]) for v in parts], strict=True)
        return torch.cat(x).flatten(0, 1), targets(torch.cat(hits)).flatten(0, 1)

    training, validation = flatten(train), flatten(dev)
    heads, logs = [], []
    for seed in RUNS:
        head, run = fit(training, validation, seed, width=9, objective=loss)
        heads.append(head)
        logs.append(run)
        print(run, flush=True)
    return heads, logs


@torch.no_grad()
def offers(data, heads):
    x, hits, order, labels = data
    values = torch.stack([net(x) for net in heads]).mean(0)
    return values, hits.numpy(), order, labels


def prepare(exe):
    setup()
    models, joint, *_, info = load()
    audits = []

    def split(seeds):
        result = []
        for seed, count in seeds.items():
            streams, audit = population(exe, seed, count)
            audits.append(audit)
            print(audit, flush=True)
            result.append(batch(streams, models, joint))
            del streams
        return result

    heads, logs = estimators(split(TRAIN), split(DEV))
    demand, = split(DEMAND)
    valid, = split(CALIBRATE)
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-scarcity/1", domain="synthetic", dataset=digest,
                 source=info["model"], heads=[packed(h) for h in heads])
    record = dict(audit=audits, prices=PRICES, runs=logs, torch=str(torch.__version__))
    return model, record, offers(demand, heads), offers(valid, heads)


def save(model, record, demand, valid, dest):
    from scarcity_budget import calibrate

    policy, log = calibrate(demand, valid)
    model.update(policy)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    record.update(model=sha256(raw).hexdigest(), **log)
    check(set(model) == {"format", "domain", "dataset", "source", "heads", "cutoffs", "standard", "costly"},
          "incomplete policy")
    dest.mkdir(exist_ok=False)
    (dest/"model.json").write_bytes(raw)
    (dest/"model.sha256").write_text(record["model"]+"\n")
    (dest/"fit.json").write_text(json.dumps(record, sort_keys=True, indent=2, allow_nan=False)+"\n")
    print(record["model"], {q: (model[q]["weight"], model[q]["scale"], model[q]["flat"])
                            for q in ("costly", "standard")}, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    save(*prepare(args.exe), args.dest)
