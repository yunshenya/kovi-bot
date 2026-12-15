"""Hand-built, unlabeled streams. Exercise the audit without training dependencies."""
from hashlib import sha256
import unittest
from unittest.mock import patch

import blind_data as data
from test_audit import failure, stream


def calendar(i=3, held=False, seed=19, lengths=None, compact=True):
    if lengths is None:
        lengths = ([180], [30]*6, [15]*12, [30]*6)[i % 4]
    rows = []
    families = ("normal", "both", "cycle" if held else "ring")
    for j, length in enumerate(lengths):
        a, b = max(0, j-1) % 3, j % 3
        for k in range(length):
            t = len(rows)
            mix = min(1., k/(15 if held else 11)) if i % 4 == 3 and j % 2 else 1.
            world = (seed << 32) | ((i*180+t) << 14) | (int(held) << 13) | 5
            rows.append(dict(stream=i, tick=t, world=world, from_id=a, to_id=b, mix=mix,
                             family=families[b if mix > .5 else a], emitted=2, expected=0, passed=t != 0))
    if not compact:
        rows[0].update(failure())
    return rows


class BlindDataTests(unittest.TestCase):
    def test_boundaries_allow_truncated_tails_and_require_continuous_rules(self):
        # Both minima and maxima are inclusive. The final segment can be
        # just one device, even if it is still at the start of a ramp.
        for held, i, lengths in [
                (False, 1, [22, 38, 30, 30, 30, 30]), (True, 1, [15, 32, 30, 30, 30, 30, 13]),
                (False, 2, [11, 21]+[15]*9+[13]), (True, 2, [8, 18]+[15]*10+[4]),
                (False, 3, [22, 38, 30, 30, 30, 29, 1]), (True, 3, [18, 34, 26, 26, 26, 26, 23, 1])]:
            rows = calendar(i, held, lengths=lengths)
            self.assertEqual([len(s) for s in data.segments(rows)], lengths)
            data.validate(rows, 19, i, held, True)
            for delta in (-1, 1):
                # Trade one device with a middle segment, violating one limit.
                invalid = lengths.copy()
                invalid[int(delta > 0)] += delta
                invalid[2] -= delta
                with self.subTest(held=held, i=i, delta=delta), self.assertRaisesRegex(ValueError, "transition"):
                    data.validate(calendar(i, held, lengths=invalid), 19, i, held, True)
        with self.assertRaisesRegex(ValueError, "calendar"):
            data.validate(calendar(0)[:-1], 19, 0, False, True)
        with self.assertRaisesRegex(ValueError, "transition"):
            data.validate(calendar(1, lengths=[30, 30, 30, 31, 21, 38]), 19, 1, False, True)
        for j, change in [(0, dict(from_id=2)), (1, dict(from_id=2)), (5, dict(to_id=1, family="normal")),
                          (5, dict(to_id=3))]:
            rows = calendar(1)
            for r in rows[j*30:j*30+30]:
                r.update(change)
            with self.subTest(j=j, change=change), self.assertRaisesRegex(ValueError, "transition"):
                data.validate(rows, 19, 1, False, True)

    def test_no_site_cues_or_cross_split_receipts(self):
        for held in (False, True):
            rows = calendar(held=held)
            data.validate(rows, 19, 3, held, True)
            # Inside a ramp either endpoint can be sampled, but the first
            # and last draws and the held mapping family are constrained.
            for k, change in [(0, dict(site=0)), (5, dict(phase="first")), (3, dict(stream=1)),
                              (1, dict(tick=True)), (9, dict(tick=8)), (4, dict(world=rows[4]["world"] ^ 8192)),
                              (6, dict(world=rows[5]["world"])), (31, dict(mix=1/19)), (30, dict(family="both")),
                              (46, dict(family="swap")), (31, dict(family="ring")),
                              (66, dict(family="ring" if held else "cycle")), (4, dict(mix=True)),
                              (1, dict(passed=1)), (2, dict(expected=4)), (3, dict(emitted=-1)),
                              (3, dict(expected=False)), (0, dict(from_id=False)), (0, dict(to_id=False))]:
                with self.subTest(held=held, k=k, change=change), self.assertRaisesRegex(ValueError, "scope"):
                    data.validate(rows[:k]+[dict(rows[k], **change)]+rows[k+1:], 19, 3, held, True)
            for family in ("normal", "both"):
                rows[31]["family"] = family
                data.validate(rows, 19, 3, held, True)

    @patch.object(data.subprocess, "check_output")
    def test_population_replays_paid_failures_and_counts_whole_streams(self, read):
        for mode, seed, held in (("blind-receipts", 40103, False), ("blind-fit", 19, False),
                                 ("blind-test", 40103, True)):
            groups = [calendar(i, held, seed, compact=mode == "blind-receipts") for i in range(4)]
            read.return_value = stream(sum(groups, []))
            rows, log = data.population("fixture", seed, 4, held=held)
            read.assert_called_with(["fixture", mode, str(seed), "4"])
            self.assertEqual(rows, groups)
            self.assertEqual(log, dict(seed=seed, streams=4, events=720, failures=4,
                                       sha256=sha256(read.return_value).hexdigest()))
            read.return_value += b"{}\n"
            with self.assertRaisesRegex(ValueError, "truncated"):
                data.population("fixture", seed, 4, held=held)
        for compact, k, change in [(True, 0, dict(runs=[])), (False, 1, dict(readings=[0]*3)),
                                   (False, 0, dict(emitted=1)), (False, 0, dict(expected=3)),
                                   (False, 0, dict(causes=0))]:
            rows = calendar(compact=compact)
            rows[k].update(change)
            with self.subTest(k=k, change=change), self.assertRaises(ValueError):
                data.validate(rows, 19, 3, False, compact)


if __name__ == "__main__":
    unittest.main()
