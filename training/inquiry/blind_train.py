"""Fit a causal context observer and conditional value/diagnosis heads."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch
from torch.nn import functional as F

from audit import PRICES, check
from blind_data import FIT, population
from blind_budget import fit
from blind_features import augment, examples
from drift_train import calibrate, packed
from plan_train import marginal, opportunities
from train import diagnosis, export, select, setup


def split(streams, observer):
    n = len(streams)*4//5
    n -= n % 4
    return dict(train=augment(streams[:n], observer, True), validation=augment(streams[n:], observer, False))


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

    data = batch(40103)
    observer, obs = select(dict(train=data[:256], validation=data[256:]), examples, width=3, hidden=24,
                           objective=lambda n, x, y: F.cross_entropy(n(x), y))
    del data
    parts = split(batch(40109), observer)
    gain, ga = select(parts, marginal)
    cause, ca = select(parts, diagnosis)
    del parts
    parts = split(batch(40113), observer)
    option, op = select(parts, lambda rows: opportunities(rows, gain),
                        objective=lambda n, x, y: F.mse_loss(n(x), y))
    del parts
    rows = augment(batch(40119), observer, False)
    temp, reserve, threshold, cal = calibrate(rows, gain, option, cause)
    budget, curves = fit(batch(40123), observer, gain, option, reserve)
    check([a["seed"] for a in audit] == list(FIT), "unexpected calibration order")
    dataset = sha256("".join(a["sha256"] for a in audit).encode()).hexdigest()
    model = dict(format="yunxi-blind/1", domain="synthetic", dataset=dataset,
                 observer=dict(context=export(observer), budget=budget), gain=packed(gain),
                 option=packed(option), cause=packed(cause), temperature=temp, reserve=reserve, threshold=threshold)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    digest = sha256(raw).hexdigest()
    meta = dict(audit=audit, model=digest, prices=PRICES, observer=obs, gain=ga, option=op, cause=ca,
                torch=str(torch.__version__), calibration=cal, budget=curves)
    (args.dest/"model.json").write_bytes(raw)
    (args.dest/"model.sha256").write_text(digest+"\n")
    (args.dest/"fit.json").write_text(json.dumps(meta, indent=2, sort_keys=True)+"\n")
    print(digest, temp, reserve, threshold, budget, flush=True)


if __name__ == "__main__":
    main()
