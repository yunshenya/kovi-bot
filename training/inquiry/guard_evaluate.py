"""Retest the frozen purchase and rejection rules on fresh regular and shifted worlds."""
import argparse
import json
from pathlib import Path

from audit import REGULAR, SHIFT, check, population
from calibration import summarize_trust, transitions
from guard_replay import calibration, verify_guard
from guard_train import FIT, TEST
from metrics import summarize
from plan_evaluate import change, controls, parity, reliability
from plan_replay import QUOTES
from train import setup


def compare(rows, index):
    decisions = [r["runs"][index]["cautious"]["decision"] for r in rows]
    pairs = list(controls(rows, index))
    for i, (row, decision) in enumerate(zip(pairs, decisions, strict=True)):
        p = row["policies"]
        path = decision["path"]
        p.update(planned=p["learned"], learned=path, once=path[:1], shuffled=decisions[i-1]["path"])
    report = summarize(pairs)
    policies = report["policies"]
    check(policies["learned"]["cost"] == policies["shuffled"]["cost"], "unequal spend")
    # The screen either keeps the entire conditional plan or stops at the root.
    # Report the outcomes of *all* foregone plans, including missed wins.
    stops = policies["learned"]["steps"][0]-policies["planned"]["steps"][0]
    delta = report["paired"]["planned"]
    tied = stops-delta["improved"]-delta["harmed"]
    check(tied >= 0, "screen changed continuation")
    report.update(screen=dict(stopped=stops, losses_avoided=delta["improved"],
                              wins_missed=delta["harmed"], ties=tied),
                  trust=summarize_trust(reliability(r, index, cautious=True) for r in rows),
                  planned_trust=summarize_trust(reliability(r, index) for r in rows))
    return report


def evaluate(exe, seed, model, guard):
    parts, audit = population(exe, seed, True, planning=True, guarded=True)
    result = {}
    for split, rows in parts.items():
        check({r["family"] for r in rows} == (SHIFT if split == "shift" else REGULAR), "incomplete trial")
        for row in rows:
            verify_guard(row, model, guard)
        checks = parity(rows, model)
        schedules = {}
        for i, name in enumerate(QUOTES):
            report = compare(rows, i)
            report["transitions"] = transitions(
                change(r, i, guard["threshold"], cautious=True) for r in rows)
            schedules[name] = report
        result[split] = dict(parity=checks, schedules=schedules)
    return dict(audit=audit, splits=result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    args = parser.parse_args()
    setup()
    model, guard, meta = calibration()
    for seed, expected in zip(FIT, meta["audit"], strict=True):
        _, actual = population(args.executable, seed, False, planning=True, practice=True)
        check(actual == expected, "calibration data changed")
    report = dict(guard=meta["model"], planner=guard["planner"],
                  populations={s: evaluate(args.executable, s, model, guard) for s in TEST})
    print(json.dumps(report, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
