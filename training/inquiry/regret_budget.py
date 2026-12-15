"""Learn the value lost by reducing the same future wallet, separately from risk."""
from math import gcd

import numpy as np

from audit import check
from blind_data import CONDITIONS
from horizon_budget import TICKS
from outlook_budget import opportunities, plan, predictions
from regret_data import GRID, PARAMS
from regret_train import augment
from scarcity_budget import CASES, STATES, schedule
from tempo_train import utility

PRIOR = 24


def suffixes(hits, order, labels, prices, width):
    """Yield strictly future labels before inserting the current device into the frontier."""
    unit = gcd(*prices)
    eligible, minimum = opportunities(hits, prices)
    costs = np.array([sum(c for i, c in enumerate(prices) if m & (1 << i)) for m in range(7)])
    diff = hits-hits[:, :1]
    reward = 100*diff.sum(-1)+50*diff[..., 1]-costs
    frontier = np.zeros((len(labels), width), dtype=int)
    bills = np.zeros(len(labels), dtype=int)
    for t in reversed(range(labels.shape[1])):
        idx = np.flatnonzero(order[:, 1] == t)
        ids = order[idx, 0]
        previous = frontier[ids]
        yield labels.shape[1]-1-t, labels[ids, t], bills[ids], previous
        bills[ids] += minimum[idx]
        updated = previous.copy()
        for m in range(1, 7):
            k = costs[m]//unit
            if k >= width:
                continue
            take = eligible[idx, m]
            updated[take, k:] = np.maximum(updated[take, k:], previous[take, :-k]+reward[idx[take], m, None])
        frontier[ids] = updated


def curves(demand, prices, limit, raw):
    """Shrink sparse state cells towards the old risk and the pooled practice value."""
    unit = gcd(*prices)
    width = 1+limit//unit
    prior = np.asarray(raw)
    check(prior.shape == (STATES, TICKS, width), "wrong source risk shape")
    counts = np.zeros((STATES, TICKS, 1), dtype=int)
    events = np.zeros_like(prior)
    values = np.zeros_like(prior)
    cash = unit*np.arange(width)
    for hits, order, labels in demand:
        schedule(labels, order)
        for left, states, bill, future in suffixes(hits, order, labels, prices, width):
            np.add.at(counts[:, left, 0], states, 1)
            np.add.at(events[:, left], states, bill[:, None] > cash)
            np.add.at(values[:, left], states, future)
    size = counts.sum(0)
    check((size > 0).all(), "no time coverage")
    # All sums remain integer until the final half-up rounding.
    denom = counts+PRIOR
    calibrated = (10000*events+PRIOR*prior+denom//2)//denom
    pooled = values.sum(0)
    expected = (values*size+PRIOR*pooled+denom*size//2)//(denom*size)
    check((np.diff(calibrated, axis=2) <= 0).all() and (np.diff(expected, axis=2) >= 0).all()
          and not expected[:, 0].any() and not calibrated[:, 0].any(), "invalid risk or opportunity value")
    return calibrated, expected, counts[..., 0].tolist()


def choose(prices, cash, bids, state, left, base, risk, value, params):
    """Evaluate a first bid, its possible continuation and the paid follow-up at their own balances."""
    scales, fees, options, weights = params
    unit = gcd(*prices)
    index = cash//unit
    costs = [p//unit for p in prices]
    rates, retained = {}, {}
    for i in (None, 0, 1, 2):
        b = index if i is None else np.maximum(0, index-costs[i])
        key = (state, left, b)
        rates[i] = base[key]*scales//100+risk[key]*fees//10000
        retained[i] = value[key]

    def loss(i, j):
        if i is None:
            reduced = retained[j]
        else:
            reduced = value[state, left, np.maximum(0, index-costs[i]-costs[j])]
        return (retained[i]-reduced)*weights/10000

    return plan(prices, cash, rates[None], rates, options, *bids, loss=loss)


def simulate(prediction, hits, order, labels, old, tables, condition, grid=GRID):
    prices, limit = CONDITIONS[condition]
    prob, actual, possible = prediction
    base = np.asarray(old["tables"][:STATES])*old["scale"]//100
    eligible, _ = opportunities(hits, prices)
    diff = hits-hits[:, :1]
    weights, *params = np.asarray(grid).T[:, :, None]
    balance = np.full((len(grid), len(labels)), limit)
    sums = np.zeros((len(grid), 2, 4), dtype=int)
    for weight in np.unique(weights):
        selected = np.flatnonzero(weights[:, 0] == weight)
        now, later = (utility(x, int(weight)).numpy() for x in (actual, possible))
        settings = [p[selected] for p in params]
        for tick in range(TICKS):
            rows = np.flatnonzero(order[:, 1] == tick)
            if not len(rows):
                continue
            ids = order[rows, 0]
            wallets = np.ix_(selected, ids)
            cash = balance[wallets]
            bids = prob[rows], now[rows], later[rows]
            after, path = choose(prices, cash, bids, labels[ids, tick], TICKS-1-tick, base, *tables, settings)
            spent = cash-after
            balance[wallets] = after
            change = diff[rows, path]
            lost = eligible[rows].any(1) & ~eligible[rows, path]
            values = 100*change.sum(-1)-spent, change[..., 1], spent, lost
            sums[selected, tick//90] += np.stack([v.sum(1) for v in values], axis=1)
    check((balance >= 0).all() and np.array_equal(sums[:, :, 2].sum(1), (limit-balance).sum(1)),
          "regret wallet imbalance")
    fields = "net", "future", "spent", "unrealized"
    return [[dict(zip(fields, part, strict=True)) for part in trial] for trial in sums.tolist()]


def objective(cases):
    score = 0
    for halves in cases.values():
        a, b = (v["net"]+50*(v["future"]-v["unrealized"]) for v in halves)
        score += a+b+min(a, b)
    return score


def calibrate(model, scarcity, outlook, demand, valid):
    contexts, (x, hits, order, labels) = valid
    prediction = predictions(outlook, model, contexts, augment(x, contexts))
    policy, log = {}, dict(counts={}, trials={}, prior=PRIOR)
    for key, cases in CASES.items():
        risk, value, sizes = curves(demand, *CONDITIONS[cases[-1]], outlook[key]["tables"])
        log["counts"][key] = sizes
        results = {q: simulate(prediction, hits.numpy(), order, labels, scarcity[key], (risk, value), q)
                   for q in cases}
        trials = []
        for i, settings in enumerate(GRID):
            totals = {q: result[i] for q, result in results.items()}
            trials.append(dict(params=dict(zip(PARAMS, settings, strict=True)), score=objective(totals), cases=totals))
        log["trials"][key] = trials
        policy[key] = dict(**max(trials, key=lambda v: v["score"])["params"],
                           tables=risk.tolist(), values=value.tolist())
    return policy, log
