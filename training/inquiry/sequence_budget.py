"""Choose an interpolation with the wait premium and a price for complementary evidence."""
from math import gcd

import numpy as np

from audit import check
from blind_data import CONDITIONS
from horizon_budget import TICKS
from outlook_budget import opportunities, plan, predictions
from realize_value import PRIOR, bins
from regret_train import augment
from scarcity_budget import CASES, STATES
from sequence_data import GRID, PARAMS
from sequence_train import WIDTH
from sequence_value import estimate, risk_state

FIELDS = ("net", "future", "spent", "unrealized", "unhelpful", "pair_realized", "early_exhausted")


def utility(scores, weight, bonus, first):
    gain, future, advantage, direct, necessary, redundant = np.split(scores, 6, axis=-1)
    pair = advantage.clip(0, 1)+necessary.clip(0, 1)-first/100*redundant.clip(0, 1)
    return gain+weight/100*future+np.where(first == 0, .25*direct.clip(0, 1), bonus/100*pair)


def bids(prediction, prices, weight, bonus):
    prob, now, later = prediction
    return (prob, utility(now, weight, bonus, np.array([0, *prices])[:, None]),
            utility(later, weight, bonus, np.asarray(prices)[:, None, None]))


def choose(prices, cash, scores, state, history, left, base, table, option, wait, value, early):
    # Replace a fraction of the old fee with the signed loss. The post-payment
    # fee must use the remaining balance even for a hypothetical follow-up.
    unit = gcd(*prices)
    rates, index = {}, {}
    for i in (None, 0, 1, 2):
        index[i] = np.maximum(0, cash-(0 if i is None else prices[i]))//unit
        rates[i] = base[state, left, index[i]]*wait//100+(early if left >= 90 else 0)

    def loss(i, j):
        return table[history, bins(left), index[i], j]*value/10000

    return plan(prices, cash, rates[None], rates, option, *scores, loss=loss)


def simulate(prediction, data, old, table, condition, grid=GRID):
    prices, limit = CONDITIONS[condition]
    x, hits, order, labels = data
    hits = hits.numpy()
    base = np.asarray(old["tables"][:STATES])*old["scale"]//100
    states = labels[tuple(order.T)]
    history = risk_state(states, x[:, 0, 38].numpy())
    eligible, _ = opportunities(hits, prices)
    required = eligible.any(1) & ~eligible[:, [1, 2, 4]].any(1)
    diff = hits-hits[:, :1]
    config = np.asarray(grid)
    balance = np.full((len(grid), len(labels)), limit)
    sums = np.zeros((len(grid), 2, len(FIELDS)), int)
    for settings in np.unique(config[:, :2], axis=0):
        selected = np.flatnonzero((config[:, :2] == settings).all(1))
        option, blend, early = config[selected, 2:].T[:, :, None]
        scores = bids(prediction, prices, *settings)
        for tick in range(TICKS):
            if tick == 90:
                sums[selected, 0, -1] = (balance[selected] < min(prices)).sum(1)
            rows = np.flatnonzero(order[:, 1] == tick)
            if not len(rows):
                continue
            wallets = np.ix_(selected, order[rows, 0])
            cash = balance[wallets]
            after, path = choose(prices, cash, [s[rows] for s in scores], states[rows], history[rows],
                                 TICKS-1-tick, base, table, option, 100-blend, blend, early)
            spent = cash-after
            balance[wallets] = after
            change = diff[rows, path]
            net = 100*change.sum(-1)-spent
            realized = eligible[rows, path]
            columns = (net, change[..., 1], spent, eligible[rows].any(1) & ~realized,
                       (spent > 0) & (net <= 0), required[rows] & realized)
            sums[selected, tick//90, :-1] += np.stack([c.sum(1) for c in columns], axis=1)
    check((balance >= 0).all() and np.array_equal(sums[:, :, 2].sum(1), (limit-balance).sum(1)),
          "unbalanced sequence accounts")
    return [[dict(zip(FIELDS, v, strict=True)) for v in trial] for trial in sums.tolist()]


def objective(cases):
    total = 0
    for halves in cases.values():
        a, b = (h["net"]+50*h["future"]-25*h["unrealized"]-10*h["unhelpful"]
                +100*(h["pair_realized"]-h["early_exhausted"]) for h in halves)
        total += a+b+min(a, b)
    return total


def select(scarcity, outlook, heads, tables, valid):
    contexts, data = valid
    prob, actual, possible = predictions(outlook, dict(heads=heads), contexts, augment(data[0], contexts), width=WIDTH)
    prediction = prob, actual.numpy(), possible.numpy()
    policy, log = {}, dict(prior=PRIOR, forecasts={}, trials={})
    for key, cases in CASES.items():
        table, log["forecasts"][key] = tables[key]
        results = {q: simulate(prediction, data, scarcity[key], table, q) for q in cases}
        trials = []
        for i, params in enumerate(GRID):
            totals = {q: result[i] for q, result in results.items()}
            trials.append(dict(params=dict(zip(PARAMS, params, strict=True)), score=objective(totals), cases=totals))
        log["trials"][key] = trials
        policy[key] = dict(**max(trials, key=lambda v: v["score"])["params"], losses=table.tolist())
    return policy, log


def calibrate(scarcity, outlook, realize, heads, demand, valid):
    return select(scarcity, outlook, heads, estimate(scarcity, outlook, realize, demand), valid)
