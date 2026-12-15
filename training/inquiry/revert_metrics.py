"""Pair a reversible trial with holding its target and with keeping the live baseline."""
import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_metrics import modes, ratio
from metrics import verify_outcomes
from revert_data import BLOCK, DYNAMIC, LIMIT, QUOTA
from revise_metrics import calibration, recovery
from switch_metrics import transitions
from tempo_metrics import MODES, compare_forecasts
from trust_metrics import budgets, matched, paired, predictions

TRACKERS = ("revert", "hold", "trust", "review", "pivot")


def project(r):
    s = r["snapshot"]
    p = {k: s[k]["p"] for k in ("revert", "trust", "review", "pivot")}
    p["hold"] = s["revert"]["hold"]
    return dict(stream=r["stream"], tick=r["tick"], from_id=r["from_id"],
                to_id=r["to_id"], mix=r["mix"], snapshot=p)


def corrections(mask, choice, baseline, truth, batch):
    n = batch @ mask.sum(1)
    if not n[0]:
        return None
    change = mask & (choice != baseline)
    corrected = (change & (choice == truth)).sum(1)
    abandoned = (change & (baseline == truth)).sum(1)
    return dict(ticks=int(n[0]), changes=int(change.sum()), corrected=int(corrected.sum()),
                abandoned=int(abandoned.sum()),
                both_wrong=int(change.sum()-corrected.sum()-abandoned.sum()),
                accuracy_delta=paired(ratio(batch @ (corrected-abandoned), n)))


def windows(streams, guess, truth, signal, weights):
    """Attribute a whole trial to the predicted mode *when it opened*.

    Include truncated windows through the last observed tick. Separate the
    immediate undo from its subsequent effects; agreement is not a repair.
    """
    state = [[r["snapshot"]["revert"] for r in s] for s in streams]
    events = np.array([[v["event"] for v in s] for s in state])
    age = np.array([[v["age"] for v in s] for s in state])
    gain = np.array([[v["gain"] for v in s] for s in state])
    start = np.arange(truth.shape[1])-age
    check(age.dtype.kind in "iu" and np.all((age >= 0) & (age <= 3) & (start >= 0))
          and np.all(np.isfinite(gain)), "invalid trial history")
    opened, undo = events == "open", events == "undo"
    active = opened | (age > 0)
    check(np.array_equal(active, np.take_along_axis(opened, start, 1))
          and np.array_equal(age > 0, np.isin(events, ["undo", "keep", "rest"])), "unpaired trial")
    origin = np.take_along_axis(signal, start, 1)
    revert, hold, trust, _, pivot = guess.transpose(2, 0, 1)
    batch = np.vstack((np.ones(len(streams), int), weights))

    def effect(mask, choice, baseline):
        return corrections(mask, choice, baseline, truth, batch)

    def selection(mask):
        block = effect(mask, pivot, trust)
        if block:
            block["mean_gain"] = float(gain[mask].mean())
        return block

    groups = {"all": np.ones_like(active), **{k: origin == i for i, k in enumerate(MODES)}}
    return {k: dict(open=selection(m & opened), skip=selection(m & (events == "skip")),
                    undo=effect(m & undo, revert, hold),
                    rest=effect(m & (events == "rest"), revert, hold),
                    versus_hold=effect(m & active, revert, hold),
                    versus_trust=effect(m & active, revert, trust))
            for k, m in groups.items()}


def purchases(failures, *, names=QUOTA, early="early"):
    """Independently check purchase slots and actual spending, including a partial final block."""
    flags = np.zeros((len(failures), len(names)), bool)
    paid = [0]*len(names)
    for t, r in enumerate(failures):
        flags[t] = [bool(r["runs"][0][name]["path"]) for name in names]
        for run, (prices, limit) in zip(r["runs"], CONDITIONS.values(), strict=True):
            check(run["prices"] == prices, "wrong experiment quote")
            for j, name in enumerate(names):
                choice = run[name]
                path = choice["path"]
                check(bool(path) == flags[t, j], "experiment timing depends on price")
                before = limit-paid[j]*prices[2]
                check(path in ([], [2]) and choice["before"] == before
                      and choice["after"] == before-len(path)*prices[2] >= 0, "wrong experiment payment")
        for j, bought in enumerate(flags[t]):
            paid[j] += int(bought)
    check(not flags[LIMIT:].any(), "experiment outside quota")
    for i in range(0, min(len(failures), LIMIT), BLOCK):
        group = flags[i:i+BLOCK]
        n = group.sum(0)
        check((early is None or group[0, names.index(early)]) and (n <= 1).all()
              and (len(group) < BLOCK or (n == 1).all()),
              "invalid experiment block")
    return flags


