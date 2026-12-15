"""Paired scoring of early warnings, causal belief updates and full-wallet decisions."""
import numpy as np

from audit import check
from blind_data import CONDITIONS
from blind_evaluate import outcomes
from drift_metrics import draws, interval, summarize as actions
from horizon_data import NAMES
from tempo_metrics import MODES, compare_forecasts, labels, opportunities

OBSERVERS = ("horizon", "tempo")
TRACKERS = ("horizon", "fixed", "tempo")


def warnings(early, alarm):
    """A missed onset is censored at the end of its observed pre-midpoint window."""
    segments = np.zeros(len(early), dtype=int)
    hits = np.zeros((len(early), len(OBSERVERS)), dtype=int)
    delay = np.zeros_like(hits)
    for i, mask in enumerate(early):
        edges = np.flatnonzero(np.diff(np.r_[False, mask, False]))
        for a, b in edges.reshape(-1, 2):
            window = alarm[i, a:b]
            seen = window.any(0)
            segments[i] += 1
            hits[i] += seen
            delay[i] += np.where(seen, window.argmax(0), b-a)
    return segments, hits, delay


def ratio(num, den):
    # Precision is undefined for a policy making no positive predictions.
    return np.divide(num, den, out=np.full(num.shape, np.nan), where=den > 0)


def modes(streams, weights):
    truth = np.array([list(labels(rows)) for rows in streams])
    ramp = truth == 2
    early = ramp & np.array([[r["mix"] < .5 for r in rows] for rows in streams])
    states = [[[r["snapshot"][k] for k in OBSERVERS] for r in rows] for rows in streams]
    p = np.array([[[f["mode"] for f in pair] for pair in rows] for rows in states])
    rates = np.array([[[f["rate"] for f in pair] for pair in rows] for rows in states])
    shape = (*truth.shape, len(OBSERVERS))
    check(p.shape == (*shape, 3) and np.all((0 <= p) & (p <= 1))
          and np.all(abs(p.sum(-1)-1) < 1e-9), "invalid mode distribution")
    check(rates.shape == shape and np.all((0 <= rates) & (rates <= 1)), "invalid update rate")
    pred = p.argmax(-1)
    alarm = pred == 2
    count, hits, delay = warnings(early, alarm)

    # First row is the point estimate. Recompute all ratios (including the
    # policy-dependent precision denominator) after each paired stream draw.
    draws_with_base = np.vstack((np.ones(len(streams), dtype=int), weights))
    def total(mask):
        return draws_with_base @ mask.sum(1)

    actual = truth[:, :, None]
    correct = pred == actual
    scores = dict(
        early_recall=ratio(total(alarm & early[:, :, None]), total(early)[:, None]),
        early_detection=ratio(draws_with_base @ hits, (draws_with_base @ count)[:, None]),
        early_delay=ratio(draws_with_base @ delay, (draws_with_base @ count)[:, None]),
        precision=ratio(total(alarm & (actual == 2)), total(alarm)),
        false_alarm=ratio(total(alarm & (actual != 2)), total(actual != 2)),
        accuracy=total(correct)/truth.size,
        brier=total(np.square(p-np.eye(3)[actual]).sum(-1))/truth.size,
    )
    for i, name in enumerate(MODES):
        scores[name+"_recall"] = ratio(total(correct & (actual == i)), total(actual == i))
        scores[name+"_rate"] = ratio(total(rates*(actual == i)), total(actual == i))
    scores["macro_recall"] = np.mean([scores[name+"_recall"] for name in MODES], axis=0)

    policies = {}
    for j, name in enumerate(OBSERVERS):
        confusion = np.zeros((3, 3), dtype=int)
        np.add.at(confusion, (truth, pred[:, :, j]), 1)
        policies[name] = dict(confusion=confusion.tolist(), detected=int(hits[:, j].sum()),
                              **{k: float(v[0, j]) if np.isfinite(v[0, j]) else None for k, v in scores.items()})
    paired = {}
    for key, values in scores.items():
        delta = values[:, 0]-values[:, 1]
        paired[key] = interval(delta[0], delta[1:]) if np.all(np.isfinite(delta)) else None
    return dict(order=MODES, early_ticks=int(early.sum()), segments=int(count.sum()),
                policies=policies, paired=dict(tempo=paired)), ramp


def tracking(streams, ramp, weights):
    # Only the new observer changes the smoothing rate in the fixed control.
    enriched = []
    for rows in streams:
        group = []
        for r in rows:
            h, t = r["snapshot"]["horizon"], r["snapshot"]["tempo"]
            group.append(dict(stream=r["stream"], tick=r["tick"], mix=r["mix"],
                              from_id=r["from_id"], to_id=r["to_id"],
                              snapshot=dict(horizon=h["p"], fixed=h["fixed"], tempo=t["p"])))
        enriched.append(group)
    return compare_forecasts(enriched, TRACKERS, ramp, weights)


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    mode, ramp = modes(streams, weights)
    result = outcomes(streams, NAMES, detailed=True)
    first = [[dict(r, phase="first") for r in s[:90]] for s in streams]
    result["groups"]["first"] = {k: actions(first, "first", i, NAMES) for i, k in enumerate(CONDITIONS)}
    return dict(mode=mode, tracking=tracking(streams, ramp, weights),
                opportunities=opportunities(streams, weights, NAMES), **result)
