"""Scalar verification of inferred demand, paid evidence and stopping times."""
import math
from pathlib import Path
import sys

from audit import check
from drift_replay import joined, weights
from horizon_replay import reserve
import joint_replay
from revert_data import BLOCK
from revert_replay import quota_rule, verify_accounts
from scarcity_data import DYNAMIC, FIT, FLAT, NAMES, QUOTA, ROOT, SCALES, WEIGHTS, population, state
from tempo_replay import schedule, verify_head

UNIT = ((("unit",), "joint", 1),)


def validate_curve(curve, trials, width, quotes):
    grid = [(w, dynamic, rate) for w in WEIGHTS for dynamic, options in ((True, SCALES), (False, FLAT))
            for rate in options]
    check([(r["weight"], r["dynamic"], r["rate"]) for r in trials] == grid, "incomplete pricing grid")
    for r in trials:
        cases = r["cases"]
        check(set(cases) == set(quotes) and all(
            set(v) == {"net", "future", "spent", "missed"} and all(type(n) is int for n in v.values())
            and v["spent"] >= 0 and v["missed"] >= 0 for v in cases.values())
            and r["objective"] == sum(v["net"]+50*v["future"]-50*v["missed"] for v in cases.values()),
            "wrong calibration objective")
    best = max((v for v in trials if v["dynamic"]), key=lambda v: v["objective"])
    flat = max((v for v in trials if not v["dynamic"] and v["weight"] == best["weight"]),
               key=lambda v: v["objective"])
    check(set(curve) == {"weight", "scale", "flat", "tables"}
          and (curve["weight"], curve["scale"], curve["flat"]) == (best["weight"], best["rate"], flat["rate"]),
          "wrong selected price")
    tables = curve["tables"]
    check(len(tables) == 7 and all(len(t) == 180 and not any(t[0]) and all(
        len(row) == width and row[0] == 0 and all(type(n) is int and 0 <= n <= 4000 for n in row)
        for row in t) for t in tables), "invalid continuation rate")


def valid_head(net, width=9, history=8):
    def vector(row, width):
        return len(row) == width and all(type(x) is float and math.isfinite(x) for x in row)

    def layer(data, rows):
        return (set(data) == {"weight", "bias"} and vector(data["bias"], rows)
                and len(data["weight"]) == rows and all(vector(w, 32) for w in data["weight"]))

    return (set(net) == {"hidden", "output", "history"} and layer(net["hidden"], 32)
            and layer(net["output"], width) and len(net["history"]) == 32
            and all(vector(row, history) for row in net["history"]))


def load():
    models, joint, *logs = joint_replay.load()
    model, info = weights(ROOT, FIT)
    check(set(model) == {"format", "domain", "dataset", "source", "heads", "cutoffs", "standard", "costly"}
          and model["format"] == "yunxi-scarcity/1" and model["domain"] == "synthetic"
          and model["source"] == logs[-1]["model"] and len(model["heads"]) == 3
          and all(valid_head(net) for net in model["heads"])
          and [r["seed"] for r in info["runs"]] == [17, 43, 97]
          and all(1 <= r["epoch"] <= r["epochs"] <= 48 and math.isfinite(r["validation"])
                  for r in info["runs"]), "invalid scarcity model")
    check(len(model["cutoffs"]) == 7 and model["cutoffs"] == info["cutoffs"] and all(
        len(row) == BLOCK-1 and sorted(row) == row and all(math.isfinite(v) for v in row)
        for row in model["cutoffs"]), "invalid block cutoffs")
    for key in ("calendar", "failed"):
        check(len(info[key]) == 6 and all(len(row) == 6 and all(0 < v < 1 for v in row)
              and abs(sum(row)-1) < 1e-12 for row in info[key]), "invalid transition estimate")
    validate_curve(model["costly"], info["trials"]["costly"], 241, ("costly", "larger"))
    validate_curve(model["standard"], info["trials"]["standard"], 301, ("standard",))
    return models, joint, model, logs, info


def rate(model, old, row, name, prices, left, cash):
    if name in ("unit", "legacy"):
        return reserve("horizon", old, prices, left, cash)
    if name in QUOTA or name == "greedy":
        return 0
    curve = schedule(model, prices)
    if name == "flat":
        return curve["flat"]
    step = math.gcd(*prices)
    check(cash % step == 0 and name in ("adaptive", "pooled"), "unreachable wallet")
    bucket = row["bucket"] if name == "adaptive" else 6
    return curve["tables"][bucket][left][cash//step]*curve["scale"]//100


def verify_stream(rows, models, joint, model):
    error = 0.
    for r, estimate, _, previous, gap in joint_replay.predictions(rows, models, joint):
        error = max(error, gap)
        if not r["passed"]:
            p = estimate["p"]
            r["bucket"] = state(p, r["snapshot"]["horizon"]["mode"])
            r["priors"] = {name: previous if name in ("legacy", "previous") else p for name in NAMES}
    policy = models[-3]["policy"]
    verify_accounts(rows, models[2], models[3], policy, DYNAMIC, QUOTA,
                    premium=lambda *args: rate(model, policy, *args))
    return error


def fixed_rule(cutoffs):
    def choose(row, name, score):
        if name not in row["available"]:
            return []
        i = row["ordinal"] % BLOCK
        prices = cutoffs[row["bucket"] if name == "fixed" else 6]
        bid = score[2]+.5*score[5]+.25*min(1., max(0., score[8]))
        return [2] if i == BLOCK-1 or bid >= prices[-1-i] else []
    return choose


def controls(models, model):
    previous = models[-3]["policy"]
    yield previous, ("legacy",), None
    yield previous, ("previous", "early"), quota_rule(models[-1]["cutoffs"])
    yield model, DYNAMIC[:4], None
    yield model, QUOTA[:2], fixed_rule(model["cutoffs"])


def replay(exe):
    models, joint, model, *_ = load()
    base = models[0]
    diagnostic = joined(base["cause"])
    plans = [(policy, [joined(h) for h in policy["heads"]], names, rule)
             for policy, names, rule in controls(models, model)]
    streams, _ = population(exe, 53, 4, held=True)
    for rows in streams:
        verify_stream(rows, models, joint, model)
        for r in rows:
            if r["passed"]:
                continue
            joint_replay.verify_arms(r, base, diagnostic, joint, UNIT)
            for policy, heads, names, rule in plans:
                for name in names:
                    verify_head(r, name, base, diagnostic, heads, policy, "horizon", rule=rule)


if __name__ == "__main__":
    replay(Path(sys.argv[1]))
