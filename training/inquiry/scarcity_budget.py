"""Conditional continuation values. Time passes on every device, including successes."""
from math import gcd

import numpy as np

from audit import PRICES, check
from blind_data import CONDITIONS
from horizon_budget import TICKS, next_value, offers_by_cost, opportunity_rate, purchase
from revert_data import BLOCK
from revert_train import continuation
from scarcity_data import FLAT, SCALES, WEIGHTS
from tempo_train import utility

STATES = 6
CASES = {"costly": ("costly", "larger"), "standard": ("standard",)}


def transitions(before, after):
    # One pseudo-count per destination. Never join the tail of one stream to another.
    counts = np.ones((STATES, STATES), dtype=int)
    np.add.at(counts, (before, after), 1)
    return counts/counts.sum(1, keepdims=True)


def schedule(labels, order):
    check(labels.ndim == 2 and labels.shape[1] == TICKS and labels.dtype.kind in "iu"
          and np.all((0 <= labels) & (labels < STATES)), "invalid forecast states")
    streams, ticks = order.T
    key = streams*TICKS+ticks
    check(order.dtype.kind in "iu" and np.all((0 <= streams) & (streams < len(labels)))
          and np.all((0 <= ticks) & (ticks < TICKS)) and np.all(np.diff(key) > 0),
          "non-chronological failures")
    states = labels[streams, ticks]
    same = streams[1:] == streams[:-1]
    calendar = transitions(labels[:, :-1].ravel(), labels[:, 1:].ravel())
    failed = transitions(states[:-1][same], states[1:][same])
    counts = np.bincount(labels.ravel(), minlength=STATES)
    check(np.all(np.bincount(states, minlength=STATES) > 0), "unobserved failure state")
    return states, counts, calendar, failed


def waits(scores, states, transition):
    # Within a block the next opportunity is a failure, not the next device.
    samples = [scores[states == s] for s in range(STATES)]
    cuts = np.empty((STATES+1, BLOCK-1))
    cuts[:-1, 0] = transition @ np.array([x.mean() for x in samples])
    for t in range(1, BLOCK-1):
        take_or_wait = [np.maximum(x, cuts[s, t-1]).mean() for s, x in enumerate(samples)]
        cuts[:-1, t] = transition @ take_or_wait
    cuts[-1] = continuation(scores)
    check(np.isfinite(cuts).all() and np.all(np.diff(cuts) >= -1e-12), "invalid waiting values")
    return np.maximum.accumulate(cuts, axis=1)


def tables(bids, states, counts, transition, prices, limit, steps=TICKS):
    """Value of retaining cash for the next t devices, conditional on today's forecast.

    Integrate the best positive first bid per future failure. No bid for a success.
    A second purchase remains possible in live decisions and calibration.
    """
    unit = gcd(*prices)
    check(bids.shape == (len(states), 3) and np.isfinite(bids).all()
          and np.all(counts >= np.bincount(states, minlength=STATES)) and np.all(counts > 0)
          and limit % unit == 0, "invalid conditional demand")
    groups = [offers_by_cost(bids[states == s], prices, unit) for s in range(STATES)]
    groups.append(offers_by_cost(bids, prices, unit))
    events = np.append(counts, counts.sum())
    previous = np.zeros((STATES+1, 1+limit//unit))
    rates = np.zeros((STATES+1, steps, previous.shape[1]), dtype=int)
    for left in range(1, steps):
        estimates = np.stack([next_value(v, offers, n) for v, offers, n in
                              zip(previous, groups, events, strict=True)])
        # Current state -> next forecast -> offer distribution at that forecast.
        previous[:-1] = transition @ estimates[:-1]
        previous[-1] = estimates[-1]
        rate = opportunity_rate(previous, prices)
        rates[:, left] = np.clip(np.floor(rate+.5), 0, 4000)
    return rates


def simulate(scores, hits, order, labels, table, condition):
    prices, limit = CONDITIONS[condition]
    unit = gcd(*prices)
    costs, bits = np.array([*prices, 0]), np.array([1, 2, 4, 0])
    scales = np.asarray(SCALES)[:, None]
    balance = np.full((len(SCALES)+len(FLAT), len(labels)), limit)
    totals = np.zeros((len(balance), 4), dtype=int)
    branch_price = np.array([sum(v for i, v in enumerate(prices) if m & (1 << i)) for m in range(7)])
    diff = hits-hits[:, :1]
    important = ((diff[..., 1] >= 2) & (100*diff.sum(-1) > branch_price)).any(-1)
    for tick in range(TICKS):
        rows = np.flatnonzero(order[:, 1] == tick)
        if not len(rows):
            continue
        ids = order[rows, 0]
        cash = balance[:, ids]
        dynamic = table[labels[ids, tick], TICKS-1-tick, cash[:len(scales)]//unit]*scales//100
        constant = np.broadcast_to(np.array(FLAT)[:, None], (len(FLAT), len(rows)))
        path = purchase(scores, rows, cash, np.vstack((dynamic, constant)), costs, bits)
        spent = balance[:, ids]-cash
        balance[:, ids] = cash
        delta = diff[rows, path]
        missed = (path == 0) & important[rows]
        net = 100*delta.sum(-1)-spent
        totals += np.stack([v.sum(1) for v in (net, delta[..., 1], spent, missed)], axis=1)
    check(np.all(balance >= 0) and np.array_equal(totals[:, 2], (limit-balance).sum(1)),
          "inconsistent calibration wallet")
    return [dict(zip(("net", "future", "spent", "missed"), row, strict=True)) for row in totals.tolist()]


def calibrate(demand, valid):
    values, _, order, labels = demand
    states, counts, calendar, failed = schedule(labels, order)
    cutoffs = waits(utility(values, 50)[:, 0, 2].numpy(), states, failed)
    log = dict(counts=counts.tolist(), calendar=calendar.tolist(), failed=failed.tolist(),
               cutoffs=cutoffs.tolist(), trials={})
    policy = dict(cutoffs=cutoffs.tolist())
    for quote, conditions in CASES.items():
        trials, curves = [], {}
        limit = CONDITIONS[conditions[-1]][1]
        for weight in WEIGHTS:
            bids = utility(values, weight)[:, 0].numpy()
            table = curves[weight] = tables(bids, states, counts, calendar, PRICES[quote], limit)
            scores = utility(valid[0], weight).numpy()
            simulations = {c: simulate(scores, *valid[1:], table, c) for c in conditions}
            for i, rate in enumerate((*SCALES, *FLAT)):
                cases = {c: v[i] for c, v in simulations.items()}
                objective = sum(r["net"]+50*(r["future"]-r["missed"]) for r in cases.values())
                trials.append(dict(weight=weight, dynamic=i < len(SCALES), rate=rate,
                                   objective=objective, cases=cases))
        dynamic = max((r for r in trials if r["dynamic"]), key=lambda r: r["objective"])
        w = dynamic["weight"]
        flat = max((r for r in trials if not r["dynamic"] and r["weight"] == w),
                   key=lambda r: r["objective"])
        policy[quote] = dict(weight=w, scale=dynamic["rate"], flat=flat["rate"], tables=curves[w].tolist())
        log["trials"][quote] = trials
    return policy, log
