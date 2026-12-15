"""Hand-scored risk strata, conditional repairs, and factorial wallet comparisons."""
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from pivot_data import NAMES, RECHECK
from pivot_metrics import disagreements, interactions, review, selection, summarize
from test_blind_metrics import hot, stream
from test_horizon_metrics import annotate, mixed
from test_metrics import world
from test_trust_metrics import trial


def incident(r, paths, names=NAMES):
    r.update(world(r["stream"]*180+r["tick"], []), passed=False, runs=[], x=[[0]*32])
    for prices, limit in CONDITIONS.values():
        arms = {n: dict(path=paths.get(n, []), before=limit, confidence=.7, cause=2, prediction=2)
                for n in names}
        r["runs"].append(dict(arms, prices=prices))


class PivotMetricsTests(unittest.TestCase):
    def test_condition_on_same_device_errors_and_risk_threshold(self):
        # Trust is wrong on the first two, correct on the next three.
        # One wrong-to-wrong switch by fast must not count as a correction.
        guess = np.array([[[0, 1, 2, 0], [1, 1, 0, 0], [0, 1, 0, 1],
                           [1, 0, 0, 1], [1, 0, 1, 0], [0, 2, 1, 0]]])
        truth = np.array([[0, 1, 0, 0, 1, 0]])
        rows = [dict(snapshot=dict(pivot=dict(risk=r, blend=b)))
                for r, b in ((.25, .5), (.5, .75), (.75, 1.), (.4, .6), (.6, .8), (0., 0.))]
        weights = draws([3])
        report = selection([rows], guess, truth, weights)
        json.dumps(report, allow_nan=False)
        a, b = report["high"], report["low"]
        self.assertIsNotNone(a)
        self.assertIsNotNone(b)
        self.assertEqual(report["all"]["ticks"], 6)
        self.assertEqual((a["ticks"], a["trust_wrong"], a["trust_error"], a["risk"]), (5, 2, .4, .5))
        self.assertEqual(a["policies"]["pivot"], dict(correct_count=2, correct=1., abandon_count=1,
                                                       abandon=1/3, error_count=1, error=.2))
        self.assertEqual(a["policies"]["fast"]["correct"], .5)
        self.assertEqual(a["pivot_minus_fast"]["correct"], dict(delta=.5, ci95=[.5, .5]))
        self.assertEqual(a["pivot_minus_fast"]["error"], dict(delta=-.4, ci95=[-.4, -.4]))
        self.assertEqual(b["ticks"], 1)
        self.assertIsNone(b["policies"]["pivot"]["abandon"])
        self.assertIsNone(b["pivot_minus_fast"]["abandon"])
        self.assertEqual(b["pivot_minus_fast"]["correct"]["delta"], 1.)
        for name in ("risk", "blend"):
            for bad in (float("nan"), float("inf"), -.1, 1.1):
                rows[-1]["snapshot"]["pivot"][name] = bad
                with self.assertRaisesRegex(ValueError, "invalid selection scores"):
                    selection([rows], guess, truth, weights)
                rows[-1]["snapshot"]["pivot"][name] = 0.

    def test_sparse_condition_has_no_interval_if_a_draw_lacks_the_denominator(self):
        rows = [[dict(snapshot=dict(pivot=dict(risk=.9, blend=.9))) for _ in range(2)] for _ in range(2)]
        guess = np.array([[[1, 0, 1, 0], [0, 1, 1, 0]], [[1, 0, 0, 0], [1, 0, 0, 0]]])
        truth = np.zeros((2, 2), int)
        result = selection(rows, guess, truth, draws([0, 4]))
        self.assertIsNone(result["low"])
        self.assertIsNotNone(result["all"])
        self.assertEqual(result["high"], result["all"])
        a = result["all"]
        self.assertEqual(a["policies"]["pivot"]["correct"], .5)
        self.assertEqual(a["policies"]["pivot"]["abandon"], 1.)
        self.assertIsNone(a["pivot_minus_fast"]["correct"])
        self.assertIsNone(a["pivot_minus_fast"]["abandon"])
        self.assertEqual(a["pivot_minus_fast"]["error"], dict(delta=.5, ci95=[0., 1.]))

    def test_interaction_pairs_whole_streams_and_normalizes_by_failures(self):
        a, b = (annotate(stream(i)) for i in (0, 4))
        incident(a[89], dict(pivot=[1], correct=[0], allocate=[2]))
        for tick in (90, 179):
            incident(b[tick], dict(pivot=[2], correct=[1], belief=[0]))
        a[89]["runs"][1]["pivot"]["path"] = [1, 0]
        groups = {phase: {k: dict(failures=n) for k in CONDITIONS}
                  for phase, n in (("all", 3), ("first", 1), ("late", 2))}
        # At the high quote, +3.35 - 1.80 - .50 + 2.00 = +3.05.
        # Stream b reverses the sign twice. Only one stream has each half.
        weights = draws([0, 4])
        interactions(groups, [a, b], weights)
        result = groups["all"]["costly"]["interaction"]
        self.assertEqual(result["net"], dict(delta=-305/300, ci95=[-3.05, 3.05]))
        self.assertEqual(result["future"], dict(delta=-1/6, ci95=[-.5, .5]))
        self.assertIsNone(groups["first"]["costly"]["interaction"]["net"])
        self.assertIsNone(groups["late"]["standard"]["interaction"]["future"])
        self.assertEqual(groups["all"]["larger"]["interaction"]["net"]["delta"], -225/300)
        self.assertEqual(groups["all"]["standard"]["interaction"]["net"]["delta"], -302/300)
        for n in (0, 2):
            groups["first"]["costly"]["failures"] = n
            with self.assertRaisesRegex(ValueError, "mismatched interaction sample"):
                interactions(groups, [a, b], weights)

    def test_tracking_pricing_and_controls_stay_aligned(self):
        streams = [trial(annotate(stream(0))), trial(mixed()), trial(annotate(stream(2)))]
        for rows in streams:
            for r in rows:
                r["snapshot"]["pivot"] = dict(p=hot(0), fast=hot(2), risk=.1, blend=.1)
        streams[1][0]["snapshot"]["trust"]["p"] = hot(1)
        incident(streams[0][89], dict(pivot=[1], correct=[0], allocate=[2]))
        streams[0][89]["runs"][0]["fast"]["before"] = 19
        for rows in streams:
            incident(rows[120], dict(pivot=[0], correct=[0], allocate=[2], belief=[2]))
        report = summarize(streams)
        json.dumps(report, allow_nan=False)
        tracking = report["tracking"]["all"]["policies"]
        self.assertEqual(tuple(tracking), ("pivot", "fast", "trust", "revise"))
        self.assertEqual([v["error"] for v in tracking.values()], [v/540 for v in (13, 530, 1, 0)])
        self.assertEqual(report["quotas"][180]["policies"]["pivot"]["error"], 13/540)
        self.assertEqual(report["timing"]["gradual"]["policies"]["revise"]["third"], 2.)
        self.assertIsNotNone(report["selection"]["low"])
        self.assertEqual(report["selection"]["low"]["trust_wrong"], 1)
        self.assertEqual(report["tracking"]["ramp"]["ticks"], 6)
        self.assertEqual(report["calibration"]["policies"]["trust"]["brier"], 2/540)
        self.assertEqual(report["behavior"]["gradual"]["policies"]["trust"]["correct_count"], 2)
        self.assertEqual(report["exhaustion"]["costly"]["policies"]["fast"]["first"], 449/3)
        self.assertEqual(report["exhaustion"]["standard"]["policies"]["fast"]["first"], 180.)
        self.assertEqual(report["resources"]["costly"]["policies"]["pivot"]["spend"], 1.25/3)
        self.assertEqual(report["opportunities"]["all"]["costly"]["policies"]["trust"]["missed_any_count"], 4)
        groups = report["groups"]
        first = groups["first"]["costly"]
        self.assertIn("belief_minus_correct", first)
        self.assertAlmostEqual(first["belief_minus_correct"]["net"]["delta"], .2)
        self.assertAlmostEqual(first["belief_minus_allocate"]["net"]["delta"], 1.5)
        self.assertEqual(first["interaction"]["net"]["delta"], 3.05)
        self.assertEqual(groups["late"]["costly"]["interaction"]["future"]["delta"], 0.)
        self.assertEqual(groups["all"]["costly"]["interaction"]["net"]["delta"], 3.05/4)
        self.assertEqual(groups["all"]["standard"]["interaction"]["net"]["delta"], 3.02/4)


