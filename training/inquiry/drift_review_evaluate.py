"""New streams for selective diagnosis and a retrospective recovery control."""
import json
from pathlib import Path
import sys

import torch

from audit import V2, check
from drift_data import QUOTES, population
from drift_evaluate import parity
from drift_metrics import group, summarize
from drift_recovery import recovery
from drift_replay import weights
from drift_review import N, TEST, TRAIN, cell, fit, policy
from metrics import BOOTSTRAP_SEED, DRAWS
from plan_train import restore
from replay import load, mask
from train import encode, setup


@torch.no_grad()
def opinions(streams, table=None):
    # Recompute the old diagnosis on the *new* controller's evidence only.
    net = restore(load(V2)[0]["cause"], 15)
    for offset in range(0, len(streams), 8):
        rows = [r for s in streams[offset:offset+8] for r in s if not r["passed"]]
        guesses = (net(encode(rows)).argmax(-1)+1).tolist()
        for r, by_mask in zip(rows, guesses, strict=True):
            for run in r["runs"]:
                d = run["dynamic"]
                check(run["second_opinion"] == by_mask[mask(d["path"])], "wrong evidence for second opinion")
                if table is None:
                    check("reviewed" not in run, "review contaminated its training sample")
                    continue
                k = cell(r, run)
                accept = k is not None and table[k[0]][k[1]][k[2]]
                cause = d["cause"] if accept else None
                check(run["reviewed"] == dict(cause=cause), "wrong selective diagnosis")


def compare(streams, phase, i):
    # Only the final label changes. No new probe, response or posterior.
    clusters = []
    for stream in streams:
        rows = []
        for r in group(stream, phase):
            if not r["passed"]:
                run = r["runs"][i]
                selected = dict(run["dynamic"], cause=run["reviewed"]["cause"])
                r = dict(r, runs=[dict(run, selected=selected)])
            rows.append(r)
        if rows:
            clusters.append(rows)
    report = summarize(clusters, phase, 0, names=("selected", "dynamic", "planned", "guarded", "reset"))
    rows = [r for s in clusters for r in s if not r["passed"]]
    n = sum(r["runs"][0]["selected"]["cause"] is not None for r in rows)
    check(report["policies"]["selected"]["net"] == report["policies"]["dynamic"]["net"],
          "diagnostic screening changed the reward")
    for name in ("dynamic", "planned", "guarded", "reset"):
        order = sorted(rows, key=lambda r: -r["runs"][0][name]["confidence"])
        hits = sum(r["runs"][0][name]["prediction"] == r["causes"] for r in order[:n])
        report["policies"][name]["accuracy_at_review_coverage"] = hits/n if n else None
    report["accepted"] = n
    return report


def evaluate(exe, seed, model, table):
    streams, audit = population(exe, seed, N, held=True, review=True)
    checks = parity(streams, model)
    opinions(streams, table)
    return dict(audit=audit, parity=checks, recovery=recovery(streams, model),
                groups={phase: {name: compare(streams, phase, i) for i, name in enumerate(QUOTES)}
                        for phase in ("changed", "steady", "return")})


def main(exe):
    setup()
    model, meta = weights()
    rule, info = policy()
    training, audit = population(exe, TRAIN, N, review=True)
    check(audit == info["audit"], "changed review training data")
    opinions(training)
    check(fit(training) == (rule["allow"], info["stats"]), "review fit changed")
    del training
    report = dict(model=meta["model"], review=info["digest"],
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(exe, seed, model, rule["allow"]) for seed in TEST})
    print(json.dumps(report, indent=2, sort_keys=True, allow_nan=False))


if __name__ == "__main__":
    main(Path(sys.argv[1]))
