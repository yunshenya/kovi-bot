#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""T02 synthetic competing arrivals. No text, network, files or neural weights."""

import argparse
import json
import math
import random
import unittest
from collections import defaultdict
from statistics import fmean

ENDS = (500, 1000, 1500, 2000, 4000, 4500, 5000, 8000)
SAME, OTHER, QUIET = range(3)
PER_GROUP = 32


def labels(cutoff, events, stop):
    """Events are (arrival_ms, ingress_sequence, actor). Stop is exclusive."""
    at, _, actor = min(events)
    target = [None] * len(ENDS)
    if at <= cutoff:
        return target  # Already queued during preprocessing.
    for i, elapsed in enumerate(ENDS):
        end = cutoff + elapsed
        if stop <= min(at, end):
            break
        if at <= end:
            target[i] = actor
            break
        target[i] = QUIET
    return target


def prefix(rng, large):
    """Raw 32 slots in the order of surf-neural-architecture §4.2, then validity.

    The frequency table only reads categorical slots. Keep time/count slots in
    source units here. A later neural experiment must fit scaling on training only.
    """
    # Independent windows. Only inbound traffic is visible, no bot history.
    history = sorted((rng.randint(1, 60000), rng.randrange(5 if large else 2),
                      rng.random() < 0.4) for _ in range(rng.randrange(13)))
    same = [(age, short) for age, author, short in history if author == 0]
    batch = [age for age, _, _ in history if age <= 2000]
    bare = rng.random() < 0.08
    unfinished = not bare and rng.random() < 0.35
    angle = math.tau * rng.randrange(24) / 24  # Synthetic local time.
    raw = (
        True, rng.random() < 0.1, rng.random() < 0.1, False, False,
        0 if bare else rng.randint(1, 80), unfinished, bare,
        history[0][0] if history else None, same[0][0] if same else None,
        None, history[0][1] == 0 if history else None,
        sum(age <= 10000 for age, _, _ in history), len(history),
        len({author for _, author, _ in history}), batch[-1] if batch else None,
        len(batch), len(history), None, None, large, None, None, None,
        math.sin(angle), math.cos(angle), rng.randrange(7) >= 5, rng.randrange(301),
        False, bool(batch), 2000 - batch[0] if batch else None,
        fmean(short for _, short in same) if same else None,
    )
    return tuple(0 if v is None else v for v in raw) + tuple(v is not None for v in raw)


def windows(seed, split, groups):
    # Disjoint session groups and RNG streams. Timing varies across groups.
    for group in range(groups):
        rng = random.Random(f"t02-v1/{seed}/{split}/{group}")
        large = rng.random() < 0.5
        pace = rng.uniform(0.75, 1.25)
        for _ in range(PER_GROUP):
            x = prefix(rng, large)
            cutoff = x[27]  # Time origin is the current inbound arrival.
            mean_same = 900 if x[6] else 6800
            mean_other = 2000 if large else 9000
            if split == "shift":
                mean_same *= 4
                mean_other /= 2
            # Arrival order breaks millisecond ties independently of the author.
            sequence = rng.randrange(2)
            events = [(1 + int(rng.expovariate(1 / (pace * mean_same))), sequence, SAME),
                      (1 + int(rng.expovariate(1 / (pace * mean_other))), 1 - sequence, OTHER)]
            stop = cutoff + (rng.randint(1, 8000) if rng.random() < 0.4 else 8001)
            at, _, actor = min(events)
            # Score against observed arrival times independently of the binning code.
            known = at > cutoff and min(at, cutoff + 2000) < stop
            truth = int(at <= cutoff + 2000 and actor == SAME) if known else None
            yield group, x, labels(cutoff, events, stop), at <= cutoff, truth


def fit(rows):
    counts = defaultdict(lambda: [[1, 1, 1] for _ in ENDS])  # Laplace smoothing.
    for _, x, target, _, _ in rows:
        for i, label in enumerate(target):
            if label is not None:
                counts[x[6], x[20]][i][label] += 1
    return counts


def probability(counts, horizon):
    survival, same = 1.0, 0.0
    for end, row in zip(ENDS, counts, strict=True):
        if end > horizon:
            break
        same += survival * row[SAME] / sum(row)
        survival *= row[QUIET] / sum(row)
    return same


