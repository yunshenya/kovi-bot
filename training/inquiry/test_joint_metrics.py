"""Hand-scored counterfactual forecasts, ordered paths and purchase times."""
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from joint_data import NAMES, QUOTA
from joint_metrics import changes, revisions, summarize, upcoming
from test_blind_metrics import hot, stream
from test_horizon_metrics import annotate, mixed
from test_pivot_metrics import incident
from test_trust_metrics import trial


def sequence(rows, start, n, slots=(3, 1, 3, 6, 5)):
    paid = dict.fromkeys(QUOTA, 0)
    for i, r in enumerate(rows[start:start+n]):
        paths = {k: [2] for k, slot in zip(QUOTA, slots, strict=True) if i < 84 and i % 7 == slot}
        incident(r, paths, NAMES)
        for run, (prices, limit) in zip(r["runs"], CONDITIONS.values(), strict=True):
            for k in QUOTA:
                cash = limit-paid[k]*prices[2]
                run[k].update(before=cash, after=cash-int(k in paths)*prices[2])
        for k in paths:
            paid[k] += 1
    return rows


class JointMetricsTests(unittest.TestCase):
    def test_upcoming_averages_soft_labels_and_censors_at_each_stream_end(self):
        def row(source, destination, mix, later, now):
            return dict(from_id=source, to_id=destination, mix=mix,
                        snapshot=dict(joint=dict(later=later, now=now)))

        # The later head is perfect on a. The now head misses once on a
        # but is perfect on b. Neither terminal prediction has a label.
        a = [row(2, 2, 1., [.5, 1/3, 1/6], [.5, 1/3, 1/6]),
             row(0, 0, 1., [1/6, 2/3, 1/6], [1/6, 2/3, 1/6]),
             row(1, 1, 1., [.25, .5, .25], [.25, .5, .25]),
             row(0, 2, .5, hot(1), hot(0)),
             row(1, 1, 1., hot(2), hot(2))]
        b = [row(0, 0, 1., hot(2), hot(0)) for _ in range(5)]
        weights = draws([0, 4])
        self.assertEqual(upcoming([a, b], weights), dict(ticks=8, later=1., now=.25,
                                                       later_minus_now=dict(delta=.75, ci95=[-.5, 2.])))
        for key, bad in (("now", [1., 0., .5]), ("later", [-1., 1., 1.]), ("later", [0., 0., float("nan")])):
            b[0]["snapshot"]["joint"].update(later=hot(2), now=hot(0))
            b[0]["snapshot"]["joint"][key] = bad
            with self.assertRaisesRegex(ValueError, "horizon prediction"):
                upcoming([a, b], weights)

    def test_revisions_use_same_tick_signal_and_distinguish_two_wrong_guesses(self):
        guess = np.array([[[0, 1, 2, 0], [2, 0, 0, 0], [1, 2, 2, 0]], [[0, 1, 1, 1]]*3])
        signal = np.array([[1, 1, 1], [2, 0, 2]])
        result = revisions(guess, np.zeros((2, 3), int), signal, draws([0, 4]))
        self.assertEqual(result["all"]["trust"], dict(ticks=6, changes=6, corrected=4, abandoned=1,
                                                       both_wrong=1, accuracy_delta=dict(delta=.5, ci95=[0., 1.])))
        self.assertEqual(result["all"]["revert"]["accuracy_delta"], dict(delta=1/6, ci95=[-2/3, 1.]))
        a = result["abrupt"]["detached"]
        self.assertEqual([a[k] for k in ("ticks", "corrected", "abandoned", "both_wrong")], [3, 1, 1, 1])
        self.assertIsNone(a["accuracy_delta"])
        self.assertEqual(result["stable"]["trust"]["corrected"], 1)
        self.assertEqual(result["gradual"]["revert"]["corrected"], 2)

    def test_paths_count_order_and_split_by_tick_and_quote(self):
        a = sequence(annotate(stream(0)), 89, 2)
        b = sequence(annotate(stream(4)), 90, 4)
        a[89]["runs"][0]["joint"]["path"] = [1, 0]
        a[89]["runs"][0]["blind"]["path"] = [0, 1]
        a[90]["runs"][1]["prior"]["path"] = [0]
        b[91]["runs"][0]["legacy"]["path"] = [2]
        result = changes([a, b], draws([0, 4]))
        g = result["all"]["costly"]
        self.assertEqual(g["blind"], dict(failures=6, changed=1, rate=dict(delta=1/6, ci95=[0., .5])))
        self.assertEqual(g["detached"], g["blind"])
        self.assertEqual(g["prior"], g["blind"])
        self.assertEqual(g["legacy"], dict(failures=6, changed=2, rate=dict(delta=1/3, ci95=[.25, .5])))
        self.assertEqual(result["first"]["costly"]["blind"], dict(failures=1, changed=1, rate=None))
        self.assertEqual(result["late"]["costly"]["blind"]["changed"], 0)
        self.assertEqual(result["late"]["larger"]["prior"]["rate"], dict(delta=.2, ci95=[0., 1.]))
        self.assertEqual(result["all"]["standard"]["legacy"]["changed"], 0)
        self.assertIsNone(result["blocks"]["previous"]["rate"])
        self.assertIsNone(result["complete_blocks"])

    def test_timing_excludes_truncated_blocks_and_caps_at_twelve(self):
        a = sequence(annotate(stream(0)), 0, 84)
        b = sequence(annotate(stream(4)), 12, 98, (4, 4, 4, 4, 4))
        c = sequence(annotate(stream(8)), 84, 13, (1, 2, 3, 4, 5))
        result = changes([a, b, c], draws([0, 4, 8]))
        complete = result["complete_blocks"]
        self.assertEqual(complete["previous"], dict(blocks=24, changed=12, earlier=12, later=0,
                                                    rate=dict(delta=.5, ci95=[0., 1.])))
        self.assertEqual(complete["slot_blind"], complete["previous"])
        self.assertEqual(complete["slot_prior"]["changed"], 0)
        self.assertEqual(complete["slot_detached"]["later"], 12)
        self.assertEqual(result["blocks"]["slot_detached"], dict(blocks=25, changed=13, earlier=1, later=12,
                                                                 rate=dict(delta=13/25, ci95=[0., 1.])))
        self.assertEqual(result["blocks"]["slot_prior"]["changed"], 1)
        with self.assertRaisesRegex(ValueError, "block"):
            changes([sequence(annotate(stream(0)), 0, 7, (1, 2, 3, 4, 7))], draws([0]))

    def test_whole_report_maps_joint_and_frozen_arms_without_an_early_policy(self):
        streams = [trial(annotate(stream(0))), trial(annotate(stream(2))), trial(mixed())]
        for rows, n in zip(streams, [84, 13, 11], strict=True):
            for r in rows:
                s = r["snapshot"]
                p = s["trust"]["p"]
                s.update(revert=dict(p=hot(2)), joint=dict(p=p, now=p, later=p, detached=hot(1)))
            sequence(rows, 85, n)
            rows[90]["runs"][0]["joint"]["path"] = [1]
            rows[90]["runs"][0]["prior"]["path"] = [0]
        streams[0][1]["snapshot"]["joint"].update(p=[.48, .52, 0.], now=[.6, .4, 0.], later=hot(1))
        streams[0][88]["branches"][4] = dict(actions=[0, 3, 2, 0, 2], hits=4)
        report = summarize(streams)
        json.dumps(report, allow_nan=False)
        self.assertEqual(report["upcoming"]["ticks"], 3*179)
        self.assertAlmostEqual(report["upcoming"]["later_minus_now"]["delta"], (2-2*.4**2)/(3*179))
        policies = report["tracking"]["all"]["policies"]
        self.assertEqual(tuple(policies), ("joint", "detached", "trust", "revert"))
        self.assertEqual([p["error"] for p in policies.values()], [n/540 for n in (1, 537, 0, 530)])
        self.assertEqual(report["tracking"]["steady"]["policies"]["joint"]["false_switch"], 2/358)
        self.assertEqual(report["revisions"]["stable"]["trust"]["abandoned"], 1)
        self.assertEqual(report["revisions"]["gradual"]["trust"]["ticks"], 4)
        self.assertEqual(report["timing"]["gradual"]["policies"]["trust"]["third"], 2.)
        self.assertAlmostEqual(report["quotas"][180]["policies"]["joint"]["error"], 1/540)
        self.assertAlmostEqual(report["calibration"]["policies"]["joint"]["brier"], 2*.52**2/540)
        self.assertEqual(report["changes"]["all"]["costly"]["prior"]["changed"], 3)
        pair = report["groups"]["late"]["costly"]["paired"]["prior"]["net"]
        self.assertAlmostEqual(pair["delta"], 3*1.55/93)
        self.assertAlmostEqual(report["groups"]["late"]["costly"]["prior_minus_blind"]["net"]["delta"], -.2*3/93)
        f = report["fixed"]
        self.assertEqual((f["streams"], f["complete"], f["matched"], f["unequal_streams"]), (3, 1, 1, [2, 3]))
        self.assertEqual(f["groups"]["all"]["costly"]["failures"], 108)
        self.assertEqual(f["matched_groups"], f["complete_groups"])
        full = f["complete_groups"]["all"]["costly"]
        self.assertEqual(tuple(full["paired"]), ("slot_detached", "slot_prior", "slot_blind", "previous"))
        self.assertEqual(full["paired"]["previous"]["net"], dict(delta=3/84, ci95=[3/84]*2))
        self.assertEqual(full["paired"]["previous"]["future"]["delta"], 4/336)
        self.assertEqual(full["paired"]["previous"]["retry"]["delta"], -1/84)
        self.assertEqual(full["paired"]["previous"]["cost"]["delta"], 0.)


if __name__ == "__main__":
    unittest.main()
