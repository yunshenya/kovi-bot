"""Rebuild all training fingerprints and verify every Rust decision before scoring."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np

from audit import check
from blind_data import CONDITIONS
from blind_evaluate import accounting
from drift_metrics import draws, summarize as actions
from metrics import BOOTSTRAP_SEED, DRAWS
from revise_data import FIT, NAMES, RECHECK, RECHECK_STREAMS, RETEST, ROOT, STREAMS, TEST, population
from revise_metrics import calibration, summarize
from revise_replay import controls, load, verify_stream
import switch_evaluate
from switch_metrics import decisions
from tempo_evaluate import verify_heads
from tempo_metrics import opportunities
from train import setup


def crossed(streams):
    """Compare both temperatures at each reserve setting on new streams."""
    weights = draws([s[0]["stream"] for s in streams])
    groups = {}
    for phase, window in (("all", slice(None)), ("first", slice(90)), ("late", slice(90, None))):
        labeled = [[dict(r, phase=phase) for r in s[window]] for s in streams]
        groups[phase] = {}
        for index, quote in enumerate(CONDITIONS):
            block = decisions(labeled, phase, index, weights, RECHECK, ("fixed", "switch", "horizon", "revise"))
            scaled = actions(labeled, phase, index, ("raw_scaled", "revise"))
            block["raw_scaled_minus_revise"] = scaled["paired"]["revise"]
            groups[phase][quote] = block
    names = ("raw", "fixed", "switch", "horizon")
    p = np.array([[[r["snapshot"]["revise"]["raw"], r["snapshot"]["revise"]["p"],
                    r["snapshot"]["switch"]["p"], r["snapshot"]["horizon"]["p"]] for r in s] for s in streams])
    truth = np.array([[r["to_id"] if r["mix"] >= .5 else r["from_id"] for r in s] for s in streams])
    resources = {k: accounting(streams, i, RECHECK, detailed=True) for i, k in enumerate(CONDITIONS)}
    return dict(groups=groups, calibration=calibration(p, truth, weights, names), resources=resources,
                opportunities=opportunities(streams, weights, RECHECK))


def evaluate(exe, seed, base, previous, old, horizon, gate, model, *, recheck=False):
    names, count = (RECHECK, RECHECK_STREAMS) if recheck else (NAMES, STREAMS)
    streams, audit = population(exe, seed, count, held=True, recheck=recheck)
    error = max(verify_stream(s, base, previous, old, horizon, gate, model, recheck=recheck) for s in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    for net, arms in controls(old, horizon, names):
        verify_heads(streams, base, net, parity, arms)
    check(parity["decisions"] == audit["failures"]*len(names)*len(CONDITIONS), "missing decisions")
    result = crossed(streams) if recheck else summarize(streams)
    return dict(audit=audit, parity=parity, **result)


def validate(exe, logs):
    parents, current = logs[:-1], logs[-1]
    switch_evaluate.validate(exe, parents)
    seeds = set(switch_evaluate.TEST)
    for parent in parents:
        audits = parent["audit"]
        seeds.update(a["seed"] for a in (audits if isinstance(audits, list) else [audits]))
    fresh = (*FIT, *TEST, *RETEST)
    check(len(set(fresh)) == len(fresh) and not seeds.intersection(fresh), "overlapping revision populations")
    for a in current["audit"]:
        rows, actual = population(exe, a["seed"], a["streams"])
        check(actual == a, "revision training data changed")
        del rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--recheck", action="store_true")
    args = parser.parse_args()
    setup()
    *models, logs = load()
    validate(args.exe, logs)
    result = dict(model=logs[-1]["model"], previous=logs[-2]["model"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED))
    if args.recheck:
        raw = (ROOT/"report.json").read_bytes()
        original = json.loads(raw)
        check(original["model"] == result["model"] and set(original["populations"]) == set(map(str, TEST)),
              "wrong reference experiment")
        result["report"] = sha256(raw).hexdigest()
    result["populations"] = {seed: evaluate(args.exe, seed, *models, recheck=args.recheck)
                             for seed in (RETEST if args.recheck else TEST)}
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
