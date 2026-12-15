"""Evaluate the additional high-price schedules on new paired streams only."""
import argparse
import json
from pathlib import Path

from audit import check
from blind_data import CONDITIONS
from blind_evaluate import accounting
from drift_metrics import draws, summarize
from even_train import COUNT, NAMES, SEED, STREAMS, TEST, load_plan
from horizon_data import TEST as PRIMARY, population
from horizon_replay import controls, load, verify_stream
from metrics import BOOTSTRAP_SEED, DRAWS
from tempo_evaluate import verify_heads
from tempo_metrics import opportunities
from train import setup


def evaluate(exe, seed, base, previous, old, model, plan):
    streams, audit = population(exe, seed, STREAMS, held=True, recheck=True)
    error = max(verify_stream(s, base, previous, old, model, plan) for s in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    for net, arms in controls(old, model, NAMES):
        verify_heads(streams, base, net, parity, arms)
    check(parity["decisions"] == audit["failures"]*len(NAMES), "missing recheck decisions")
    phases = {}
    for key, span in (("all", slice(None)), ("first", slice(90)), ("late", slice(90, None))):
        group = [[dict(r, phase=key) for r in s[span]] for s in streams]
        phases[key] = summarize(group, key, 0, NAMES)
    weights = draws([s[0]["stream"] for s in streams])
    misses = opportunities(streams, weights, NAMES, ("costly",))
    return dict(audit=audit, parity=parity, groups=phases, resources=accounting(streams, 0, NAMES, detailed=True),
                opportunities={k: v["costly"] for k, v in misses.items()})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    base, previous, old, model, logs = load()
    plan, fit = load_plan(logs[-1]["model"])
    prior = [a["seed"] for log in logs for a in (log["audit"] if isinstance(log["audit"], list) else [log["audit"]])]
    all_seeds = [*prior, *PRIMARY, SEED, *TEST]
    check(len(set(all_seeds)) == len(all_seeds), "overlapping recheck streams")
    calibration, audit = population(args.exe, SEED, COUNT)
    check(audit == fit["audit"], "calibration streams changed")
    del calibration
    result = dict(schedule=fit["model"], source=plan["source"], condition=CONDITIONS["costly"],
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, base, previous, old, model, plan) for seed in TEST})
    print(json.dumps(result, indent=2, sort_keys=True, allow_nan=False))


if __name__ == "__main__":
    main()
