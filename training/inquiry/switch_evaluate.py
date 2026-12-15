"""Verify Rust in chronological order, then score held decisions and tracking."""
import argparse
import json
from pathlib import Path

import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
import horizon_evaluate
from metrics import BOOTSTRAP_SEED, DRAWS
from switch_data import FIT, NAMES, STREAMS, TEST, population
import switch_filter as gate
from switch_metrics import summarize
from switch_replay import controls, load, verify_stream
from tempo_evaluate import verify_heads
from tempo_metrics import compare_forecasts, labels
from train import setup


def ablate(rows, model):
    """Change only the named input. Keep each control's own previous commitment."""
    present = dict(model, weight=0.)
    previous = cold = None
    result = []
    for r in rows:
        snap = r["snapshot"]
        new, lead = snap["switch"], snap["horizon"]
        previous = gate.decide(present, previous, new["instant"], new["future"], lead["mode"][1])
        state = (*gate.initial()[:2], cold)
        cold = gate.predict(model, state, snap["tempo"], lead)
        fields = {k: r[k] for k in ("stream", "tick", "mix", "to_id", "from_id")}
        result.append(dict(**fields, snapshot=dict(switch=new["p"], present=previous["p"], cold=cold["p"])))
    return result


def evaluate(exe, seed, base, previous, old, horizon, model):
    streams, audit = population(exe, seed, STREAMS, held=True)
    error = max(verify_stream(s, base, previous, old, horizon, model) for s in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    for net, arms in controls(old, horizon):
        verify_heads(streams, base, net, parity, arms)
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing decisions")
    ramp = np.array([list(labels(s)) for s in streams]) == 2
    weights = draws([s[0]["stream"] for s in streams])
    ablation = compare_forecasts([ablate(s, model) for s in streams], ("switch", "present", "cold"), ramp, weights)
    return dict(audit=audit, parity=parity, ablation=ablation, **summarize(streams))


def validate(exe, logs):
    parents, current = logs[:-1], logs[-1]
    horizon_evaluate.validate(exe, parents)
    seeds = set(horizon_evaluate.TEST)
    for parent in parents:
        audits = parent["audit"]
        seeds.update(a["seed"] for a in (audits if isinstance(audits, list) else [audits]))
    check(len(set(FIT) | set(TEST)) == len(FIT)+len(TEST)
          and not seeds.intersection((*FIT, *TEST)), "overlapping switch populations")
    for a in current["audit"]:
        _, actual = population(exe, a["seed"], a["streams"])
        check(actual == a, "switch training data changed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    base, previous, old, horizon, model, logs = load()
    validate(args.exe, logs)
    result = dict(model=logs[-1]["model"], previous=logs[-2]["model"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, base, previous, old, horizon, model)
                               for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
