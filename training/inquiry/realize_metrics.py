"""Did the controller buy useful evidence, and what did charging both prices change?"""
import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_metrics import ratio
from metrics import verify_outcomes
from outlook_metrics import EXTENSION, MATCHED, choices, extension, matched
from realize_data import NAMES
from regret_metrics import offers
from replay import mask
from trust_metrics import budgets, paired

# All rates use initial failures as the denominator. A purchase is an entire
# paid path. Currency accumulates in cents through paired resampling.
SELECTION = ("purchased", "unhelpful", "unhelpful_cost", "missed_affordable",
             "pair_only", "pair_realized", "single_available", "single_realized", "single_direct",
             "beats_single", "synergy", "same_as_second", "net_over_single")
PRICING = ("stacked", "wait_only", "value_only", "neither")
OVERLAP = ("same_cash", "agreed_first", "stacked_stopped", "both_helped", "both_realized", "both_unhelpful")
UNITS = dict(net=100, cost=100, future=4, unhelpful_cost=100, net_over_single=100)


def classify(run, hits, branches):
    prices = run["prices"]
    costs = [sum(p for i, p in enumerate(prices) if m & (1 << i)) for m in range(7)]
    net = [100*sum(h)-c for h, c in zip(hits, costs, strict=True)]
    best_hits = max(sum(hits[m]) for m in (0, 1, 2, 4))
    important = offers(hits, prices)
    direct = min((c for m, (c, _) in important.items() if m.bit_count() == 1), default=None)
    minimum = min((c for c, _ in important.values()), default=None)
    records = []
    for name in NAMES:
        c = run[name]
        cash, path = c["before"], c["path"]
        end = mask(path)
        affordable = minimum is not None and minimum <= cash
        single = direct is not None and direct <= cash
        pair_only = affordable and not single
        realized = end in important
        unhelpful = bool(path) and net[end] <= net[0]
        # These alternatives are known only to the evaluator. Even a channel
        # absent from the purchased pair can be the best affordable single.
        same, gain = False, 0
        if len(path) == 2:
            same = branches[end]["actions"] == branches[1 << path[1]]["actions"]
            gain = net[end]-max(net[m] for m in (1, 2, 4) if costs[m] <= cash)
        records.append((bool(path), unhelpful, costs[end] if unhelpful else 0, affordable and not path,
                        pair_only, pair_only and realized, single, single and realized,
                        single and realized and len(path) == 1, gain > 0, sum(hits[end]) > best_hits, same, gain))

    # Descriptive, post-treatment subset. Equal balances allow a comparison
    # of first choices, even when subsequent probes differ.
    stacked, wait, value, neither = (run[k] for k in PRICING)
    equal = stacked["before"] == wait["before"] == value["before"] == neither["before"]
    agreed = equal and bool(wait["path"]) and wait["path"][:1] == value["path"][:1] == neither["path"][:1]
    stop = agreed and not stacked["path"]
    a, b = mask(wait["path"]), mask(value["path"])
    overlap = (equal, agreed, stop, stop and min(net[a], net[b]) > net[0],
               stop and a in important and b in important, stop and max(net[a], net[b]) <= net[0])
    base = choices(run, hits, bool(important), NAMES)
    return [left+right for left, right in zip(base, records, strict=True)], overlap


def selection(data, sizes, batch):
    counts = batch @ sizes
    totals = (batch @ data.reshape(len(sizes), -1)).reshape(len(batch), len(NAMES), len(SELECTION))
    units = np.array([UNITS.get(k, 1) for k in SELECTION])
    policies, contrasts = {}, {}
    for j, name in enumerate(NAMES):
        values = totals[:, j]
        raw = dict(zip(SELECTION, values[0].tolist(), strict=True))
        policy = {k+"_count": v for k, v in raw.items() if k not in UNITS}
        policy.update(zip(SELECTION, (values[0]/(counts[0]*units)).tolist(), strict=True))
        policy["unhelpful_per_purchase"] = raw["unhelpful"]/raw["purchased"] if raw["purchased"] else None
        policies[name] = policy
        if j:
            delta = ratio(totals[:, 0]-values, counts[:, None]*units)
            contrasts[name] = {k: paired(delta[:, i]) for i, k in enumerate(SELECTION)}
    return dict(failures=int(counts[0]), policies=policies, paired=contrasts)


def pricing(data, sizes, batch, overlap):
    """Factorial interaction before division, plus stacked versus each single price."""
    fields = (*MATCHED, "unhelpful", "missed_affordable")
    columns = [(MATCHED+SELECTION).index(k) for k in fields]
    both, wait, value, neither = (data[:, NAMES.index(n), columns] for n in PRICING)
    den = (batch @ sizes)[:, None]*[UNITS.get(k, 1) for k in fields]

    def compare(difference):
        values = ratio(batch @ difference, den)
        return {k: paired(values[:, i]) for i, k in enumerate(fields)}

    return dict(interaction=compare(both-wait-value+neither),
                stacked_minus_wait_only=compare(both-wait), stacked_minus_value_only=compare(both-value),
                overlap=dict(zip(OVERLAP, overlap.tolist(), strict=True)))


def outcomes(streams, weights):
    shape = (2, len(streams), len(CONDITIONS))
    failures = np.zeros(shape[:2], int)
    scores = np.zeros((*shape, len(NAMES), len(EXTENSION)+len(MATCHED)+len(SELECTION)), int)
    overlap = np.zeros((*shape, len(OVERLAP)), int)
    for i, rows in enumerate(streams):
        for row in rows:
            if row["passed"]:
                continue
            h = int(row["tick"] >= 90)
            failures[h, i] += 1
            hits = verify_outcomes(row)
            for q, (run, (prices, _)) in enumerate(zip(row["runs"], CONDITIONS.values(), strict=True)):
                check(run["prices"] == prices, "wrong quote order")
                records, equal = classify(run, hits, row["branches"])
                scores[h, i, q] += records
                overlap[h, i, q] += equal

    batch = np.vstack((np.ones(len(streams), int), weights))
    spending = scores.sum(0)[..., len(EXTENSION)+MATCHED.index("cost")]
    report = {k: {} for k in ("extension", "matched", "selection", "pricing")}
    for phase, h in (("all", slice(None)), ("first", slice(1)), ("late", slice(1, None))):
        sizes = failures[h].sum(0)
        for group in report.values():
            group[phase] = {} if sizes.sum() else None
        if sizes.sum():
            for q, quote in enumerate(CONDITIONS):
                extra, data = np.split(scores[h, :, q].sum(0), [len(EXTENSION)], axis=-1)
                fixed, routes = np.split(data, [len(MATCHED)], axis=-1)
                report["extension"][phase][quote] = extension(extra, sizes, batch, NAMES)
                report["matched"][phase][quote] = matched(fixed, sizes, spending[:, q], NAMES)
                report["selection"][phase][quote] = selection(routes, sizes, batch)
                report["pricing"][phase][quote] = pricing(data, sizes, batch, overlap[h, :, q].sum((0, 1)))
    return report


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    return dict(**budgets(streams, weights, NAMES, ("regret", "outlook", "adaptive")),
                **outcomes(streams, weights))
