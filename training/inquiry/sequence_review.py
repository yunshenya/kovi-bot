"""Same-wallet interventions, forecast errors and evidence labels at the high tariff."""
import argparse
import json
from math import gcd
from pathlib import Path

import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_budget import TICKS
from horizon_metrics import ratio
from realize_value import bins
from regret_metrics import offers
from regret_review import continuations, rewards, stats
from replay import mask
from scarcity_train import batch
from sequence_budget import bids, choose
from sequence_data import STREAMS, TEST, population
from sequence_evaluate import outputs
from sequence_replay import load, route
from sequence_train import setup, targets
from sequence_value import risk_state
from trust_metrics import paired

PRICES, LIMIT = CONDITIONS["costly"]
UNIT = gcd(*PRICES)


def forecast_quality(now, hits):
    labels = targets(hits).numpy()
    offered = ~np.eye(3, dtype=bool)
    result = {}
    for key, col in (("direct", 9), ("necessary", 12), ("substitute", 15), ("advantage", 6)):
        def cells(a):
            block = a[..., col:col+3]
            return block[:, 0] if key == "direct" else block[:, 1:][:, offered]

        y, score = cells(labels), cells(now).clip(0, 1)
        result[key] = dict(count=y.size, positive=int((y > 0).sum()), actual=float(y.mean()),
                           prediction=float(score.mean()), mse=float(((y-score)**2).mean()),
                           zero_mse=float((y**2).mean()))
    # The rare head is fitted with outcome weighting. Compare ranks on the
    # same six directed actions, never its raw logits against probabilities.
    truth = labels[:, 1:, 12:15][:, offered].ravel()
    size = (len(truth)+99)//100
    top = {}
    for key, col in (("sequence", 12), ("rare", 18)):
        rank = now[:, 1:, col:col+3][:, offered].ravel()
        top[key] = int(truth[np.argsort(-rank, kind="stable")[:size]].sum())
    result["top_percent"] = dict(count=size, **top)
    return result


def local(rows, prediction, states, hits, model, scarcity):
    """Price all alternatives at the main account's cash without carrying changes forward."""
    names = ("sequence", "wait_only", "residual", "stacked", "single", "rare")
    fields = ("changed", "paid", "pairs", "spent", "net", "later", "unhelpful")
    # Post-hoc pricing control. Remove all reserves, keep the same tariff,
    # current balance, estimated gains and conditional evidence incentive.
    no_reserve = dict(costly=dict(model["costly"], blend=0, early=0))
    no_wait = dict(costly=dict(scarcity["costly"], scale=0))
    totals = {k: dict.fromkeys(fields, 0) for k in (*names, "commit_second", "cash_only")}
    required = {k: dict(stopped=0, failed=0, success=0) for k in totals}
    branch = dict(add=0, skip=0, redirect=0, better=0, worse=0)
    for row, state, outcome, *scores in zip(rows, states.tolist(), hits.tolist(),
                                           *(s.tolist() for s in prediction), strict=True):
        live = row["runs"][0]
        before = live["sequence"]["before"]
        run = dict(prices=PRICES, **{k: dict(before=before) for k in names})
        context = dict(bucket=state, tick=row["tick"], snapshot=row["snapshot"])
        paths = {n: route(model, scarcity, context, run, n, *scores) for n in names}
        for n in names:
            if live[n]["before"] == before:
                check(paths[n] == live[n]["path"], "different decision at equal balance")
        main = paths["sequence"]
        fixed = route(model, scarcity, context, run, "sequence", *scores, commit_second=True)
        check(main[:1] == fixed[:1], "commitment changed first choice")
        paths["commit_second"] = fixed
        paths["cash_only"] = route(no_reserve, no_wait, context, run, "sequence", *scores)
        affordable = {m for m, (price, _) in offers(outcome, PRICES).items() if price <= before}
        necessary = bool(affordable) and not affordable.intersection((1, 2, 4))
        gains = {}
        for key, path in paths.items():
            if necessary:
                result = "stopped" if not path else "success" if mask(path) in affordable else "failed"
                required[key][result] += 1
            end = outcome[mask(path)]
            cost = sum(PRICES[j] for j in path)
            gain = 100*(sum(end)-sum(outcome[0]))-cost
            gains[key] = gain
            values = (path != main, bool(path), len(path) == 2, cost, gain, end[1]-outcome[0][1],
                      bool(path) and gain <= 0)
            for k, v in zip(fields, values, strict=True):
                totals[key][k] += int(v)
        if main != fixed:
            branch["add" if len(main) > len(fixed) else "skip" if len(main) < len(fixed) else "redirect"] += 1
            branch["better"] += gains["sequence"] > gains["commit_second"]
            branch["worse"] += gains["sequence"] < gains["commit_second"]
    return dict(accounts=totals, conditioned_on_reading=branch, necessary=required)


