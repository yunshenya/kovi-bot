"""Fit all candidates on a freshly audited lab export. No adapters or external checkpoints."""
import argparse
from collections import defaultdict
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch

from data import HELD_OUT, generate, t02
from heads import Batch, SEEDS, calibrate, export, fit, output, primary, standardize


def frequency(train, batch):
    if train.task == "T02":
        target = ((None if z == -1 else z for z in seq) for seq in train.labels.tolist())
        rows = ((None, x, list(y), None, None) for x, y in zip(train.raw.tolist(), target, strict=True))
        # Reuse the original smoothed conditional table, grouped by unfinished / large.
        table = t02.fit(rows)
        return np.array([t02.probability(table[x[6], x[20]], 2000) for x in batch.raw.tolist()])

    def key(x):
        if train.task == "T21":
            return x[3], x[4], x[13] >= 0, x[14] >= 0
        return x[4], x[1], x[2]  # noise, practice size, reuse horizon

    totals = defaultdict(lambda: [0., 0.])
    weight = train.ipw * train.observed if train.task == "T21" else torch.ones_like(train.truth)
    prior = (weight * train.truth).sum().item() / weight.sum().item()
    for x, y, w in zip(train.raw.tolist(), train.truth.tolist(), weight.tolist(), strict=True):
        cell = totals[key(x)]
        cell[0] += y*w
        cell[1] += w
    return np.array([(a+2*prior)/(n+2) for a, n in (totals[key(x)] for x in batch.raw.tolist())])


def run_task(study, task, features, predictions):
    sets = {s: Batch(task, rows) for s, rows in study.rows[task].items()}
    scaling = standardize(sets)
    train, val, cal = sets["train"], sets["validation"], sets["calibration"]
    check_names = {}
    for split in HELD_OUT:
        check_names[split] = f"{task}_{split}_"
        predictions[check_names[split]+"frequency"] = frequency(train, sets[split])

    candidates, runs = {}, {}
    for name, seed in [("linear", SEEDS[0])] + [(str(s), s) for s in SEEDS]:
        net, info = fit(train, val, seed, linear=name == "linear")
        candidates[name] = net
        runs[name] = info
        print(task, name, info, flush=True)
    # Lock the checkpoint before any calibration or final scoring.
    winner = min(map(str, SEEDS), key=lambda name: runs[name]["validation_loss"])
    with torch.no_grad():
        for name, model in candidates.items():
            params = calibrate(model, cal)
            runs[name].update(params)
            for split, prefix in check_names.items():
                y = output(task, model(sets[split].x), **params)
                predictions[prefix+name] = primary(task, y).numpy()
                if name == winner:
                    predictions[prefix+"full"] = y.numpy()
        bundle = export(task, features, scaling, candidates[winner], runs[winner], cal)
    if task == "T02":
        # Is any gain just dependence on the previous scheduler? Refit without
        # busy / pending wake / remaining time AND their validity flags.
        for batch in sets.values():
            batch.x[:, [28, 29, 30, 60, 61, 62]] = 0
        net, runs["no_wake"] = fit(train, val, int(winner))
        params = calibrate(net, cal)
        runs["no_wake"].update(params)
        with torch.no_grad():
            for split, prefix in check_names.items():
                y = output(task, net(sets[split].x), **params)
                predictions[prefix+"no_wake"] = primary(task, y).numpy()
    return bundle, dict(selected=winner, runs=runs)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("agent", type=Path)
    parser.add_argument("directory", type=Path, help="new directory (never overwrite a release)")
    args = parser.parse_args()
    torch.set_default_dtype(torch.float64)
    torch.set_num_threads(1)
    torch.use_deterministic_algorithms(True)
    study = generate(args.agent)
    directory = args.directory
    directory.mkdir(exist_ok=False)
    print("Audited", study.audit["sha256"], flush=True)
    models, predictions = [], {}
    meta = dict(torch=str(torch.__version__), numpy=np.__version__, audit=study.audit,
                optimizer="AdamW", learning_rate=.001, weight_decay=.0001, clip=1.,
                max_epochs=30, patience=4, batch_size=128, dtype="float64", training={})
    for spec in study.schema["tasks"]:
        model, summary = run_task(study, **spec, predictions=predictions)
        models.append(model)
        meta["training"][spec["task"]] = summary
    manifest = dict(format="yunxi-dense/1", schema=study.schema["schema"],
                    dataset_sha256=study.audit["sha256"], expires=1830297600,
                    domain="synthetic", fallback="rule", edges_ms=study.schema["edges_ms"],
                    models=models)
    raw = (json.dumps(manifest, separators=(",", ":"), allow_nan=False)+"\n").encode()
    meta["models_sha256"] = sha256(raw).hexdigest()
    (directory / "models.json").write_bytes(raw)
    (directory / "models.sha256").write_text(meta["models_sha256"]+"\n")
    # Local scratch for paired scores and cross-language replay. No pickle.
    pred_path = directory / "predictions.npz"
    np.savez_compressed(pred_path, **predictions)
    meta["predictions_sha256"] = sha256(pred_path.read_bytes()).hexdigest()
    (directory / "fit.json").write_text(json.dumps(meta, sort_keys=True, indent=2)+"\n")


if __name__ == "__main__":
    main()
