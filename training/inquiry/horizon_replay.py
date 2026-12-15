"""Independent standard-library reconstruction from past signals and actual payments."""
from hashlib import sha256
import json
from math import gcd
from pathlib import Path
import sys

import even_train
import lead_filter
import tempo_filter
import tempo_replay
from audit import check
from blind_data import CONDITIONS
from blind_replay import premium
from drift_replay import joined, verify_runs, weights
from horizon_data import FIT, FLAT, NAMES, ROOT, SCALES, WEIGHTS, population
from return_replay import compare
from tempo_replay import schedule, verify_head

OLD_PRICE = ("tempo", "track")


def load():
    base, previous, old, logs = tempo_replay.load()
    model, info = weights(ROOT, FIT)
    lead, observer = model["lead"], info["observer"]
    raw = (json.dumps(lead, separators=(",", ":"), allow_nan=False)+"\n").encode()
    check(model["format"] == "yunxi-horizon/1" and model["domain"] == "synthetic"
          and model["source"] == logs[-1]["model"] == observer["source"]
          and observer["audit"] == info["audit"][:2] and observer["model"] == sha256(raw).hexdigest()
          and len(model["heads"]) == len(info["runs"]) == 3 and lead_filter.valid(lead),
          "wrong horizon lineage")
    grid = observer["calibration"]
    modes = max((r for r in grid["modes"] if r["eligible"]), key=lambda r: r["utility"])
    picks = {k: modes[k] for k in ("jump", "ramp")}
    for key, field in (("dynamic", "shift"), ("constant", "fixed")):
        picks[field] = min(grid[key], key=lambda r: r["objective"])[field]
    check(picks == grid["selected"] and all(lead[k] == v for k, v in picks.items()), "wrong lead setting")
    validate_prices(model, info["calibration"], late_bonus=100)
    return base, previous, old, model, (*logs, info)


def validate_prices(model, calibration, *, late_bonus):
    grid = [(w, i < len(SCALES), rate) for w in WEIGHTS for i, rate in enumerate((*SCALES, *FLAT))]
    for quote, conditions in (("costly", {"costly", "larger"}), ("standard", {"standard"})):
        data, curve = calibration[quote], model[quote]
        for trial, params in zip(data["trials"], grid, strict=True):
            cases = trial["cases"]
            check((trial["weight"], trial["dynamic"], trial["rate"]) == params
                  and type(trial["dynamic"]) is bool and cases.keys() == conditions, "wrong price trial")
            score = 0
            for case in cases.values():
                check(case.keys() == {"first", "late"}, "missing price phase")
                for phase, bonus in (("first", 50), ("late", late_bonus)):
                    row = case[phase]
                    check(row.keys() == {"net", "future", "spent", "paid"}
                          and all(type(v) is int for v in row.values())
                          and min(row["paid"], row["spent"]) >= 0, "invalid price ledger")
                    score += row["net"]+bonus*row["future"]
            check(score == trial["score"], "invalid score")
        best = max((r for r in data["trials"] if r["dynamic"]), key=lambda r: r["score"])
        flat = max((r for r in data["trials"] if not r["dynamic"] and r["weight"] == best["weight"]),
                   key=lambda r: r["score"])
        check(data["selected"] == best and flat == data["flat"]
              and best["weight"] == curve["weight"] and best["rate"] == curve["scale"]
              and flat["rate"] == curve["flat"], "wrong spending grid")
        table = curve["table"]
        width = 241 if quote == "costly" else 301
        check(len(table) == 180 and not any(table[0]) and any(table[-1])
              and all(len(row) == width and not row[0] and all(type(v) is int and 0 <= v <= 4000 for v in row)
                      for row in table), "wrong horizon or cash range")


def observer(name):
    return "tempo" if name in ("budget", "tempo") else "horizon"


def reserve(name, policy, prices, left, cash, even=None):
    plan = schedule(policy, prices)
    if name in OLD_PRICE:
        return premium(policy["budget"], prices, left, cash)*plan["scale"]//100
    if name == "unpaced":
        return 0
    if name == "flat":
        return plan["flat"]
    unit = gcd(*prices)
    check(cash % unit == 0, "unreachable wallet balance")
    scale = even["first" if left >= 90 else "late"] if name == "even" else plan["scale"]
    return plan["table"][left][cash//unit]*scale//100


def forecasts(rows, base, previous, old, model):
    lead = model["lead"]
    state = lead_filter.initial(lead)
    for r, (past, tempo) in zip(rows, tempo_replay.forecasts(rows, base, previous, old), strict=True):
        new = lead_filter.predict(lead, state, tempo)
        yield past, tempo, new
        state = lead_filter.advance(lead, state, tempo, tempo_filter.symbol(r))


def verify_stream(rows, base, previous, old, model, even=None):
    names = even_train.NAMES if even else NAMES
    conditions = [CONDITIONS["costly"]] if even else list(CONDITIONS.values())
    accounts = [dict.fromkeys(names, limit) for _, limit in conditions]
    error = 0.
    for i, (past, tempo, new) in enumerate(forecasts(rows, base, previous, old, model)):
        r = rows[i]
        seen = dict(r["snapshot"])
        error = max(error, compare(seen.pop("tempo"), tempo), compare(seen.pop("horizon"), new), compare(seen, past))
        if r["passed"]:
            continue
        verify_runs(r, names, [p for p, _ in conditions])
        r["states"] = {}
        for name in names:
            source = tempo if observer(name) == "tempo" else new
            p = source["fixed" if name == "fixed" else "p"]
            r["states"][name] = p+[v*v for v in p]
            policy = old["tempo"] if name in OLD_PRICE else model
            for run, wallet in zip(r["runs"], accounts, strict=True):
                c, prices, cash = run[name], run["prices"], wallet[name]
                rate = reserve(name, policy, prices, 179-i, cash, even)
                check(all(type(c[k]) is int for k in ("premium", "before", "after"))
                      and c["premium"] == rate and c["before"] == cash, "wrong reserve or wallet")
                wallet[name] -= sum(prices[k] for k in c["path"])
                check(c["after"] == wallet[name] >= 0, "incorrect debit")
    return error


def controls(old, model, names=NAMES):
    for net, policy, use_old in ((old, old["tempo"], True), (model, model, False)):
        yield net, [(n, policy, observer(n)) for n in names if (n in OLD_PRICE) == use_old]


def replay(exe, base, previous, old, model, even=None):
    names = even_train.NAMES if even else NAMES
    layers = [([joined(h) for h in net["heads"]], arms) for net, arms in controls(old, model, names)]
    diagnostic = joined(base["cause"])
    streams, _ = population(exe, 53, 4, held=True, recheck=bool(even))
    for rows in streams:
        verify_stream(rows, base, previous, old, model, even)
        for r in rows:
            if not r["passed"]:
                for heads, arms in layers:
                    for name, policy, key in arms:
                        verify_head(r, name, base, diagnostic, heads, policy, key)


def main(exe):
    base, previous, old, model, logs = load()
    plan, _ = even_train.load_plan(logs[-1]["model"])
    replay(exe, base, previous, old, model)
    replay(exe, base, previous, old, model, plan)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
