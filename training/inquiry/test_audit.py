"""Check the inquiry recorder with hand-scored evidence and one mock block."""
from hashlib import sha256
import json
import unittest
from unittest.mock import patch

import audit


def failure():
    c = dict(original=[0, 1, 2, 3], initial=0, emitted=2, test=2, raw=1,
             state=[.7, .2, .05, .05], confidence=.68, quality=.65, expired=False,
             last=0, last_raw=1, last_pass=True, successes=3)
    # Extra primary matches the failed lamp, and both other probes return zero.
    # The equality at feature 31 is available only after paying for both.
    x = []
    for extra in ((), (0, 12), (1, 25, 28), (0, 1, 12, 25, 28), (2, 26),
                  (0, 2, 12, 26), (1, 2, 25, 26, 28, 31)):
        features = [0.] * 32
        features[6:10] = [.68, .65, .2, .05]
        features[21] = .5
        for j in (3, 19, 20, 23, *extra):
            features[j] = 1.
        x.append(features)
    return dict(context=c, readings=[2, 0, 0], x=x, passed=False, fixes=1 << 4, causes=4,
                wiring=[2, 1, 0, 3], targets=[0, 1, 2, 2, 3],
                branches=[dict(actions=[2, 1, 0, 1, 3], hits=4) for _ in x])


def block():
    rows = []
    for split, count in (("train", 12), ("validation", 3), ("calibration", 2), ("test", 3), ("shift", 3)):
        for i in range(count):
            row = failure() if i == 0 else dict(passed=True)
            row.update(world=(3 << 32) + len(rows), split=split, family="cycle" if split == "shift" else "swap")
            rows.append(row)
    return rows


def stream(rows):
    return b"".join((json.dumps(r)+"\n").encode() for r in rows)


class AuditTests(unittest.TestCase):
    def test_each_feature_requires_its_own_paid_evidence(self):
        row = failure()
        for mask, expected in enumerate(row["x"]):
            self.assertEqual(audit.features(row["context"], row["readings"], mask), expected)
            for j in range(3):
                if not mask & (1 << j):
                    changed = row["readings"].copy()
                    changed[j] = (changed[j] + 1) % 4
                    self.assertEqual(audit.features(row["context"], changed, mask), expected)
        audit.verify(row)
        for mask, index in ((0, 12), (1, 25), (2, 31), (4, 31), (6, 31)):
            bad = failure()
            bad["x"][mask][index] = 1. - bad["x"][mask][index]
            with self.subTest(mask=mask, index=index), self.assertRaisesRegex(ValueError, "unpaid evidence"):
                audit.verify(bad)
        with self.assertRaisesRegex(ValueError, "missing evidence"):
            audit.verify(dict(row, x=row["x"][:-1]))

    def test_context_is_valid_before_indexing_or_training(self):
        row = failure()
        c = row["context"]
        audit.verify(dict(row, context=dict(c, state=[.7+1e-10, .2, .05, .05])))
        for change in (dict(initial=-4), dict(test=-2), dict(raw=4), dict(last_raw=True),
                       dict(original=[False, 1, 2, 3]), dict(original=[0, 1, 1, 3]),
                       dict(state=[.7, .2, .05, .06]), dict(state=[.7, .2, .05, .05, 0.]),
                       dict(state=[.7, .2, .11, -.01]), dict(state=[.7, .2, .05, float("nan")]),
                       dict(last_pass=1), dict(expired=0), dict(successes=True), dict(quality=None)):
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, "invalid"):
                audit.verify(dict(row, context=dict(c, **change)))

    def test_minimal_alternatives_and_experiment_receipt(self):
        # Mask 7 succeeds, but a smaller repair (1) suffices even though no
        # immediate subset does. The alternative joint repair 12 still counts.
        row = dict(failure(), fixes=(1 << 1) | (1 << 7) | (1 << 12), causes=13)
        for change in (dict(causes=1), dict(causes=12), dict(causes=15), dict(causes=True, fixes=2),
                       dict(fixes=row["fixes"] | 1), dict(fixes=0), dict(fixes=row["fixes"] | (1 << 16))):
            with self.subTest(change=change), self.assertRaises(ValueError):
                audit.verify(dict(row, **change))
        audit.verify(row)
        for change in (dict(readings=[2, 0, 3]), dict(readings=[2, 0, False]),
                       dict(context=dict(row["context"], emitted=1)),
                       dict(context=dict(row["context"], test=0), readings=[2, 0, 2])):
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, "wrong evidence"):
                audit.verify(dict(row, **change))

    @patch.object(audit.subprocess, "check_output")
    def test_whole_splits_and_failure_denominators(self, read):
        rows = block()
        for group, mode, sizes in ((rows[:17], "inquire-fit", dict(train=12, validation=3, calibration=2)),
                                   (rows[17:], "inquire-test", dict(test=3, shift=3))):
            read.return_value = stream(group)
            parts, meta = audit.population("fixture", 3, mode == "inquire-test", 1)
            read.assert_called_with(["fixture", mode, "3", "1"])
            self.assertEqual(meta, dict(seed=3, sha256=sha256(read.return_value).hexdigest(),
                                        worlds=sizes, failures=dict.fromkeys(sizes, 1)))
            self.assertEqual(parts, {r["split"]: [r] for r in group if not r["passed"]})

    @patch.object(audit.subprocess, "check_output")
    def test_reject_split_contamination_or_sampling_after_success(self, read):
        rows = block()
        ok = rows[1]
        for change in (dict(world=rows[2]["world"]), dict(world=ok["world"]+23),
                       dict(world=ok["world"]+(1 << 32)), dict(world=float(ok["world"])),
                       dict(split="validation"), dict(family="intermittent"),
                       dict(world=rows[18]["world"], split="test"), dict(passed=1), dict(readings=[])):
            read.return_value = stream([rows[0], dict(ok, **change), *rows[2:17]])
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, "contaminated|invalid|unnecessary"):
                audit.population("fixture", 3, False, 1)
        read.return_value = stream(rows[17:22])
        with self.assertRaisesRegex(ValueError, "incomplete"):
            audit.population("fixture", 3, True, 1)


if __name__ == "__main__":
    unittest.main()
