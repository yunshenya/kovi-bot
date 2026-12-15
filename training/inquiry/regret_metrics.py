"""Score observed choices separately from the hindsight value of a future budget."""
from math import gcd

import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_metrics import ratio
from metrics import verify_outcomes
from outlook_metrics import EXTENSION, MATCHED, choices, extension, matched
from regret_data import NAMES
from replay import mask
from trust_metrics import budgets, paired


def offers(hits, prices):
    """Each item is a qualifying alternative on this device, including two-probe routes."""
    result = {}
    for m, hit in enumerate(hits[1:], 1):
        cost = sum(p for i, p in enumerate(prices) if m & (1 << i))
        gain = 100*(sum(hit)-sum(hits[0]))-cost
        later = hit[1]-hits[0][1]
        if later >= 2 and gain > 0:
            result[m] = cost, gain+50*later
    return result


def prepend(frontier, alternatives, unit):
    # Always use the *old* frontier as the source. In-place knapsack updates
    # would permit multiple incompatible purchases on this single device.
    if not alternatives:
        return frontier
    added = frontier.copy()
    for cost, value in alternatives.values():
        k = cost//unit
        np.maximum(added[k:], frontier[:-k]+value, out=added[k:])
    return added


def loss_totals(totals, values, frontier, c, prices, unit):
    # The first comparison is over every affordable channel, even when the
    # policy declines. The second is restricted to actual first purchases.
    b = c["before"]//unit
    for j, cost in enumerate(prices):
        after = b-cost//unit
        if after < 0:
            continue
        forecast = values[b]-values[after]
        actual = int(frontier[b]-frontier[after])
        check(forecast >= 0, "negative predicted opportunity loss")
        error = forecast-actual
        sample = (1, forecast, actual, abs(error), error**2, actual**2)
        totals[0] += sample
        if c["path"][:1] == [j]:
            totals[1] += sample


def loss(data, batch):
    n, predicted, observed, absolute, squared, base = (batch @ data).T
    if not n[0]:
        return None
    return dict(count=int(n[0]), predicted=float(predicted[0]/(100*n[0])),
                observed=float(observed[0]/(100*n[0])), mae=float(absolute[0]/(100*n[0])),
                zero_mae=float(observed[0]/(100*n[0])), mse=float(squared[0]/(10000*n[0])),
                zero_mse=float(base[0]/(10000*n[0])),
                mae_minus_zero=paired(ratio(absolute-observed, 100*n)),
                mse_minus_zero=paired(ratio(squared-base, 10000*n)))


def risk(data, batch):
    n, event, raw, new, baseline, score = (batch @ data).T
    if not n[0]:
        return None
    return dict(failures=int(n[0]), events=int(event[0]), observed=float(event[0]/n[0]),
                raw=float(raw[0]/(10000*n[0])), calibrated=float(new[0]/(10000*n[0])),
                raw_brier=float(baseline[0]/(10**8*n[0])), brier=float(score[0]/(10**8*n[0])),
                brier_minus_raw=paired(ratio(score-baseline, 10**8*n)))


OPTION = ("same_cash", "different_first", "saved", "lost", "second", "pair_only", "pair_realized")


def option(run, alternatives):
    """Effect of looking ahead at matched cash, plus coverage of true two-probe opportunities."""
    full, ablated = run["regret"], run["no_option"]
    same = full["before"] == ablated["before"]
    change = same and full["path"][:1] != ablated["path"][:1]
    realized = mask(full["path"]) in alternatives
    other = mask(ablated["path"]) in alternatives
    affordable = [m for m, (cost, _) in alternatives.items() if cost <= full["before"]]
    pair_only = bool(affordable) and all(m.bit_count() == 2 for m in affordable)
    return (same, change, change and realized and not other, change and other and not realized,
            change and len(full["path"]) == 2, pair_only, pair_only and realized)


def outcomes(streams, model, outlook, weights):
    shape = (2, len(streams), len(CONDITIONS))
    failures = np.zeros(shape[:2], int)
    scores = np.zeros((*shape, len(NAMES), len(EXTENSION)+len(MATCHED)), int)
    losses = np.zeros((*shape, 2, 6), int)
    risks = np.zeros((*shape, 2, 6), int)
    options = np.zeros((*shape, len(OPTION)), int)
    for i, rows in enumerate(streams):
        # Label t before adding its opportunities. Never reset the suffix at tick 90.
        bill = [0]*len(CONDITIONS)
        suffix = [np.zeros(1+limit//gcd(*prices), int) for prices, limit in CONDITIONS.values()]
        for row in reversed(rows):
            if row["passed"]:
                continue
            half = int(row["tick"] >= 90)
            failures[half, i] += 1
            hits = verify_outcomes(row)
            left, state = 179-row["tick"], row["bucket"]
            for q, (run, quote) in enumerate(zip(row["runs"], CONDITIONS, strict=True)):
                key = "standard" if quote == "standard" else "costly"
                prices, c = run["prices"], run["regret"]
                unit = gcd(*prices)
                index = c["before"]//unit
                raw = outlook[key]["tables"][state][left][index]
                new = model[key]["tables"][state][left][index]
                check(0 <= raw <= 10000 and 0 <= new <= 10000, "invalid budget risk")
                event = int(bill[q] > c["before"])
                risks[half, i, q, int(new < raw)] += (1, event, raw, new,
                                                       (raw-10000*event)**2, (new-10000*event)**2)
                values = model[key]["values"][state][left]
                loss_totals(losses[half, i, q], values, suffix[q], c, prices, unit)
                alternatives = offers(hits, prices)
                options[half, i, q] += option(run, alternatives)
                scores[half, i, q] += choices(run, hits, bool(alternatives), NAMES)
                bill[q] += min((v[0] for v in alternatives.values()), default=0)
                suffix[q] = prepend(suffix[q], alternatives, unit)

    batch = np.vstack((np.ones(len(streams), int), weights))
    spending = scores.sum(0)[..., len(EXTENSION)+MATCHED.index("cost")]
    report = {k: {} for k in ("extension", "matched", "risk", "loss", "option")}
    for phase, h in (("all", slice(None)), ("first", slice(1)), ("late", slice(1, None))):
        sizes = failures[h].sum(0)
        for group in report.values():
            group[phase] = {} if sizes.sum() else None
        if sizes.sum():
            for q, quote in enumerate(CONDITIONS):
                extra, equal = np.split(scores[h, :, q].sum(0), [len(EXTENSION)], axis=-1)
                report["extension"][phase][quote] = extension(extra, sizes, batch, NAMES)
                report["matched"][phase][quote] = matched(equal, sizes, spending[:, q], NAMES)
                group = risks[h, :, q].sum(0)
                report["risk"][phase][quote] = dict(all=risk(group.sum(1), batch),
                                                     lowered=risk(group[:, 1], batch),
                                                     other=risk(group[:, 0], batch))
                probes = losses[h, :, q].sum(0)
                report["loss"][phase][quote] = dict(affordable=loss(probes[:, 0], batch),
                                                     purchased=loss(probes[:, 1], batch))
                counts = options[h, :, q].sum((0, 1))
                report["option"][phase][quote] = dict(zip(OPTION, counts.tolist(), strict=True))
    return report


def summarize(streams, model, outlook):
    weights = draws([s[0]["stream"] for s in streams])
    return dict(**budgets(streams, weights, NAMES, ("outlook", "adaptive")),
                **outcomes(streams, model, outlook, weights))
