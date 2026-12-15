"""Fit conditional evidence returns, then learn future budget prices on disjoint streams."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch

from audit import PRICES, check
from drift_train import packed
from horizon_budget import calibrate
from horizon_data import FIT, RECEIPTS, population
import lead_filter
from tempo_replay import load
from tempo_train import examples, loss, targets
from train import RUNS, fit, setup


def train(batch):
    x, hits, order = batch
    y = targets(hits)
    training = order[:, 0] < 512
    parts = [(x[a].flatten(0, 1), y[a].flatten(0, 1)) for a in (training, ~training)]
    models, logs = [], []
    for seed in RUNS:
        head, record = fit(*parts, seed, width=9, objective=loss)
        print(record, flush=True)
        models.append(head)
        logs.append(record)
    return models, logs


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("observer", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    _, _, old, logs = load()
    lead = json.loads((args.observer/"model.json").read_bytes())
    observer = json.loads((args.observer/"fit.json").read_bytes())
    audit = list(observer["audit"])
    check(lead_filter.valid(lead) and [(a["seed"], a["streams"]) for a in audit] == list(RECEIPTS.items()),
          "wrong lead training population")

    def batch(seed):
        rows, meta = population(args.exe, seed, FIT[seed])
        print(meta, flush=True)
        audit.append(meta)
        return examples(rows, lead_filter.predict_all(rows, lead, old["speed"]))

    heads, runs = train(batch(70111))
    x, hits, order = batch(70133)
    with torch.no_grad():
        predictions = torch.stack([head(x) for head in heads]).mean(0)
    pricing, calibration = calibrate(predictions, hits.numpy(), order)
    digest = sha256("".join(a["sha256"] for a in audit).encode()).hexdigest()
    model = dict(format="yunxi-horizon/1", domain="synthetic", dataset=digest, source=logs[-1]["model"],
                 lead=lead, heads=[packed(h) for h in heads], **pricing)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(model=sha256(raw).hexdigest(), prices=PRICES, audit=audit, observer=observer,
                runs=runs, calibration=calibration, torch=str(torch.__version__))
    args.dest.mkdir(exist_ok=False)
    (args.dest/"model.json").write_bytes(raw)
    (args.dest/"model.sha256").write_text(info["model"]+"\n")
    (args.dest/"fit.json").write_text(json.dumps(info, indent=2, sort_keys=True, allow_nan=False)+"\n")
    print(info["model"], flush=True)


if __name__ == "__main__":
    main()
