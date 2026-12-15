"""Exploratory decomposition of the frozen comparison. No model selection."""
from hashlib import sha256
import json
from pathlib import Path
import sys

import numpy as np

from audit import check
from blind_data import segments
from drift_metrics import draws
from switch_data import ROOT, STREAMS, TEST, population
from switch_filter import top
from tempo_metrics import paired_rates

POLICIES = ("switch", "instant")
COLUMNS = ("first", "third", "errors_after_first", "no_hit", "no_streak")


def analyze(rows):
    changes = dict(abrupt=[], gradual=[])
    overrides = dict(hold=[0, 0, 0], replace=[0, 0, 0])
    previous = None
    for phase in segments(rows):
        start = next((i for i, r in enumerate(phase) if r["mix"] >= .5), len(phase))
        correct = []
        for i, r in enumerate(phase):
            truth = r["to_id"] if i >= start else r["from_id"]
            s = r["snapshot"]["switch"]
            active, instant = top(s["p"]), top(s["instant"])
            if active != instant:
                group = "hold" if active == previous else "replace"
                index = 0 if active == truth else 1 if instant == truth else 2
                overrides[group][index] += 1
            previous = active
            if i >= start:
                correct.append((active == truth, instant == truth))
        if phase[0]["from_id"] == phase[0]["to_id"] or not correct:
            continue
        kind = "gradual" if phase[0]["mix"] == 0 else "abrupt"
        pair = []
        for hits in zip(*correct, strict=True):
            n = len(hits)
            first = hits.index(True) if any(hits) else n
            third = next((j for j in range(2, n) if all(hits[j-2:j+1])), n)
            pair.append([first, third, hits[first:].count(False), int(first == n), int(third == n)])
        changes[kind].append(pair)
    return changes, overrides


def diagnose(streams, main):
    weights = draws([s[0]["stream"] for s in streams])
    stats, overrides = zip(*(analyze(s) for s in streams), strict=True)
    result = {}
    for kind in ("abrupt", "gradual"):
        counts = np.zeros((len(stats), 2, len(COLUMNS)), dtype=int)
        sizes = np.array([len(s[kind]) for s in stats])
        for i, s in enumerate(stats):
            for pair in s[kind]:
                counts[i] += pair
        rates = paired_rates(POLICIES, COLUMNS, counts, sizes, weights)
        old = main["tracking"][kind]
        check(old["changes"] == sizes.sum() and all(
            rates["policies"][k]["third"] == old["policies"][k]["delay"]
            and rates["policies"][k]["no_streak_count"] == old["policies"][k]["censored"]
            for k in POLICIES), "recovery mismatch")
        result[kind] = dict(changes=old["changes"], **rates)
    result["overrides"] = {}
    delta = 0
    for kind in ("hold", "replace"):
        won, lost, neither = np.sum([s[kind] for s in overrides], 0).tolist()
        result["overrides"][kind] = dict(won=won, lost=lost, neither=neither)
        delta += lost-won
    total = main["tracking"]["all"]
    check(delta == round(total["paired"]["instant"]["error"]["delta"]*total["ticks"]), "unexplained errors")
    return result


def main(exe):
    raw = (ROOT/"report.json").read_bytes()
    report = json.loads(raw)
    result = dict(report=sha256(raw).hexdigest(), populations={})
    for seed in TEST:
        streams, audit = population(exe, seed, STREAMS, held=True)
        original = report["populations"][str(seed)]
        check(audit == original["audit"], "not the frozen trajectories")
        result["populations"][seed] = diagnose(streams, original)
        del streams
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main(Path(sys.argv[1]))
