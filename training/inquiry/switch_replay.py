"""Reconstruct the switch gate and all six paid policies without PyTorch."""
from pathlib import Path
import sys

from audit import check
from blind_data import CONDITIONS
from drift_replay import joined, verify_runs, weights
import horizon_replay
from return_replay import compare
from switch_data import FIT, NAMES, ROOT, TRAIN, population
import switch_filter as gate
from tempo_filter import symbol
from tempo_replay import verify_head


def validate_grid(model, info):
    grid = info["calibration"]
    for trial, params in zip(grid["trials"], gate.GRID, strict=True):
        views = trial["views"]
        check(tuple(trial[k] for k in gate.PARAMETERS) == params and len(views) == 2
              and trial["objective"] == sum(v["objective"] for v in views)/2, "invalid switch trial")
    best = min(grid["trials"], key=lambda row: row["objective"])
    check(grid["selected"] == {k: best[k] for k in gate.PARAMETERS}
          and all(model[k] == best[k] for k in gate.PARAMETERS), "wrong switch setting")


def load():
    base, previous, old, horizon, logs = horizon_replay.load()
    model, info = weights(ROOT, FIT)
    check(gate.valid(model) and model["source"] == logs[-1]["model"]
          and info["training"] == TRAIN and info["validation"] == sum(FIT.values())-TRAIN
          and info["lookahead"] == 4, "wrong switch lineage")
    validate_grid(model, info)
    return base, previous, old, horizon, model, (*logs, info)


def controls(old, horizon):
    yield horizon, [(n, horizon, "horizon") for n in ("switch", "instant", "confirm", "horizon")]
    yield old, [(n, old["tempo"], "tempo") for n in ("tempo", "transfer")]


def forecasts(rows, base, previous, old, horizon, model):
    state = gate.initial()
    source = horizon_replay.forecasts(rows, base, previous, old, horizon)
    for r, (past, tempo, lead) in zip(rows, source, strict=True):
        result = gate.predict(model, state, tempo, lead)
        seen = dict(r["snapshot"])
        error = max(compare(seen.pop("switch"), result), compare(seen.pop("horizon"), lead),
                    compare(seen.pop("tempo"), tempo))
        yield past, tempo, lead, result, seen, error
        state = gate.advance(state, lead, result, symbol(r))


def accounts_for(names):
    return [dict.fromkeys(names, limit) for _, limit in CONDITIONS.values()]


def verify_wallets(r, i, accounts, values, old, horizon, scale=None, *, policies=None, premium=None):
    verify_runs(r, values, [p for p, _ in CONDITIONS.values()])
    r["states"] = {name: p+[v*v for v in p] for name, p in values.items()}
    for run, wallet, (_, limit) in zip(r["runs"], accounts, CONDITIONS.values(), strict=True):
        check(set(run) == {"prices", *values} and values.keys() == wallet.keys(), "unexpected switch trial")
        for name in values:
            c, prices, cash = run[name], run["prices"], wallet[name]
            prior = name in ("tempo", "transfer")
            plan = old["tempo"] if prior else horizon
            if policies is not None:
                plan = policies[name]
            mode = "tempo" if prior else ("flat" if name == "flat" else "horizon")
            rate = (premium(r, name, prices, 179-i, cash) if premium is not None else
                    horizon_replay.reserve(mode, plan, prices, 179-i, cash))
            if scale is not None:
                rate = rate*scale(name, prices, limit, cash)//100
            check(all(type(c[k]) is int for k in ("premium", "before", "after"))
                  and c["premium"] == rate and c["before"] == cash, "wrong switch reserve or wallet")
            wallet[name] -= sum(prices[k] for k in c["path"])
            check(c["after"] == wallet[name] >= 0, "incorrect switch debit")


def verify_stream(rows, base, previous, old, horizon, model):
    accounts = accounts_for(NAMES)
    error = 0.
    source = forecasts(rows, base, previous, old, horizon, model)
    for i, (past, tempo, lead, result, seen, gap) in enumerate(source):
        error = max(error, gap, compare(seen, past))
        if rows[i]["passed"]:
            continue
        values = dict(switch=result["p"], instant=result["instant"], confirm=result["confirm"],
                      horizon=lead["p"], tempo=tempo["p"], transfer=result["p"])
        verify_wallets(rows[i], i, accounts, values, old, horizon)
    return error


def replay_heads(rows, base, layers):
    diagnostic = joined(base["cause"])
    for r in rows:
        if not r["passed"]:
            for heads, arms in layers:
                for name, policy, key in arms:
                    verify_head(r, name, base, diagnostic, heads, policy, key)


def main(exe):
    base, previous, old, horizon, model, _ = load()
    layers = [([joined(h) for h in net["heads"]], arms) for net, arms in controls(old, horizon)]
    streams, _ = population(exe, 53, 4, held=True)
    for rows in streams:
        verify_stream(rows, base, previous, old, horizon, model)
        replay_heads(rows, base, layers)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
