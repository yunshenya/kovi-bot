"""Score pre-receipt regime predictions and memory selection on whole visits."""
from collections import Counter

import numpy as np

from audit import check
from drift_metrics import draws, interval
from return_data import visits as split_visits

POLICIES = ("selected", "fresh", "fixed", "soft")
MEASURES = ("brier", "error", "delay", "miss_rate")
RETURNS = ("repeat", "replace", "gradual")


def _memory(phase, records):
    # The old estimate is retained for shadow comparisons after its deletion.
    # It cannot count as a restart once the selected policy has dropped it.
    available = records[0]["old"] is not None
    active = [m["old"] is not None and m["active"] and m["weight"] >= .5 for m in records]
    erased = sum(m["erased"] for m in records)
    check(erased <= int(available), "unexpected or repeated erase")
    return Counter(available=int(available), restarted=int(active[0]),
                   late_restart=int(not active[0] and any(active)), restart_ticks=sum(active),
                   retained=int(available and not erased), erased=erased,
                   false_erased=erased if phase == "repeat" else 0)


def _visit(rows, names):
    phase, source, target = (rows[0][k] for k in ("phase", "from_id", "to_id"))
    check(phase in ("first", *RETURNS) and source in range(3) and target in range(3)
          and all((r["phase"], r["from_id"], r["to_id"]) == (phase, source, target) for r in rows),
          "inconsistent visit labels")
    mix = np.array([r["mix"] for r in rows])
    check(np.all((0 <= mix) & (mix <= 1)) and np.all(np.diff(mix) >= 0) and mix[-1] == 1.,
          "invalid regime mixture")
    # Accumulate both terms into the same class on an unchanged visit.
    truth = np.zeros((len(rows), 3))
    truth[:, source] = 1.-mix
    truth[:, target] += mix
    records = [r["memory"] for r in rows]
    probabilities = np.array([[m[k] for k in names] for m in records])
    check(probabilities.shape == (len(rows), len(names), 3)
          and np.all((0 <= probabilities) & (probabilities <= 1))
          and np.all(abs(probabilities.sum(axis=2)-1.) < 1e-9), "invalid regime prediction")
    loss = ((probabilities-truth[:, None])**2).sum(axis=(0, 2))
    top = probabilities.argmax(axis=2)
    wrong = (top != np.where(mix >= .5, target, source)[:, None]).sum(axis=0)

    # Delay ends at the third consecutive correct prediction. Immediate
    # sustained recognition costs two ticks. Censor at the remaining horizon.
    start = int(np.argmax(mix >= .5)) if phase == "gradual" else 0
    matches = top[start:] == target
    streak = matches[:-2] & matches[1:-1] & matches[2:]
    missed = ~streak.any(axis=0)
    delay = np.full(len(names), len(matches))
    if len(streak):
        delay[~missed] = streak[:, ~missed].argmax(axis=0)+2
    counts = _memory(phase, records)
    if "suspended" in records[0]:
        counts.update(suspended=sum(m["suspended"] for m in records),
                      resumed=sum(m["resumed"] for m in records),
                      reactivated=int(any(m["resumed"] for m in records)))
        if counts["available"]:
            valid = np.argmax(records[0]["old"]) == target
            counts.update(valid=int(valid), stale=int(not valid))
            for name, key in (("selected", "erased"), ("single", "single_erased")):
                dropped = any(m[key] for m in records)
                counts[name+"_discarded_valid"] = int(valid and dropped)
                counts[name+"_retained_stale"] = int(not valid and not dropped)
    return phase, np.stack((loss, wrong, delay, missed), axis=1), counts


def _group(sequences, weights, phases, names):
    totals = np.zeros((len(sequences), len(names), len(MEASURES)))
    sizes = np.zeros((len(sequences), 2), dtype=int)
    memory = Counter()
    for i, visits in enumerate(sequences):
        for phase, ticks, scores, counts in visits:
            if phase in phases:
                totals[i] += scores
                sizes[i] += (ticks, 1)
                memory.update(counts)
    ticks, visits = map(int, sizes.sum(axis=0))
    if not visits:
        return None
    # Losses have a per-tick denominator, latency and misses a per-visit one.
    denominators = sizes[:, [0, 0, 1, 1]]
    mean = totals.sum(axis=0)/denominators.sum(axis=0)
    diff = totals[:, :1] - totals[:, 1:]
    sampled = (weights @ diff.reshape(len(sequences), -1)).reshape(-1, *diff.shape[1:])
    sample_sizes = weights @ denominators
    check(sample_sizes.min() > 0, "empty bootstrap sample")
    sampled /= sample_sizes[:, None]
    policies, paired = {}, {}
    for i, name in enumerate(names):
        policies[name] = dict(zip(MEASURES, mean[i].tolist(), strict=True),
                              censored=int(totals[:, i, 3].sum()))
        if i:
            paired[name] = {k: interval(mean[0, j]-mean[i, j], sampled[:, i-1, j])
                            for j, k in enumerate(MEASURES)}
    return dict(streams=int((sizes[:, 1] > 0).sum()), visits=visits, ticks=ticks,
                policies=policies, paired=paired, memory=dict(memory))


def summarize(streams, names=POLICIES):
    """Site changes delimit visits. All contrasts share stratified stream draws."""
    ids, sequences = [], []
    for rows in streams:
        check(len(rows) == 180 and all(r["tick"] == t and r["stream"] == rows[0]["stream"]
                                      and r["site"] in range(3) for t, r in enumerate(rows)),
              "invalid stream order or size")
        ids.append(rows[0]["stream"])
        visits = []
        for visit in split_visits(rows):
            phase, scores, memory = _visit(visit, names)
            visits.append((phase, len(visit), scores, memory))
        check(len(visits) == 6 and sum(v[0] == "first" for v in visits) == 3, "unexpected visits")
        sequences.append(visits)
    check(ids and len(ids) == len(set(ids)), "missing or duplicate streams")
    weights = draws(ids)
    result = {phase: _group(sequences, weights, (phase,), names) for phase in ("first", *RETURNS)}
    result["all_returns"] = _group(sequences, weights, RETURNS, names)
    return result
