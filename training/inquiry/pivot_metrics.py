"""Selective corrections and the interaction of belief and evidence pricing."""
import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_metrics import modes, ratio
from metrics import verify_outcomes
import pivot_data
from replay import mask
from revise_metrics import calibration, recovery
from switch_metrics import transitions
from tempo_metrics import compare_forecasts
from trust_metrics import budgets, matched, paired, predictions

TRACKERS = ("pivot", "fast", "trust", "revise")
REVIEW = ("review", "pivot", "trust")


def project(r):
    s = r["snapshot"]
    p = dict(pivot=s["pivot"]["p"], fast=s["pivot"]["fast"],
             trust=s["trust"]["p"], revise=s["revise"]["p"])
    if "review" in s:
        p["review"] = s["review"]["p"]
    return dict(stream=r["stream"], tick=r["tick"], from_id=r["from_id"],
                to_id=r["to_id"], mix=r["mix"], snapshot=p)


def repairs(selected, guess, truth, batch, names):
    """Compare two same-device guesses to trust, the third forecast.

    Correct and abandon rates condition on trust being wrong and right
    respectively. The error rate uses all selected devices, including passes.
    """
    wrong = guess[:, :, 2] != truth
    errors = guess[:, :, :2] != truth[:, :, None]
    count = batch @ selected.sum(1)
    if not count[0]:
        return None
    misses = batch @ (selected & wrong).sum(1)
    policies = {k: {} for k in names}
    contrasts = {}
    for key, event, den in (("correct", ~errors & wrong[..., None], misses),
                            ("abandon", errors & ~wrong[..., None], count-misses),
                            ("error", errors, count)):
        totals = batch @ (event & selected[..., None]).sum(1)
        for j, name in enumerate(policies):
            policies[name][key+"_count"] = int(totals[0, j])
            policies[name][key] = float(totals[0, j]/den[0]) if den[0] else None
        contrasts[key] = paired(ratio(totals[:, 0]-totals[:, 1], den))
    return dict(ticks=int(count[0]), trust_wrong=int(misses[0]), trust_error=float(misses[0]/count[0]),
                policies=policies, **{f"{names[0]}_minus_{names[1]}": contrasts})


def selection(streams, guess, truth, weights):
    """Compare pivot and fast to the same trust prediction on the same device.

    Correction conditions on trust being wrong, abandonment on trust being
    right. Error and predicted risk use the whole stratum, including passes.
    """
    risk, blend = np.array([[[r["snapshot"]["pivot"][k] for k in ("risk", "blend")]
                             for r in s] for s in streams]).transpose(2, 0, 1)
    check(np.all((risk >= 0) & (risk <= 1) & (blend >= 0) & (blend <= 1)), "invalid selection scores")
    batch = np.vstack((np.ones(len(streams), int), weights))
    result = {}
    high = blend >= .5
    for group, selected in dict(all=np.ones_like(high), high=high, low=~high).items():
        block = repairs(selected, guess, truth, batch, TRACKERS[:2])
        if block:
            block["risk"] = float(risk[selected].mean())
        result[group] = block
    return result


def disagreements(streams, guess, truth, weights):
    """Accept or reject pivot only on a disagreement with trust at this tick."""
    advantage = np.array([[r["snapshot"]["review"]["advantage"] for r in s] for s in streams])
    check(np.isfinite(advantage).all(), "invalid review advantage")
    choice, pivot, trust = guess.transpose(2, 0, 1)
    check(np.all((choice == pivot) | (choice == trust)), "unexpected review decision")
    split = trust != pivot
    accepted = split & (choice == pivot)
    batch = np.vstack((np.ones(len(streams), int), weights))
    result = {}
    for group, selected in dict(all=split, accepted=accepted, rejected=split & ~accepted).items():
        block = repairs(selected, guess, truth, batch, REVIEW[:2])
        if block:
            # Even when the proposal is rejected we observe both forecasts.
            # A change between two wrong categories has zero realized gain.
            old_right = (trust == truth) & selected
            new_right = (pivot == truth) & selected
            delta = (old_right & accepted).sum(1)-(new_right & accepted).sum(1)
            block.update(share=float(selected.sum()/split.sum()),
                         advantage=float(advantage[selected].mean()),
                         pivot_gain=float((new_right.sum()-old_right.sum())/selected.sum()),
                         both_wrong=int(selected.sum()-new_right.sum()-old_right.sum()),
                         review_minus_trust=paired(ratio(batch @ delta, batch @ selected.sum(1))))
        result[group] = block
    return result


def interactions(groups, streams, weights):
    """Pair (pivot - correct) - (allocate - belief) before normalizing by failures."""
    values = np.zeros((2, len(streams), len(CONDITIONS), 2), int)
    counts = np.zeros((2, len(streams)), int)
    for i, rows in enumerate(streams):
        for r in rows:
            if r["passed"]:
                continue
            outcomes = verify_outcomes(r)
            half = int(r["tick"] >= 90)
            counts[half, i] += 1
            for j, run in enumerate(r["runs"]):
                for name, sign in (("pivot", 1), ("correct", -1), ("allocate", -1), ("belief", 1)):
                    path = run[name]["path"]
                    retry, future = outcomes[mask(path)]
                    cost = sum(run["prices"][k] for k in path)
                    values[half, i, j, 0] += sign*(100*(retry+future)-cost)
                    values[half, i, j, 1] += sign*future
    batch = np.vstack((np.ones(len(streams), int), weights))
    for phase, totals, n in (("all", values.sum(0), counts.sum(0)),
                             ("first", values[0], counts[0]), ("late", values[1], counts[1])):
        den = batch @ n
        for j, quote in enumerate(CONDITIONS):
            block = groups[phase][quote]
            check(den[0] == block["failures"], "mismatched interaction sample")
            means = ratio(batch @ totals[:, j], den[:, None]*[100, 4])
            block["interaction"] = dict(net=paired(means[:, 0]), future=paired(means[:, 1]))


def evaluate(streams, *, reviewed):
    names, trackers = (pivot_data.RECHECK, REVIEW) if reviewed else (pivot_data.NAMES, TRACKERS)
    weights = draws([s[0]["stream"] for s in streams])
    mode, ramp = modes(streams, weights)
    rows, p, truth = predictions(streams, project, trackers)
    tracking = compare_forecasts(rows, trackers, ramp, weights)
    guess = p.argmax(-1)
    signal = np.argmax([[r["snapshot"]["horizon"]["mode"] for r in s] for s in streams], axis=-1)
    spending = budgets(streams, weights, names, ("belief", "correct", "allocate"))
    interactions(spending["groups"], streams, weights)
    if reviewed:
        diagnostics = dict(disagreements=disagreements(streams, guess, truth, weights))
    else:
        diagnostics = dict(selection=selection(streams, guess, truth, weights))
    return dict(mode=mode, tracking=tracking, calibration=calibration(p, truth, weights, trackers),
                timing=recovery(rows, guess == truth[:, :, None], weights, tracking, trackers),
                behavior=transitions(guess, truth, signal, weights, trackers),
                quotas=matched(p, truth, weights, names=trackers),
                **diagnostics, **spending)


def summarize(streams):
    return evaluate(streams, reviewed=False)


def review(streams):
    return evaluate(streams, reviewed=True)
