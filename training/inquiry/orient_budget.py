"""Select an opening by its best directed continuation under a live budget."""
import numpy as np

from audit import check
from blind_data import CONDITIONS
from horizon_budget import TICKS
from orient_data import GRID, ORDERS, PARAMS, WEIGHT
from outlook_budget import opportunities
from pathway_budget import positive, quotes, tariff
from scarcity_budget import CASES
from tempo_train import BITS


def rare(logit, amount):
    # Undo the positive-class multiplier before using the score in a bid.
    # Ranking supervision can still affect calibration.
    return amount.clip(0., 5.)/(1+WEIGHT*np.exp(-logit))


def continuation(y, boost):
    return y[..., :3]+.25*y[..., 3:6]+boost*rare(y[..., 6:9], y[..., 9:12])


def directed(y):
    signal = np.zeros((*y.shape[:-1], 3, 3))
    i, j = zip(*ORDERS, strict=True)
    signal[..., i, j] = rare(y[..., 9:15], y[..., 15:21])
    return signal


def choose(prices, cash, opening, follow, root, child, penalty, boost):
    """Vectorized Full policy for all calibration accounts at one tick."""
    best = np.where(follow >= 0, directed(root), 0.).max(-1)
    risk = 1-root[:, 6:9].clip(0., 1.)
    direct = root[:, :3]+.25*root[:, 3:6]-penalty[..., None]/100*risk
    bid = direct+boost[..., None]*best-opening
    first = positive(np.where(cash[..., None] >= prices, bid, -np.inf))
    # Only the selected prefix may determine the follow-up.
    col = np.arange(len(root))
    observed = child[col, first]
    cost = follow[np.arange(len(cash))[:, None], col, first]
    gain = continuation(observed, boost[..., None])
    second = positive(np.where((first[..., None] >= 0) & (cost >= 0), gain-cost, -np.inf))
    return first, second


FIELDS = ("net", "future", "spent", "unrealized", "unhelpful", "pair_realized", "rare", "early_exhausted")


def simulate(root, child, data, old, condition, grid=GRID):
    prices, limit = CONDITIONS[condition]
    _, hits, order, labels = data
    hits = hits.numpy()
    base = tariff(old)
    states = labels[tuple(order.T)]
    eligible, _ = opportunities(hits, prices)
    required = eligible.any(1) & ~eligible[:, BITS].any(1)
    diff = hits-hits[:, :1]
    best = (100*diff[:, BITS].sum(-1)-prices).max(-1).clip(min=0)
    scale, early, penalty, boost = np.asarray(grid).T[:, :, None]
    balance = np.full((len(grid), len(labels)), limit)
    sums = np.zeros((len(grid), 2, len(FIELDS)), int)
    bits, costs = np.array([*BITS, 0]), np.array([*prices, 0])
    for tick in range(TICKS):
        if tick == 90:
            sums[:, 0, -1] = (balance < min(prices)).sum(1)
        rows = np.flatnonzero(order[:, 1] == tick)
        if not len(rows):
            continue
        streams = order[rows, 0]
        cash = balance[:, streams]
        opening, follow = quotes(prices, cash, base, states[rows], TICKS-1-tick, scale, early)
        first, second = choose(prices, cash, opening, follow, root[rows], child[rows], penalty, boost)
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
          "unbalanced ordered accounts")
    return [[dict(zip(FIELDS, v, strict=True)) for v in trial] for trial in sums.tolist()]


def objective(cases):
    total = 0
    for key, halves in cases.items():
        pair = [h["net"]+50*h["future"]-25*(h["unrealized"]+h["unhelpful"])
                +100*(3*h["pair_realized"]+h["rare"]-h["early_exhausted"]) for h in halves]
        total += (2 if key == "costly" else 1)*(sum(pair)+min(pair))
    return total


def calibrate(scarcity, after, root, valid):
    from orient_train import predict, tagged
    from regret_train import augment

    contexts, data = valid
    features = augment(data[0], contexts)
    policies, log = {}, {}
    for key, cases in CASES.items():
        x = tagged(features, key == "costly")
        initial, paid = predict(root, x[:, 0]), predict(after, x[:, 1:])
        results = {q: simulate(initial, paid, data, scarcity[key], q) for q in cases}
        trials = []
        for i, params in enumerate(GRID):
            totals = {q: result[i] for q, result in results.items()}
            trials.append(dict(params=dict(zip(PARAMS, params, strict=True)), score=objective(totals), cases=totals))
        log[key] = trials
        policies[key] = max(trials, key=lambda v: v["score"])["params"]
    return policies, log
