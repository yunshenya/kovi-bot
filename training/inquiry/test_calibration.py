"""Exact cause sets, selective prediction and paired binary Brier comparisons."""
import json
import unittest

from calibration import summarize_trust, transitions


def prediction(world, truth, label, confidence, trust, accepted):
    return dict(world=world, truth=truth, prediction=label, confidence=confidence, trust=trust, accepted=accepted)


class TrustTests(unittest.TestCase):
    def test_exact_set_scoring_includes_unresolved_worlds(self):
        rows = [prediction(1, 1, 1, 0., .60, False), prediction(2, 3, 1, .80, .35, False),
                prediction(3, 15, 15, .85, .85, True), prediction(4, 4, 12, 1., .80, True),
                prediction(5, 6, 6, .90, .88, True)]
        result = summarize_trust(rows)
        json.dumps(result, allow_nan=False)
        self.assertEqual((result["worlds"], result["accepted"], result["unknown"], result["correct"]), (5, 3, 2, 2))
        self.assertEqual((result["coverage"], result["accepted_accuracy"]), (.6, 2/3))
        self.assertEqual((result["unknown_error_rate"], result["forced_accuracy"]), (.5, .6))
        raw, calibrated = result["raw"], result["calibrated"]
        self.assertAlmostEqual(raw["brier"], (1+.8**2+.15**2+1+.1**2)/5)
        self.assertAlmostEqual(calibrated["brier"], (.4**2+.35**2+.15**2+.8**2+.12**2)/5)
        self.assertAlmostEqual(raw["mean_confidence"], 3.55/5)
        self.assertAlmostEqual(calibrated["mean_confidence"], 3.48/5)
        # Confidence 1 shares the final bin with .90, so their residuals partially cancel.
        self.assertAlmostEqual(raw["ece"], (1+.65+.90)/5)
        self.assertAlmostEqual(calibrated["ece"], (.4+.35+.53)/5)
        self.assertEqual((raw["high_confidence"], raw["overconfident_errors"]), (4, 2))
        self.assertEqual((calibrated["high_confidence"], calibrated["overconfident_errors"]), (3, 1))
        self.assertEqual(calibrated["high_confidence_given_error"], .5)
        self.assertEqual([r["count"] for r in raw["risk_coverage"]], [2, 3, 4, 5])

    def test_fixed_coverage_ranks_ties_by_world_without_labels(self):
        rows = [prediction(4, 9, 9, .8, .8, True), prediction(1, 15, 14, .8, .3, False),
                prediction(3, 5, 5, .8, .8, False), prediction(2, 2, 3, .8, .3, True)]
        result = summarize_trust(rows)
        self.assertEqual(result, summarize_trust(reversed(rows)))
        self.assertEqual(result["accepted_accuracy"], .5)
        self.assertEqual(result["raw"]["equal_coverage_accuracy"], 0.)
        self.assertEqual(result["calibrated"]["equal_coverage_accuracy"], 1.)
        for arm, expected in [("raw", [1., 1., 2/3, .5]), ("calibrated", [0., 0., 1/3, .5])]:
            curve = result[arm]["risk_coverage"]
            self.assertEqual([r["risk"] for r in curve], expected)
            self.assertEqual([r["coverage"] for r in curve], [.25, .5, .75, 1.])

    def test_bootstrap_subtracts_within_world_before_resampling(self):
        rows = [prediction(1, 15, 15, .5, .75, True), prediction(2, 2, 2, .25, .5, False)]
        result = summarize_trust(rows)
        self.assertEqual(result["bootstrap"]["draws"], 1000)
        self.assertEqual(result["paired_brier"], dict(delta=-.25, ci95=[-.3125, -.1875]))

    def test_empty_subgroups_are_not_scored_as_zero(self):
        row = prediction(1, 3, 3, .8, .3, False)
        rejected = summarize_trust([row])
        self.assertIsNone(rejected["accepted_accuracy"])
        self.assertIsNone(rejected["raw"]["equal_coverage_accuracy"])
        self.assertIsNone(rejected["calibrated"]["high_confidence_given_error"])
        self.assertEqual(rejected["unknown_error_rate"], 0.)
        retained = summarize_trust([dict(row, accepted=True)])
        self.assertIsNone(retained["unknown_error_rate"])
        self.assertEqual(retained["calibrated"]["equal_coverage_accuracy"], 1.)

    def test_reject_bad_worlds_classes_probabilities_and_verdicts(self):
        row = prediction(1, 3, 2, .8, .3, False)
        for rows in ([], [row, row], [dict(row, world=-1)], [dict(row, truth=0)], [dict(row, truth=True)],
                     [dict(row, prediction=16)], [dict(row, confidence=float("nan"))], [dict(row, confidence=-.1)],
                     [dict(row, trust=1.01)], [dict(row, trust=False)], [dict(row, accepted=0)]):
            with self.subTest(rows=rows), self.assertRaises(ValueError):
                summarize_trust(rows)


class TransitionTests(unittest.TestCase):
    def test_each_world_counts_once_including_paid_but_unchanged_claims(self):
        # Both unchanged decisions and unchanged abstentions can incur costs.
        cases = [(6, 6, 6), (2, None, None), (1, 1, 1), (15, None, None),
                 (6, 2, None), (6, 6, None), (3, 1, None),
                 (15, None, 15), (2, None, 3), (1, None, 1),
                 (6, 3, 6), (6, 6, 1), (2, 6, 3), (12, 4, 12)]
        rows = (dict(world=i, truth=t, before=a, after=b, paid=i >= 2) for i, (t, a, b) in enumerate(cases))
        actual = transitions(rows)
        self.assertTrue(all(type(v) is int for v in actual.values()))
        self.assertEqual(actual, dict(worlds=14, paid=12, withdrawn=3, restored=3, revised=4,
                                      withdrawn_wrong=2, restored_correct=2, revised_before_correct=1,
                                      revised_after_correct=2))

    def test_unpaid_changes_and_invalid_claims_are_rejected(self):
        row = dict(world=1, truth=6, before=6, after=2, paid=True)
        for a, b in ((1, None), (None, 1), (6, 2)):
            with self.subTest(before=a, after=b), self.assertRaisesRegex(ValueError, "without new evidence"):
                transitions([dict(row, paid=False, before=a, after=b)])
        missing = {k: v for k, v in row.items() if k != "after"}
        for rows in ([row, row], [missing], [dict(row, world=True)], [dict(row, world=-1)],
                     [dict(row, truth=None)], [dict(row, truth=0)], [dict(row, truth=True)],
                     [dict(row, before=16)], [dict(row, before=False)], [dict(row, after=0)],
                     [dict(row, after=2.)], [dict(row, paid=1)]):
            with self.subTest(rows=rows), self.assertRaises(ValueError):
                transitions(rows)


if __name__ == "__main__":
    unittest.main()
