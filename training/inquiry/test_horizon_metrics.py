"""Hand-scored warnings, truncated pre-midpoint windows and matched account controls."""
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_data import NAMES
from horizon_metrics import modes, summarize, tracking
from test_blind_metrics import hot, stream
from test_metrics import world


def annotate(rows):
    for r in rows:
        r["passed"] = True
        r["snapshot"] = dict(horizon=dict(mode=hot(0), p=r["snapshot"]["adaptive"], fixed=hot(1), rate=.25),
                             tempo=dict(mode=hot(0), p=hot(2), fixed=hot(0), rate=.125))
    return rows


def mixed():
    rows = annotate(stream(3, (1, [0., .25, .5, .75, 1.]), (2, [1.]*8), (0, [0., .25])))
    for t, guess in enumerate([0, 2, 2, 0, 2, 2, 1, 1, 1, 0, 1], 165):
        rows[t]["snapshot"]["horizon"].update(mode=hot(guess), rate=.75 if t >= 170 else .5)
    for t in (165, 178, 179):
        rows[t]["snapshot"]["tempo"]["mode"] = hot(2)
    return rows


class HorizonMetricsTests(unittest.TestCase):
    def test_onset_stops_before_midpoint_and_censors_last_window(self):
        rows = mixed()
        report, ramp = modes([rows], draws([3]))
        h, t = (report["policies"][name] for name in ("horizon", "tempo"))
        self.assertEqual(report["order"], ("stable", "abrupt", "gradual"))
        self.assertEqual((report["early_ticks"], report["segments"]), (4, 2))
        self.assertEqual(np.flatnonzero(ramp).tolist(), [165, 166, 167, 168, 178, 179])
        self.assertEqual(h["confusion"], [[167, 0, 1], [1, 4, 1], [4, 0, 2]])
        self.assertEqual((h["early_recall"], h["detected"], h["early_detection"]), (.25, 1, .5))
        self.assertEqual(h["early_delay"], (1+2)/2)
        self.assertEqual((t["early_recall"], t["detected"], t["early_delay"]), (.75, 2, 0))
        self.assertEqual(h["accuracy"], 173/180)
        self.assertEqual(h["brier"], 14/180)
        self.assertEqual(h["precision"], 2/4)
        self.assertEqual(h["false_alarm"], 2/174)
        self.assertEqual(h["macro_recall"], (167/168+4/6+2/6)/3)
        self.assertEqual(h["gradual_recall"], 2/6)
        self.assertEqual(h["gradual_rate"], (4*.5+2*.25)/6)
        self.assertEqual(h["abrupt_rate"], .75)
        self.assertEqual(report["paired"]["tempo"]["early_delay"], dict(delta=1.5, ci95=[1.5]*2))
        # Soft probabilities change Brier without changing a single warning.
        rows[166]["snapshot"]["horizon"]["mode"] = [.25, 0., .75]
        self.assertEqual(modes([rows], draws([3]))[0]["policies"]["horizon"]["brier"], 14.125/180)
        # Alarms exactly at the midpoint and on the settled tail are too late.
        rows[166]["snapshot"]["horizon"]["mode"] = hot(0)
        misses = modes([rows], draws([3]))[0]["policies"]["horizon"]
        self.assertEqual((misses["detected"], misses["early_delay"]), (0, 2.))

    def test_stream_draws_recompute_precision_and_segment_denominators(self):
        second = annotate(stream(7, (1, [1.]*6), (2, [0., .2, .3, .5, .8, 1.])))
        for t in (174, 175, 179):
            second[t]["snapshot"]["horizon"]["mode"] = hot(2)
        second[177]["snapshot"]["tempo"]["mode"] = hot(2)
        report, _ = modes([mixed(), second], draws([3, 7]))
        h = report["policies"]["horizon"]
        self.assertEqual((h["precision"], h["early_recall"], h["early_detection"]), (4/7, 3/7, 2/3))
        paired = report["paired"]["tempo"]
        self.assertEqual(paired["early_delay"], dict(delta=0., ci95=[-3., 1.5]))
        self.assertEqual(paired["early_detection"]["ci95"], [-.5, 1.])
        self.assertEqual(paired["early_recall"], dict(delta=0., ci95=[-.5, 2/3]))
        np.testing.assert_allclose(paired["precision"]["ci95"], [-.5, -1/3])
        self.assertAlmostEqual(paired["precision"]["delta"], -3/7)

    def test_undefined_rates_and_invalid_forecasts(self):
        rows = annotate(stream(0))
        report, _ = modes([rows], draws([0]))
        json.dumps(report, allow_nan=False)
        self.assertEqual(report["early_ticks"], 0)
        for item in ("early_detection", "early_recall", "early_delay", "gradual_recall", "precision"):
            self.assertIsNone(report["policies"]["horizon"][item])
            self.assertIsNone(report["paired"]["tempo"][item])
        self.assertEqual(report["policies"]["horizon"]["false_alarm"], 0.)
        for key, bad in (("mode", [1, 1, 0]), ("mode", [-1, 1, 1]), ("rate", -.01),
                         ("rate", 1.01), ("rate", float("nan"))):
            example = mixed()
            example[4]["snapshot"]["tempo"][key] = bad
            with self.subTest(key=key, bad=bad), self.assertRaisesRegex(ValueError, "invalid"):
                modes([example], draws([3]))

    def test_fixed_changes_the_new_prior_and_not_the_legacy_one(self):
        rows = mixed()
        weights = draws([3])
        _, ramp = modes([rows], weights)
        comparison = tracking([rows], ramp, weights)
        self.assertEqual((comparison["gradual"]["ticks"], comparison["ramp"]["ticks"]), (7, 6))
        errors = comparison["ramp"]["policies"]
        self.assertEqual(tuple(errors), ("horizon", "fixed", "tempo"))
        self.assertEqual([p["error_count"] for p in errors.values()], [0, 4, 4])
        self.assertEqual(comparison["all"]["policies"]["fixed"]["error"], 177/180)
        self.assertEqual(comparison["all"]["policies"]["tempo"]["error"], 170/180)
        self.assertEqual(comparison["gradual"]["policies"]["fixed"]["delay"], 2.)
        self.assertEqual(comparison["abrupt"]["policies"]["fixed"]["delay"], 8.)
        self.assertEqual(comparison["abrupt"]["policies"]["tempo"]["delay"], 2.)
        self.assertEqual(comparison["gradual"]["paired"]["tempo"]["delay"]["delta"], -1.)
        self.assertIn("mode", rows[0]["snapshot"]["horizon"])

    def test_first_and_late_decisions_keep_separate_wallets_and_counterfactuals(self):
        streams = [annotate(stream(0)), mixed(), annotate(stream(2))]
        for rows, tick in zip(streams, [89, 170, 90], strict=True):
            row = rows[tick]
            row.update(world(row["stream"]*180+tick, []), passed=False, runs=[], x=[[0]*32])
            for prices, limit in CONDITIONS.values():
                arms = {n: dict(path=[1], before=limit, confidence=.7, cause=2, prediction=2) for n in NAMES}
                arms["tempo"].update(path=[], before=20)
                arms["flat"].update(path=[], before=65)
                row["runs"].append(dict(arms, prices=prices))
        streams[0][89]["runs"][0]["horizon"].update(path=[0])
        report = summarize(streams)
        json.dumps(report, allow_nan=False)
        groups = report["groups"]
        self.assertEqual(groups["first"]["costly"]["failures"], 1)
        self.assertEqual(groups["late"]["costly"]["failures"], 2)
        self.assertEqual(groups["first"]["costly"]["policies"]["horizon"]["net"], 1.8)
        self.assertEqual(groups["late"]["costly"]["policies"]["horizon"]["net"], 3.35)
        self.assertEqual(report["resources"]["costly"]["policies"]["horizon"]["unhelpful_channels"], 1/3)
        all_misses = report["opportunities"]["all"]["costly"]["policies"]
        self.assertEqual(tuple(all_misses), NAMES)
        self.assertEqual(all_misses["flat"]["missed_affordable_count"], 3)
        self.assertEqual(all_misses["tempo"]["missed_affordable_count"], 0)
        self.assertEqual(all_misses["tempo"]["missed_any_count"], 3)
        self.assertEqual(report["tracking"]["ramp"]["ticks"], 6)
        self.assertEqual(report["mode"]["early_ticks"], 4)


if __name__ == "__main__":
    unittest.main()
