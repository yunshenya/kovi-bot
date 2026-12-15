"""Evaluate forecasts after inference, using hidden transitions only for scoring."""
from itertools import accumulate, pairwise

import numpy as np

from audit import check
from blind_data import STATES as POLICIES, segments
from drift_metrics import draws, interval

GROUPS = ("all", "steady", "abrupt", "gradual", "rapid")
MEASURES = ("brier", "error", "delay", "miss_rate", "false_switch")


def _stream(rows, names):
    check(len(rows) == 180 and all(r["tick"] == t and r["stream"] == rows[0]["stream"]
                                   for t, r in enumerate(rows)), "invalid stream order or size")
    source, target = (np.array([r[k] for r in rows]) for k in ("from_id", "to_id"))
    mix = np.array([r["mix"] for r in rows])
    check(all(v.dtype.kind in "iu" and np.all((0 <= v) & (v < 3)) for v in (source, target))
          and np.all((0 <= mix) & (mix <= 1)), "invalid hidden regime")
    p = np.array([[r["snapshot"][k] for k in names] for r in rows])
    check(p.shape == (len(rows), len(names), 3) and np.all((0 <= p) & (p <= 1))
          and np.all(abs(p.sum(axis=2)-1) < 1e-9), "invalid regime prediction")
    classes = np.eye(3)
    truth = (1-mix[:, None])*classes[source]+mix[:, None]*classes[target]
    dominant = np.where(mix >= .5, target, source)
    top = p.argmax(axis=2)
    loss = ((p-truth[:, None])**2).sum(axis=2)
    wrong = top != dominant[:, None]
    # Attribute adjacent pairs to their second tick, even across segment
    # boundaries. Corrections also count if the dominant regime did not change.
    stable = np.r_[False, dominant[1:] == dominant[:-1]]
    switched = stable[:, None] & (top != np.roll(top, 1, axis=0))

    phases = segments(rows)
    bounds = accumulate(map(len, phases), initial=0)
    totals = {k: np.zeros((len(names), len(MEASURES))) for k in GROUPS}
    sizes = {k: np.zeros(3, dtype=int) for k in GROUPS}
    for a, b in pairwise(bounds):
        check((source[a] == target[a]) == (a == 0) and mix[a] in (0, 1)
              and (mix[a] == 1 if not a else source[a] == target[a-1])
              and np.all(np.diff(mix[a:b]) >= 0) and (b == len(rows) or mix[b-1] == 1),
              "inconsistent regime sequence")
        groups = ["all"]
        if len(phases) == 1:
            groups.append("steady")
        if rows[0]["stream"] % 4 == 2:
            groups.append("rapid")
        if a:
            groups.append("gradual" if mix[a] == 0 else "abrupt")

        # A truncated ramp before its midpoint has no observable change.
        # Otherwise censor misses at the remaining length of this segment.
        changed = a > 0 and mix[b-1] >= .5
        delay = np.zeros(len(names))
        missed = np.zeros(len(names))
        if changed:
            start = a+np.argmax(mix[a:b] >= .5)
            correct = ~wrong[start:b]
            streak = correct[:-2] & correct[1:-1] & correct[2:]
            missed = ~streak.any(axis=0)
            delay.fill(len(correct))
            if len(streak):
                delay[~missed] = streak[:, ~missed].argmax(axis=0)+2
        scores = np.stack((loss[a:b].sum(0), wrong[a:b].sum(0), delay, missed,
                           switched[a:b].sum(0)), axis=1)
        for group in groups:
            totals[group] += scores
            sizes[group] += (b-a, changed, stable[a:b].sum())
    return totals, sizes


def _group(clusters, weights, group, names):
    sizes = np.array([s[group] for _, s in clusters])
    ticks, changes, stable = map(int, sizes.sum(axis=0))
    if not ticks:
        return None
    totals = np.array([t[group] for t, _ in clusters])
    counts = sizes[:, [0, 0, 1, 1, 2]]
    den = counts.sum(axis=0)
    means = totals.sum(axis=0)/np.maximum(den, 1)
    diff = totals[:, :1]-totals[:, 1:]
    samples = (weights @ diff.reshape(len(clusters), -1)).reshape(-1, *diff.shape[1:])
    sampled_den = weights @ counts
    check(np.all(sampled_den[:, den > 0] > 0), "empty bootstrap sample")
    samples /= np.maximum(sampled_den[:, None], 1)
    policies, paired = {}, {}
    for i, name in enumerate(names):
        policy = {k: float(means[i, j]) if den[j] else None for j, k in enumerate(MEASURES)}
        policies[name] = dict(policy, censored=int(totals[:, i, 3].sum()))
        if i:
            paired[name] = {k: interval(means[0, j]-means[i, j], samples[:, i-1, j]) if den[j] else None
                            for j, k in enumerate(MEASURES)}
    return dict(streams=int((sizes[:, 0] > 0).sum()), ticks=ticks, changes=changes,
                stable_pairs=stable, policies=policies, paired=paired)


def summarize(streams, names=POLICIES):
    """Use matched, stratified whole-stream draws, including censored changes."""
    clusters = [_stream(rows, names) for rows in streams]
    ids = [rows[0]["stream"] for rows in streams]
    check(ids and len(ids) == len(set(ids)), "missing or duplicate streams")
    weights = draws(ids)
    return {group: _group(clusters, weights, group, names) for group in GROUPS}
