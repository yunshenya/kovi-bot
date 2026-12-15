"""Fit a distribution over future bills and calibrate a two-purchase policy."""
from math import gcd

import numpy as np
import torch

from audit import check, features
from blind_data import CONDITIONS
from drift_replay import joined
from horizon_budget import TICKS
from outlook_data import GRID, PARAMS, flags, symbols
from revise_train import frozen
from scarcity_budget import CASES, STATES, schedule
from tempo_train import utility


def opportunities(hits, prices):
    prices = np.asarray([sum(c for i, c in enumerate(prices) if m & (1 << i)) for m in range(7)])
    diff = hits-hits[:, :1]
    eligible = (diff[..., 1] >= 2) & (100*diff.sum(-1) > prices)
    minimum = np.where(eligible.any(1), np.where(eligible, prices, prices.max()+1).min(1), 0)
    return eligible, minimum


def risk_table(distribution, transition, width, steps=TICKS):
    """P(total future cost > cash). Move first, then draw a bill at the new state."""
    count = len(distribution)
    check(distribution.ndim == 2 and transition.shape == (count, count)
          and all((x >= 0).all() and np.allclose(x.sum(1), 1) for x in (distribution, transition)),
          "invalid risk inputs")
    support = np.flatnonzero(distribution.any(0))
    curve = np.zeros((count, steps, width), dtype=int)
    previous = np.zeros((count, width))
    for left in range(1, steps):
        result = np.zeros_like(previous)
        for cost in support:
            probability = distribution[:, cost, None]
            result[:, :cost] += probability
            result[:, cost:] += probability*previous[:, :max(width-cost, 0)]
        previous = transition @ result
        curve[:, left] = np.floor(previous*10000+.5)
    check(((0 <= curve) & (curve <= 10000)).all() and (np.diff(curve, axis=2) <= 0).all(),
          "nonmonotonic cash risk")
    return curve


