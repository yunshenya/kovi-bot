"""Rebuild unmarked beliefs, spending hurdles and receipts from completed prefixes."""
from pathlib import Path
import sys

import plastic
from audit import check, PRICES
from balance_data import FIT, ROOT, NAMES
from blind_data import CONDITIONS, FIT as BASE_FIT, ROOT as BASE, read_population
from blind_replay import inputs, premium, repeat_rule, replay, snapshot
from drift_data import symbol
from drift_replay import joined, verify_runs, weights
from replay import forward
from return_replay import compare


def load():
    base, prior = weights(BASE, BASE_FIT)
    rule, previous = repeat_rule(prior["model"])
    model, info = weights(ROOT, FIT)
    observer = model["plastic"]
    check(model["format"] == "yunxi-balance/1" and model["domain"] == "synthetic"
          and model["source"] == info["source"] == prior["model"] and plastic.valid(observer),
          "invalid balance source")
    fit = info["observer"]
    check(fit["selected"] == min(fit["grid"], key=lambda q: q["objective"])
          and all(observer[k] == fit["selected"][k] for k in ("dwell", "hazard")), "observer mismatch")
    for key in ("costly", "standard"):
        grid = info["calibration"]["grid"][key]
        best = max(grid, key=lambda r: sum(v["net"]-5*v["waste"] for v in r["trials"].values()))
        check(len(grid) == 36 and best == info["calibration"]["selected"][key]
              and all(best[k] == model[key][k] for k in ("scale", "repeat")), "schedule mismatch")
    return base, rule, model, (prior, previous, info)


def terms(model, p, prices, left, cash, recent):
    schedule = model["standard" if prices == PRICES["standard"] else "costly"]
    concentration = sum(v*v for v in p)
    fees = forward(model["correction"], [*p, 1.-concentration, *(v/100 for v in prices)])
    extra = int(schedule["repeat"]*concentration+.5)
    fees = [min(100, max(0, int(v*100+.5)))+extra*(k in recent) for k, v in enumerate(fees)]
    return premium(model["budget"], prices, left, cash)*schedule["scale"]//100, fees


def verify_stream(rows, base, rule, model):
    accounts = [dict.fromkeys(NAMES, limit) for _, limit in CONDITIONS.values()]
    observer = model["plastic"]
    state, past, error = plastic.initial(observer), [], 0.
    for i, r in enumerate(rows):
        s = snapshot(base["observer"]["context"], inputs(past))
        s["balanced"] = plastic.predict(observer, state)
        error = max(error, compare(r["snapshot"], s))
        past.append(symbol(r))
        state = plastic.advance(observer, state, past[-1])
        if r["passed"]:
            continue
        verify_runs(r, NAMES, [p for p, _ in CONDITIONS.values()])
        r["states"] = {}
        for name in NAMES:
            p = s["balanced" if name in ("balanced", "observer") else "slow" if name == "slow" else "adaptive"]
            r["states"][name] = p+[a*a for a in p]
            for j, (run, wallet) in enumerate(zip(r["runs"], accounts, strict=True)):
                c, prices, cash = run[name], run["prices"], wallet[name]
                recent = {k for prev in rows[max(0, i-5):i] if not prev["passed"]
                          and prev["x"][0][3:6] == r["x"][0][3:6] for k in prev["runs"][j][name]["path"]}
                if name in ("balanced", "pricing"):
                    rate, fees = terms(model, p, prices, 179-i, cash, recent)
                else:
                    rate = 0 if name == "greedy" else premium(base["observer"]["budget"], prices, 179-i, cash)
                    fees = [0, 0, 0]
                    if name in ("selective", "observer"):
                        rate = rate*rule["scale"]//100
                        for k in recent:
                            fees[k] = rule["fee"]
                c["fees"] = fees
                check(all(type(c[k]) is int for k in ("premium", "before", "after"))
                      and c["premium"] == rate and c["before"] == cash, "wrong budget or pacing")
                wallet[name] -= sum(prices[k] for k in c["path"])
                check(c["after"] == wallet[name] >= 0, "overdraft or incorrect charge")
    return error


def main(exe):
    base, rule, model, _ = load()
    layers = {key: joined(base[key]) for key in ("gain", "option", "cause")}
    streams, _ = read_population(exe, "balance-test", 53, 4, True, False)
    for rows in streams:
        verify_stream(rows, base, rule, model)
        for r in rows:
            if not r["passed"]:
                for name in NAMES:
                    replay(r, name, base, layers)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
