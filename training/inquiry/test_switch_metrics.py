"""Hand-scored common alarms and paired comparisons of changes in judgment."""
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_metrics import modes
from switch_data import NAMES
from switch_metrics import TRACKERS, beliefs, summarize, transitions
from test_blind_metrics import hot, stream
from test_horizon_metrics import annotate, mixed
from test_metrics import world


def fixture(rows):
    for r in rows:
        r["snapshot"]["switch"] = dict(p=hot(1), instant=hot(0), confirm=hot(2))
    return rows


class SwitchMetricsTests(unittest.TestCase):
    def test_alarm_conditions_on_previous_guess_at_current_truth(self):
        truth = np.array([[0]*4+[1]*7])
        # The initial alarm has no predecessor. Silence at ticks 3 and 7.
        signal = np.array([[2, 1, 2, 0, 1, 1, 2, 0, 2, 1, 2]])
        guess = np.repeat(truth[:, :, None], len(TRACKERS), axis=2)
        guess[0, :, 0] = [0, 1, 0, 0, 0, 2, 1, 1, 0, 1, 2]
        guess[0, :, 1] = [0, 0, 0, 1, 0, 1, 1, 1, 1, 1, 1]
        report = transitions(guess, truth, signal, draws([1]))
        self.assertEqual({k: v["pairs"] for k, v in report.items()},
                         dict(all=10, alarm=8, quiet=2, abrupt=4, gradual=4))
        alarm = report["alarm"]
        self.assertEqual(alarm["policies"]["switch"], dict(
            switch_count=7, hold_count=1, old_right_count=3, old_wrong_count=5,
            abandon_count=3, correct_count=3, stale_count=1, wrong_switch_count=1,
            eligible_count=6, reversal_count=2, switch=7/8, hold=1/8, abandon=1.,
            correct=3/5, stale=1/5, wrong_switch=1/5, reversal=2/6))
        self.assertEqual(report["abrupt"]["policies"]["switch"]["stale_count"], 1)
        self.assertEqual(report["gradual"]["policies"]["switch"]["correct_count"], 2)
        self.assertEqual(report["quiet"]["policies"]["switch"]["abandon"], 0.)
        # Neither instantaneous A -> B -> A straddling the true change counts.
        self.assertEqual(report["all"]["policies"]["instant"]["eligible_count"], 1)
        self.assertEqual(report["all"]["policies"]["instant"]["reversal_count"], 0)
        self.assertIsNone(alarm["policies"]["confirm"]["reversal"])
        self.assertIsNone(alarm["paired"]["confirm"]["reversal"])
        json.dumps(report, allow_nan=False)

    def test_recompute_policy_denominators_in_each_paired_draw(self):
        truth = np.zeros((2, 4), dtype=int)
        guess = np.repeat(truth[:, :, None], len(TRACKERS), axis=2)
        guess[:, :, 0] = [[0, 1, 0, 1], [0, 0, 0, 1]]
        guess[:, :, 1] = [[0, 1, 1, 1], [0, 1, 1, 0]]
        report = transitions(guess, truth, np.ones_like(truth), draws([1, 5]))
        alarm = report["alarm"]
        self.assertEqual(alarm["policies"]["switch"]["abandon"], 3/5)
        self.assertEqual(alarm["policies"]["instant"]["abandon"], 2/2)
        paired = alarm["paired"]["instant"]
        self.assertEqual(paired["abandon"], dict(delta=3/5-1, ci95=[1/3-1, 0.]))
        self.assertEqual(alarm["policies"]["switch"]["correct"], 1.)
        # A draw containing only stream 5 has no old mistakes for switch.
        self.assertIsNone(paired["correct"])
        self.assertIsNone(report["quiet"]["policies"]["instant"]["hold"])
        self.assertIsNone(report["quiet"]["paired"]["instant"]["switch"])
        json.dumps(report, allow_nan=False)

    def test_shared_signal_midpoint_and_executed_forecasts(self):
        rows = fixture(mixed())
        rows[165]["snapshot"]["tempo"]["p"] = hot(0)
        weights = draws([3])
        _, ramp = modes([rows], weights)
        tracking, behavior = beliefs([rows], ramp, weights)
        self.assertEqual(tuple(tracking["all"]["policies"]), ("switch", "instant", "confirm", "horizon", "tempo"))
        self.assertEqual([v["error"] for v in tracking["all"]["policies"].values()],
                         [177/180, 13/180, 170/180, 0., 169/180])
        self.assertEqual([v["error_count"] for v in tracking["ramp"]["policies"].values()], [4, 4, 4, 0, 3])
        self.assertEqual(tracking["gradual"]["policies"]["switch"]["delay"], 2.)
        self.assertEqual(tracking["abrupt"]["policies"]["instant"]["delay"], 8.)
        self.assertEqual(behavior["all"]["policies"]["horizon"]["correct_count"], 2)
        self.assertEqual(behavior["gradual"]["pairs"], 4)
        self.assertEqual(behavior["gradual"]["policies"]["horizon"]["correct_count"], 2)
        self.assertEqual(behavior["gradual"]["policies"]["switch"]["old_right_count"], 2)
        self.assertEqual(behavior["abrupt"]["pairs"], 4)
        for key in ("p", "instant", "confirm"):
            bad = fixture(mixed())
            bad[12]["snapshot"]["switch"][key] = [.5, .5, .5]
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, "invalid regime prediction"):
                beliefs([bad], ramp, weights)

    def test_two_halves_and_transfer_use_executed_accounts(self):
        streams = [fixture(annotate(stream(0))), fixture(mixed()), fixture(annotate(stream(2)))]
        for rows, tick in zip(streams, (89, 170, 90), strict=True):
            row = rows[tick]
            row.update(world(row["stream"]*180+tick, []), passed=False, runs=[], x=[[0]*32])
            for prices, limit in CONDITIONS.values():
                arms = {n: dict(path=[1], before=limit, confidence=.7, cause=2, prediction=2) for n in NAMES}
                arms["transfer"].update(path=[], before=65)
                arms["instant"].update(path=[], before=20)
                row["runs"].append(dict(arms, prices=prices))
        streams[0][89]["runs"][0]["switch"].update(path=[0])
        streams[0][89]["runs"][1]["switch"].update(path=[2])
        streams[2][90]["runs"][0]["instant"].update(before=19)
        report = summarize(streams)
        json.dumps(report, allow_nan=False)
        groups = report["groups"]
        self.assertEqual(groups["all"]["costly"]["failures"], 3)
        self.assertEqual(groups["first"]["costly"]["failures"], 1)
        self.assertEqual(groups["late"]["costly"]["failures"], 2)
        self.assertEqual([groups["first"][k]["policies"]["switch"]["net"] for k in CONDITIONS],
                         [1.8, .5, 3.88])
        self.assertEqual(groups["late"]["costly"]["policies"]["switch"]["net"], 3.35)
        contrast = groups["all"]["costly"]["transfer_minus_tempo"]
        self.assertAlmostEqual(contrast["net"]["delta"], -1.35)
        self.assertEqual(contrast["future"], dict(delta=-.5, ci95=[-.5, -.5]))
        self.assertAlmostEqual(groups["late"]["standard"]["transfer_minus_tempo"]["net"]["delta"], -1.88)
        self.assertEqual(groups["first"]["costly"]["unaffordable"]["policies"]["instant"]["empty"], 0.)
        self.assertEqual(groups["late"]["costly"]["unaffordable"]["policies"]["instant"]["empty"], .5)
        self.assertEqual(groups["late"]["costly"]["unaffordable"]["paired"]["instant"]["empty"],
                         dict(delta=-.5, ci95=[-.5, -.5]))
        self.assertEqual(report["resources"]["costly"]["policies"]["switch"]["unhelpful_channels"], 1/3)
        misses = report["opportunities"]["all"]["costly"]["policies"]
        self.assertEqual(tuple(misses), NAMES)
        self.assertEqual(misses["transfer"]["missed_affordable_count"], 3)
        self.assertEqual(misses["instant"]["missed_affordable_count"], 0)
        self.assertEqual(misses["instant"]["missed_any_count"], 3)
        self.assertEqual(report["tracking"]["ramp"]["ticks"], 6)
        self.assertEqual(report["mode"]["early_ticks"], 4)
        self.assertEqual(report["behavior"]["all"]["pairs"], 3*179)


if __name__ == "__main__":
    unittest.main()
