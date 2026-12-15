"""Cross the waiting premium with signed learning loss, without charging either to cash."""
from math import gcd

import numpy as np

from audit import check
from blind_data import CONDITIONS
from horizon_budget import TICKS
from outlook_budget import opportunities, plan, predictions
from realize_data import GRID, PARAMS
from realize_value import PRIOR, bins, estimate
from regret_train import augment
from scarcity_budget import CASES, STATES

FIELDS = ("net", "future", "spent", "unrealized", "unhelpful")


def utility(scores, weight, penalty, pair, first_cost):
    total, future, positive, synergy = np.split(scores, 4, axis=-1)
    return (total+weight/100*future-penalty/100*(1-positive.clip(0, 1))
            - pair*first_cost/10000*(1-synergy.clip(0, 1)))


def choose(prices, cash, bids, state, left, base, table, wait, value, option):
    unit = gcd(*prices)
    rates, index = {}, {}
    for i in (None, 0, 1, 2):
        index[i] = np.maximum(0, cash-(0 if i is None else prices[i]))//unit
        rates[i] = base[state, left, index[i]]*wait//100

    def loss(i, j):
        return table[state, bins(left), index[i], j]*value/10000

    return plan(prices, cash, rates[None], rates, option, *bids, loss=loss)


def simulate(prediction, hits, order, labels, old, table, condition, grid=GRID):
    prices, limit = CONDITIONS[condition]
    prob, actual, possible = prediction
    base = np.asarray(old["tables"][:STATES])*old["scale"]//100
    eligible, _ = opportunities(hits, prices)
    diff = hits-hits[:, :1]
    config = np.asarray(grid)
    balance = np.full((len(grid), len(labels)), limit)
    sums = np.zeros((len(grid), 2, len(FIELDS)), int)
    groups = config[:, [0, 3, 4]]
    for settings in np.unique(groups, axis=0):
        selected = np.flatnonzero((groups == settings).all(1))
        wait, value, option = config[selected][:, [1, 2, 5]].T[:, :, None]
        now = utility(actual, *settings, np.array([0, *prices])[:, None])
        later = utility(possible, *settings, np.asarray(prices)[:, None, None])
        for tick in range(TICKS):
            rows = np.flatnonzero(order[:, 1] == tick)
            if not len(rows):
                continue
            ids = order[rows, 0]
            wallets = np.ix_(selected, ids)
            cash = balance[wallets]
            bids = prob[rows], now[rows], later[rows]
            after, path = choose(prices, cash, bids, labels[ids, tick], TICKS-1-tick, base, table,
                                 wait, value, option)
            spent = cash-after
            balance[wallets] = after
            change = diff[rows, path]
            net = 100*change.sum(-1)-spent
            missed = eligible[rows].any(1) & ~eligible[rows, path]
            waste = (spent > 0) & (net <= 0)
            columns = net, change[..., 1], spent, missed, waste
            sums[selected, tick//90] += np.stack([c.sum(1) for c in columns], axis=1)
    check((balance >= 0).all() and np.array_equal(sums[:, :, 2].sum(1), (limit-balance).sum(1)),
          "unbalanced calibration accounts")
    return [[dict(zip(FIELDS, v, strict=True)) for v in trial] for trial in sums.tolist()]


def objective(cases):
    total = 0
    for halves in cases.values():
        a, b = (h["net"]+50*h["future"]-25*h["unrealized"]-10*h["unhelpful"] for h in halves)
        total += a+b+min(a, b)
    return total


def select(scarcity, outlook, heads, tables, valid):
    contexts, (x, hits, order, labels) = valid
    prob, actual, possible = predictions(outlook, dict(heads=heads), contexts, augment(x, contexts), width=12)
    prediction = prob, actual.numpy(), possible.numpy()
    policy, log = {}, dict(prior=PRIOR, forecasts={}, trials={})
    for key, cases in CASES.items():
        table, log["forecasts"][key] = tables[key]
        results = {q: simulate(prediction, hits.numpy(), order, labels, scarcity[key], table, q) for q in cases}
        trials = []
        for i, params in enumerate(GRID):
            totals = {q: result[i] for q, result in results.items()}
            trials.append(dict(params=dict(zip(PARAMS, params, strict=True)), score=objective(totals), cases=totals))
        log["trials"][key] = trials
        policy[key] = dict(**max(trials, key=lambda v: v["score"])["params"], losses=table.tolist())
    return policy, log


def calibrate(scarcity, outlook, regret, heads, demand, valid):
    tables = {key: estimate(scarcity, outlook, regret, demand, key, CONDITIONS[cases[-1]][1])
              for key, cases in CASES.items()}
    return select(scarcity, outlook, heads, tables, valid)
