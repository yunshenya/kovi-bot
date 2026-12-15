"""Counterfactual learning opportunities, second purchases and future-budget risk."""
from math import gcd

import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_metrics import ratio
from metrics import verify_outcomes
from outlook_data import NAMES
from replay import mask
from tempo_metrics import minimum_price
from trust_metrics import budgets, paired

# Integer cents and hit counts until aggregation. Each policy sees the same
# denominators, including all failures where it has already run out of money.
EXTENSION = ("realized", "unrealized", "second", "second_net", "missed_second", "missed_affordable_second")
MATCHED = ("net", "retry", "future", "cost", "missed_any", "unrealized")


def choices(run, hits, important, names=NAMES):
    """Compare the second reading to the actual first, and the final path to stopping."""
    prices = run["prices"]
    costs = [sum(p for i, p in enumerate(prices) if m & (1 << i)) for m in range(7)]
    net = [100*sum(h)-c for h, c in zip(hits, costs, strict=True)]

    def improves(m, base):
        return hits[m][1]-hits[base][1] >= 2 and net[m] > net[base]

    records = []
    for name in names:
        c = run[name]
        path = c["path"]
        first, end = mask(path[:1]), mask(path)
        realized = improves(end, 0)
        # A paid but ineffective branch does not count as realizing the opportunity.
        lost = important and not realized
        extra = None
        if len(path) == 1:
            extra = min((p for k, p in enumerate(prices)
                         if k != path[0] and improves(first | (1 << k), first)), default=None)
        records.append((realized, lost, len(path) == 2, net[end]-net[first],
                        extra is not None, extra is not None and c["after"] >= extra,
                        net[end], *hits[end], costs[end], important and not path, lost))
    return records


def extension(data, failures, batch, names=NAMES):
    # Second-reading gain is in net reward per failure; also report the mean
    # conditional on making that second purchase, undefined when never bought.
    counts = batch @ failures
    totals = (batch @ data.reshape(len(data), -1)).reshape(len(batch), len(names), -1)
    denominators = counts[:, None]*np.array([1, 1, 1, 100, 1, 1])
    policies, contrasts = {}, {}
    for i, name in enumerate(names):
        values = totals[:, i]
        policy = dict(zip(EXTENSION, (values[0]/denominators[0]).tolist(), strict=True))
        policy.update({k+"_count": int(v) for k, v in zip(EXTENSION, values[0], strict=True) if k != "second_net"})
        policy["per_second"] = float(values[0, 3]/(100*values[0, 2])) if values[0, 2] else None
        policies[name] = policy
        if i:
            diff = totals[:, 0]-values
            contrasts[name] = {k: paired(ratio(diff[:, j], denominators[:, j]))
                               for j, k in enumerate(EXTENSION)}
    return dict(failures=int(counts[0]), policies=policies, paired=contrasts)


def matched(data, failures, spending, names=NAMES):
    """Select on equal *whole-stream* expenditure separately per control.

    This is a post-treatment restriction. Only descriptive differences are
    reported, even on streams with many failures. Equal spend need not mean
    equal timing, spend within a half, channel mix or number of probes.
    """
    result = {}
    for j, name in enumerate(names[1:], 1):
        keep = spending[:, 0] == spending[:, j]
        n = int(failures[keep].sum())
        delta = None
        if n:
            diff = (data[keep, 0]-data[keep, j]).sum(0)
            values = diff/(n*np.array([100, 1, 4, 100, 1, 1]))
            delta = dict(zip(MATCHED, values.tolist(), strict=True))
        result[name] = dict(streams=int(keep.sum()), failures=n,
                            total_stream_spend=float(spending[keep, 0].sum()/100), delta=delta)
    return result


def risk(data, failures, batch):
    """Both forecasts answer the same question at the outlook wallet's opening cash."""
    n = batch @ failures
    observed, predicted, pooled, brier, baseline = (batch @ data).T
    return dict(failures=int(n[0]), events=int(observed[0]), observed=float(observed[0]/n[0]),
                predicted=float(predicted[0]/n[0]), pooled=float(pooled[0]/n[0]),
                brier=float(brier[0]/n[0]), pooled_brier=float(baseline[0]/n[0]),
                brier_minus_pooled=paired(ratio(brier-baseline, n)))


def outcomes(streams, model, pooled, weights):
    shape = (2, len(streams), len(CONDITIONS))
    failures = np.zeros(shape[:2], int)
    scores = np.zeros((*shape, len(NAMES), len(EXTENSION)+len(MATCHED)), int)
    forecasts = np.zeros((*shape, 5))
    for i, rows in enumerate(streams):
        # Traverse backwards *only* to construct the label. Successes take time
        # but add no demand. The bill is reset between independent streams.
        bill = [0]*len(CONDITIONS)
        for row in reversed(rows):
            if row["passed"]:
                continue
            half = int(row["tick"] >= 90)
            left = 179-row["tick"]
            failures[half, i] += 1
            hits = verify_outcomes(row)
            for q, (run, quote) in enumerate(zip(row["runs"], CONDITIONS, strict=True)):
                key = "standard" if quote == "standard" else "costly"
                prices = run["prices"]
                cash = run["outlook"]["before"]
                index = cash//gcd(*prices)
                p = model[key]["tables"][row["bucket"]][left][index]/10000
                base = pooled[key][left][index]/10000
                check(0 <= p <= 1 and 0 <= base <= 1, "invalid budget risk")
                event = bill[q] > cash
                forecasts[half, i, q] += (event, p, base, (p-event)**2, (base-event)**2)
                cost = minimum_price(hits, prices)
                bill[q] += cost or 0
                scores[half, i, q] += choices(run, hits, cost is not None)

    batch = np.vstack((np.ones(len(streams), int), weights))
    full = scores.sum(0)
    spending = full[..., len(EXTENSION)+MATCHED.index("cost")]
    report = {k: {} for k in ("extension", "matched", "risk")}
    for phase, data, guesses, sizes in (("all", full, forecasts.sum(0), failures.sum(0)),
                                       ("first", scores[0], forecasts[0], failures[0]),
                                       ("late", scores[1], forecasts[1], failures[1])):
        for group in report.values():
            group[phase] = {} if sizes.sum() else None
        if sizes.sum():
            for q, quote in enumerate(CONDITIONS):
                extra, equal = np.split(data[:, q], [len(EXTENSION)], axis=-1)
                report["extension"][phase][quote] = extension(extra, sizes, batch)
                report["matched"][phase][quote] = matched(equal, sizes, spending[:, q])
                report["risk"][phase][quote] = risk(guesses[:, q], sizes, batch)
    return report


def summarize(streams, model, pooled):
    weights = draws([s[0]["stream"] for s in streams])
    return dict(**budgets(streams, weights, NAMES, ("no_risk", "neither")),
                **outcomes(streams, model, pooled, weights))
