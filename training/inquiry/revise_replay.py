"""Independent scalar replay of forecasts, debits, evidence and decisions."""
import math
from pathlib import Path
import sys

from audit import check
from drift_replay import joined, weights
from return_replay import compare
from revise_data import DEV, FIT, NAMES, RECEIPTS, RECHECK, ROOT, TRAIN, population
import revise_filter as rf
import switch_replay as prior
from tempo_filter import symbol


def validate_grid(model, info):
    temperatures = info["temperatures"]
    for trial, t in zip(temperatures, rf.TEMPERATURES, strict=True):
        check(trial["temperature"] == t and len(trial["losses"]) == 2
              and all(math.isfinite(v) and v >= 0 for v in trial["losses"])
              and trial["score"] == sum(trial["losses"])/2, "invalid confidence trial")
    best = min(temperatures, key=lambda trial: trial["score"])
    check(best["temperature"] == model["temperature"], "wrong temperature selection")
    for quote, cases in (("costly", {"costly", "larger"}), ("standard", {"standard"})):
        trials = info["pricing"][quote]
        for trial, pair in zip(trials, rf.MULTIPLIERS, strict=True):
            check(tuple(trial["pair"]) == pair and trial["cases"].keys() == cases, "wrong price grid")
            score = 0
            for case in trial["cases"].values():
                check(set(case) == {"first", "late"}, "missing half")
                for v in case.values():
                    score += v["net"]+50*v["future"]
            check(score == trial["score"], "incorrect price objective")
        selected = max(trials, key=lambda r: (r["score"], -sum(abs(v-100) for v in r["pair"])))
        check(model[quote] == selected["pair"], "wrong revision pricing")


def load():
    base, previous, old, horizon, gate, logs = prior.load()
    model, info = weights(ROOT, FIT)
    check(rf.valid(model) and model["source"] == logs[-1]["model"]
          and info["training"] == TRAIN and info["validation"] == DEV-TRAIN
          and info["calibration"] == sum(RECEIPTS.values())-DEV, "wrong revision lineage")
    validate_grid(model, info)
    return base, previous, old, horizon, gate, model, (*logs, info)


def controls(old, horizon, names=NAMES):
    yield horizon, [(n, horizon, "horizon") for n in names if n != "tempo"]
    if "tempo" in names:
        yield old, [("tempo", old["tempo"], "tempo")]


def forecasts(rows, base, previous, old, horizon, gate, model):
    state = rf.initial()
    source = prior.forecasts(rows, base, previous, old, horizon, gate)
    for r, (past, tempo, lead, belief, seen, gap) in zip(rows, source, strict=True):
        output = rf.predict(model, state, tempo, lead, belief)
        error = max(gap, compare(seen.pop("revise"), output))
        yield past, tempo, lead, belief, output, seen, error
        state = rf.advance(model, state, belief, symbol(r))


def verify_stream(rows, base, previous, old, horizon, gate, model, *, recheck=False):
    accounts = prior.accounts_for(RECHECK if recheck else NAMES)
    error = 0.
    source = forecasts(rows, base, previous, old, horizon, gate, model)
    for i, (past, tempo, lead, belief, output, seen, gap) in enumerate(source):
        r = rows[i]
        error = max(error, gap, compare(seen, past))
        if r["passed"]:
            continue
        values = dict(fixed=output["p"], revise=output["p"], switch=belief["p"], horizon=lead["p"])
        if recheck:
            values.update(raw=output["raw"], raw_scaled=output["raw"])
        else:
            values.update(blind=output["blind"], hard=output["hard"], instant=belief["instant"], tempo=tempo["p"])

        def multiplier(name, prices, _limit, _cash):
            return rf.percent(model, values[name], prices) if name in ("revise", "raw_scaled") else 100

        prior.verify_wallets(r, i, accounts, values, old, horizon, multiplier)
    return error


def replay(exe, base, previous, old, horizon, gate, model, *, recheck=False):
    names = RECHECK if recheck else NAMES
    layers = [([joined(h) for h in net["heads"]], arms) for net, arms in controls(old, horizon, names)]
    streams, _ = population(exe, 53, 4, held=True, recheck=recheck)
    for rows in streams:
        verify_stream(rows, base, previous, old, horizon, gate, model, recheck=recheck)
        prior.replay_heads(rows, base, layers)


if __name__ == "__main__":
    *models, _ = load()
    for alternative in (False, True):
        replay(Path(sys.argv[1]), *models, recheck=alternative)
