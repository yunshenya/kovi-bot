"""Hand checks of dominance, confidence, censored recovery and frozen-wallet contrasts."""
import json
from math import log
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_metrics import modes
from revise_data import NAMES
from revise_metrics import beliefs, calibration, summarize
from test_blind_metrics import hot, stream
from test_horizon_metrics import annotate, mixed
from test_metrics import world
from test_switch_metrics import fixture


def example(rows):
    for r in fixture(rows):
        p = r["snapshot"]["horizon"]["p"]
        r["snapshot"]["revise"] = dict(p=p, raw=hot(2), blind=hot(1), hard=hot(0))
    rows[0]["snapshot"]["revise"].update(raw=hot(0), blind=hot(0), hard=hot(2))
    return rows


class ReviseMetricsTests(unittest.TestCase):
    def test_confidence_edges_and_true_class_log_score(self):
        truth = np.array([[0, 1, 0, 2, 2]])
        p = np.array([[[.8, .1, .1], [.8, .15, .05], [.79, .2, .01], [0., 1., 0.], [.2, .2, .6]]])
        report = calibration(p[:, :, None], truth, draws([0]), ("new",))
        self.assertEqual((report["ticks"], report["high_threshold"], report["log_floor"]), (5, .8, 1e-15))
        row = report["policies"]["new"]
        self.assertAlmostEqual(row["brier"], (.06+1.365+.0842+2+.24)/5)
        self.assertAlmostEqual(row["top_brier"], (.04+.64+.0441+1+.16)/5)
        self.assertAlmostEqual(row["nll"], -log(.8*.15*.79*1e-15*.6)/5)
        self.assertAlmostEqual(row["ece"], (.6+.21+1+.4)/5)
        self.assertEqual([b["count"] for b in row["bins"]], [0]*6+[1, 1, 2, 1])
        self.assertEqual([b["hits"] for b in row["bins"]], [0]*6+[1, 1, 1, 0])
        self.assertEqual(row["bins"][8], dict(count=2, hits=1, confidence_sum=1.6))
        self.assertEqual((row["high_count"], row["high_wrong_count"]), (3, 2))
        self.assertEqual((row["high"], row["high_wrong"], row["high_error"]), (3/5, 2/5, 2/3))

    def test_whole_stream_draws_pool_signed_gaps_and_empty_subsets(self):
        truth = np.zeros((2, 2), dtype=int)
        p = np.array([[[[.85, .1, .05], hot(0), [.6, .2, .2]]]*2,
                      [[[.1, .85, .05], hot(0), [.8, .1, .1]]]*2])
        report = calibration(p, truth, draws([1, 5]), ("new", "old", "sparse"))
        self.assertAlmostEqual(report["policies"]["new"]["ece"], .35)
        gap = report["paired"]["old"]["ece"]
        self.assertAlmostEqual(gap["delta"], .35)
        np.testing.assert_allclose(gap["ci95"], [.15, .85])
        self.assertEqual(report["paired"]["old"]["high_error"], dict(delta=.5, ci95=[0., 1.]))
        self.assertEqual(report["policies"]["sparse"]["high_error"], 0.)
        self.assertIsNone(report["paired"]["sparse"]["high_error"])
        json.dumps(report, allow_nan=False)
        p[1, :, 2] = [.7, .2, .1]
        empty = calibration(p, truth, draws([1, 5]), ("new", "old", "sparse"))
        self.assertIsNone(empty["policies"]["sparse"]["high_error"])
        self.assertEqual(empty["policies"]["sparse"]["high_wrong"], 0.)
        json.dumps(empty, allow_nan=False)

    def test_midpoint_and_first_hit_are_distinct_from_a_streak(self):
        rows = example(mixed())
        for t in (170, 172, 176):
            rows[t]["snapshot"]["revise"]["p"] = hot(1)
        weights = draws([3])
        _, ramp = modes([rows], weights)
        report = beliefs([rows], ramp, weights)
        tracked = report["tracking"]["all"]["policies"]
        self.assertEqual(tuple(tracked), ("revise", "raw", "blind", "hard", "switch", "instant", "horizon", "tempo"))
        self.assertEqual([v["error"] for v in tracked.values()],
                         [n/180 for n in (3, 169, 176, 14, 177, 13, 0, 170)])
        self.assertEqual(tracked["horizon"]["brier"], .875/180)
        self.assertEqual(report["calibration"]["policies"]["horizon"]["brier"], 0.)
        self.assertEqual(report["calibration"]["policies"]["revise"]["brier"], 6/180)
        self.assertEqual(report["behavior"]["gradual"]["policies"]["revise"]["stale_count"], 1)
        self.assertEqual(report["behavior"]["gradual"]["policies"]["horizon"]["correct_count"], 2)
        timing = report["timing"]
        self.assertEqual(timing["gradual"]["changes"], 1)
        self.assertEqual(timing["gradual"]["policies"]["revise"]["third"], 2.)
        abrupt = timing["abrupt"]["policies"]["revise"]
        self.assertEqual((abrupt["first"], abrupt["third"], abrupt["errors_after_first"]), (1., 5., 2.))
        self.assertEqual(timing["abrupt"]["paired"]["switch"]["first"], dict(delta=-7., ci95=[-7., -7.]))
        self.assertEqual(timing["abrupt"]["policies"]["switch"]["no_hit_count"], 1)
        self.assertEqual(timing["abrupt"]["policies"]["switch"]["no_streak_count"], 1)

    def test_censor_at_end_and_exclude_changes_without_a_midpoint(self):
        rows = example(annotate(stream(3, (1, [0., .5, 1.]), (2, [0., .1]))))
        weights = draws([3])
        _, ramp = modes([rows], weights)
        report = beliefs([rows], ramp, weights)
        self.assertIsNone(report["timing"]["abrupt"])
        gradual = report["timing"]["gradual"]
        self.assertEqual(gradual["changes"], 1)
        self.assertEqual(gradual["policies"]["revise"]["first"], 0.)
        self.assertEqual(gradual["policies"]["revise"]["third"], 2.)
        self.assertEqual(gradual["policies"]["revise"]["no_streak_count"], 1)
        self.assertEqual(gradual["policies"]["instant"]["no_hit_count"], 1)
        for key in ("p", "raw", "blind", "hard"):
            rows[2]["snapshot"]["revise"][key] = [.4, .4, .4]
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, "invalid regime prediction"):
                beliefs([rows], ramp, weights)
            rows[2]["snapshot"]["revise"][key] = hot(0)

    def test_frozen_budget_contrasts_and_end_to_end_paths(self):
        streams = [example(annotate(stream(0))), example(mixed()), example(annotate(stream(2)))]
        for rows, tick in zip(streams, (89, 170, 90), strict=True):
            row = rows[tick]
            row.update(world(row["stream"]*180+tick, []), passed=False, runs=[], x=[[0]*32])
            for prices, limit in CONDITIONS.values():
                arms = {n: dict(path=[1], before=limit, confidence=.7, cause=2, prediction=2) for n in NAMES}
                arms["switch"].update(path=[], before=65)
                arms["horizon"].update(path=[2])
                arms["instant"].update(path=[], before=19)
                row["runs"].append(dict(arms, prices=prices))
        streams[0][89]["runs"][0]["revise"].update(path=[0])
        streams[0][89]["runs"][1]["revise"].update(path=[2])
        report = summarize(streams)
        json.dumps(report, allow_nan=False)
        groups = report["groups"]
        self.assertEqual([groups[g]["costly"]["failures"] for g in ("all", "first", "late")], [3, 1, 2])
        self.assertEqual([groups["first"][k]["policies"]["revise"]["net"] for k in CONDITIONS],
                         [1.8, .5, 3.88])
        all_paid = groups["all"]["costly"]
        self.assertAlmostEqual(all_paid["fixed_minus_switch"]["net"]["delta"], 1.35)
        self.assertAlmostEqual(all_paid["fixed_minus_horizon"]["net"]["delta"], 2.85)
        self.assertEqual(all_paid["fixed_minus_switch"]["future"], dict(delta=.5, ci95=[.5, .5]))
        self.assertEqual(all_paid["unaffordable"]["policies"]["instant"]["empty_count"], 3)
        self.assertEqual(report["resources"]["costly"]["policies"]["revise"]["unhelpful_channels"], 1/3)
        misses = report["opportunities"]["all"]["costly"]["policies"]
        self.assertEqual(tuple(misses), NAMES)
        self.assertEqual(misses["switch"]["missed_affordable_count"], 3)
        self.assertEqual(misses["instant"]["missed_affordable_count"], 0)
        self.assertEqual(report["tracking"]["ramp"]["ticks"], 6)
        self.assertEqual(report["mode"]["early_ticks"], 4)
        self.assertEqual(report["behavior"]["all"]["pairs"], 3*179)


if __name__ == "__main__":
    unittest.main()
