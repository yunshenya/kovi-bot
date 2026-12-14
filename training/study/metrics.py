"""Paired held-out diagnostics. All intervals resample whole worlds, not rows."""
import numpy as np

from data import TASKS, check
from heads import OUTPUT, SEEDS

SIMPLE = ("rule", "frequency", "linear")
BOOTSTRAP_SEED = 20261215


def seed_summary(values):
    seeds = [values[str(seed)] for seed in SEEDS]
    return dict(mean=float(np.mean(seeds)), min=min(seeds), max=max(seeds))


def paired_gain(values, selected, references, valid, draws):
    """Positive means better. Recompute the pooled denominator on each draw."""
    worlds = draws.shape[1]
    counts = valid.reshape(worlds, -1).sum(1)[draws].sum(1)
    result = {}
    for name in references:
        diff = np.where(valid, values[selected] - values[name], 0.)
        totals = diff.reshape(worlds, -1).sum(1)[draws].sum(1)
        replicates = totals[counts > 0] / counts[counts > 0]
        result[name] = dict(delta=float(diff.sum() / valid.sum()),
                            ci95=np.quantile(replicates, [.025, .975]).tolist())
    return result


def calibration(y, p, probability):
    result = dict(actual=float(y.mean()), predicted=float(p.mean()), bias=float((p-y).mean()))
    if probability:
        bins = np.minimum((p*10).astype(int), 9)
        result["ece10"] = float(np.abs(np.bincount(bins, weights=p-y)).sum() / len(y))
    return result


def arrivals(batch, full):
    labels = batch.labels.numpy()
    p = full.reshape(-1, 8, 3)
    check((p >= 0).all() and np.allclose(p.sum(2), 1.), "invalid competing risks")
    row, interval = np.where(labels >= 0)
    observed = p[row, interval, labels[row, interval]]
    nll = -np.log(np.maximum(observed, np.finfo(float).tiny))
    return dict(visible_bins=len(row), nll=float(nll.mean()),
                by_bin=[dict(n=int((interval == i).sum()),
                             nll=float(nll[interval == i].mean()) if i in interval else None)
                        for i in range(8)])


def routes(batch, full, scores, y, losses):
    visible = batch.observed.numpy()
    weights = batch.ipw.numpy()[visible]
    check(len(weights) > 0, "no observed route outcomes")
    successes = visible & (y == 1)
    ticks, cost = batch.elapsed.numpy()[successes], batch.cost.numpy()[successes]
    check(len(ticks) > 0, "no completed route timing evidence")
    p50, p95, price = full[successes, 1:].T

    def weighted(v):
        return float(np.average(v, weights=batch.ipw.numpy()[successes]))

    # Ties select the first route in the original, fixed catalog order.
    oracle = y.reshape(-1, 3)
    utility = {name: oracle[np.arange(len(oracle)), p.reshape(-1, 3).argmax(1)]
               for name, p in scores.items()}
    extra = dict(ipw_brier={k: float(np.average(v[visible], weights=weights))
                            for k, v in losses.items()},
                 ess=float(weights.sum()**2 / (weights @ weights)),
                 attainable=float(oracle.max(1).mean()),
                 success_ipw=dict(n=len(ticks), p50_coverage=weighted(ticks <= p50),
                                  p95_coverage=weighted(ticks <= p95),
                                  cost_mae=weighted(np.abs(cost-price))))
    return utility, extra


def practice(batch, scores, y):
    cost = batch.raw[:, 3].numpy()
    noise = batch.raw[:, 4].numpy() == .5
    choices = {name: p > 0 for name, p in scores.items()}
    choices.update(rest=np.zeros_like(noise), always=np.ones_like(noise))
    utility = {name: y * choose for name, choose in choices.items()}
    by_policy = {}
    for name, choose in choices.items():
        by_policy[name] = dict(practiced=int(choose.sum()), rested=int((~choose).sum()),
                               net_loss=int((choose & (y < 0)).sum()),
                               accuracy_harm=int((choose & (y + cost < 0)).sum()),
                               pure_noise=int((choose & noise).sum()),
                               noise_cost=float(cost[choose & noise].sum()))
    return utility, dict(noise_worlds=int(noise.sum()), actions=by_policy)


def summarize(batch, scores, full, selected):
    task, worlds = batch.task, len(batch.groups)
    visible = batch.observed.numpy()
    y = (batch.oracle if task == "T21" else batch.truth).numpy()
    valid = visible if task == "T02" else np.ones_like(visible)
    check(worlds > 0 and valid.any() and len(y) == worlds * TASKS[task][1],
          "incomplete or unobservable worlds")
    check(full.shape == (len(y), OUTPUT[task]) and np.isfinite(full).all(), "invalid heads")
    for p in scores.values():
        check(p.shape == y.shape and np.isfinite(p).all(), "invalid scores")
        check(task == "T27" or ((0 <= p) & (p <= 1)).all(), "bad probability")
    expected = full[:, 0]
    if task == "T02":
        risk = full.reshape(-1, 8, 3)[:, :4]
        survived = np.cumprod(np.c_[np.ones(len(y)), risk[:, :-1, 2]], axis=1)
        expected = (survived * risk[:, :, 0]).sum(1)
    check(np.allclose(expected, scores[selected]), "selected score and heads disagree")
    losses = {k: (p-y)**2 for k, p in scores.items()}
    primary = {k: float(v[valid].mean()) for k, v in losses.items()}
    draws = np.random.default_rng(BOOTSTRAP_SEED).integers(worlds, size=(1000, worlds))
    reductions = paired_gain({k: -v for k, v in losses.items()}, selected,
                             (*SIMPLE, "no_wake") if task == "T02" else SIMPLE, valid, draws)
    for name, entry in reductions.items():
        entry["relative"] = entry["delta"] / primary[name] if primary[name] else None
    families = {}
    for f in sorted(set(batch.family)):
        mask = valid & (np.asarray(batch.family) == f)
        families[f] = dict(n=int(mask.sum()), primary={
            k: float(v[mask].mean()) if mask.any() else None for k, v in losses.items()})
    result = dict(worlds=worlds, rows=len(y), observed=int(visible.sum()),
                  unobserved=int((~visible).sum()), selected=selected, primary=primary,
                  best_simple=min(SIMPLE, key=primary.get), loss_reduction=reductions,
                  seed_summary=seed_summary(primary),
                  bootstrap=dict(seed=BOOTSTRAP_SEED, repetitions=len(draws), unit="world"),
                  families=families, calibration={
                      k: calibration(y[valid], p[valid], task != "T27") for k, p in scores.items()})
    if task == "T02":
        result["risk"] = arrivals(batch, full)
        return result
    if task == "T21":
        utility, result["routes"] = routes(batch, full, scores, y, losses)
        references = SIMPLE
    else:
        utility, result["practice"] = practice(batch, scores, y)
        references = (*SIMPLE, "rest", "always")
    result["utility"] = {name: float(v.mean()) for name, v in utility.items()}
    result["utility_seed_summary"] = seed_summary(result["utility"])
    # Route alternatives in a single world always share the same request family.
    world_family = np.asarray(batch.family).reshape(worlds, -1)[:, 0]
    for f, details in families.items():
        details["utility"] = {k: float(v[world_family == f].mean()) for k, v in utility.items()}
    result["best_simple_utility"] = max(references, key=result["utility"].get)
    result["utility_gain"] = paired_gain(utility, selected, references,
                                         np.ones(worlds, dtype=bool), draws)
    return result
