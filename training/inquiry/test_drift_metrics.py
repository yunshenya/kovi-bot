"""Hand-scored receipts, purchased actions and entire-stream uncertainty."""
import unittest

import numpy as np

import drift_metrics as metrics
from test_metrics import world


def failure(wid, path, stream=1, correct=True, confidence=.75, accepted=True):
    r = world(wid, path)
    controls = {k: dict(path=[], prediction=1, cause=None, confidence=.3) for k in metrics.POLICIES}
    prediction = 2 if correct else 1
    controls["dynamic"] = dict(path=path, prediction=prediction, confidence=confidence,
                               cause=prediction if accepted else None)
    phase = ("steady", "sensor", "mapping", "mixed")[stream % 4]
    return dict(r, passed=False, phase=phase, stream=stream, runs=[{}, dict(controls, prices=r["prices"])])


class DriftMetricsTests(unittest.TestCase):
    def test_net_loss_and_missed_gain_use_all_seven_costed_branches(self):
        def score(path, prices):
            row = failure(7, path)
            row["runs"][1]["prices"] = prices
            return dict(zip(metrics.COLUMNS, metrics.score(row, 1)[0], strict=True))

        # Stop hits twice. At these prices both cross alone and observe+cross
        # tie it. Removing a cent from observation makes only the pair better.
        self.assertFalse(score([], [100, 200, 100])["missed"])
        self.assertTrue(score([], [99, 200, 100])["missed"])
        self.assertFalse(score([1], [100, 200, 100])["waste"])
        self.assertTrue(score([0], [2, 7, 21])["waste"])
        actual = score([2, 0], [2, 7, 21])
        self.assertEqual([actual[k] for k in metrics.COLUMNS[:7]], [2.77, 0, .75, .23, False, False, False])

    def test_rejected_predictions_and_incident_denominators(self):
        rows = [failure(i, [], correct=ok, confidence=p, accepted=p > .5)
                for i, (ok, p) in enumerate([(True, .7), (False, .2), (False, .55), (True, .95), (False, .86)])]
        rows.append(dict(passed=True, stream=1, phase="sensor"))
        report = metrics.summarize([rows], "sensor", 1)
        self.assertEqual(report["failures"], 5)
        p = report["policies"]["dynamic"]
        self.assertEqual((p["error"], p["claim_error"], p["coverage"]), (.6, .4, .8))
        self.assertAlmostEqual(p["brier"], (.3**2+.2**2+.55**2+.05**2+.86**2)/5)
        self.assertAlmostEqual(p["accepted_accuracy"], .5)
        self.assertAlmostEqual(p["half_accuracy"], 2/3)
        self.assertIsNone(report["policies"]["guarded"]["accepted_accuracy"])
        self.assertNotIn("error", report["policies"]["stop"])

    def test_paired_bootstrap_preserves_streams_even_without_failures(self):
        # Sensor stream 1 contributes +2.91 and -1.21 together or neither.
        # Stream 5 has zero failures. Mapping and mixed appear exactly once.
        streams = [[failure(0, [0, 1]), failure(1, [2]), dict(failure(9, [2]), phase="return")],
                   [dict(passed=True, stream=5, phase="sensor")],
                   [failure(2, [], 2)], [failure(3, [0], 3)]]
        weights = metrics.draws([1, 5, 2, 3])
        np.testing.assert_array_equal(weights[:, :2].sum(axis=1), 2)
        np.testing.assert_array_equal(weights[:, 2:], 1)
        result = metrics.summarize(streams, "changed", 1)
        self.assertEqual((result["streams"], result["failures"]), (4, 4))
        diff = result["paired"]["stop"]["net"]
        self.assertAlmostEqual(diff["delta"], (1.70-.02)/4)
        np.testing.assert_allclose(diff["ci95"], [-.02/2, (2*1.70-.02)/6])
        with self.assertRaisesRegex(ValueError, "repeated streams"):
            metrics.summarize([*streams, streams[1]], "changed", 1)
        with self.assertRaisesRegex(ValueError, "repeated failures"):
            metrics.summarize([[*streams[0], streams[0][0]]], "changed", 1)

    def test_prior_is_scored_on_first_receipts_including_successes(self):
        def event(i, phase, passed, p, learning):
            return dict(stream=i, phase=phase, passed=passed, prior=dict(trust=p, learning=learning))

        streams = [[event(1, "stable", True, .75, False), event(1, "sensor", False, .5, True),
                    event(1, "sensor", True, .75, False)], [event(5, "sensor", False, .25, False)],
                   [event(2, "mapping", True, .25, False)]]
        result = metrics.calibration(streams, "changed")
        self.assertEqual([result[k] for k in ("events", "passed", "learning", "trust", "reset")],
                         [4, .5, .25, .4375, .75])
        self.assertEqual(result["brier"], .9375/4)
        self.assertEqual(result["reset_brier"], 1.25/4)
        self.assertEqual(result["paired_brier"],
                         dict(delta=-.3125/4, ci95=[(-1+.5)/3, (-.625+.5)/5]))

    def test_onset_and_recovery_separate_censored_and_already_active_streams(self):
        def trace(active, returned):
            return [dict(phase=phase, prior=dict(learning=bool(v)))
                    for phase, states in (("sensor", active), ("return", returned)) for v in states]

        missed = trace([0, 0], [1, 0])
        streams = [missed, trace([1, 1], [0]), trace([0, 1], [1, 1]),
                   trace([0, 0, 1], [1, 0]), trace([0]*5+[1], [1]*4+[0])]
        self.assertEqual(metrics.detection(streams, "sensor"),
                         dict(already_learning=1, missed=1, detected=3, median_delay=2,
                              already_restored=1, stuck=1, recovered=2, median_recovery=2.5))
        empty = metrics.detection([missed], "sensor")
        self.assertIsNone(empty["median_delay"])
        self.assertIsNone(empty["median_recovery"])


if __name__ == "__main__":
    unittest.main()
