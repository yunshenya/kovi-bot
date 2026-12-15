"""Audit conservative decisions before scoring, with no training runtime."""
from hashlib import sha256
import json
from pathlib import Path
import sys

from audit import V2, check, population
from guard_train import FIT, allowed
from plan_replay import PLAN, verify_paths, verify_predictions, weights
from replay import load, mask


def calibration(directory=PLAN):
    model, planner = weights()
    raw = (directory/"guard.json").read_bytes()
    guard = json.loads(raw)
    meta = json.loads((directory/"guard_fit.json").read_bytes())
    check(meta["model"] == sha256(raw).hexdigest() == (directory/"guard.sha256").read_text().strip(),
          "guard checksum mismatch")
    digest = sha256("".join(p["sha256"] for p in meta["audit"]).encode()).hexdigest()
    check(guard["planner"] == planner["model"] and guard["dataset"] == digest
          and tuple(m["seed"] for m in meta["audit"]) == FIT, "wrong calibration data")
    return model, dict(guard, reserve=model["reserve"]), meta


def verify_guard(row, model, guard):
    verify_paths(row, model)
    cutoff = guard["threshold"][int(row["x"][0][3])]
    for run in row["runs"]:
        candidate = run["decision"]
        result = run["cautious"]
        path = candidate["path"] if allowed(row, run, guard) else []
        m = mask(path)
        evidence = [v if m & (1 << j) else None for j, v in enumerate(row["readings"])]
        state = row["scores"][m]
        p = state["posterior"]
        cause = p.index(max(p))+1 if cutoff < 1. and state["trust"] >= cutoff else None
        check(result["decision"] == dict(path=path, evidence=evidence, cause=cause),
              "incorrect purchase or guarded diagnosis")
        check(result["actions"] == row["branches"][m]["actions"], "wrong guarded trajectory")


def main(exe):
    model, guard, _ = calibration()
    base, _ = load(V2)
    held, _ = population(exe, 31, True, blocks=12, planning=True, guarded=True)
    changes = purchases = accepted = 0
    for rows in held.values():
        check(rows, "missing held-out failures")
        for row in rows:
            verify_predictions(row, model, base)
            verify_guard(row, model, guard)
            for run in row["runs"]:
                d = run["cautious"]["decision"]
                changes += d["path"] != run["decision"]["path"]
                purchases += bool(d["path"])
                accepted += d["cause"] is not None
    check(changes and purchases and accepted, "guard not exercised")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
