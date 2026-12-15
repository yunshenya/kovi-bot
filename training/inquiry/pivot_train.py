"""Train selective correction, branch values and reserves on disjoint streams."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch

from audit import PRICES, check
from drift_train import packed
from horizon_budget import DEMAND, calibrate
from pivot_data import PRICING, VALUES, VALUE_TRAIN, population
import pivot_filter as pf
from pivot_observer import features, forecast, observe
from revise_train import frozen, receipts_for
from tempo_train import examples, loss, targets
from train import RUNS, fit, setup
from trust_replay import load


@torch.no_grad()
def batch(streams, parents, observer):
    x = features(parents, receipts_for(streams))
    out = frozen(observer["net"], 4)(x)
    p = (forecast(x, out, observer["threshold"])/observer["temperature"]).softmax(-1)
    predictions = [[dict(p=v, mode=m, rate=a) for v, m, a in zip(*s, strict=True)]
                   for s in zip(p.tolist(), x[..., 12:15].tolist(), x[..., 16].tolist(), strict=True)]
    return examples(streams, predictions)


def estimators(x, hits, order):
    y = targets(hits)
    training = order[:, 0] < VALUE_TRAIN
    check(training.any() and not training.all(), "empty action split")
    parts = [(x[a].flatten(0, 1), y[a].flatten(0, 1)) for a in (training, ~training)]
    heads, logs = [], []
    for seed in RUNS:
        net, record = fit(*parts, seed, width=9, objective=loss)
        heads.append(net)
        logs.append(record)
        print(record, flush=True)
    return heads, logs


def train(exe, dest):
    setup()
    _, _, *parents, logs = load()
    observer, record = observe(exe, parents)

    def data(split):
        (seed, count), = split.items()
        streams, audit = population(exe, seed, count)
        record["audit"].append(audit)
        print(audit, flush=True)
        return batch(streams, parents, observer)

    heads, runs = estimators(*data(VALUES))
    x, hits, order = data(PRICING)
    with torch.no_grad():
        values = torch.stack([head(x) for head in heads]).mean(0)
    pricing, trials = calibrate(values, hits.numpy(), order, count=sum(PRICING.values())-DEMAND,
                                score=pf.objective)
    digest = sha256("".join(a["sha256"] for a in record["audit"]).encode()).hexdigest()
    model = dict(format="yunxi-pivot/1", domain="synthetic", dataset=digest, source=logs[-1]["model"],
                 policy=dict(heads=[packed(h) for h in heads], **pricing), **observer)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    record.update(model=sha256(raw).hexdigest(), prices=PRICES, torch=str(torch.__version__),
                  value_training=VALUE_TRAIN, demand=DEMAND, runs=runs, pricing=trials)
    dest.mkdir(exist_ok=False)
    (dest/"model.json").write_bytes(raw)
    (dest/"model.sha256").write_text(record["model"]+"\n")
    (dest/"fit.json").write_text(json.dumps(record, indent=2, sort_keys=True, allow_nan=False)+"\n")
    print(record["model"], flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    train(args.exe, args.dest)
