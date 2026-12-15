"""Independent scalar replay of calibrated risk, counterfactual prices and paid actions."""
from math import gcd, isfinite
from pathlib import Path
import sys

from audit import check
from drift_replay import joined, weights
import joint_replay
import outlook_replay as prior
from regret_data import FIT, GRID, NAMES, PARAMS, ROOT, extra, population
from scarcity_replay import UNIT, rate, valid_head
from tempo_replay import schedule, verify_head


def validate(model, info, source):
    check(set(model) == {"format", "domain", "dataset", "source", "heads", "standard", "costly"}
          and model["format"] == "yunxi-regret/1" and model["domain"] == "synthetic"
          and model["source"] == source and len(model["heads"]) == 3
          and all(valid_head(h, history=16) for h in model["heads"])
          and [r["seed"] for r in info["runs"]] == [17, 43, 97]
          and all(r["rare"] > 0 and r["warm"] == 4 < r["epoch"] <= r["epochs"] <= 48
                  and isfinite(r["validation"]) for r in info["runs"]), "invalid regret weights")
    for key, width in (("standard", 301), ("costly", 241)):
        curve = model[key]
        trials = info["trials"][key]
        check(set(curve) == {*PARAMS, "tables", "values"}
              and [r["params"] for r in trials] == [dict(zip(PARAMS, p, strict=True)) for p in GRID],
              "wrong regret grid")
        for field in ("tables", "values"):
            risk = field == "tables"
            limit = 10000 if risk else 125300
            check(len(curve[field]) == 6 and all(len(t) == 180 and not any(t[0]) and all(
                len(row) == width and (risk or not row[0]) and row == sorted(row, reverse=risk)
                and all(type(v) is int and 0 <= v <= limit for v in row) for row in t)
                for t in curve[field]), "invalid future curves")
        for row in trials:
            check(set(row["cases"]) == ({"standard"} if key == "standard" else {"costly", "larger"}),
                  "wrong budget conditions")
            score = 0
            for halves in row["cases"].values():
                check(len(halves) == 2 and all(set(v) == {"net", "future", "spent", "unrealized"}
                      and min(v["spent"], v["unrealized"]) >= 0 and all(type(n) is int for n in v.values())
                      for v in halves), "wrong half-stream accounting")
                values = [r["net"]+50*r["future"]-50*r["unrealized"] for r in halves]
                score += sum(values)+min(values)
            check(score == row["score"], "wrong balance objective")
        check(max(trials, key=lambda t: t["score"])["params"] == {k: curve[k] for k in PARAMS},
              "wrong selected schedule")


def load():
    models, joint, scarcity, outlook, source, *logs = prior.load()
    model, info = weights(ROOT, FIT)
    validate(model, info, source["model"])
    return models, joint, scarcity, outlook, model, info, source, logs


def premium(model, outlook, scarcity, row, name, prices, cash):
    curve = schedule(model, prices)
    left = 179-row["tick"]
    base = rate(scarcity, None, row, "adaptive", prices, left, cash)
    source = schedule(outlook, prices) if name == "uncalibrated" else curve
    probability = source["tables"][row["bucket"]][left][cash//gcd(*prices)]
    return base*curve["scale"]//100+probability*curve["risk"]//10000


def verify_stream(rows, models, joint, scarcity, outlook, model):
    def reserve(*args):
        return premium(model, outlook, scarcity, *args)
    return prior.verify_stream(rows, models, joint, scarcity, outlook, names=NAMES, override=dict.fromkeys(NAMES[:5], reserve))


def route(model, outlook, scarcity, r, run, name, *bids):
    prices = run["prices"]
    unit = gcd(*prices)
    curve = schedule(model, prices)
    value = curve["values"][r["bucket"]][179-r["tick"]]
    coefficient = 0 if name == "no_loss" else curve["loss"]

    def quote(cash):
        fee = premium(model, outlook, scarcity, r, name, prices, cash)
        result = []
        for price in prices:
            delta = value[cash//unit]-value[(cash-price)//unit] if cash >= price else 0
            result.append((price*(100+fee)+coefficient*delta)/10000)
        return result

    option = 0 if name in ("no_option", "direct") else curve["option"]
    return prior.acquire(prices, run[name]["before"], curve["weight"], option, quote, *bids,
                         attempts=1 if name == "direct" else 2)


def replay(exe):
    models, joint, scarcity, outlook, model, *_ = load()
    base = models[0]
    diagnostic = joined(base["cause"])
    old, predictors, heads = ([joined(h) for h in m["heads"]] for m in (scarcity, outlook, model))
    streams, _ = population(exe, 32, 4, held=True)
    for rows in streams:
        verify_stream(rows, models, joint, scarcity, outlook, model)
        for r in rows:
            if r["passed"]:
                continue
            joint_replay.verify_arms(r, base, diagnostic, joint, UNIT)
            for name in ("adaptive", "pooled"):
                verify_head(r, name, base, diagnostic, old, scarcity, "horizon")
            original = prior.scalar(r, old, predictors)
            current = prior.scalar(r, heads, predictors, extra=extra(r["context"]))
            prior.verify_paths(r, base, diagnostic, ("outlook", "no_risk"), lambda run, name:
                               prior.route(outlook, scarcity, r, run, name, *original))
            prior.verify_paths(r, base, diagnostic, NAMES[:5], lambda run, name:
                               route(model, outlook, scarcity, r, run, name, *current))


if __name__ == "__main__":
    replay(Path(sys.argv[1]))
