"""Contrast predicted marginal losses with two frozen controllers' actual continuations."""
import argparse
import json
from math import gcd
from pathlib import Path

import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_budget import TICKS
from outlook_budget import predictions
from realize_budget import choose, utility
from realize_data import STREAMS, TEST, population
from realize_replay import load, premium, route
from realize_train import targets
from realize_value import bins
from regret_review import continuations, frozen_paths, rewards, stats
from regret_train import augment
from replay import mask
from scarcity_train import batch
from train import setup
from trust_metrics import paired


def active_paths(scores, curve, old, order, states, prices, limit):
    """Replay the new network for all wallets before looking at branch rewards."""
    prob, current, possible = scores
    params = curve["weight"], curve["penalty"], curve["pair"]
    bids = (prob, utility(current, *params, np.array([0, *prices])[:, None]),
            utility(possible, *params, np.asarray(prices)[:, None, None]))
    base = np.asarray(old["tables"][:6])*old["scale"]//100
    table = np.asarray(curve["losses"])
    unit = gcd(*prices)
    width = 1+limit//unit
    after, paths = np.zeros((2, len(order), width), int)
    for t in range(TICKS):
        idx = np.flatnonzero(order[:, 1] == t)
        cash = np.broadcast_to(unit*np.arange(width)[:, None], (width, len(idx)))
        remaining, path = choose(prices, cash, [x[idx] for x in bids], states[idx], TICKS-1-t, base, table,
                                 curve["wait"], curve["value"], curve["option"])
        after[idx], paths[idx] = remaining.T//unit, path.T
    return after, paths


def comparison(ids, weights, forecast, old, actual, signs):
    """Use stream-level paired errors, including streams without a purchase."""
    if not len(ids):
        return None
    loss = stats(forecast, actual)
    earlier = stats(old, actual)
    pos, neg = signs.T/1000
    neutral = 1-pos-neg
    check(np.all(neutral >= -1e-12), "invalid direction estimates")
    brier = (pos-(actual > 0))**2+(neg-(actual < 0))**2+(neutral-(actual == 0))**2
    loss.update(old_mae=earlier["mae"], old_mse=earlier["mse"], positive_rate=float(pos.mean()),
                negative_rate=float(neg.mean()), direction_brier=float(brier.mean()),
                unchanged_brier=float(2*np.mean(actual != 0)))
    n = weights @ np.bincount(ids, minlength=weights.shape[1])

    def delta(values):
        if not n.all():
            return None
        return paired((weights @ np.bincount(ids, weights=values, minlength=weights.shape[1]))/n)

    for name, baseline in (("old", old), ("zero", 0)):
        residual, reference = forecast-actual, baseline-actual
        loss["mae_minus_"+name] = delta((np.abs(residual)-np.abs(reference))/100)
        loss["mse_minus_"+name] = delta((residual**2-reference**2)/10000)
    return loss


def continuation_report(choices, wallets, rewards, order, states, weights, table, signs, old):
    prices = CONDITIONS["costly"][0]
    unit = gcd(*prices)
    after, paths = wallets
    cash = np.array([c["before"] for c in choices])//unit
    factual = np.arange(len(order)), cash
    check(np.array_equal(paths[factual], [mask(c["path"]) for c in choices])
          and np.array_equal(after[factual]*unit, [c["after"] for c in choices]), "wrong controller replay")
    suffix = np.empty_like(after)
    for rows, future in continuations(order, after, paths, rewards, weights.shape[1]):
        suffix[rows] = future
    totals = np.zeros(weights.shape[1], int)
    for k in reversed(range(len(order))):
        s = order[k, 0]
        check(suffix[k, after[k, cash[k]]] == totals[s], "suffix includes the current intervention")
        totals[s] += rewards[k, paths[k, cash[k]]]
    check(np.array_equal(totals, np.bincount(order[:, 0], weights=rewards[factual[0], paths[factual]],
                                             minlength=len(totals))), "wrong realized returns")
    i, j = np.nonzero(cash[:, None]*unit >= prices)
    before = cash[i]
    reduced = before-np.asarray(prices)[j]//unit
    state, left = states[i], TICKS-1-order[i, 1]
    key = state, bins(left), before, j
    actual = suffix[i, before]-suffix[i, reduced]
    previous = old[state, left, before]-old[state, left, reduced]
    bought = np.array([c["path"][0] if c["path"] else -1 for c in choices])[i] == j
    data = table[key], previous, actual, signs[key]
    return {k: comparison(order[i[keep], 0], weights, *(v[keep] for v in data))
            for k, keep in (("affordable", slice(None)), ("purchased", bought))}


