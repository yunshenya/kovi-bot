"""Score completed traces. Hidden transition labels and unused branches stay here."""
import numpy as np

from audit import check
from blind_data import CONDITIONS, segments
from blind_evaluate import outcomes
from blind_metrics import summarize as forecasts
from drift_metrics import draws, interval, summarize as actions
from metrics import verify_outcomes
from tempo_data import NAMES

TRACKERS = ("tempo", "fixed", "balanced", "adaptive", "slow")
MODES = ("stable", "abrupt", "gradual")
MISSES = ("missed_affordable", "missed_any")


def paired_rates(names, columns, counts, den, weights):
    """The denominator changes with the sampled streams, including for ramps."""
    if not den.sum():
        return None
    sampled_den = weights @ den
    check(np.all(sampled_den > 0), "empty comparison sample")
    totals = counts.sum(axis=0)
    means = totals/den.sum()
    delta = counts[:, :1]-counts[:, 1:]
    samples = (weights @ delta.reshape(len(den), -1)).reshape(-1, *delta.shape[1:])/sampled_den[:, None, None]
    policies, paired = {}, {}
    for j, name in enumerate(names):
        policies[name] = {k: float(means[j, i]) for i, k in enumerate(columns)}
        policies[name].update({k+"_count": int(totals[j, i]) for i, k in enumerate(columns)})
        if j:
            paired[name] = {k: interval(means[0, i]-means[j, i], samples[:, j-1, i])
                            for i, k in enumerate(columns)}
    return dict(policies=policies, paired=paired)


def labels(rows):
    # The settled tail of a ramp is stable, not another abrupt change.
    for j, phase in enumerate(segments(rows)):
        for i, row in enumerate(phase):
            if j and row["mix"] < 1:
                yield 2
            elif j and phase[0]["mix"] == 1 and i < 6:
                yield 1
            else:
                yield 0


def modes(streams, weights):
    truth = np.array([list(labels(s)) for s in streams])
    states = [[r["snapshot"]["tempo"] for r in s] for s in streams]
    p = np.array([[a["mode"] for a in s] for s in states])
    rates = np.array([[a["rate"] for a in s] for s in states])
    check(p.shape == (*truth.shape, 3) and np.all((0 <= p) & (p <= 1))
          and np.all(abs(p.sum(-1)-1) < 1e-9), "invalid mode distribution")
    check(rates.shape == truth.shape and np.all((0 <= rates) & (rates <= 1)), "invalid update rate")
    pred = p.argmax(-1)
    confusion = np.zeros((3, 3), dtype=int)
    np.add.at(confusion, (truth, pred), 1)
    errors = np.square(p-np.eye(3)[truth]).sum(axis=2)
    scores = {}
    for k, name in enumerate(MODES):
        mask = truth == k
        if mask.any():
            scores[name] = dict(ticks=int(mask.sum()), recall=float((pred[mask] == k).mean()),
                                brier=float(errors[mask].mean()), mean_rate=float(rates[mask].mean()),
                                mean_prediction=p[mask].mean(0).tolist())
    constant = truth == 0
    correct = pred == truth
    delta = correct.sum(1)-constant.sum(1)
    steady = (truth == 0).all(axis=1)
    result = dict(order=MODES, confusion=confusion.tolist(), by_mode=scores,
                  brier=float(errors.mean()), always_stable_brier=float(2*(~constant).mean()),
                  steady_only_rate=float(rates[steady].mean()) if steady.any() else None,
                  accuracy=float(correct.mean()), always_stable=float(constant.mean()),
                  macro_recall=float(np.mean([v["recall"] for v in scores.values()])),
                  always_stable_macro_recall=int("stable" in scores)/len(scores),
                  paired_accuracy=interval(delta.sum()/truth.size, weights @ delta/truth.size))
    return result, truth == 2


def tracking(streams, ramp, weights):
    # Preserve the existing "gradual" region, which includes its post-ramp tail.
    enriched = []
    for rows in streams:
        group = []
        for row in rows:
            s = row["snapshot"]
            group.append(dict(row, snapshot=dict(s, tempo=s["tempo"]["p"], fixed=s["tempo"]["fixed"])))
        enriched.append(group)
    return compare_forecasts(enriched, TRACKERS, ramp, weights)


def compare_forecasts(enriched, names, ramp, weights):
    result = forecasts(enriched, names)
    mistakes = np.zeros((len(enriched), len(names), 1), dtype=int)
    for i, t in zip(*np.nonzero(ramp), strict=True):
        r = enriched[i][t]
        dominant = r["to_id"] if r["mix"] >= .5 else r["from_id"]
        guesses = [r["snapshot"][k] for k in names]
        mistakes[i, :, 0] += np.argmax(guesses, axis=1) != dominant
    result["ramp"] = paired_rates(names, ("error",), mistakes, ramp.sum(1), weights)
    if result["ramp"]:
        result["ramp"]["ticks"] = int(ramp.sum())
    return result


def minimum_price(hits, prices):
    """Cheapest feasible branch gaining two future hits and positive total net."""
    eligible = []
    for mask, outcome in enumerate(hits[1:], 1):
        cost = sum(price for i, price in enumerate(prices) if mask & (1 << i))
        if outcome[1]-hits[0][1] >= 2 and 100*(sum(outcome)-sum(hits[0])) > cost:
            eligible.append(cost)
    return min(eligible, default=None)


def opportunities(streams, weights, names=NAMES, conditions=CONDITIONS):
    # Compare with stopping before either purchase. A policy that drains its
    # account cannot improve the second measure by becoming unable to pay.
    counts = np.zeros((2, len(streams), len(conditions), len(names), 2), dtype=int)
    failures = np.zeros((2, len(streams)), dtype=int)
    for i, rows in enumerate(streams):
        for row in rows:
            if row["passed"]:
                continue
            half = int(row["tick"] >= 90)
            failures[half, i] += 1
            hits = verify_outcomes(row)
            for q, run in enumerate(row["runs"]):
                cost = minimum_price(hits, run["prices"])
                if cost is not None:
                    for j, name in enumerate(names):
                        choice = run[name]
                        if not choice["path"]:
                            counts[half, i, q, j] += (choice["before"] >= cost, 1)
    result = {}
    for phase, totals, den in (("all", counts.sum(0), failures.sum(0)),
                               ("first", counts[0], failures[0]), ("late", counts[1], failures[1])):
        result[phase] = {key: dict(failures=int(den.sum()),
                                   **paired_rates(names, MISSES, totals[:, q], den, weights))
                         for q, key in enumerate(conditions)} if den.sum() else None
    return result


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    mode, ramp = modes(streams, weights)
    result = outcomes(streams, NAMES, detailed=True)
    first = [[dict(r, phase="first") for r in s[:90]] for s in streams]
    result["groups"]["first"] = {k: actions(first, "first", i, NAMES) for i, k in enumerate(CONDITIONS)}
    return dict(tracking=tracking(streams, ramp, weights), mode=mode,
                opportunities=opportunities(streams, weights), **result)
