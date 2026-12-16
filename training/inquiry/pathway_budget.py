"""Price both purchases on the actual wallet. Only the second bid may use a reading."""
from math import gcd

import numpy as np

from audit import PRICES, check
from blind_data import CONDITIONS
from horizon_budget import TICKS
from outlook_budget import opportunities
from pathway_data import GRID, PARAMS
from scarcity_budget import CASES, STATES
from tempo_train import BITS


def tariff(old):
    return np.asarray(old["tables"][:STATES])*old["scale"]//100


def quotes(prices, cash, base, states, left, scale, early):
    """Last two axes of follow are first choice and potential second choice."""
    unit = gcd(*prices)
    p = np.asarray(prices)
    opening = base[states, left, cash//unit]*scale//100+early*(left >= 90)
    rest = cash[..., None]-p
    fee = base[states[..., None], np.asarray(left)[..., None], rest.clip(min=0)//unit]
    fee = fee*scale[..., None]//100+(early*(left >= 90))[..., None]
    possible = (rest[..., None] >= p) & ~np.eye(3, dtype=bool)
    follow = np.where(possible, p/100*(1+fee[..., None]/100), -1.)
    return p/100*(1+opening[..., None]/100), follow


def positive(scores):
    best = np.zeros(scores.shape[:-1])
    choice = np.full(best.shape, -1)
    for i in range(3):
        update = scores[..., i] > best+1e-12
        best[update] = scores[..., i][update]
        choice[update] = i
    return choice


def second_choice(y, follow):
    return positive(np.where(follow >= 0, y[..., :3]+.25*y[..., 3:6]-follow, -np.inf))


def inputs(empty, follow, costly):
    x = np.empty((*follow.shape[:-1], 52))
    x[..., :3] = np.eye(3)
    x[..., 3:48] = empty[..., None, 3:]
    x[..., 48:51] = follow
    x[..., 51] = costly
    return x


def decide(prices, cash, opening, follow, y, child, option, buffer):
    continuation = np.where((follow >= 0).any(-1), y[..., 1], 0.)
    bid = y[..., 0]+option[..., None]/100*continuation-opening-buffer[..., None]/100
    first = positive(np.where(cash[..., None] >= prices, bid, -np.inf))
    second = np.take_along_axis(second_choice(child, follow), first[..., None], -1)[..., 0]
    second = np.where(first >= 0, second, -1)
    bits, costs = np.array([*BITS, 0]), np.array([*prices, 0])
    return cash-costs[first]-costs[second], bits[first] | bits[second]


def simulate(root, empty, child, data, old, condition, grid=GRID):
    import torch
    from pathway_train import predict
    from sequence_budget import FIELDS

    prices, limit = CONDITIONS[condition]
    _, hits, order, labels = data
    hits = hits.numpy()
    base = tariff(old)
    states = labels[tuple(order.T)]
    eligible, _ = opportunities(hits, prices)
    required = eligible.any(1) & ~eligible[:, BITS].any(1)
    diff = hits-hits[:, :1]
    scale, early, option, buffer = np.asarray(grid).T[:, :, None]
    balance = np.full((len(grid), len(labels)), limit)
    sums = np.zeros((len(grid), 2, len(FIELDS)), int)
    for tick in range(TICKS):
        if tick == 90:
            sums[:, 0, -1] = (balance < min(prices)).sum(1)
        rows = np.flatnonzero(order[:, 1] == tick)
        if not len(rows):
            continue
        streams = order[rows, 0]
        cash = balance[:, streams]
        opening, follow = quotes(prices, cash, base, states[rows], TICKS-1-tick, scale, early)
        x = inputs(empty[rows], follow, float(prices == PRICES["costly"]))
        y = predict(root, torch.from_numpy(x)).numpy()
        after, path = decide(prices, cash, opening, follow, y, child[rows], option, buffer)
        spent = cash-after
        balance[:, streams] = after
        change = diff[rows, path]
        net = 100*change.sum(-1)-spent
        realized = eligible[rows, path]
        columns = (net, change[..., 1], spent, eligible[rows].any(1) & ~realized,
                   (spent > 0) & (net <= 0), required[rows] & realized)
        sums[:, tick//90, :-1] += np.stack([c.sum(1) for c in columns], axis=1)
    check((balance >= 0).all() and np.array_equal(sums[:, :, 2].sum(1), (limit-balance).sum(1)),
          "unbalanced pathway accounts")
    return [[dict(zip(FIELDS, v, strict=True)) for v in trial] for trial in sums.tolist()]


def calibrate(scarcity, after, root, valid):
    from pathway_train import predict
    from regret_train import augment
    from sequence_budget import objective

    contexts, data = valid
    x = augment(data[0], contexts)
    child = predict(after, x[:, 1:]).numpy()
    policy, log = {}, {}
    for key, cases in CASES.items():
        results = {q: simulate(root, x[:, 0].numpy(), child, data, scarcity[key], q) for q in cases}
        trials = []
        for i, params in enumerate(GRID):
            totals = {q: result[i] for q, result in results.items()}
            score = objective(totals)-25*sum(h[1]["unhelpful"] for h in totals.values())
            trials.append(dict(params=dict(zip(PARAMS, params, strict=True)), score=score, cases=totals))
        log[key] = trials
        policy[key] = max(trials, key=lambda v: v["score"])["params"]
    return policy, log
