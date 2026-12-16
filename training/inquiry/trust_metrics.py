"""Post-hoc receipt windows and wallet exhaustion on the frozen trust experiment."""
import numpy as np

from audit import check
from blind_data import CONDITIONS
from blind_evaluate import accounting
from drift_metrics import draws, interval
from horizon_metrics import modes, ratio
from revise_metrics import calibration, recovery
from switch_metrics import decisions, transitions
from tempo_metrics import compare_forecasts, labels, opportunities, paired_rates
from trust_data import NAMES

TRACKERS = ("trust", "flat", "cold", "raw", "revise", "switch")


def project(r):
    s = r["snapshot"]
    new, old = s["trust"], s["revise"]
    p = dict(trust=new["p"], flat=new["flat"], cold=new["cold"],
             raw=old["raw"], revise=old["p"], switch=s["switch"]["p"])
    return dict(stream=r["stream"], tick=r["tick"], from_id=r["from_id"],
                to_id=r["to_id"], mix=r["mix"], snapshot=p)


def exhaustion(streams, index, weights, names=NAMES):
    """First failed task whose opening balance buys nothing. Censor at tick 180."""
    first = np.full((len(streams), len(names)), 180, dtype=int)
    for i, rows in enumerate(streams):
        for r in rows:
            if not r["passed"]:
                run = r["runs"][index]
                cheapest = min(run["prices"])
                for j, name in enumerate(names):
                    if first[i, j] == 180 and run[name]["before"] < cheapest:
                        first[i, j] = r["tick"]
    totals = np.stack((first, first < 90, first < 180), axis=-1)
    rates = paired_rates(names, ("first", "early", "ever"), totals, np.ones(len(streams), int), weights)
    return dict(streams=len(streams), censored_at=180, **rates)


def windows(streams, truth):
    """Use the successor only to classify completed episodes for scoring."""
    mode = np.array([list(labels(s)) for s in streams])
    error = np.array([[r["emitted"] != r["expected"] for r in s] for s in streams])
    previous, onset, following = mode[:, :-2], mode[:, 1:-1], mode[:, 2:]
    stable = (previous == 0) & (onset == 0) & (following == 0)
    abrupt = ((previous == 0) & (onset == 1) & (following == 1)
              & (truth[:, :-2] != truth[:, 1:-1]))
    isolated = ~error[:, :-2] & error[:, 1:-1] & ~error[:, 2:]
    quiet = ~error[:, :-2] & ~error[:, 1:-1] & ~error[:, 2:]
    return dict(spike=stable & isolated, quiet=stable & quiet, abrupt=abrupt, abrupt_spike=abrupt & isolated)


def paired(values):
    return interval(values[0], values[1:]) if np.all(np.isfinite(values)) else None


def responses(streams, truth, p, weights):
    """Compare the priors immediately before and after the receipt at t.

    Corrections and abandonments here are fractions of *all* eligible events.
    The behavior table separately conditions on each policy's previous guess.
    """
    temperature = np.array([[r["snapshot"]["trust"]["temperature"] for r in s] for s in streams])
    check(temperature.shape == truth.shape and np.all(np.isfinite(temperature) & (temperature > 0)),
          "invalid temperature")
    guess = p.argmax(-1)
    confidence = p.max(-1)
    before, after = guess[:, 1:-1], guess[:, 2:]
    old_right, right = before == truth[:, 2:, None], after == truth[:, 2:, None]
    fields = dict(switch=before != after, error=~right, correct=~old_right & right,
                  abandon=old_right & ~right, confidence=confidence[:, 2:],
                  confidence_delta=confidence[:, 2:]-confidence[:, 1:-1])
    thermal = dict(temperature=temperature[:, 2:], temperature_delta=temperature[:, 2:]-temperature[:, 1:-1])
    batch = np.vstack((np.ones(len(streams)), weights))
    result = dict(mean_temperature=float(temperature.mean()))
    estimates = {}
    for tag, mask in windows(streams, truth).items():
        den = batch @ mask.sum(1)
        if not den[0]:
            result[tag] = None
            continue
        means = {key: ratio(batch @ (mask[:, :, None]*v).sum(1), den[:, None]) for key, v in fields.items()}
        temp = {key: ratio(batch @ (mask*v).sum(1), den) for key, v in thermal.items()}
        estimates[tag] = {**temp, **{key: v[:, 0] for key, v in means.items()}}
        policies, contrasts = {}, {}
        for j, name in enumerate(TRACKERS):
            policies[name] = {key: float(v[0, j]) for key, v in means.items()}
            if j:
                contrasts[name] = {key: paired(v[:, 0]-v[:, j]) for key, v in means.items()}
        result[tag] = dict(events=int(den[0]), policies=policies, paired=contrasts,
                           **{key: float(v[0]) for key, v in temp.items()})
    # Recompute both window denominators from the same stream sample. A
    # sparse window can be absent in a draw, in which case no CI is reported.
    for a, b in (("spike", "quiet"), ("abrupt", "spike"), ("abrupt_spike", "spike")):
        key = f"{a}_minus_{b}"
        result[key] = ({k: paired(v-estimates[b][k]) for k, v in estimates[a].items()}
                       if a in estimates and b in estimates else None)
    return result