def score(rows, table, rng):
    by_group = defaultdict(list)
    pooled, empirical, rule = [], [], []
    n, queued = len(rows), 0
    support = [[0, 0, 0] for _ in ENDS]
    for group, x, target, backlog, truth in rows:
        queued += backlog
        for i, label in enumerate(target):
            if label is not None:
                support[i][label] += 1
        if truth is None:
            continue
        fixed = 0.65 if x[6] else 0.2
        grouped = table.get((x[6], x[20]))
        estimate = probability(grouped, 2000) if grouped else fixed
        pooled.append(truth)
        empirical.append((estimate - truth) ** 2)
        rule.append((fixed - truth) ** 2)
        by_group[group].append(empirical[-1] - rule[-1])

    # Paired, row-weighted Brier difference. Resample whole groups.
    blocks = [(sum(v), len(v)) for v in by_group.values()]
    deltas = []
    for _ in range(1000):
        sample = rng.choices(blocks, k=len(blocks))
        deltas.append(sum(s for s, _ in sample) / sum(k for _, k in sample))
    deltas.sort()
    return {
        "windows": n, "scored_groups": len(blocks), "backlog": queued,
        "censored_before_2s": n - queued - len(pooled),
        "support_by_bin": support, "scored_2s": len(pooled),
        "coverage_2s": len(pooled) / n, "same_first_rate_2s": fmean(pooled),
        "brier_2s": {"frequency": fmean(empirical), "rule": fmean(rule)},
        "paired_frequency_minus_rule_bootstrap95": [deltas[25], deltas[974]],
    }


def evaluate(seed):
    train = list(windows(seed, "train", 64))
    table = fit(train)
    return {
        "task": "T02 synthetic next-sender prediction", "seed": seed,
        "neural_network": "not trained", "feature_slots": "32 raw + 32 validity",
        "bin_end_ms": ENDS, "classes": ["same", "other", "quiet"],
        "frequency": "Laplace-smoothed conditional hazards by unfinished flag and group size",
        "rule": "P(same first by 2s) = 0.65 if unfinished, otherwise 0.20",
        "shift": "4x mean same-sender gap, 0.5x other-sender gap",
        "scope": "Synthetic groups only. Scores cover observable outcomes.",
        "train": {"groups": 64, "windows": len(train),
                  "usable": sum(any(y is not None for y in row[2]) for row in train)},
        "evaluation": {
            split: score(list(windows(seed, split, 32)), table, random.Random(f"{seed}/{split}"))
            for split in ("holdout", "shift")
        },
    }


class Checks(unittest.TestCase):
    def test_right_closed_bins_and_competition(self):
        self.assertEqual(ENDS, (500, 1000, 1500, 2000, 4000, 4500, 5000, 8000))
        for i, t in enumerate(ENDS):
            events = [(t + 30, 2, SAME), (t + 30, 1, OTHER)]
            self.assertEqual(labels(30, events, 9000), [QUIET] * i + [OTHER] + [None] * (7 - i))

    def test_incomplete_windows_are_not_quiet(self):
        self.assertEqual(labels(100, [(100, 1, SAME)], 9000), [None] * 8)
        self.assertEqual(labels(100, [(1500, 1, SAME)], 1400), [QUIET] * 2 + [None] * 6)
        self.assertEqual(labels(100, [(1400, 1, SAME)], 1500), [QUIET] * 2 + [SAME] + [None] * 5)
        self.assertEqual(labels(100, [(8101, 1, OTHER)], 8101), [QUIET] * 8)

    def test_masks_and_group_replay(self):
        rows = list(windows(42, "train", 2))
        self.assertEqual(rows, list(windows(42, "train", 2)))
        self.assertNotEqual(rows, list(windows(42, "holdout", 2)))
        for _, x, _, _, _ in rows:
            self.assertEqual(len(x), 64)
            self.assertFalse(x[32 + 10])
            self.assertTrue(x[32 + 3])

    def test_conditional_probability(self):
        x = prefix(random.Random(1), False)
        rows = [(0, x, [OTHER] + [None] * 7, False, 0)]
        table = fit(rows)[x[6], x[20]]
        self.assertEqual(table[:2], [[1, 2, 1], [1, 1, 1]])
        self.assertAlmostEqual(probability(table, 1000), 1 / 4 + 1 / 4 * 1 / 3)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        unittest.main(argv=["t02"], verbosity=2)
    else:
        print(json.dumps(evaluate(args.seed), indent=2, allow_nan=False))
