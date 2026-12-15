"""Compare forecasts at the same tick and purchases on the same failure sequence."""
import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws, interval
from horizon_metrics import modes, ratio
from joint_data import DYNAMIC, QUOTA
from return_data import regime
from revert_data import BLOCK, LIMIT
from revert_metrics import corrections, fixed, purchases
from revise_metrics import calibration, recovery
from switch_metrics import transitions
from tempo_metrics import MODES, compare_forecasts
from trust_metrics import budgets, matched, paired, predictions

TRACKERS = ("joint", "detached", "trust", "revert")


def project(r):
    s = r["snapshot"]
    p = dict(joint=s["joint"]["p"], detached=s["joint"]["detached"],
             trust=s["trust"]["p"], revert=s["revert"]["p"])
    return dict(stream=r["stream"], tick=r["tick"], from_id=r["from_id"],
                to_id=r["to_id"], mix=r["mix"], snapshot=p)


def upcoming(streams, weights):
    """Score both heads against the next one to three devices' mean mixture.

    Each eligible origin gets one vote. Exclude the final device of each stream.
    """
    truth = np.array([[regime(r) for r in s] for s in streams])
    target = np.zeros_like(truth, dtype=float)
    for lag in (1, 2, 3):
        target[:, :-lag] += truth[:, lag:]
    count = np.minimum(3, np.arange(truth.shape[1]-1, 0, -1))
    target = target[:, :-1]/count[:, None]
    scores = {}
    for key in ("later", "now"):
        p = np.array([[r["snapshot"]["joint"][key] for r in s[:-1]] for s in streams])
        check(p.shape == target.shape and np.all((0 <= p) & (p <= 1))
              and np.all(abs(p.sum(-1)-1) < 1e-9), "invalid horizon prediction")
        scores[key] = np.square(p-target).sum(-1).mean(1)
    delta = scores["later"]-scores["now"]
    return dict(ticks=len(streams)*len(count), later=float(scores["later"].mean()),
                now=float(scores["now"].mean()),
                later_minus_now=interval(delta.mean(), (weights @ delta)/weights.sum(1)))


def revisions(guess, truth, signal, weights):
    """Use the shared pre-device alarm to group repairs, losses and wrong-to-wrong changes."""
    batch = np.vstack((np.ones(len(guess), int), weights))
    groups = {"all": np.ones_like(signal, bool), **{k: signal == i for i, k in enumerate(MODES)}}
    return {k: {name: corrections(mask, guess[..., 0], guess[..., j], truth, batch)
                for j, name in enumerate(TRACKERS[1:], 1)}
            for k, mask in groups.items()}


def changes(streams, weights):
    """Compare ordered paths. A shifted purchase is one changed block, not two changed ticks.

    Only full seven-failure blocks have a well-defined pair of purchase times.
    Also report the pre-specified subset of streams that fill all twelve blocks.
    """
    ids = np.array([s[0]["stream"] for s in streams])
    failures = np.zeros((2, len(streams)), int)
    paths = np.zeros((2, len(streams), len(CONDITIONS), len(DYNAMIC)-1), int)
    blocks = np.zeros(len(streams), int)
    shifts = np.zeros((len(streams), len(QUOTA)-1, 2), int)
    for i, s in enumerate(streams):
        rows = [r for r in s if not r["passed"]]
        for r in rows:
            h = int(r["tick"] >= 90)
            failures[h, i] += 1
            for q, run in enumerate(r["runs"]):
                chosen = run[DYNAMIC[0]]["path"]
                paths[h, i, q] += [chosen != run[name]["path"] for name in DYNAMIC[1:]]
        n = blocks[i] = min(len(rows), LIMIT)//BLOCK
        flags = purchases(rows, names=QUOTA, early=None)
        times = flags[:n*BLOCK].reshape(n, BLOCK, len(QUOTA)).argmax(1)
        shifts[i, :, 0] = (times[:, :1] < times[:, 1:]).sum(0)
        shifts[i, :, 1] = (times[:, :1] > times[:, 1:]).sum(0)

    def rates(counts, sizes, sample, names, unit):
        batch = np.vstack((np.ones(len(sizes), int), sample))
        denominator = batch @ sizes
        return {name: {unit: int(denominator[0]), "changed": int(values.sum()),
                       "rate": paired(ratio(batch @ values, denominator))}
                for name, values in zip(names, counts.T, strict=True)}

    def timing(selected, sample):
        earlier, later = shifts[selected].sum(0).T
        result = rates(shifts[selected].sum(-1), blocks[selected], sample, QUOTA[1:], "blocks")
        for j, name in enumerate(QUOTA[1:]):
            result[name].update(earlier=int(earlier[j]), later=int(later[j]))
        return result

    complete = blocks == LIMIT//BLOCK
    result = dict(blocks=timing(np.ones(len(ids), bool), weights),
                  complete_blocks=timing(complete, draws(ids[complete])) if complete.any() else None)
    for phase, data, n in (("all", paths.sum(0), failures.sum(0)),
                           ("first", paths[0], failures[0]), ("late", paths[1], failures[1])):
        result[phase] = {k: rates(data[:, q], n, weights, DYNAMIC[1:], "failures")
                         for q, k in enumerate(CONDITIONS)}
    return result


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    mode, ramp = modes(streams, weights)
    rows, p, truth = predictions(streams, project, TRACKERS)
    tracking = compare_forecasts(rows, TRACKERS, ramp, weights)
    guess = p.argmax(-1)
    signal = np.argmax([[r["snapshot"]["horizon"]["mode"] for r in s] for s in streams], axis=-1)
    return dict(mode=mode, upcoming=upcoming(streams, weights), tracking=tracking,
                calibration=calibration(p, truth, weights, TRACKERS),
                timing=recovery(rows, guess == truth[:, :, None], weights, tracking, TRACKERS),
                behavior=transitions(guess, truth, signal, weights, TRACKERS),
                quotas=matched(p, truth, weights, names=TRACKERS),
                revisions=revisions(guess, truth, signal, weights), changes=changes(streams, weights),
                fixed=fixed(streams, names=QUOTA, early=None),
                **budgets(streams, weights, DYNAMIC, ("prior", "blind")))