def demand_curves(demand, prices, limit):
    hits, order, labels = demand
    states, counts, transition, _ = schedule(labels, order)
    unit = gcd(*prices)
    _, bills = opportunities(hits, prices)
    freq = np.zeros((STATES, sum(prices)//unit+1), dtype=int)
    np.add.at(freq, (states, bills//unit), 1)
    freq[:, 0] += counts-np.bincount(states, minlength=STATES)
    width = 1+limit//unit
    conditional = risk_table(freq/counts[:, None], transition, width)
    pooled = risk_table(freq.sum(0, keepdims=True)/counts.sum(), np.ones((1, 1)), width)
    return conditional, pooled[0], dict(transition=transition.tolist(), counts=freq.tolist())


@torch.no_grad()
def predictions(model, scarcity, contexts, x, *, width=9):
    def ensemble(policy, width, inputs):
        outputs = [frozen(joined(h), width, inputs.shape[-1])(inputs) for h in policy["heads"]]
        return torch.stack(outputs).mean(0)

    initial = x[:, 0].clone()
    check(len(initial) == len(contexts) and not initial[:, :3].any(), "unpaid evidence at root")
    initial[:, :3] = torch.tensor([flags(c) for c in contexts])
    logits = ensemble(model, 12, initial[:, :40]).reshape(-1, 3, 4)
    # Every possible lamp is synthesized before payment. Actual readings only
    # enter the separate post-purchase array, indexed by the selected channel.
    candidates = torch.tensor([[[features(c, [v]*3, 1 << i) for v in order]
                                for i, order in enumerate(symbols(c))] for c in contexts])
    history = initial[:, None, None, 32:].expand(-1, 3, 4, -1)
    futures = ensemble(scarcity, width, torch.cat((candidates, history), -1))
    return logits.softmax(-1).numpy(), ensemble(scarcity, width, x), futures


def plan(prices, cash, premium, after, option, prob, now, later, *, loss=None):
    """All candidate accounts × failures. Only selected first readings can affect continuation."""
    def threshold(i, j):
        rate = premium if i is None else after[i]
        price = prices[j]*(100+rate)/10000
        return price if loss is None else price+loss(i, j)

    first = np.full_like(cash, 3)
    high = np.zeros_like(cash, dtype=float)
    for i, cost in enumerate(prices):
        best = np.zeros((*cash.shape, 4))
        for j, extra in enumerate(prices):
            if i != j:
                margin = later[:, i, :, j]-threshold(i, j)[..., None]
                np.maximum(best, margin, out=best, where=(cash >= cost+extra)[..., None])
        continuation = (best*prob[:, i]).sum(-1)
        net = now[:, 0, i]+option/100*continuation-threshold(None, i)
        take = (cash >= cost) & (net > high+1e-12)
        first[take], high[take] = i, net[take]
    costs = np.array([*prices, 0])
    bits = np.array([1, 2, 4, 0])
    remaining = cash-costs[first]
    second = np.full_like(cash, 3)
    high.fill(0)
    for i in range(3):
        for j, cost in enumerate(prices):
            if i != j:
                net = now[:, 1+i, j]-threshold(i, j)
                take = (first == i) & (remaining >= cost) & (net > high+1e-12)
                second[take], high[take] = j, net[take]
    return remaining-costs[second], bits[first] | bits[second]


def simulate(predicted, hits, order, labels, old, risks, condition, grid=GRID):
    prices, limit = CONDITIONS[condition]
    prob, actual, hypothetical = predicted
    unit = gcd(*prices)
    base = np.asarray(old["tables"][:STATES])*old["scale"]//100
    eligible, _ = opportunities(hits, prices)
    important = eligible.any(1)
    diff = hits-hits[:, :1]
    weights, scales, fees, options = np.asarray(grid).T[:, :, None]
    balance = np.full((len(grid), len(labels)), limit)
    totals = np.zeros((len(grid), 5), dtype=int)
    for weight in np.unique(weights):
        selected = np.flatnonzero(weights[:, 0] == weight)
        scores = [utility(t, int(weight)).numpy() for t in (actual, hypothetical)]
        for tick in range(TICKS):
            rows = np.flatnonzero(order[:, 1] == tick)
            if not len(rows):
                continue
            ids = order[rows, 0]
            index = np.ix_(selected, ids)
            cash = balance[index]
            state = labels[ids, tick]

            def rate(available):
                k = (state, TICKS-1-tick, np.maximum(available, 0)//unit)
                return base[k]*scales[selected]//100 + risks[k]*fees[selected]//10000

            after = [rate(cash-price) for price in prices]
            remaining, path = plan(prices, cash, rate(cash), after, options[selected], prob[rows],
                                   scores[0][rows], scores[1][rows])
            spent = cash-remaining
            balance[index] = remaining
            outcome = diff[rows, path]
            missed = (tick >= 90) & important[rows]
            values = (100*outcome.sum(-1)-spent, outcome[..., 1], spent, missed & (path == 0),
                      missed & ~eligible[rows, path])
            totals[selected] += np.stack([v.sum(1) for v in values], axis=1)
    check((balance >= 0).all() and np.array_equal((limit-balance).sum(1), totals[:, 2]), "unbalanced plans")
    fields = ("net", "future", "spent", "late_missed", "late_unrealized")
    return [dict(zip(fields, row, strict=True)) for row in totals.tolist()]


def calibrate(model, scarcity, demand, contexts, data):
    x, hits, order, labels = data
    predicted = predictions(model, scarcity, contexts, x)
    policy, log = {}, dict(pooled={}, trials={}, demand={})
    for key, conditions in CASES.items():
        risk, pooled, record = demand_curves(demand, *CONDITIONS[conditions[-1]])
        log["pooled"][key] = pooled.tolist()
        log["demand"][key] = record
        outcomes = {q: simulate(predicted, hits.numpy(), order, labels, scarcity[key], risk, q)
                    for q in conditions}
        trials = []
        for i, params in enumerate(GRID):
            cases = {k: results[i] for k, results in outcomes.items()}
            score = sum(r["net"]+50*(r["future"]-r["late_missed"]-r["late_unrealized"]) for r in cases.values())
            trials.append(dict(params=dict(zip(PARAMS, params, strict=True)), score=score, cases=cases))
        log["trials"][key] = trials
        policy[key] = dict(**max(trials, key=lambda row: row["score"])["params"], tables=risk.tolist())
    return policy, log
