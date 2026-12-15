"""Causal histories and hand-scored calibration paths. No model files or lab output."""
import math
import unittest
from unittest.mock import patch

import torch

import drift_data as data
import drift_train as train
from test_audit import failure
from test_plan_train import gain, world
from train import Head


OBSERVER = dict(initial=[.5, .25, .125, .125], transition=torch.eye(4).tolist(),
                emission=[[.125, .625, .125, .125]] + [[.25, .125, .5, .125]]*3)


def timeline(stream, held=False, start=21, end=73):
    kind = ("steady", "sensor", "mapping", "mixed")[stream % 4]
    family = dict(sensor="jam", mapping="cycle" if held else "ring",
                  mixed="combined" if held else "fading_ring")
    rows = []
    for t in range(96):
        phase = kind if kind == "steady" or start <= t < end else "stable" if t < start else "return"
        wid = (19 << 32) | ((stream*96+t) << 14) | (int(held) << 13) | 5
        rows.append(dict(world=wid, stream=stream, tick=t, phase=phase, family=family.get(phase, "normal"),
                         expected=0, emitted=0, passed=True))
        if held:
            rows[-1]["prior"] = data.start(OBSERVER)
    rows[0].update(failure(), emitted=2)
    return rows


class StreamTests(unittest.TestCase):
    def test_schedule_uses_complete_ordered_streams_and_separate_device_ranges(self):
        for held in (False, True):
            for i in range(4):
                rows = timeline(i, held)
                data.validate(rows, 19, held, i)
                data.validate(timeline(i, held, 30, 62), 19, held, i)
                with self.assertRaisesRegex(ValueError, "contaminated"):
                    data.validate(rows, 19, not held, i)
                for delta in (dict(tick=32), dict(tick=31.), dict(stream=i+1), dict(stream=float(i)),
                              dict(world=rows[32]["world"]), dict(world=float(rows[31]["world"])),
                              dict(world=rows[31]["world"]+(1 << 32)), dict(phase="return"),
                              dict(family="ring" if held else "cycle")):
                    with self.subTest(i=i, delta=delta), self.assertRaises(ValueError):
                        data.validate(rows[:31]+[dict(rows[31], **delta)]+rows[32:], 19, held, i)
        for start, end in ((20, 62), (31, 62), (30, 61), (30, 74)):
            with self.assertRaisesRegex(ValueError, "change times"):
                data.validate(timeline(1, start=start, end=end), 19, False, 1)
        with self.assertRaisesRegex(ValueError, "truncated"):
            data.validate(timeline(2)[:-1], 19, False, 2)

    def test_receipt_must_match_action_and_must_not_buy_after_success(self):
        rows = timeline(1)
        for index, delta in [(0, dict(expected=1)), (0, dict(emitted=1)), (1, dict(expected=True)),
                             (1, dict(emitted=4)), (1, dict(passed=1)), (1, dict(x=[])), (1, dict(runs=[])),
                             (1, dict(readings=[])), (1, dict(prior={}))]:
            bad = rows.copy()
            bad[index] = dict(rows[index], **delta)
            with self.subTest(delta=delta), self.assertRaisesRegex(ValueError, "receipt|after success"):
                data.validate(bad, 19, False, 1)
        held = timeline(1, True)
        del held[1]["prior"]
        with self.assertRaisesRegex(ValueError, "after success"):
            data.validate(held, 19, True, 1)

    def test_learning_starts_and_ends_at_different_posterior_boundaries(self):
        state = data.start(OBSERVER)
        self.assertEqual(state["local"], [.75, .25])
        self.assertEqual(state["trust"], .5)
        for active, p, learns in ((False, .45, False), (False, .449, True),
                                  (True, .45, True), (True, .849, True), (True, .85, False)):
            before = dict(state, learning=active, local=[.5, .5])
            with patch.object(data, "step", return_value=[p, 1-p, 0., 0.]):
                after = data.update(OBSERVER, before, 2)
            self.assertEqual(after["learning"], learns)
            self.assertAlmostEqual(after["trust"], .75*p+.25*(1-p))
            for a, b in zip(after["local"], [.4, .6] if learns else [.75, .25], strict=True):
                self.assertAlmostEqual(a, b)


class TrainingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def test_history_precedes_its_own_receipt_and_resets_between_streams(self):
        # Four symbols in order. A failure with mismatch makes the first-state
        # odds 1:4. Success multiplies them by five, then failure halves them.
        rows = [dict(world(i+1), tick=i, passed=bool(v % 2), expected=0, emitted=v//2)
                for i, v in enumerate((2, 1, 0, 1, 2, 3))]
        self.assertEqual(list(map(data.symbol, rows)), [2, 1, 0, 1, 2, 3])
        histories = [[.5, .25, .125, .125, .75, .25], [5/9, 2/9, 1/9, 1/9, .68, .32],
                     [25/33, 4/33, 2/33, 2/33, .6352, .2048]]
        validation = train.augment([rows, rows[:1]], OBSERVER, False)
        self.assertEqual([r["causes"] for r in validation], [1, 3, 5, 1])
        self.assertEqual(validation[0], validation[-1])
        for r, source, history in zip(validation[:3], rows[::2], histories, strict=True):
            torch.testing.assert_close(torch.tensor(r["x"]), torch.tensor([x+history for x in source["x"]]))
        fitted = train.augment([rows], OBSERVER, True)
        self.assertEqual(fitted[::2], validation[:3])
        self.assertEqual(fitted[1], validation[0])
        for i, prior in ((3, histories[1][:4]), (5, histories[0][:4])):
            expected = [x+prior+[.75, .25] for x in rows[i-1]["x"]]
            torch.testing.assert_close(torch.tensor(fitted[i]["x"]), torch.tensor(expected))

    def test_split_keeps_entire_validation_streams_out_of_augmentation(self):
        streams = [[dict(world(), tick=0, expected=0, emitted=1, passed=False, causes=i//256+1)]
                   for i in range(320)]
        result = train.split(streams, OBSERVER)
        self.assertEqual([r["causes"] for r in result["train"]], [1]*512)
        self.assertEqual([r["causes"] for r in result["validation"]], [2]*64)
        with self.assertRaises(ValueError):
            train.split(streams[:-1], OBSERVER)

    def test_packed_layer_keeps_the_four_probabilities_and_two_local_inputs(self):
        net = Head(3, 38)
        with torch.no_grad():
            net.hidden.weight.copy_(torch.arange(32*38).reshape(32, 38))
        packed = train.packed(net)
        for i in range(32):
            self.assertEqual(packed["hidden"]["weight"][i], list(range(38*i, 38*i+32)))
            self.assertEqual(packed["history"][i], list(range(38*i+32, 38*i+38)))

    @patch.object(train, "temperature_for", return_value=2.)
    def test_calibration_prices_the_real_path_and_counts_a_failure_once(self, _):
        # First gain .06 plus option .03. Margins are .05, .08, negative, .07.
        # Experiment as second probe gains .15, so only the first two buy it.
        rows = []
        for i in range(120):
            row = world([1, 6, 1, 2][i % 4] if i < 80 else 15)
            row["branches"][1]["hits"] = 2
            peak = .825 if i < 100 else .625
            for j, x in enumerate(row["x"]):
                x[3:6] = [.06, 0., 0.] if j == 0 else [0., 0., .15]
                x[6] = 2*math.log(14*peak/(1-peak))
                x.extend([0.]*6)
            rows.append(row)

        def fit(batch):
            return train.calibrate(batch, gain, lambda x: torch.tensor([.03, -.8, 0.]),
                                   lambda x: x[..., 6:7]*x[..., 17:32])

        temp, reserve, cutoff, stats = fit(rows)
        self.assertEqual((temp, reserve, cutoff, stats["n"], stats["correct"]), (2., .05, .63, 100, 80))
        for k, value in stats["grid"].items():
            # Realized deltas -.14, -.03, 0, +.98. At .05 only the standard
            # purchase is removed. At .08 all purchases stop.
            self.assertAlmostEqual(value, ((.98-.03-.14) if k < 5 else .98-.03 if k < 8 else 0.)/4)
        self.assertEqual(fit(rows[:99])[2], 1.)
        rows[79]["causes"] = 15
        self.assertEqual(fit(rows)[2], 1.)


if __name__ == "__main__":
    unittest.main()