def predictions(streams, project=project, names=TRACKERS):
    rows = [[project(r) for r in s] for s in streams]
    p = np.array([[[r["snapshot"][k] for k in names] for r in s] for s in rows])
    truth = np.array([[r["to_id"] if r["mix"] >= .5 else r["from_id"] for r in s] for s in rows])
    return rows, p, truth


def matched(p, truth, weights, sizes=(90, 120, 144, 180), *, names=TRACKERS):
    """Offline selective risk. Each tracker gets the same quota on every stream."""
    confidence = p.max(-1)
    error = (p.argmax(-1) != truth[..., None]).astype(float)
    order = np.argsort(-confidence, axis=1, kind="stable")
    conf = np.take_along_axis(confidence, order, axis=1)
    wrong = np.take_along_axis(error, order, axis=1)
    results = {}
    for k in sizes:
        check(0 < k <= p.shape[1], "invalid confidence quota")
        # Pair counts before normalizing. A bootstrap draw tied on the
        # number of errors must remain exactly zero, even for k=90.
        mass = conf[:, :k].sum(1)
        misses = wrong[:, :k].sum(1)
        block = dict(selected=k*len(p), policies={}, paired={})
        for i, name in enumerate(names):
            block["policies"][name] = {}
            if i:
                block["paired"][name] = {}
            for key, value in (("confidence", mass), ("error", misses), ("gap", mass+misses-k)):
                block["policies"][name][key] = float(value[:, i].mean()/k)
                if i:
                    diff = value[:, 0]-value[:, i]
                    block["paired"][name][key] = interval(diff.mean()/k, (weights @ diff)/(weights.sum(1)*k))
        results[k] = block
    return results


def coverage(streams):
    _, p, truth = predictions(streams)
    weights = draws([s[0]["stream"] for s in streams])
    return dict(quotas=matched(p, truth, weights))


def beliefs(streams, ramp, weights):
    rows, p, truth = predictions(streams)
    tracking = compare_forecasts(rows, TRACKERS, ramp, weights)
    guess = p.argmax(-1)
    signal = np.argmax([[r["snapshot"]["horizon"]["mode"] for r in s] for s in streams], axis=-1)
    return dict(tracking=tracking, calibration=calibration(p, truth, weights, TRACKERS),
                timing=recovery(rows, guess == truth[:, :, None], weights, tracking, TRACKERS),
                behavior=transitions(guess, truth, signal, weights, TRACKERS),
                responses=responses(streams, truth, p, weights))


def budgets(streams, weights, names, contrast, *, additional=()):
    groups = {}
    for phase, window in (("all", slice(None)), ("first", slice(90)), ("late", slice(90, None))):
        labeled = [[dict(r, phase=phase) for r in s[window]] for s in streams]
        groups[phase] = {k: decisions(labeled, phase, i, weights, names, contrast, additional=additional)
                         for i, k in enumerate(CONDITIONS)}
    resources = {k: accounting(streams, i, names, detailed=True) for i, k in enumerate(CONDITIONS)}
    depleted = {k: exhaustion(streams, i, weights, names) for i, k in enumerate(CONDITIONS)}
    return dict(groups=groups, resources=resources, exhaustion=depleted,
                opportunities=opportunities(streams, weights, names))


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    mode, ramp = modes(streams, weights)
    forecasts = beliefs(streams, ramp, weights)
    spending = budgets(streams, weights, NAMES, ("belief", "raw", "cold", "fixed"))
    return dict(mode=mode, **spending, **forecasts)
