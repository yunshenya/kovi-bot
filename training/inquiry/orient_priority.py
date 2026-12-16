"""A sparse priority rule for ordered, profitable and necessary purchases."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch
from torch.nn import functional as F

from audit import PRICES, check
from orient_data import OPEN, OPEN_DEV, ORDERS, PRIORITY_WEIGHT, QUANTILE
from orient_train import openings, pooled, predict, read, train
from outlook_budget import opportunities
from pathway_replay import load
from tempo_train import BITS
from train import setup


def required(hits, prices, reached):
    eligible, _ = opportunities(hits.numpy(), prices)
    masks = [BITS[i] | BITS[j] for i, j in ORDERS]
    necessary = eligible[:, masks] & ~eligible[:, BITS].any(1, keepdims=True)
    return reached*torch.from_numpy(necessary)


def candidates(data, after):
    hits = data[1][1]
    for key, (x, targets) in zip(("costly", "standard"), openings(data, after), strict=True):
        yield x, required(hits, PRICES[key], targets[:, 9:15])


def loss(net, x, y):
    return F.binary_cross_entropy_with_logits(net(x), y, pos_weight=x.new_tensor(PRIORITY_WEIGHT))


def cutoffs(heads, x):
    highest = predict(heads, x).max(1)
    return {key: float(np.quantile(highest[x[:, -1].numpy() == flag], QUANTILE))
            for key, flag in (("costly", 1), ("standard", 0))}


def fit_priority(split, dest):
    raw = (dest/"model.json").read_bytes()
    source = sha256(raw).hexdigest()
    check(source == (dest/"model.sha256").read_text().strip(), "unverified order policy")
    after = json.loads(raw)["after"]
    audits = []

    def examples(seeds):
        for audit, data in split(seeds):
            audits.append(audit)
            yield candidates(data, after)

    training, valid = pooled(examples(OPEN)), pooled(examples(OPEN_DEV))
    heads, runs = train(training, valid, 6, loss)
    thresholds = cutoffs(heads, valid[0])
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-orient-priority/1", domain="synthetic", source=source,
                 dataset=digest, heads=heads, **thresholds)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(model=sha256(raw).hexdigest(), audit=audits, runs=runs, torch=str(torch.__version__),
                positives=training[1].sum(0).long().tolist(), dev_positives=valid[1].sum(0).long().tolist(),
                weight=PRIORITY_WEIGHT, quantile=QUANTILE)
    (dest/"priority.json").write_bytes(raw)
    (dest/"priority.sha256").write_text(info["model"]+"\n")
    (dest/"priority_fit.json").write_text(json.dumps(info, sort_keys=True, indent=2, allow_nan=False)+"\n")
    print(info["model"], thresholds, flush=True)


def main(exe, dest):
    setup()
    models, joint = load()[2][:2]

    def split(seeds):
        for seed, count in seeds.items():
            yield read(exe, seed, count, models, joint)

    fit_priority(split, dest)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    main(args.exe, args.dest)
