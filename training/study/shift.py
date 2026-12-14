"""Fresh-world follow-up. Validate a frozen, diagnostic-only T02 intercept after a clock shock."""
import argparse
import json
from pathlib import Path

import numpy as np
import torch

from data import check, generate
from heads import Batch, primary
from metrics import BOOTSTRAP_SEED, calibration, paired_gain
from replay import replay


def score(study, report, actual):
    task, split = "T02", "shift"
    stream = next(s for s in report["streams"] if (s["task"], s["split"]) == (task, split))
    offset = stream["log_odds_offset"]
    b = Batch(task, study.rows[task][split])
    raw = primary(task, torch.tensor(actual[task, split])).numpy()
    y = b.truth.numpy()
    visible = b.observed.numpy()
    prior = np.asarray(actual[task, split, "eligible"]) & visible
    corrected = np.asarray(actual[task, split, "corrected"], dtype=float)
    used = np.isfinite(corrected)
    valid = visible & used
    # Independently check the alarm fired after 64 scored worlds. No forecast
    # used for fitting may enter the paired post-alarm comparison.
    n = len(b.groups)
    fit_groups = prior.reshape(n, -1).any(1)
    check(fit_groups.sum() == 64 and fit_groups[:64].all() and used.any()
          and np.flatnonzero(fit_groups)[-1] < np.flatnonzero(used.reshape(n, -1).any(1))[0],
          "post-alarm outcomes in intercept fit")
    adjusted = 1 / (1 + (1-raw)/raw * np.exp(-offset))
    check(abs((adjusted[prior]-y[prior]).sum() + offset) < 1e-7
          and np.allclose(adjusted[used], corrected[used], atol=1e-9, rtol=0),
          "invalid lagged calibration")
    # Also compare an intercept-only estimate from the same newly closed data.
    predictions = dict(rule=b.rule.numpy(), uncorrected=raw, corrected=corrected,
                       recent_rate=np.full_like(raw, y[prior].mean()))
    loss = {k: (p-y)**2 for k, p in predictions.items()}
    draws = np.random.default_rng(BOOTSTRAP_SEED).integers(64, n, size=(1000, n-64))
    # Exclude the fitting period from the bootstrap population as well.
    changes = paired_gain({k: -v.reshape(n, -1)[64:].flatten() for k, v in loss.items()},
                          "corrected", ("rule", "uncorrected", "recent_rate"),
                          valid.reshape(n, -1)[64:].flatten(), draws - 64)
    return dict(dataset_sha256=study.audit["sha256"], trace=report["rule_trace"],
                fit_worlds=int(fit_groups.sum()), fit_rows=int(prior.sum()),
                scored_worlds=int(valid.reshape(n, -1).any(1).sum()), scored_rows=int(valid.sum()),
                offset=offset, brier={k: float(v[valid].mean()) for k, v in loss.items()},
                calibration={k: calibration(y[valid], v[valid], True) for k, v in predictions.items()},
                reduction=changes)


def groups(study):
    return {g for splits in study.rows.values() for rows in splits.values() for g, _ in rows}


def follow_up(agent, directory):
    torch.set_default_dtype(torch.float64)
    torch.set_num_threads(1)
    used = groups(generate(agent))
    results = {}
    for seed in (11, 73, 109):
        study = generate(agent, seed=seed)
        new = groups(study)
        check(used.isdisjoint(new), "reused worlds")
        used.update(new)
        report, raw = replay(agent, study, directory, embedded=False)
        results[seed] = score(study, report, raw)
        del study
    return dict(scope="synthetic T02 diagnostic only", models_sha256=report["model_sha256"],
                seeds=results)


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("agent", type=Path)
    p.add_argument("directory", type=Path)
    a = p.parse_args()
    print(json.dumps(follow_up(a.agent, a.directory), sort_keys=True, indent=2, allow_nan=False))
