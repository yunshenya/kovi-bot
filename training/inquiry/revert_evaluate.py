"""Validate parent training populations before comparing two independent cohorts."""
import argparse
import json
from pathlib import Path

from audit import check
from blind_data import CONDITIONS
from metrics import BOOTSTRAP_SEED, DRAWS
import pivot_evaluate
from revert_data import DYNAMIC, FIT, NAMES, QUOTA, RECHECK, RETEST, STREAMS, TEST, population
from revert_metrics import summarize
from revert_replay import load, quota_rule, verify_stream
from tempo_evaluate import verify_heads
from train import setup


def evaluate(exe, seed, models, balanced):
    streams, audit = population(exe, seed, RECHECK if balanced else STREAMS, held=True, balanced=balanced)
    error = max(verify_stream(s, *models) for s in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    policy = models[-3]["policy"]
    for names, rule in ((DYNAMIC, None), (QUOTA, quota_rule(models[-1]["cutoffs"]))):
        arms = [(n, policy, "horizon") for n in names]
        verify_heads(streams, models[0], policy, parity, arms, rule=rule)
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing decisions")
    return dict(audit=audit, parity=parity, **summarize(streams))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--balanced", action="store_true")
    args = parser.parse_args()
    setup()
    models, logs, reviewer, info = load(args.balanced)
    pivot_evaluate.validate(args.exe, logs, reviewer["audit"], (*FIT, *TEST, *RETEST))
    for audit in info["audit"]:
        rows, actual = population(args.exe, audit["seed"], audit["streams"])
        check(actual == audit, "revert training data changed")
        del rows
    result = dict(model=info["model"], pivot=logs[-1]["model"], review=reviewer["model"],
                  thresholds={k: models[-1][k] for k in ("open", "keep")}, balanced=args.balanced,
                  conditions=CONDITIONS, bootstrap=dict(unit="stream", stratified=True,
                                                       draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, models, args.balanced)
                               for seed in (RETEST if args.balanced else TEST)})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
