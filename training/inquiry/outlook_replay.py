"""Standard-library reconstruction of hypothetical readings and actual debits."""
import math
from pathlib import Path
import sys

from audit import check, features
from drift_replay import joined, verify_choice, weights
import joint_replay
from outlook_data import FIT, GRID, NAMES, PARAMS, ROOT, flags, population, symbols
from replay import forward, mask
from revert_replay import verify_accounts
from scarcity_data import state
import scarcity_replay as prior
from tempo_replay import history, schedule, verify_head


def validate(model, info, source):
    check(set(model) == {"format", "domain", "dataset", "source", "heads", "standard", "costly"}
          and model["format"] == "yunxi-outlook/1" and model["domain"] == "synthetic"
          and model["source"] == source and len(model["heads"]) == 3
          and all(prior.valid_head(h, 12) for h in model["heads"])
          and [r["seed"] for r in info["runs"]] == [17, 43, 97]
          and all(1 <= r["epoch"] <= r["epochs"] <= 48 and math.isfinite(r["validation"])
                  for r in info["runs"]), "invalid outlook network")
    for key, width in (("standard", 301), ("costly", 241)):
        curve, trials = model[key], info["trials"][key]
        check(set(curve) == {*PARAMS, "tables"} and len(curve["tables"]) == 6
              and [r["params"] for r in trials] == [dict(zip(PARAMS, p, strict=True)) for p in GRID],
              "wrong outlook grid")
        for table in (*curve["tables"], info["pooled"][key]):
            check(len(table) == 180 and all(len(row) == width and all(
                type(n) is int and 0 <= n <= 10000 for n in row) and row == sorted(row, reverse=True)
                for row in table) and not any(table[0]), "invalid budget probabilities")
        for trial in trials:
            cases = trial["cases"]
            check(set(cases) == ({"standard"} if key == "standard" else {"costly", "larger"})
                  and all(set(v) == {"net", "future", "spent", "late_missed", "late_unrealized"}
                          and all(type(n) is int for n in v.values()) and v["spent"] >= 0
                          and 0 <= v["late_missed"] <= v["late_unrealized"] for v in cases.values())
                  and trial["score"] == sum(v["net"]+50*(v["future"]-v["late_missed"]-v["late_unrealized"])
                                            for v in cases.values()), "invalid outlook calibration")
        check(max(trials, key=lambda v: v["score"])["params"] == {k: curve[k] for k in PARAMS},
              "wrong outlook selection")


def load():
    models, joint, scarcity, logs, source = prior.load()
    model, info = weights(ROOT, FIT)
    validate(model, info, source["model"])
    return models, joint, scarcity, model, info, logs, source


def premium(model, scarcity, name, row, prices, cash):
    curve = schedule(model, prices)
    left = 179-row["tick"]
    base = prior.rate(scarcity, None, row, "adaptive", prices, left, cash)
    risk = curve["tables"][row["bucket"]][left][cash//math.gcd(*prices)]
    extra = risk*curve["risk"]//10000 if name in ("outlook", "no_option") else 0
    return base*curve["scale"]//100+extra


def verify_stream(rows, models, joint, scarcity, model, *, names=NAMES, override=None):
    error = 0.
    policy = models[-3]["policy"]

    def rate(row, name, prices, left, cash):
        if override is not None and name in override:
            return override[name](row, name, prices, cash)
        if name in NAMES[:4]:
            return premium(model, scarcity, name, row, prices, cash)
        return prior.rate(scarcity, policy, row, name, prices, left, cash)

    for r, estimate, _, previous, gap in joint_replay.predictions(rows, models, joint):
        error = max(error, gap)
        if not r["passed"]:
            p = estimate["p"]
            r["bucket"] = state(p, r["snapshot"]["horizon"]["mode"])
            r["priors"] = {name: previous if name == "legacy" else p for name in names}
    verify_accounts(rows, models[2], models[3], policy, names, (), premium=rate)
    return error


def route(model, scarcity, r, run, name, prob, scores, simulated):
    prices = run["prices"]
    curve = schedule(model, prices)

    def quote(balance):
        rate = premium(model, scarcity, name, r, prices, balance)
        return [cost*(100+rate)/10000 for cost in prices]

    option = curve["option"] if name in ("outlook", "no_risk") else 0
    return acquire(prices, run[name]["before"], curve["weight"], option, quote, prob, scores, simulated)


def acquire(prices, cash, weight, option, quote, prob, scores, simulated, attempts=2):
    path = []

    def margin(values, i, fees):
        bonus = values[i+3]+.5*min(1., max(0., values[i+6]))
        return values[i]+weight/100*bonus-fees[i]

    for _ in range(attempts):
        fees = quote(cash)
        values = scores[1+path[0] if path else 0]
        high, take = 0., None
        for i, cost in enumerate(prices):
            if i in path or cost > cash:
                continue
            net = margin(values, i, fees)
            if not path and option:
                after = quote(cash-cost)
                allowed = [k for k, p in enumerate(prices) if k != i and p <= cash-cost]
                gain = sum(p*max([0.]+[margin(v, k, after) for k in allowed])
                           for p, v in zip(prob[i], simulated[i], strict=True))
                net += option/100*gain
            if net > high+1e-12:
                high, take = net, i
        if take is None:
            break
        path.append(take)
        cash -= prices[take]
    return path


def scalar(r, heads, predictors, *, extra=()):
    h = history(r, "outlook", "horizon")
    c = r["context"]

    def output(nets, x):
        values = [forward(net, x+h) for net in nets]
        return [sum(group)/len(nets) for group in zip(*values, strict=True)]

    root = features(c, [0]*3, 0)
    logits = output(predictors, flags(c)+root[3:])
    h = h+list(extra)
    prob, simulated = [], []
    for i, order in enumerate(symbols(c)):
        group = logits[4*i:4*i+4]
        unscaled = [math.exp(v-max(group)) for v in group]
        prob.append([x/sum(unscaled) for x in unscaled])
        simulated.append([output(heads, features(c, [v]*3, 1 << i)) for v in order])
    return prob, [output(heads, r["x"][m]) for m in (0, 1, 2, 4)], simulated


def replay(exe):
    models, joint, scarcity, model, *_ = load()
    base, old = models[0], models[-3]["policy"]
    diagnostic = joined(base["cause"])
    heads, predictors, legacy = ([joined(h) for h in m["heads"]] for m in (scarcity, model, old))
    streams, _ = population(exe, 14, 4, held=True)
    for rows in streams:
        verify_stream(rows, models, joint, scarcity, model)
        for r in rows:
            if r["passed"]:
                continue
            joint_replay.verify_arms(r, base, diagnostic, joint, prior.UNIT)
            verify_head(r, "legacy", base, diagnostic, legacy, old, "horizon")
            for name in ("adaptive", "pooled"):
                verify_head(r, name, base, diagnostic, heads, scarcity, "horizon")
            bids = scalar(r, heads, predictors)
            verify_paths(r, base, diagnostic, NAMES[:4], lambda run, name:
                         route(model, scarcity, r, run, name, *bids))


def verify_paths(r, base, diagnostic, names, choose):
    for run in r["runs"]:
        for name in names:
            path = choose(run, name)
            logits = forward(diagnostic, r["x"][mask(path)]+r["states"][name])
            peak = max(logits)
            confidence = 1/sum(math.exp((v-peak)/base["temperature"]) for v in logits)
            verify_choice(run[name], path, logits.index(peak)+1, confidence, base["threshold"])


if __name__ == "__main__":
    replay(Path(sys.argv[1]))