def wallets(prediction, model, base, order, states, history):
    """Decision maps for every possible high-price six-point balance before scoring."""
    curve = model["costly"]
    table = np.asarray(curve["losses"])
    scores = bids([prediction[0], *(v[..., :18] for v in prediction[1:])], PRICES, curve["weight"], curve["bonus"])
    width = LIMIT//UNIT+1
    after, paths = np.zeros((2, len(order), width), int)
    for tick in range(TICKS):
        idx = np.flatnonzero(order[:, 1] == tick)
        balances = np.broadcast_to(np.arange(width)[:, None]*UNIT, (width, len(idx)))
        remaining, path = choose(PRICES, balances, [s[idx] for s in scores], states[idx], history[idx],
                                 TICKS-1-tick, base, table, curve["option"], 100-curve["blend"],
                                 curve["blend"], curve["early"])
        after[idx], paths[idx] = remaining.T//UNIT, path.T
    return after, paths


def value_errors(rows, prediction, model, scarcity, data, count):
    x, hits, order, labels = data
    states = labels[tuple(order.T)]
    history = risk_state(states, x[:, 0, 38].numpy())
    old = scarcity["costly"]
    base = np.asarray(old["tables"][:6])*old["scale"]//100
    after, paths = wallets(prediction, model, base, order, states, history)
    choices = [r["runs"][0]["sequence"] for r in rows]
    cash = np.array([c["before"] for c in choices])//UNIT
    factual = np.arange(len(rows)), cash
    check(np.array_equal(paths[factual], [mask(c["path"]) for c in choices])
          and np.array_equal(after[factual]*UNIT, [c["after"] for c in choices]), "wrong wallet replay")
    suffix = np.empty_like(after)
    for idx, values in continuations(order, after, paths, rewards(hits, PRICES), count):
        suffix[idx] = values
    i, j = np.nonzero(cash[:, None]*UNIT >= PRICES)
    price = np.asarray(PRICES)[j]
    before = cash[i]
    left = TICKS-1-order[i, 1]
    actual = suffix[i, before]-suffix[i, before-price//UNIT]
    curve = model["costly"]
    loss = np.asarray(curve["losses"])[history[i], bins(left), before, j]
    prior = base[states[i], left, before]
    # The extra pacing fee is a separate budget control, not a loss forecast.
    wait = prior*price/100
    blend = (prior*(100-curve["blend"])//100*price+curve["blend"]*loss)/100
    weights = np.vstack((np.ones(count, int), draws(np.arange(count))))
    stream = order[i, 0]
    denominator = weights @ np.bincount(stream, minlength=count)
    result = {}
    for name, predicted in (("wait", wait), ("loss", loss), ("blend", blend)):
        delta = ((predicted-actual)**2-(wait-actual)**2)/10000
        error = weights @ np.bincount(stream, weights=delta, minlength=count)
        result[name] = dict(**stats(predicted, actual), mse_minus_wait=paired(ratio(error, denominator)))
    return result


def evaluate(exe, seed, models, joint, scarcity, outlook, regret, realize, model, detector, count=STREAMS):
    streams, audit = population(exe, seed, count, held=True)
    rows = [r for s in streams for r in s if not r["passed"]]
    contexts = [r["context"] for r in rows]
    data = batch(streams, models, joint)
    x, hits, order, labels = data
    prediction = tuple(np.asarray(a) for a in outputs(model, detector, outlook, contexts, x))
    return dict(audit=audit, evidence=forecast_quality(prediction[1], hits),
                same_wallet=local(rows, prediction, labels[tuple(order.T)], hits, model, scarcity),
                losses=value_errors(rows, prediction, model, scarcity, data, count))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    setup()
    exe = parser.parse_args().exe
    args = load()
    populations = {s: evaluate(exe, s, *args[:8]) for s in TEST}
    print(json.dumps(dict(model=args[8]["model"], detector=args[9]["model"], populations=populations),
                     sort_keys=True, indent=2, allow_nan=False))