class ReviewMetricsTests(unittest.TestCase):
    def test_disagreements_include_rejected_and_wrong_to_wrong_proposals(self):
        # The first tick is unanimous. Accept four disagreements (two
        # corrections, one abandonment, one wrong-to-wrong), reject two.
        guess = np.array([[[0, 0, 0], [0, 0, 1], [1, 1, 2], [0, 0, 1],
                           [1, 1, 2], [1, 0, 1], [0, 2, 0]]])
        truth = np.array([[0, 0, 1, 1, 0, 0, 0]])
        rows = [dict(snapshot=dict(review=dict(advantage=v))) for v in (1., 0., .2, .1, .5, -.2, -.4)]
        weights = draws([0])
        stats = disagreements([rows], guess, truth, weights)
        total, kept, dropped = [stats[k] for k in ("all", "accepted", "rejected")]
        for group in (total, kept, dropped):
            self.assertIsNotNone(group)
        self.assertEqual([group["ticks"] for group in (total, kept, dropped)], [6, 4, 2])
        self.assertEqual((kept["share"], dropped["share"]), (4/6, 2/6))
        self.assertEqual((kept["trust_wrong"], kept["both_wrong"]), (3, 1))
        self.assertAlmostEqual(kept["advantage"], .2)
        self.assertAlmostEqual(dropped["advantage"], -.3)
        self.assertEqual(kept["pivot_gain"], .25)
        self.assertEqual(total["policies"]["review"]["correct"], .5)
        self.assertEqual(total["policies"]["review"]["abandon"], .5)
        self.assertEqual(dropped["policies"]["review"]["correct"], 0.)
        self.assertEqual(dropped["policies"]["pivot"]["correct"], 1.)
        self.assertEqual(dropped["review_minus_pivot"]["abandon"]["delta"], -1.)
        self.assertEqual(total["review_minus_trust"], dict(delta=-1/6, ci95=[-1/6, -1/6]))
        self.assertEqual(dropped["review_minus_trust"], dict(delta=0., ci95=[0., 0.]))
        self.assertTrue(all(v is None for v in disagreements([rows], guess*0, truth, weights).values()))
        guess[0, 1, 0] = 2
        with self.assertRaisesRegex(ValueError, "unexpected review decision"):
            disagreements([rows], guess, truth, weights)
        rows[0]["snapshot"]["review"]["advantage"] = float("nan")
        with self.assertRaisesRegex(ValueError, "invalid review advantage"):
            disagreements([rows], guess, truth, weights)

    def test_review_reuses_stream_pairing_and_its_own_wallet(self):
        streams = [trial(annotate(stream(i))) for i in (0, 4)]
        for rows in streams:
            for r in rows:
                r["snapshot"]["pivot"] = dict(p=hot(0), fast=hot(1), risk=.4, blend=.2)
                r["snapshot"]["review"] = dict(p=hot(0), advantage=-.2)
            for tick in (1, 90):
                incident(rows[tick], dict(review=[1], pivot=[0]), RECHECK)
        streams[0][0]["snapshot"]["trust"]["p"] = hot(1)
        streams[0][0]["snapshot"]["review"]["advantage"] = .3
        streams[0][1]["runs"][0]["allocate"]["before"] = 15
        streams[1][1]["snapshot"]["pivot"]["p"] = hot(2)
        streams[1][2]["snapshot"]["pivot"]["p"] = hot(2)
        result = review(streams)
        json.dumps(result, allow_nan=False)
        self.assertNotIn("selection", result)
        self.assertIn("disagreements", result)
        tracked = result["tracking"]["all"]["policies"]
        self.assertEqual(tuple(tracked), ("review", "pivot", "trust"))
        self.assertEqual([v["error"] for v in tracked.values()], [0., 2/360, 1/360])
        contrast = result["disagreements"]["all"]["review_minus_trust"]
        self.assertEqual(contrast, dict(delta=-1/3, ci95=[-1., 0.]))
        self.assertIsNone(result["disagreements"]["accepted"]["review_minus_trust"])
        self.assertEqual(result["quotas"][120]["policies"]["review"]["error"], 0.)
        costly = result["groups"]["all"]["costly"]
        self.assertEqual(list(costly["policies"]), [*RECHECK, "stop"])
        self.assertAlmostEqual(costly["paired"]["pivot"]["net"]["delta"], 1.55)
        self.assertEqual(result["exhaustion"]["costly"]["paired"]["allocate"]["early"]["delta"], -.5)


if __name__ == "__main__":
    unittest.main()
