"""Compare two-step inquiry, matched myopic control and calibrated abstention."""
import argparse
from collections import Counter
import json
from pathlib import Path

import torch

from audit import REGULAR, SHIFT, V2, check, population
from calibration import summarize_trust, transitions
from metrics import summarize
from plan_replay import FIT, PLAN, QUOTES, TEST, verify_paths, weights
from plan_train import quoted, restore
from replay import load, mask
from train import encode, setup


@torch.no_grad()
def parity(rows, model):
    base = load(V2)[0]
    x = encode(rows)
    p = (restore(base["cause"], 15)(x)/base["temperature"]).softmax(-1)
    inputs = torch.cat([x[..., :17], p], -1)
    logit = restore(model["trust"], 1)(inputs).squeeze(-1)
    expected = dict(posterior=p, legacy=restore(base["gain"], 3)(inputs),
                    gain=restore(model["gain"], 3)(x),
                    trust=(model["slope"]*logit+model["intercept"]).sigmoid())
    count, error = 0, 0.

    def compare(target, rust):
        nonlocal count, error
        check(target.shape == rust.shape, "unexpected output shape")
        diff = (target-rust).abs().max().item()
        check(diff <= 1e-9, "Rust/PyTorch drift")
        error = max(error, diff)
        count += target.numel()

    for k, target in expected.items():
        compare(target, torch.tensor([[z[k] for z in r["scores"]] for r in rows]))
    option = restore(model["option"], 3)
    for i, prices in enumerate([*QUOTES.values(), [0]*3]):
        before = quoted(x, torch.tensor(prices)/100)
        compare(option(before), torch.tensor([r["runs"][i]["option"] if i < len(QUOTES)
                                              else r["free_option"] for r in rows]))
    return dict(values=count, max_absolute_error=error)


def controls(rows, index):
    paths = [r["runs"][index]["decision"]["path"] for r in rows]
    for i, (r, path) in enumerate(zip(rows, paths, strict=True)):
        run = r["runs"][index]
        policies = dict(learned=path, once=path[:1], shuffled=paths[i-1], ignore_cost=r["free"],
                        stop=[], observe=[0], cross=[1], experiment=[2], observe_cross=[0, 1],
                        observe_experiment=[0, 2], cross_experiment=[1, 2],
                        **{k: run[k] for k in ("myopic", "legacy", "unguarded", "frozen")})
        yield dict(r, prices=run["prices"], policies=policies)


def reliability(row, i, *, cautious=False):
    run = row["runs"][i]
    decision = (run["cautious"] if cautious else run)["decision"]
    state = row["scores"][mask(decision["path"])]
    p = state["posterior"]
    return dict(world=row["world"], truth=row["causes"], prediction=p.index(max(p))+1,
                confidence=max(p), trust=state["trust"], accepted=decision["cause"] is not None)


def change(row, i, thresholds, *, cautious=False):
    # Apply the same acceptance rule before and after the intervention.
    # The preliminary label is a shadow decision and cannot affect purchases.
    root = row["scores"][0]
    p = root["posterior"]
    cutoff = thresholds[int(row["x"][0][3])]
    before = p.index(max(p))+1 if cutoff < 1. and root["trust"] >= cutoff else None
    run = row["runs"][i]
    d = (run["cautious"] if cautious else run)["decision"]
    return dict(world=row["world"], truth=row["causes"], before=before, after=d["cause"], paid=bool(d["path"]))


def trace(r, i):
    path = r["policies"]["learned"]
    run = r["runs"][i]
    return dict(world=r["world"], prices=r["prices"], decision=run["decision"], option=run["option"],
                single=r["scores"][0]["gain"], initial_trust=r["scores"][0]["trust"],
                next_gain=r["scores"][mask(path[:1])]["gain"] if path else None,
                myopic=run["myopic"], diagnosis=reliability(r, i),
                hits={k: r["branches"][mask(r["policies"][k])]["hits"]
                      for k in ("stop", "myopic", "once", "learned")})


def opportunities(rows, index):
    # Define the opportunity subgroup BEFORE seeing the first result. Outcomes
    # conditional on an actual follow-up are descriptive, not a causal effect.
    counts, samples, candidates = Counter(), {}, []
    for r in rows:
        p = r["policies"]
        path = p["learned"]
        counts["different_first"] += path[:1] != p["myopic"][:1]
        counts["changed_second"] += path != p["frozen"]
        counts["guard_stops"] += not path and bool(p["unguarded"])
        counts["stopped_unknown"] += not path and r["runs"][index]["decision"]["cause"] is None
        counts["observe_then_experiment"] += path == [0, 2]
        if not path:
            if "unknown" not in samples and r["runs"][index]["decision"]["cause"] is None:
                samples["unknown"] = trace(r, index)
            continue
        j = path[0]
        a = r["branches"][1 << j]["hits"]
        b = r["branches"][mask(path)]["hits"]
        incremental = b-a-sum(r["prices"][k] for k in path[1:])/100
        if path == [0, 2]:
            name = "experiment_helped" if incremental > 0 else "experiment_hurt"
            if name not in samples:
                samples[name] = trace(r, index)
        if r["scores"][0]["gain"][j] <= r["prices"][j]/100:
            candidates.append(dict(r, policies={k: p[k] for k in ("learned", "once", "stop", "myopic")}))
            counts["otherwise_unprofitable"] += 1
            counts["continued"] += len(path) == 2
            counts["started_observing"] += j == 0
            counts["then_experimented"] += path == [0, 2]
            if "opportunity" not in samples:
                samples["opportunity"] = trace(r, index)
    subgroup = summarize(candidates) if candidates else None
    return dict(counts=dict(counts), examples=samples,
                paired_if_unprofitable=subgroup["paired"] if subgroup else None)


def evaluate(exe, seed, model):
    parts, audit = population(exe, seed, True, planning=True)
    result = {}
    for split, rows in parts.items():
        check({r["family"] for r in rows} == (SHIFT if split == "shift" else REGULAR), "incomplete trial")
        for row in rows:
            verify_paths(row, model)
        checks = parity(rows, model)
        schedules = {}
        for i, name in enumerate(QUOTES):
            paired = list(controls(rows, i))
            report = summarize(paired)
            check(report["policies"]["learned"]["cost"] == report["policies"]["shuffled"]["cost"],
                  "unequal spend")
            levels = [model["threshold"]]*2
            report.update(transitions=transitions(change(r, i, levels) for r in rows),
                          trust=summarize_trust(reliability(r, i) for r in rows),
                          opportunities=opportunities(paired, i))
            schedules[name] = report
        result[split] = dict(parity=checks, schedules=schedules)
    return dict(audit=audit, splits=result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("weights", type=Path, nargs="?", default=PLAN)
    args = parser.parse_args()
    setup()
    model, meta = weights(args.weights)
    check((model, meta) == weights(), "planner differs from embedded weights")
    for seed, expected in zip(FIT, meta["audit"], strict=True):
        _, actual = population(args.executable, seed, False, planning=True)
        check(actual == expected, "training data changed")
    report = dict(model=meta["model"], populations={s: evaluate(args.executable, s, model) for s in TEST})
    print(json.dumps(report, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
