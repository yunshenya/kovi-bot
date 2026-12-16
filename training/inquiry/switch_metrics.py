"""Post-inference decisions to retain or replace a belief under a common alarm."""
import numpy as np

from blind_data import CONDITIONS
from blind_evaluate import accounting
from drift_metrics import draws, interval, summarize as actions
from horizon_metrics import modes, ratio
from switch_data import NAMES
from tempo_metrics import compare_forecasts, opportunities, paired_rates

# The transfer arm uses the same beliefs as switch with a different spending rule.
TRACKERS = ("switch", "instant", "confirm", "horizon", "tempo")


def project(row):
    snap = row["snapshot"]
    new = snap["switch"]
    forecasts = dict(switch=new["p"], instant=new["instant"], confirm=new["confirm"],
                     horizon=snap["horizon"]["p"], tempo=snap["tempo"]["p"])
    return dict(stream=row["stream"], tick=row["tick"], from_id=row["from_id"],
                to_id=row["to_id"], mix=row["mix"], snapshot=forecasts)


def transitions(guess, truth, signal, weights, names=TRACKERS):
    """Condition on the shared horizon signal at the second tick of each pair.

    Score each policy's previous guess against today's dominant regime. A
    correction on a stable pair is counted separately from a harmful switch.
    """
    previous, current = guess[:, :-1], guess[:, 1:]
    changed = current != previous
    valid = previous == truth[:, 1:, None]
    correct = current == truth[:, 1:, None]
    # A -> B -> A is attributed to B. Require all three dominant regimes to
    # agree and censor the last switch, which has no observed successor.
    stable = truth[:, :-1] == truth[:, 1:]
    eligible = np.zeros_like(changed)
    eligible[:, :-1] = changed[:, :-1] & (stable[:, :-1] & stable[:, 1:])[:, :, None]
    reversed_next = np.zeros_like(changed)
    reversed_next[:, :-1] = eligible[:, :-1] & (previous[:, :-1] == current[:, 1:])
    events = dict(switch=changed, hold=~changed, old_right=valid, old_wrong=~valid,
                  abandon=valid & changed, correct=~valid & correct, stale=~valid & ~changed,
                  wrong_switch=~valid & changed & ~correct, eligible=eligible, reversal=reversed_next)
    denominators = dict(switch="pairs", hold="pairs", abandon="old_right", correct="old_wrong",
                        stale="old_wrong", wrong_switch="old_wrong", reversal="eligible")

    # Recompute policy-specific denominators for every whole-stream draw.
    batch = np.vstack((np.ones(len(guess)), weights))
    result = {}
    alarm = signal[:, 1:]
    for group, mask in dict(all=np.ones_like(alarm, bool), alarm=alarm != 0, quiet=alarm == 0,
                            abrupt=alarm == 1, gradual=alarm == 2).items():
        counts = {k: batch @ (v & mask[:, :, None]).sum(1) for k, v in events.items()}
        counts["pairs"] = (batch @ mask.sum(1))[:, None]
        rates = {k: ratio(counts[k], counts[den]) for k, den in denominators.items()}
        policies, paired = {}, {}
        for j, name in enumerate(names):
            policies[name] = {k+"_count": int(counts[k][0, j]) for k in events}
            policies[name].update({k: float(v[0, j]) if np.isfinite(v[0, j]) else None
                                   for k, v in rates.items()})
            if j:
                paired[name] = {}
                for key, values in rates.items():
                    delta = values[:, 0]-values[:, j]
                    paired[name][key] = interval(delta[0], delta[1:]) if np.all(np.isfinite(delta)) else None
        result[group] = dict(pairs=int(mask.sum()), policies=policies, paired=paired)
    return result


def beliefs(streams, ramp, weights):
    rows = [[project(r) for r in s] for s in streams]
    tracking = compare_forecasts(rows, TRACKERS, ramp, weights)
    guess = np.argmax([[[r["snapshot"][k] for k in TRACKERS] for r in s] for s in rows], axis=-1)
    truth = np.array([[r["to_id"] if r["mix"] >= .5 else r["from_id"] for r in s] for s in rows])
    signal = np.argmax([[r["snapshot"]["horizon"]["mode"] for r in s] for s in streams], axis=-1)
    return tracking, transitions(guess, truth, signal, weights)


def decisions(rows, phase, index, weights, names=NAMES, contrast=("transfer", "tempo"), *, additional=()):
    result = actions(rows, phase, index, names)
    # Recompute the matched contrasts with their own reference policy.
    for group in (contrast, *additional):
        extra = actions(rows, phase, index, group)
        for control in group[1:]:
            result[f"{group[0]}_minus_{control}"] = extra["paired"][control]
    # Count failures already unable to pay for any channel before the decision.
    counts = np.zeros((len(rows), len(names), 1), dtype=int)
    failures = np.zeros(len(rows), dtype=int)
    for i, stream in enumerate(rows):
        for row in stream:
            if not row["passed"]:
                run = row["runs"][index]
                floor = min(run["prices"])
                failures[i] += 1
                for j, name in enumerate(names):
                    counts[i, j, 0] += run[name]["before"] < floor
    result["unaffordable"] = paired_rates(names, ("empty",), counts, failures, weights)
    return result


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    mode, ramp = modes(streams, weights)
    tracking, behavior = beliefs(streams, ramp, weights)
    groups = {}
    for phase, window in (("all", slice(None)), ("first", slice(90)), ("late", slice(90, None))):
        labeled = [[dict(r, phase=phase) for r in s[window]] for s in streams]
        groups[phase] = {k: decisions(labeled, phase, i, weights) for i, k in enumerate(CONDITIONS)}
    resources = {k: accounting(streams, i, NAMES, detailed=True) for i, k in enumerate(CONDITIONS)}
    return dict(mode=mode, tracking=tracking, behavior=behavior, groups=groups, resources=resources,
                opportunities=opportunities(streams, weights, NAMES))