def fixed(streams, *, names=QUOTA, early="early"):
    """All failures count, including those after the last opportunity to buy.

    The same purchase timing runs at each quote. Compute hits once and use
    integer cents until after the pairing to keep exact cost ties at zero.
    """
    # Totals per half, stream and policy: retry hits, following hits, purchases.
    records = np.zeros((2, len(streams), len(names), 3), int)
    counts = np.zeros((2, len(streams)), int)
    for i, s in enumerate(streams):
        failures = [r for r in s if not r["passed"]]
        for r, paid in zip(failures, purchases(failures, names=names, early=early), strict=True):
            h = int(r["tick"] >= 90)
            counts[h, i] += 1
            hits = verify_outcomes(r)
            records[h, i, :, :2] += np.where(paid[:, None], hits[4], hits[0])
            records[h, i, :, 2] += paid

    totals = records.sum(0)
    probes = totals[:, :, 2]
    equal = np.all(probes == probes[:, :1], axis=1)
    # This restriction uses only exogenous failures, never a policy's
    # purchases. Keep every decision on the selected streams.
    complete = counts.sum(0) >= LIMIT
    ids = np.array([s[0]["stream"] for s in streams])

    def groups(selected):
        weights = draws(ids[selected])
        batch = np.vstack((np.ones(selected.sum(), int), weights))
        result = {}
        for phase, data, sizes in (("all", totals, counts.sum(0)), ("first", records[0], counts[0]),
                                   ("late", records[1], counts[1])):
            n = batch @ sizes[selected]
            if not n[0]:
                result[phase] = None
                continue
            retry, future, paid = (batch @ column for column in data[selected].transpose(2, 0, 1))
            result[phase] = {}
            for tag, (prices, _) in CONDITIONS.items():
                cost = paid*prices[2]
                values = dict(net=(100*(retry+future)-cost, 100), retry=(retry, 1), future=(future, 4),
                              cost=(cost, 100), purchased=(paid, 1))
                policies, pairs = {}, {}
                for j, name in enumerate(names):
                    policies[name] = {k: float(v[0, j]/(n[0]*scale)) for k, (v, scale) in values.items()}
                    policies[name].update(probes=int(paid[0, j]), spend=float(cost[0, j]/100))
                    if j:
                        pairs[name] = {k: paired(ratio(v[:, 0]-v[:, j], n*scale))
                                       for k, (v, scale) in values.items()}
                result[phase][tag] = dict(streams=int(selected.sum()), failures=int(n[0]),
                                          policies=policies, paired=pairs)
        return result

    return dict(streams=len(streams), complete=int(complete.sum()),
                matched=int(equal.sum()), unequal_streams=ids[~equal].tolist(),
                groups=groups(np.ones(len(streams), bool)),
                complete_groups=groups(complete) if complete.any() else None,
                matched_groups=groups(equal) if equal.any() and not equal.all() else None)


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    mode, ramp = modes(streams, weights)
    rows, p, truth = predictions(streams, project, TRACKERS)
    tracking = compare_forecasts(rows, TRACKERS, ramp, weights)
    guess = p.argmax(-1)
    signal = np.argmax([[r["snapshot"]["horizon"]["mode"] for r in s] for s in streams], axis=-1)
    return dict(mode=mode, tracking=tracking, calibration=calibration(p, truth, weights, TRACKERS),
                timing=recovery(rows, guess == truth[:, :, None], weights, tracking, TRACKERS),
                behavior=transitions(guess, truth, signal, weights, TRACKERS),
                quotas=matched(p, truth, weights, names=TRACKERS),
                windows=windows(streams, guess, truth, signal, weights), fixed=fixed(streams),
                **budgets(streams, weights, DYNAMIC, ("hold", "allocate")))
