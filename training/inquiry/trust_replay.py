"""Audit the fitted schedules and replay each forecast, debit and action without PyTorch."""
import math
from pathlib import Path
import sys

from audit import check
from drift_replay import joined, weights
from return_replay import compare
import revise_filter
import revise_replay
import switch_replay
from tempo_filter import symbol
from trust_data import DEV, FIT, NAMES, RECEIPTS, ROOT, TRAIN, population
import trust_filter as tf


def validate_grid(model, info):
    for key in ("scale", "flat"):
        trials = info["temperatures"][key]
        for trial, scale in zip(trials, tf.SCALES, strict=True):
            views = trial["views"]
            check(trial["value"] == scale and len(views) == 2
                  and all(0 <= v["nll"] < math.inf and abs(v["high_gap"]) <= 1 and abs(v["gap"]) <= 1
                          for v in views)
                  and trial["score"] == tf.calibration_score(views), "incorrect temperature trial")
        check(model[key] == min(trials, key=lambda r: r["score"])["value"], "incorrect temperature")
    for quote, names in (("costly", {"costly", "larger"}), ("standard", {"standard"})):
        grid = info["pricing"][quote]
        base = grid[tf.PLANS.index(tf.BASELINE)]["cases"]
        for trial, plan in zip(grid, tf.PLANS, strict=True):
            cases = trial["cases"]
            check(cases.keys() == names and tuple(trial["plan"]) == plan, "incorrect pacing candidate")
            for case in cases.values():
                check(set(case) == {"first", "late"} and all(
                    row.keys() == {"net", "future", "spent", "paid", "empty"}
                    and all(type(i) is int for i in row.values())
                    and min(row["spent"], row["paid"], row["empty"]) >= 0 for row in case.values()),
                    "invalid pricing ledger")
            check(trial == dict(plan=list(plan), cases=cases, **tf.ranked(cases, base)), "incorrect pricing gain")
        check(tf.select(grid) == model[quote], "wrong budgeting policy")


def load():
    *parents, logs = revise_replay.load()
    model, info = weights(ROOT, FIT)
    check(tf.valid(model, parents[-1]) and model["source"] == logs[-1]["model"]
          and info["training"] == TRAIN and info["validation"] == DEV-TRAIN
          and info["calibration"] == sum(RECEIPTS.values())-DEV, "wrong trust lineage")
    validate_grid(model, info)
    return *parents, model, (*logs, info)


def forecasts(rows, base, previous, old, horizon, gate, revision, model):
    state = tf.initial()
    source = revise_replay.forecasts(rows, base, previous, old, horizon, gate, revision)
    for r, (past, _, lead, belief, revised, seen, gap) in zip(rows, source, strict=True):
        output = tf.predict(model, state, revised, belief, lead)
        error = max(gap, compare(seen.pop("trust"), output))
        yield past, lead, belief, revised, output, seen, error
        state = tf.advance(model, state, revised, symbol(r))


def verify_stream(rows, base, previous, old, horizon, gate, revision, model):
    accounts = switch_replay.accounts_for(NAMES)
    error = 0.
    source = forecasts(rows, base, previous, old, horizon, gate, revision, model)
    for i, (past, _, belief, revised, output, seen, gap) in enumerate(source):
        r = rows[i]
        error = max(error, gap, compare(seen, past))
        if r["passed"]:
            continue
        values = dict(trust=output["p"], belief=output["p"], eager=output["p"], cold=output["cold"],
                      raw=revised["raw"], revise=revised["p"], fixed=revised["p"], switch=belief["p"])

        def multiplier(name, prices, limit, cash):
            if name == "trust":
                return tf.percent(model, prices, limit, cash, 179-i)
            if name in ("revise", "eager"):
                return revise_filter.percent(revision, values[name], prices)
            return 100

        switch_replay.verify_wallets(r, i, accounts, values, old, horizon, multiplier)
    return error


if __name__ == "__main__":
    *models, _ = load()
    layers = [([joined(h) for h in net["heads"]], arms)
              for net, arms in revise_replay.controls(models[2], models[3], NAMES)]
    streams, _ = population(Path(sys.argv[1]), 53, 4, held=True)
    for rows in streams:
        verify_stream(rows, *models)
        switch_replay.replay_heads(rows, models[0], layers)
