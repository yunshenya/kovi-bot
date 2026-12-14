"""Score frozen candidates and independently replay every held-out world through Rust."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch

from data import HELD_OUT, check, generate
from heads import Batch
from metrics import summarize
from replay import replay


def gates(task, result):
    loss = result["loss_reduction"][result["best_simple"]]
    checks = {"beats_best_simple_loss": loss["ci95"][0] > 0}
    if task == "T02":
        checks["relative_brier_at_least_5pct"] = (loss["relative"] or 0) >= .05
    else:
        best = result["best_simple_utility"]
        checks["beats_best_simple_utility"] = result["utility_gain"][best]["ci95"][0] > 0
    if task == "T27":
        checks["beats_rest"] = result["utility_gain"]["rest"]["ci95"][0] > 0
        checks["avoids_pure_noise"] = result["practice"]["actions"][result["selected"]]["pure_noise"] == 0
    return checks


def evaluate(agent, directory, embedded):
    torch.set_default_dtype(torch.float64)
    torch.set_num_threads(1)
    meta = json.loads((directory / "fit.json").read_text())
    study = generate(agent)
    check(study.audit == meta["audit"], "dataset changed since training")
    pred_path = directory / "predictions.npz"
    check(sha256(pred_path.read_bytes()).hexdigest() == meta["predictions_sha256"],
          "predictions do not match fit")
    shadow, actual = replay(agent, study, directory, embedded)
    check(meta["models_sha256"] == shadow["model_sha256"], "unexpected model")
    report = dict(domain="synthetic", dataset_sha256=study.audit["sha256"], shadow=shadow,
                  parity_tolerance=1e-7, tasks={})
    with np.load(pred_path, allow_pickle=False) as predictions:
        for task, run in meta["training"].items():
            result = report["tasks"][task] = {"mode": "rule", "splits": {}}
            for split in HELD_OUT:
                b = Batch(task, study.rows[task][split])
                prefix = f"{task}_{split}_"
                scores = {k.removeprefix(prefix): predictions[k]
                          for k in predictions.files if k.startswith(prefix)}
                expected = scores.pop("full")
                rust = np.asarray(actual[task, split])
                check(rust.shape == expected.shape, "Rust output shape changed")
                error = float(np.abs(rust-expected).max())
                check(error <= report["parity_tolerance"], "Rust/PyTorch divergence")
                scores["rule"] = b.rule.numpy()
                stats = summarize(b, scores, expected, run["selected"])
                stats["rust"] = dict(outputs=int(rust.size), max_abs_error=error)
                stats["checks"] = gates(task, stats)
                result["splits"][split] = stats
            result["passes_both"] = all(all(s["checks"].values()) for s in result["splits"].values())
    return report


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("agent", type=Path)
    p.add_argument("directory", type=Path, help="output of train.py, including predictions.npz")
    p.add_argument("--embedded", action="store_true", help="check the binary's built-in release")
    a = p.parse_args()
    print(json.dumps(evaluate(a.agent, a.directory, a.embedded), sort_keys=True,
                     ensure_ascii=False, indent=2, allow_nan=False))
