"""Select a launch threshold using independent, continuously debited accounts."""
import numpy as np

from audit import check
from blind_data import CONDITIONS
from launch_data import GRID, PARAMS
from launch_train import forecast, inputs, offer, prepare
from orient_budget import FIELDS, objective
from outlook_budget import opportunities
from pathway_budget import positive, tariff
from scarcity_budget import CASES
from tempo_train import BITS


def scores(y, wait, available, loss, future, floor):
    p = 1/(1+np.exp(-y[..., 0]))
    # Two estimates of the SAME net outcome. Never add continuation to the
    # win/loss estimate, which already includes it and both sticker prices.
    risk = p*y[..., 1].clip(0, 5)-(1-p)*y[..., 2].clip(0, 7)*loss/100
    split = y[..., 3]+np.where(available, y[..., 4], 0.)
    reserve = np.where(available, y[..., 6].clip(min=0), 0.)
    return .5*(risk+split)+future/100*y[..., 5]-wait-reserve-floor/100


def simulate(nets, data, old, condition, grid=GRID):
    prices, limit = CONDITIONS[condition]
    empty, hits, bids, order, labels = data
    base = tariff(old)
    states = labels[tuple(order.T)]
    eligible, _ = opportunities(hits, prices)
    required = eligible.any(1) & ~eligible[:, BITS].any(1)
    diff = hits-hits[:, :1]
    best = (100*diff[:, BITS].sum(-1)-prices).max(-1).clip(min=0)
    scale, early, loss, future, floor = np.asarray(grid).T[:, :, None]
    balance = np.full((len(grid), len(labels)), limit)
    sums = np.zeros((len(grid), 2, len(FIELDS)), int)
    bits, costs = np.array([*BITS, 0]), np.array([*prices, 0])
    unit = np.gcd.reduce(prices)
    for tick in range(180):
        if tick == 90:
            sums[:, 0, -1] = (balance < min(prices)).sum(1)
        rows = np.flatnonzero(order[:, 1] == tick)
        if not len(rows):
            continue
        streams = order[rows, 0]
        cash = balance[:, streams]
        left = 179-tick
        rate = base[states[rows], left, cash//unit]*scale//100+early*(tick < 90)
        wait = rate[..., None]*np.array(prices)/10000
        # Identical wallets on the same device have identical forecasts.
        key, inverse = np.unique((np.arange(len(rows))*1201+cash).ravel(), return_inverse=True)
        index, funds = np.divmod(key, 1201)
        r = rows[index]
        q = offer(prices, funds, base, states[r], left)
        x = inputs(empty[r], condition != "standard", q)
        y = forecast(nets, x)
        possible = (q >= 0).any(-1)
        follow = positive(np.where(q >= 0, bids[r]-q, -np.inf))
        idx = inverse.reshape(cash.shape)
        score = scores(y[idx], wait, possible[idx], loss[..., None], future[..., None], floor[..., None])
        first = positive(np.where(cash[..., None] >= prices, score, -np.inf))
        second = np.where(first >= 0, follow[idx, first], -1)
        spent = costs[first]+costs[second]
        balance[:, streams] = cash-spent
        path = bits[first] | bits[second]
        change = diff[rows, path]
        net = 100*change.sum(-1)-spent
        realized = eligible[rows, path]
        columns = (net, change[..., 1], spent, eligible[rows].any(1) & ~realized,
                   (spent > 0) & (net <= 0), required[rows] & realized, (second >= 0) & (net > best[rows]))
        sums[:, tick//90, :-1] += np.stack([c.sum(1) for c in columns], axis=1)
    check((balance >= 0).all() and np.array_equal(sums[:, :, 2].sum(1), (limit-balance).sum(1)),
          "unbalanced launch accounts")
    return [[dict(zip(FIELDS, v, strict=True)) for v in trial] for trial in sums.tolist()]


def calibrate(nets, parent, scarcity, valid):
    policies, log = {}, {}
    for key, cases in CASES.items():
        data = prepare(valid, parent, key)
        results = {q: simulate(nets, data, scarcity[key], q) for q in cases}
        trials = []
        for i, params in enumerate(GRID):
            totals = {q: result[i] for q, result in results.items()}
            trials.append(dict(params=dict(zip(PARAMS, params, strict=True)), score=objective(totals), cases=totals))
        log[key] = trials
        policies[key] = max(trials, key=lambda v: v["score"])["params"]
    return policies, log
