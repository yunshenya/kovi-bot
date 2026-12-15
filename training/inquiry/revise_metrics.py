"""Score frozen decisions and calibrate top-class confidence against the dominant regime."""
import numpy as np

from audit import check
from blind_data import CONDITIONS, segments
from blind_evaluate import accounting
from drift_metrics import draws, interval
from horizon_metrics import modes, ratio
from revise_data import NAMES
from switch_metrics import decisions, transitions
from switch_timing import COLUMNS, timing
from tempo_metrics import compare_forecasts, opportunities, paired_rates

# Fixed spends differently but uses the same forecast. Raw has no spending arm.
TRACKERS = ("revise", "raw", "blind", "hard", "switch", "instant", "horizon", "tempo")
HIGH = .8
FLOOR = 1e-15


def project(r):
    snap = r["snapshot"]
    new = snap["revise"]
    previous = snap["switch"]
    p = dict(revise=new["p"], raw=new["raw"], blind=new["blind"], hard=new["hard"],
             switch=previous["p"], instant=previous["instant"],
             horizon=snap["horizon"]["p"], tempo=snap["tempo"]["p"])
    return dict(stream=r["stream"], tick=r["tick"], from_id=r["from_id"],
                to_id=r["to_id"], mix=r["mix"], snapshot=p)


def calibration(p, truth, weights, names=TRACKERS):
    """The three-class target is one-hot. Tracking separately scores the mixture."""
    batch = np.vstack((np.ones(len(p)), weights))

    def total(v):
        return batch @ v.sum(1)

    confidence = p.max(-1)
    correct = p.argmax(-1) == truth[:, :, None]
    mass = np.take_along_axis(p, truth[:, :, None, None], axis=-1)[..., 0]
    high = confidence >= HIGH
    selected = total(high)
    errors = total(high & ~correct)
    ticks = truth.size
    scores = dict(
        brier=total(np.square(p-np.eye(3)[truth][:, :, None]).sum(-1))/ticks,
        top_brier=total(np.square(confidence-correct))/ticks,
        nll=total(-np.log(np.maximum(mass, FLOOR)))/ticks,
        high=selected/ticks, high_wrong=errors/ticks, high_error=ratio(errors, selected),
    )
    # Each bin is [i/10, (i+1)/10), with 1 included in the last bin. Pool
    # signed gaps across selected streams *before* taking each absolute value.
    bucket = np.minimum((confidence*10).astype(int), 9)
    bins = {k: [] for k in names}
    ece = np.zeros_like(selected)
    for i in range(10):
        mask = bucket == i
        count = mask.sum((0, 1))
        hits = (correct & mask).sum((0, 1))
        predicted = (confidence*mask).sum((0, 1))
        ece += abs(total((confidence-correct)*mask))
        for j, name in enumerate(names):
            bins[name].append(dict(count=int(count[j]), hits=int(hits[j]),
                                   confidence_sum=float(predicted[j])))
    scores["ece"] = ece/ticks

    policies, paired = {}, {}
    for j, name in enumerate(names):
        policies[name] = dict(bins=bins[name], high_count=int(selected[0, j]),
                              high_wrong_count=int(errors[0, j]),
                              **{k: float(v[0, j]) if np.isfinite(v[0, j]) else None for k, v in scores.items()})
        if j:
            paired[name] = {}
            for key, values in scores.items():
                delta = values[:, 0]-values[:, j]
                paired[name][key] = interval(delta[0], delta[1:]) if np.all(np.isfinite(delta)) else None
    return dict(ticks=ticks, high_threshold=HIGH, log_floor=FLOOR, policies=policies, paired=paired)


def recovery(streams, correct, weights, tracking, names=TRACKERS):
    """A censored change contributes its remaining length, including at stream end."""
    kinds = ("abrupt", "gradual")
    counts = {k: np.zeros((len(streams), len(names), len(COLUMNS)), dtype=int) for k in kinds}
    sizes = {k: np.zeros(len(streams), dtype=int) for k in kinds}
    for i, rows in enumerate(streams):
        for phase in segments(rows)[1:]:
            start = next((r["tick"] for r in phase if r["mix"] >= .5), None)
            if start is None:
                continue
            kind = "abrupt" if phase[0]["mix"] == 1 else "gradual"
            end = phase[-1]["tick"]+1
            sizes[kind][i] += 1
            for j, hits in enumerate(correct[i, start:end].T):
                counts[kind][i, j] += timing(tuple(hits))
    result = {}
    for k in kinds:
        rates = paired_rates(names, COLUMNS, counts[k], sizes[k], weights)
        if rates:
            check(tracking[k]["changes"] == sizes[k].sum() and all(
                rates["policies"][n]["third"] == tracking[k]["policies"][n]["delay"]
                and rates["policies"][n]["no_streak_count"] == tracking[k]["policies"][n]["censored"]
                for n in names), "inconsistent recovery")
        result[k] = dict(changes=int(sizes[k].sum()), **rates) if rates else None
    return result


def beliefs(streams, ramp, weights):
    rows = [[project(r) for r in s] for s in streams]
    tracking = compare_forecasts(rows, TRACKERS, ramp, weights)
    p = np.array([[[r["snapshot"][k] for k in TRACKERS] for r in s] for s in rows])
    guess = p.argmax(-1)
    truth = np.array([[r["to_id"] if r["mix"] >= .5 else r["from_id"] for r in s] for s in rows])
    signal = np.argmax([[r["snapshot"]["horizon"]["mode"] for r in s] for s in streams], axis=-1)
    return dict(tracking=tracking, calibration=calibration(p, truth, weights),
                timing=recovery(rows, guess == truth[:, :, None], weights, tracking),
                behavior=transitions(guess, truth, signal, weights, TRACKERS))


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    mode, ramp = modes(streams, weights)
    forecasts = beliefs(streams, ramp, weights)
    groups = {}
    for phase, window in (("all", slice(None)), ("first", slice(90)), ("late", slice(90, None))):
        labeled = [[dict(r, phase=phase) for r in s[window]] for s in streams]
        groups[phase] = {k: decisions(labeled, phase, i, weights, NAMES, ("fixed", "switch", "horizon"))
                         for i, k in enumerate(CONDITIONS)}
    resources = {k: accounting(streams, i, NAMES, detailed=True) for i, k in enumerate(CONDITIONS)}
    return dict(mode=mode, groups=groups, resources=resources,
                opportunities=opportunities(streams, weights, NAMES), **forecasts)
