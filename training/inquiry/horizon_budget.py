"""Price future opportunities using an empirical finite-horizon Bellman recursion."""
from math import gcd

import numpy as np

from audit import PRICES, check
from blind_data import CONDITIONS
from horizon_data import DEMAND, FLAT, SCALES, WEIGHTS

VALID = 256
TICKS = 180


def offers_by_cost(offers, prices, unit):
    margins = offers*100-np.asarray(prices)
    winners = margins.argmax(axis=1)
    groups = []
    for i, price in enumerate(prices):
        gains = np.sort(margins[(winners == i) & (margins[:, i] > 0), i])
        groups.append((price//unit, gains, np.r_[0., gains.cumsum()]))
    return groups


def next_value(previous, groups, events):
    row = previous.copy()
    for cost, gains, sums in groups:
        difference = previous[cost:]-previous[:-cost]
        start = gains.searchsorted(difference, side="right")
        row[cost:] += (sums[-1]-sums[start]-(len(gains)-start)*difference)/events
    return row


def opportunity_rate(value, prices):
    unit = gcd(*prices)
    b = np.arange(value.shape[1])
    span = np.minimum(b, sorted(prices)[1]//unit)
    price = (value-value[:, b-span])*100/(unit*np.maximum(span, 1))
    return price


def purchase(scores, rows, cash, hurdle, costs, bits):
    """Debit each wallet at most twice and return the purchased mask."""
    threshold = (100+hurdle[..., None])*costs[:3]/10000
    path = np.zeros_like(cash)
    prefix = np.zeros_like(cash)
    for _ in range(2):
        bids = scores[rows, prefix]-threshold
        high = np.zeros_like(cash, dtype=float)
        chosen = np.full_like(cash, 3)
        for k in range(3):
            take = ((cash >= costs[k]) & ((path & bits[k]) == 0)
                    & (bids[..., k] > high+1e-12))
            high[take] = bids[..., k][take]
            chosen[take] = k
        path |= bits[chosen]
        cash -= costs[chosen]
        # With no purchase there is no new information, so a repeated
        # evaluation at the same prefix also stops.
        prefix = (chosen+1) % 4
    return path


def continuation(offers, prices, events, limit, steps):
    """Expected *additional* net utility in cents at each remaining time and balance.

    Model future devices as independent draws of their best first offer. Passes
    and non-positive offers are implicit zero draws. Sort once per channel to
    integrate the positive part above a different threshold for every wallet.
    """
    unit = gcd(*prices)
    check(0 < len(offers) <= events and offers.shape[1] == 3 and limit % unit == 0, "invalid offers")
    groups = offers_by_cost(offers, prices, unit)
    value = np.zeros((steps+1, limit//unit+1))
    for previous, row in zip(value[:-1], value[1:], strict=True):
        row[:] = next_value(previous, groups, events)
    return value


def table(offers, quote):
    prices, limit = PRICES[quote], CONDITIONS["larger" if quote == "costly" else quote][1]
    value = continuation(offers, prices, DEMAND*TICKS, limit, TICKS-1)
    # One common rate per incident. Smooth the price of cash over the cost
    # of the median channel to avoid jumps at wallet denomination boundaries.
    price = opportunity_rate(value, prices)
    return np.clip(np.floor(price+.5), 0, 4000).astype(int)


def simulate(scores, hits, order, reserve, condition, *, pairs=None, start=DEMAND, count=VALID,
             buckets=None, floors=None):
    """Replay every candidate in parallel, carrying each stream's cash through all 180 devices."""
    prices, limit = CONDITIONS[condition]
    unit = gcd(*prices)
    costs = np.array([*prices, 0])
    bits = np.array([1, 2, 4, 0])
    if buckets is not None:
        check(pairs is not None and buckets.shape == (len(order),) and buckets.dtype.kind in "iu"
              and np.all((0 <= buckets) & (buckets < 2)), "invalid reserve buckets")
    if floors is not None:
        check(buckets is None and pairs is not None and len(floors) == len(pairs), "wrong pacing floor count")
        floor = np.asarray(floors, dtype=int)[:, None]
        empty = np.zeros((len(floors), 2), dtype=int)
    scales = np.array(pairs if pairs is not None else [(v, v) for v in SCALES])
    constants = () if pairs is not None else FLAT
    variants = len(scales)+len(constants)
    flat = np.broadcast_to(constants, (count, len(constants))).T.astype(int)
    balance = np.full((variants, count), limit)
    totals = np.zeros((variants, 2, 4), dtype=int)
    streams = order[:, 0]-start
    check(np.all((0 <= streams) & (streams < count)) and np.all((0 <= order[:, 1]) & (order[:, 1] < TICKS))
          and len(np.unique(streams*TICKS+order[:, 1])) == len(order), "invalid calibration coordinates")
    for tick in range(TICKS):
        rows = np.flatnonzero(order[:, 1] == tick)
        if not len(rows):
            continue
        ids = streams[rows]
        cash = balance[:, ids]
        half = int(tick >= TICKS//2)
        multiplier = scales[:, half, None] if buckets is None else scales[:, buckets[rows]]
        if floors is not None:
            behind = cash*TICKS < limit*(TICKS-tick)
            multiplier = np.where(behind, np.maximum(multiplier, floor), multiplier)
            empty[:, half] += (cash < min(prices)).sum(axis=1)
        rates = reserve[TICKS-1-tick, cash[:len(scales)]//unit]*multiplier//100
        hurdle = np.concatenate((rates, flat[:, ids]))
        path = purchase(scores, rows, cash, hurdle, costs, bits)
        spent = balance[:, ids]-cash
        balance[:, ids] = cash
        delta = hits[rows, path]-hits[rows, 0]
        net = 100*delta.sum(-1)-spent
        totals[:, half] += np.stack(
            [v.sum(1) for v in (net, delta[..., 1], spent, path != 0)], axis=1)
    check(np.all(balance >= 0) and np.array_equal(totals[:, :, 2].sum(1), (limit-balance).sum(1)),
          "invalid budget ledger")
    columns = ("net", "future", "spent", "paid")
    if floors is not None:
        totals = np.concatenate([totals, empty[..., None]], axis=2)
        columns = (*columns, "empty")
    return [{half: dict(zip(columns, values, strict=True))
             for half, values in zip(("first", "late"), trial, strict=True)}
            for trial in totals.tolist()]


def objective(cases):
    # The learning bonus ranks schedules on practice only. Evaluation uses
    # realized five-step net and follow-up accuracy separately.
    return sum(row["net"]+(100 if half == "late" else 50)*row["future"]
               for case in cases.values() for half, row in case.items())


def calibrate(values, hits, order, *, count=VALID, score=objective):
    from tempo_train import utility

    demand = order[:, 0] < DEMAND
    check(demand.any() and not demand.all(), "missing calibration split")
    policies, log = {}, {}
    for quote, conditions in (("costly", ("costly", "larger")), ("standard", ("standard",))):
        trials, tables = [], {}
        for weight in WEIGHTS:
            scores = utility(values, weight).numpy()
            tables[weight] = table(scores[demand, 0], quote)
            results = {key: simulate(scores[~demand], hits[~demand], order[~demand], tables[weight], key, count=count)
                       for key in conditions}
            for i, rate in enumerate((*SCALES, *FLAT)):
                cases = {key: records[i] for key, records in results.items()}
                trials.append(dict(weight=weight, dynamic=i < len(SCALES), rate=rate,
                                   score=score(cases), cases=cases))
        selected = max((r for r in trials if r["dynamic"]), key=lambda r: r["score"])
        w = selected["weight"]
        flat = max((r for r in trials if not r["dynamic"] and r["weight"] == w), key=lambda r: r["score"])
        policies[quote] = dict(weight=w, scale=selected["rate"], flat=flat["rate"], table=tables[w].tolist())
        log[quote] = dict(trials=trials, selected=selected, flat=flat)
        print(quote, selected, flat, flush=True)
    return policies, log
