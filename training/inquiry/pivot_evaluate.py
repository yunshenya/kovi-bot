"""Rebuild fitting fingerprints and independently verify every held decision."""
import argparse
import json
from pathlib import Path

from audit import check
from blind_data import CONDITIONS
from metrics import BOOTSTRAP_SEED, DRAWS
from pivot_data import FIT, NAMES, RECHECK, RECHECK_STREAMS, RETEST, REVIEW, STREAMS, TEST, population
import pivot_metrics
from pivot_replay import controls, load, load_review, verify_stream
from tempo_evaluate import verify_heads
from train import setup
import trust_evaluate


def validate(exe, logs, extra, additional=()):
    trust_evaluate.validate(exe, logs[:-1], (*FIT, *TEST, *REVIEW, *RETEST, *additional))
    for audit in [*logs[-1]["audit"], *extra]:
        rows, actual = population(exe, audit["seed"], audit["streams"])
        check(actual == audit, "pivot training data changed")
        del rows


def evaluate(exe, seed, base, previous, old, horizon, gate, revision, trust, model, review=None):
    names, count = (RECHECK, RECHECK_STREAMS) if review is not None else (NAMES, STREAMS)
    streams, audit = population(exe, seed, count, held=True, recheck=review is not None)
    error = max(verify_stream(s, base, previous, old, horizon, gate, revision, trust, model, review)
                for s in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    for net, arms in controls(horizon, model["policy"], names):
        verify_heads(streams, base, net, parity, arms)
    check(parity["decisions"] == audit["failures"]*len(names)*len(CONDITIONS), "missing decisions")
    score = pivot_metrics.summarize if review is None else pivot_metrics.review
    return dict(audit=audit, parity=parity, **score(streams))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--recheck", action="store_true")
    args = parser.parse_args()
    setup()
    *models, logs = load()
    review, info = load_review(logs[-1]["model"]) if args.recheck else (None, None)
    validate(args.exe, logs, info["audit"] if info else [])
    result = dict(model=logs[-1]["model"], previous=logs[-2]["model"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, *models, review)
                               for seed in (RETEST if args.recheck else TEST)})
    if info:
        result["review"] = info["model"]
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
