"""Post-hoc check of the frozen controller's attainable future learning value."""
import argparse
import json
from math import gcd
from pathlib import Path

import numpy as np
import torch

from audit import check
from blind_data import CONDITIONS
from horizon_budget import TICKS
from outlook_budget import predictions
from regret_budget import choose
from regret_data import STREAMS, TEST, population
from regret_metrics import offers
from regret_replay import load
from regret_train import augment
from replay import mask
from scarcity_train import batch
from tempo_train import utility
from train import setup


def continuations(order, after, path, rewards, streams):
    """Value under the actual policy. A nonqualifying purchase still depletes cash."""
    future = np.zeros((streams, after.shape[1]), int)
    for tick in reversed(range(TICKS)):
        rows = np.flatnonzero(order[:, 1] == tick)
        ids = order[rows, 0]
        yield rows, future[ids]
        future[ids] = rewards[rows[:, None], path[rows]] + future[ids[:, None], after[rows]]


def stats(forecast, actual):
    error = forecast-actual
    return dict(count=len(actual), negative=int((actual < 0).sum()), zero=int((actual == 0).sum()),
                predicted=float(forecast.mean()/100), observed=float(actual.mean()/100),
                mae=float(np.abs(error).mean()/100), zero_mae=float(np.abs(actual).mean()/100),
                mse=float((error**2).mean()/10000), zero_mse=float((actual**2).mean()/10000))


def second_only(rows, q):
    count = same = net = 0
    for row in rows:
        run = row["runs"][q]
        path = run["regret"]["path"]
        if len(path) != 2:
            continue
        count += 1
        both, second = (row["branches"][mask(p)]["actions"] for p in (path, path[1:]))
        same += both == second

        def hits(actions):
            return sum(row["wiring"][a] == t for a, t in zip(actions, row["targets"], strict=True))

        net += 100*(hits(both)-hits(second))-run["prices"][path[0]]
    return dict(count=count, same_actions=same, combined_minus_second=net/100)


@torch.no_grad()
def frozen_paths(scarcity, outlook, model, data, key, limit):
    """Choose every balance independently of the later outcomes used to score it."""
    contexts, (x, _, order, labels) = data
    prob, now, later = predictions(outlook, model, contexts, augment(x, contexts))
    prices = CONDITIONS[key][0]
    unit = gcd(*prices)
    width = 1+limit//unit
    curve, old = model[key], scarcity[key]
    base = np.asarray(old["tables"][:6])*old["scale"]//100
    risk, value = np.asarray(curve["tables"]), np.asarray(curve["values"])
    params = [curve[k] for k in ("scale", "risk", "option", "loss")]
    bids = prob, utility(now, curve["weight"]).numpy(), utility(later, curve["weight"]).numpy()
    states = labels[tuple(order.T)]
    after, paths = np.zeros((2, len(order), width), int)
    # Decisions depend on common receipts and balance. Compute them without suffix labels.
    for tick in range(TICKS):
        idx = np.flatnonzero(order[:, 1] == tick)
        balances = np.broadcast_to(np.arange(width)[:, None]*unit, (width, len(idx)))
        remaining, path = choose(prices, balances, [v[idx] for v in bids], states[idx], TICKS-1-tick,
                                 base, risk, value, params)
        after[idx], paths[idx] = remaining.T//unit, path.T
    return after, paths


def rewards(hits, prices):
    reward = np.zeros((len(hits), 7), int)
    for k, h in enumerate(hits.tolist()):
        for m, (_, gain) in offers(h, prices).items():
            reward[k, m] = gain
    return reward


@torch.no_grad()
def evaluate(exe, seed, models, joint, scarcity, outlook, model):
    streams, audit = population(exe, seed, STREAMS, held=True)
    rows = [r for s in streams for r in s if not r["passed"]]
    contexts = [r["context"] for r in rows]
    x, hits, order, labels = batch(streams, models, joint)
    prices, limit = CONDITIONS["costly"]
    unit = gcd(*prices)
    value = np.asarray(model["costly"]["values"])
    states = labels[tuple(order.T)]
    after, paths = frozen_paths(scarcity, outlook, model, (contexts, (x, hits, order, labels)), "costly", limit)
    left = TICKS-1-order[:, 1]
    choices = [r["runs"][0]["regret"] for r in rows]
    cash = np.array([c["before"] for c in choices])//unit
    factual = np.arange(len(rows)), cash
    check(np.array_equal(paths[factual], [mask(c["path"]) for c in choices])
          and np.array_equal(after[factual]*unit, [c["after"] for c in choices]),
          "frozen replay diverges from Rust")
    reward = rewards(hits, prices)
    suffix = np.empty_like(after)
    for idx, values in continuations(order, after, paths, reward, len(streams)):
        suffix[idx] = values
    # Actual post-payment balances must reproduce exactly the sum of later realized offers.
    totals = np.zeros(len(streams), int)
    for k in reversed(range(len(rows))):
        s = order[k, 0]
        check(suffix[k, after[k, cash[k]]] == totals[s], "wrong factual suffix")
        totals[s] += reward[k, paths[k, cash[k]]]
    i, j = np.nonzero(cash[:, None]*unit >= prices)
    b = cash[i]
    reduced = b-np.asarray(prices)[j]//unit
    predicted = value[states[i], left[i], b]-value[states[i], left[i], reduced]
    actual = suffix[i, b]-suffix[i, reduced]
    bought = np.array([c["path"][0] if c["path"] else -1 for c in choices])[i] == j
    return dict(audit=audit, balances=after.size, affordable=stats(predicted, actual),
                purchased=stats(predicted[bought], actual[bought]),
                second_only={key: second_only(rows, q) for q, key in enumerate(CONDITIONS)})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    setup()
    exe = parser.parse_args().exe
    models, joint, scarcity, outlook, model, info, *_ = load()
    result = {s: evaluate(exe, s, models, joint, scarcity, outlook, model) for s in TEST}
    print(json.dumps(dict(model=info["model"], populations=result), sort_keys=True, indent=2, allow_nan=False))