def synergy(predicted, hits):
    # Six directed follow-ups per incident. Only the first reading is an input.
    eligible = ~np.eye(3, dtype=bool)
    label = targets(hits).numpy()[:, 1:, 9:][:, eligible]
    prob = predicted[:, 1:, 9:][:, eligible].clip(0, 1)
    return dict(count=prob.size, positive=int(label.sum()), predicted=float(prob.mean()),
                brier=float(((prob-label)**2).mean()), zero_brier=float(label.mean()))


def fixed_wallet(rows, states, bids, hits, model, scarcity):
    """Post-hoc one-step price intervention. Do not carry these balances onward."""
    prices = CONDITIONS["costly"][0]
    names = "stacked", "wait_only", "value_only", "neither"
    counts = dict(stopped=0, both_positive_fees=0, both_helped=0, both_important=0, both_unhelpful=0)
    for r, state, outcome, *scores in zip(rows, states.tolist(), hits.tolist(),
                                          *(b.tolist() for b in bids), strict=True):
        live = r["runs"][0]
        before = live["realize"]["before"]
        run = dict(prices=prices, **{k: dict(before=before) for k in names})
        context = dict(bucket=state, tick=r["tick"])
        paths = [route(model, scarcity, context, run, k, *scores) for k in names]
        for name, path in zip(names, paths, strict=True):
            if live[name]["before"] == before:
                check(live[name]["path"] == path, "same wallet produced a different path")
        stacked, wait, value, free = paths
        if stacked or not wait or not (wait[:1] == value[:1] == free[:1]):
            continue
        counts["stopped"] += 1
        loss = model["costly"]["losses"][state][bins(179-r["tick"])][before//gcd(*prices)][wait[0]]
        fee = premium(model, scarcity, context, "wait_only", prices, before)
        counts["both_positive_fees"] += int(fee > 0 and loss > 0)
        gains = [100*(sum(outcome[mask(p)])-sum(outcome[0]))-sum(prices[j] for j in p)
                 for p in (wait, value)]
        future = min(outcome[mask(p)][1]-outcome[0][1] for p in (wait, value))
        counts["both_helped"] += int(min(gains) > 0)
        counts["both_important"] += int(min(gains) > 0 and future >= 2)
        counts["both_unhelpful"] += int(max(gains) <= 0)
    return counts


def evaluate(exe, seed, models, joint, scarcity, outlook, regret, model, info, count=STREAMS):
    streams, audit = population(exe, seed, count, held=True)
    rows = [r for s in streams for r in s if not r["passed"]]
    contexts = [r["context"] for r in rows]
    x, hits, order, labels = batch(streams, models, joint)
    states = labels[tuple(order.T)]
    prob, current, possible = predictions(outlook, model, contexts, augment(x, contexts), width=12)
    bids = prob, current.numpy(), possible.numpy()
    prices, limit = CONDITIONS["costly"]
    curve = model["costly"]
    table = np.asarray(curve["losses"])
    signs = np.asarray(info["forecasts"]["costly"]["directions"]).reshape(*table.shape, 2)
    old = np.asarray(regret["costly"]["values"])
    weights = np.vstack((np.ones(count, int), draws(np.arange(count))))
    gain = rewards(hits, prices)
    report = dict(audit=audit, synergy=synergy(bids[1], hits))
    for name in ("regret", "realize"):
        choices = [r["runs"][0][name] for r in rows]
        if name == "regret":
            paths = frozen_paths(scarcity, outlook, regret, (contexts, (x, hits, order, labels)), "costly", limit)
        else:
            paths = active_paths(bids, curve, scarcity["costly"], order, states, prices, limit)
        report[name] = continuation_report(choices, paths, gain, order, states, weights, table, signs, old)
    report["fixed_wallet"] = fixed_wallet(rows, states, bids, hits, model, scarcity)
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    setup()
    exe = parser.parse_args().exe
    args = load()[:7]
    populations = {s: evaluate(exe, s, *args) for s in TEST}
    print(json.dumps(dict(model=args[-1]["model"], populations=populations),
                     sort_keys=True, indent=2, allow_nan=False))
