"""Calibrate selective attribution without changing the purchased evidence or actions."""
import argparse
from bisect import bisect_right
from hashlib import sha256
import json
from pathlib import Path

from audit import check
from drift_data import QUOTES, ROOT, population
from drift_replay import verify_stream, weights

TRAIN = 20131
TEST = (241031, 247067)
N = 192


def cell(r, run):
    d = run["dynamic"]
    if d["cause"] is None:
        return None
    bin_id = bisect_right((.60, .75, .90), d["confidence"])-1
    if bin_id < 0:
        return None
    return int(r["prior"]["learning"]), int(d["prediction"] == run["second_opinion"]), bin_id


def fit(streams):
    import numpy as np
    from drift_metrics import draws

    totals = np.zeros((len(streams), 2, 2, 3, 2), dtype=int)
    for i, rows in enumerate(streams):
        for r in rows:
            if r["passed"]:
                continue
            run = r["runs"][r["tick"] % len(QUOTES)]
            key = cell(r, run)
            if key is not None:
                totals[(i, *key)] += (1, run["dynamic"]["prediction"] == r["causes"])
    samples = draws([s[0]["stream"] for s in streams]) @ totals.reshape(len(streams), -1)
    samples = samples.reshape((-1, 2, 2, 3, 2))
    lower = np.quantile(samples[..., 1]/np.maximum(1, samples[..., 0]), .05, axis=0)
    n, correct = totals.sum(axis=0).transpose(3, 0, 1, 2)
    support = (totals[..., 0] > 0).sum(axis=0)
    allow = (n >= 50) & (support >= 10) & (lower >= .80)
    return allow.tolist(), dict(n=n.tolist(), streams=support.tolist(),
                                correct=correct.tolist(), lower=lower.tolist())


def policy():
    raw = (ROOT/"review.json").read_bytes()
    data = json.loads(raw)
    meta = json.loads((ROOT/"review_fit.json").read_text())
    check(sha256(raw).hexdigest() == meta["digest"] == (ROOT/"review.sha256").read_text().strip()
          and data["model"] == weights()[1]["model"] and data["dataset"] == meta["audit"]["sha256"]
          and (meta["audit"]["seed"], meta["audit"]["streams"]) == (TRAIN, N), "invalid review metadata")
    return data, meta


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    model, meta = weights()
    streams, audit = population(args.exe, TRAIN, N, review=True)
    for s in streams:
        verify_stream(s, model)
    allow, stats = fit(streams)
    data = dict(format="yunxi-drift-review/1", domain="synthetic", model=meta["model"],
                dataset=audit["sha256"], allow=allow)
    raw = (json.dumps(data, separators=(",", ":"), allow_nan=False)+"\n").encode()
    digest = sha256(raw).hexdigest()
    args.out.mkdir(exist_ok=False)
    (args.out/"review.json").write_bytes(raw)
    (args.out/"review.sha256").write_text(digest+"\n")
    report = dict(digest=digest, audit=audit, stats=stats)
    (args.out/"review_fit.json").write_text(json.dumps(report, indent=2, sort_keys=True)+"\n")
    print(data)


if __name__ == "__main__":
    main()
