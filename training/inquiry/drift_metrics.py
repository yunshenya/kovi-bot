"""Paired trajectory scores and stratified bootstrap over whole device streams."""
from statistics import fmean, median

import numpy as np

from audit import check
from drift_replay import POLICIES
from metrics import BOOTSTRAP_SEED, DRAWS, verify_outcomes
from replay import mask

CHANGED = ("sensor", "mapping", "mixed")
GROUPS = ("changed", *CHANGED, "steady", "stable", "return")
COLUMNS = ("net", "retry", "future", "cost", "stopped", "missed", "waste",
           "error", "claim_error", "coverage", "brier")


def group(rows, name):
    return [r for r in rows if r["phase"] in (CHANGED if name == "changed" else (name,))]


def draws(ids):
    """Preserve each stream type's sample size, including streams with zero failures."""
    rng = np.random.default_rng(BOOTSTRAP_SEED)
    strata = np.asarray(ids) % 4
    weights = np.empty((DRAWS, len(ids)), dtype=int)
    for kind in np.unique(strata):
        selected = strata == kind
        n = selected.sum()
        weights[:, selected] = rng.multinomial(n, np.full(n, 1/n), size=DRAWS)
    return weights


def interval(delta, samples):
    return dict(delta=float(delta), ci95=np.quantile(samples, [.025, .975]).tolist())


def score(r, index, names=POLICIES):
    run = r["runs"][index]
    # Reconstruct every outcome from the executed command, including stop.
    outcomes = verify_outcomes(r)
    costs = [sum(p for i, p in enumerate(run["prices"]) if m & (1 << i)) for m in range(7)]
    net = [100*sum(result)-cost for result, cost in zip(outcomes, costs, strict=True)]
    could_help = max(net) > net[0]
    result = []
    for name in (*names, "stop"):
        decision = run[name] if name != "stop" else None
        m = mask(decision["path"]) if decision else 0
        retry, future = outcomes[m]
        measures = [net[m]/100, retry, future/4, costs[m]/100, m == 0, m == 0 and could_help, net[m] < net[0]]
        if decision:
            error = decision["prediction"] != r["causes"]
            accepted = decision["cause"] is not None
            measures += [error, accepted and error, accepted, (decision["confidence"]-(not error))**2]
        else:
            measures += [0.]*4  # No cause prediction is attributed to this action-only control.
        result.append(measures)
    return result


def summarize(streams, phase, index, names=POLICIES):
    clusters = [segment for s in streams if (segment := group(s, phase))]
    ids = [s[0]["stream"] for s in clusters]
    check(ids and len(ids) == len(set(ids)), "missing or repeated streams")
    sizes = np.array([sum(not r["passed"] for r in s) for s in clusters])
    rows = [r for s in clusters for r in s if not r["passed"]]
    check(rows and len({r["world"] for r in rows}) == len(rows), "missing or repeated failures")
    scores = np.array([score(r, index, names) for r in rows], dtype=np.float64)
    means = scores.mean(axis=0)
    sums = np.zeros((len(clusters), *means.shape))
    np.add.at(sums, np.repeat(np.arange(len(clusters)), sizes), scores)
    weights = draws(ids)
    counts = weights @ sizes
    check(counts.min() > 0, "empty bootstrap sample")
    diff = sums[:, :1, :]-sums[:, 1:, :]
    samples = (weights @ diff.reshape(len(ids), -1)).reshape(DRAWS, *diff.shape[1:])/counts[:, None, None]
    policies, paired = {}, {}
    for j, name in enumerate((*names, "stop")):
        cols = COLUMNS if name != "stop" else COLUMNS[:7]
        policy = {k: float(means[j, i]) for i, k in enumerate(cols)}
        if name != "stop":
            order = sorted(range(len(rows)), key=lambda i: -rows[i]["runs"][index][name]["confidence"])
            keep = order[:(len(order)+1)//2]
            policy["half_accuracy"] = 1.-float(scores[keep, j, COLUMNS.index("error")].mean())
            policy["accepted_accuracy"] = (1-policy["claim_error"]/policy["coverage"]
                                            if policy["coverage"] else None)
        policies[name] = policy
        if j:
            paired[name] = {k: interval(means[0, i]-means[j, i], samples[:, j-1, i])
                            for i, k in enumerate(cols)}
    return dict(streams=len(ids), failures=len(rows), policies=policies, paired=paired)


def calibration(streams, phase):
    clusters = [segment for s in streams if (segment := group(s, phase))]
    ids = [s[0]["stream"] for s in clusters]
    baseline = streams[0][0]["prior"]["trust"]
    weights = draws(ids)
    sizes = np.array(list(map(len, clusters)))
    rows = [r for s in clusters for r in s]
    error = np.array([[(r["prior"]["trust"]-r["passed"])**2, (baseline-r["passed"])**2] for r in rows])
    loss = error[:, 0]-error[:, 1]
    sums = np.bincount(np.repeat(np.arange(len(sizes)), sizes), weights=loss)
    return dict(events=len(rows), passed=fmean(r["passed"] for r in rows),
                trust=fmean(r["prior"]["trust"] for r in rows), reset=baseline,
                learning=fmean(r["prior"]["learning"] for r in rows),
                brier=float(error[:, 0].mean()), reset_brier=float(error[:, 1].mean()),
                paired_brier=interval(loss.mean(), (weights @ sums)/(weights @ sizes)))


def detection(streams, phase):
    """Count onset and recovery from the first prediction using the new belief."""
    active_before = left_early = missed = stuck = 0
    onset, recovery = [], []
    for rows in streams:
        segment = group(rows, phase)
        if not segment:
            continue
        if segment[0]["prior"]["learning"]:
            active_before += 1
        elif not any(r["prior"]["learning"] for r in segment):
            missed += 1
            continue
        else:
            onset.append(next(i for i, r in enumerate(segment) if r["prior"]["learning"]))
        returned = group(rows, "return")
        if not returned[0]["prior"]["learning"]:
            left_early += 1
        elif all(r["prior"]["learning"] for r in returned):
            stuck += 1
        else:
            recovery.append(next(i for i, r in enumerate(returned) if not r["prior"]["learning"]))
    return dict(already_learning=active_before, missed=missed, detected=len(onset),
                median_delay=median(onset) if onset else None, already_restored=left_early,
                stuck=stuck, recovered=len(recovery), median_recovery=median(recovery) if recovery else None)
