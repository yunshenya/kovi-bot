"""Verify all training fingerprints, then replay the predeclared held populations."""
import argparse
import json
from pathlib import Path

from audit import check
import balance_data
import blind_data
from blind_data import CONDITIONS
import drift_data
import horizon_data
from metrics import BOOTSTRAP_SEED, DRAWS
import return_data
import revise_data
import revise_evaluate
import switch_data
import tempo_data
from revise_replay import controls
from tempo_evaluate import verify_heads
from train import setup
from trust_data import COVERAGE, COVERAGE_STREAMS, FIT, NAMES, STREAMS, TEST, population
from trust_metrics import coverage, summarize
from trust_replay import load, verify_stream


def validate(exe, logs, additional=()):
    revise_evaluate.validate(exe, logs[:-1])
    seeds = {*drift_data.TEST, *return_data.TEST, *blind_data.TEST, *blind_data.RETEST,
             *balance_data.TEST, *tempo_data.TEST, *horizon_data.TEST, *switch_data.TEST,
             *revise_data.TEST, *revise_data.RETEST}
    for parent in logs[:-1]:
        audits = parent["audit"]
        seeds.update(a["seed"] for a in (audits if isinstance(audits, list) else [audits]))
    fresh = (*FIT, *TEST, *COVERAGE, *additional)
    check(len(set(fresh)) == len(fresh) and not seeds.intersection(fresh), "overlapping trust populations")
    for audit in logs[-1]["audit"]:
        rows, actual = population(exe, audit["seed"], audit["streams"])
        check(actual == audit, "trust training data changed")
        del rows


def evaluate(exe, seed, base, previous, old, horizon, gate, revision, model, *, matched=False):
    streams, audit = population(exe, seed, COVERAGE_STREAMS if matched else STREAMS, held=True)
    error = max(verify_stream(s, base, previous, old, horizon, gate, revision, model) for s in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    for net, arms in controls(old, horizon, NAMES):
        verify_heads(streams, base, net, parity, arms)
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing decisions")
    scores = coverage(streams) if matched else summarize(streams)
    return dict(audit=audit, parity=parity, **scores)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--coverage", action="store_true")
    args = parser.parse_args()
    setup()
    *models, logs = load()
    validate(args.exe, logs)
    result = dict(model=logs[-1]["model"], previous=logs[-2]["model"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, *models, matched=args.coverage)
                               for seed in (COVERAGE if args.coverage else TEST)})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
