"""Hand-scored isolated receipts, post-receipt behavior and depleted accounts."""
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_metrics import modes
from test_blind_metrics import hot, stream
from test_horizon_metrics import annotate, mixed
from test_metrics import world
from test_revise_metrics import example
from trust_data import NAMES
from trust_metrics import TRACKERS, beliefs, exhaustion, matched, summarize, windows


def trial(rows, mismatches=()):
    for r in example(rows):
        r.update(expected=0, emitted=int(r["tick"] in mismatches))
        r["snapshot"]["trust"] = dict(p=r["snapshot"]["horizon"]["p"], flat=hot(0),
                                      cold=hot(2), temperature=1.)
    return rows


def evaluate(streams):
    weights = draws([s[0]["stream"] for s in streams])
    _, ramp = modes(streams, weights)
    return beliefs(streams, ramp, weights)


class TrustMetricsTests(unittest.TestCase):
    def test_equal_quota_pairs_by_stream_and_breaks_confidence_ties_by_time(self):
        # At k=2, trust misses one on the first stream, none on the second.
        # The other trackers miss none on the first and both on the second.
        trust = [[[.9, .1, 0], [.2, .8, 0], [.8, .2, 0]],
                 [[.7, .3, 0], [.2, .8, 0], [.9, .1, 0]]]
        other = [[[.9, .1, 0], [.3, .7, 0], [.8, .2, 0]],
                 [[.7, .3, 0], [.9, .1, 0], [.1, .9, 0]]]
        p = np.stack([trust]+[other]*(len(TRACKERS)-1), axis=2)
        truth = np.array([[0, 0, 0], [0, 1, 0]])
        weights = np.array([[2, 0], [0, 2]])
        result = matched(p, truth, weights, (2, 3))
        self.assertEqual(result[2]["selected"], 4)
        self.assertAlmostEqual(result[2]["policies"]["trust"]["error"], .25)
        self.assertAlmostEqual(result[2]["policies"]["trust"]["confidence"], .85)
        self.assertAlmostEqual(result[2]["policies"]["trust"]["gap"], .1)
        self.assertAlmostEqual(result[3]["policies"]["trust"]["error"], 1/6)
        for name in TRACKERS[1:]:
            pair = result[2]["paired"][name]
            self.assertAlmostEqual(pair["error"]["delta"], -.25)
            np.testing.assert_allclose(pair["error"]["ci95"], [-.9625, .4625])
            self.assertAlmostEqual(pair["gap"]["delta"], -.275)
        for k in (0, 4):
            with self.assertRaisesRegex(ValueError, "invalid confidence quota"):
                matched(p, truth, weights, (k,))

    def test_exact_tie_in_errors_remains_zero_in_every_paired_draw(self):
        right, wrong = [.9, .1, 0.], [.1, .9, 0.]
        trust = [[wrong]+[right]*89, [wrong]*2+[right]*88]
        other = [[right]*90, [wrong]*3+[right]*87]
        p = np.stack([trust]+[other]*(len(TRACKERS)-1), axis=2)
        result = matched(p, np.zeros((2, 90), dtype=int), draws([0, 1]), (90,))
        self.assertEqual(result[90]["paired"]["revise"]["error"], dict(delta=0., ci95=[0., 0.]))

    def test_windows_exclude_runs_edges_abrupt_tails_and_real_ramps(self):
        rows = trial(annotate(stream(1, (1, [1]*7), (2, [0., .25, .5, .75, 1.]))),
                     (0, 2, 5, 6, 10, 165, 168, 174, 179))
        truth = np.array([[0]*168+[1]*9+[2]*3])
        masks = windows([rows], truth)
        self.assertEqual(np.flatnonzero(masks["spike"]).tolist(), [1, 9, 164])
        self.assertEqual(int(masks["quiet"].sum()), 153)
        for k in ("abrupt", "abrupt_spike"):
            self.assertEqual(np.flatnonzero(masks[k]).tolist(), [167])
        rows[169]["emitted"] = 1
        self.assertFalse(windows([rows], truth)["abrupt_spike"].any())
        self.assertTrue(windows([rows], truth)["abrupt"].any())

    def test_compare_priors_on_each_side_of_the_receipt(self):
        rows = trial(annotate(stream(1, (1, [1]*12))), (10, 168))
        for t, p, temp in ((10, [.8, .1, .1], 1.), (11, [.1, .7, .2], 1.5),
                           (168, [.6, .3, .1], 1.5), (169, [.1, .9, 0.], 2.5)):
            rows[t]["snapshot"]["trust"].update(p=p, temperature=temp)
        result = evaluate([rows])["responses"]
        self.assertEqual(result["mean_temperature"], 182.5/180)
        spike, abrupt = result["spike"], result["abrupt"]
        self.assertIsNotNone(spike)
        self.assertIsNotNone(abrupt)
        self.assertIsNotNone(result["quiet"])
        self.assertEqual((spike["events"], spike["temperature"], spike["temperature_delta"]), (1, 1.5, .5))
        self.assertEqual((abrupt["events"], abrupt["temperature"], abrupt["temperature_delta"]), (1, 2.5, 1.))
        self.assertEqual(result["abrupt_spike"], abrupt)
        a, b = (s["policies"]["trust"] for s in (spike, abrupt))
        self.assertEqual((a["switch"], a["error"], a["abandon"], a["correct"]), (1., 1., 1., 0.))
        self.assertEqual((b["switch"], b["error"], b["abandon"], b["correct"]), (1., 0., 0., 1.))
        self.assertEqual((a["confidence"], b["confidence"]), (.7, .9))
        self.assertAlmostEqual(a["confidence_delta"], -.1)
        self.assertAlmostEqual(b["confidence_delta"], .3)
        self.assertEqual(spike["paired"]["flat"]["error"], dict(delta=1., ci95=[1., 1.]))
        self.assertEqual(result["abrupt_minus_spike"]["error"], dict(delta=-1., ci95=[-1., -1.]))
        self.assertEqual(result["abrupt_spike_minus_spike"]["temperature_delta"]["delta"], .5)
        self.assertAlmostEqual(result["spike_minus_quiet"]["confidence_delta"]["delta"], -.1)
        for temp in (float("nan"), float("inf"), 0., -1.):
            rows[4]["snapshot"]["trust"]["temperature"] = temp
            with self.subTest(temp=temp), self.assertRaisesRegex(ValueError, "invalid temperature"):
                evaluate([rows])

    def test_pair_whole_streams_with_different_event_counts(self):
        a = trial(annotate(stream(0)), (10,))
        b = trial(annotate(stream(4)), (10, 20))
        a[11]["snapshot"]["trust"].update(p=hot(1), temperature=2.)
        result = evaluate([a, b])["responses"]
        self.assertIsNotNone(result["spike"])
        self.assertIsNotNone(result["quiet"])
        self.assertEqual(result["spike"]["events"], 3)
        self.assertEqual(result["spike"]["paired"]["flat"]["switch"], dict(delta=1/3, ci95=[0., 1.]))
        self.assertEqual(result["spike_minus_quiet"]["temperature_delta"], dict(delta=1/3, ci95=[0., 1.]))
        self.assertIsNone(result["abrupt"])
        self.assertIsNone(result["abrupt_minus_spike"])
        for r in b:
            r["emitted"] = 0
        sparse = evaluate([a, b])["responses"]
        self.assertEqual(sparse["spike"]["policies"]["trust"]["switch"], 1.)
        self.assertIsNone(sparse["spike"]["paired"]["flat"]["switch"])
        self.assertIsNone(sparse["spike_minus_quiet"]["temperature_delta"])
        json.dumps(sparse, allow_nan=False)

    def test_first_unaffordable_failure_keeps_never_depleted_streams(self):
        streams = [trial(annotate(stream(i))) for i in (0, 4, 1)]
        for rows, t in zip(streams, (89, 90, 179), strict=True):
            for tick in (t, 179):
                run = {n: dict(before=20) for n in NAMES}
                if rows[0]["stream"] != 1:
                    run["trust"]["before"] = 19
                rows[tick].update(passed=False, runs=[dict(run, prices=[20, 65, 50])])
        result = exhaustion(streams, 0, draws([0, 4, 1]))
        self.assertEqual((result["streams"], result["censored_at"]), (3, 180))
        a = result["policies"]["trust"]
        self.assertEqual((a["first"], a["early"], a["ever"]), (359/3, 1/3, 2/3))
        self.assertEqual(result["policies"]["belief"]["first"], 180.)
        self.assertEqual(result["paired"]["belief"]["early"], dict(delta=1/3, ci95=[0., 2/3]))
        self.assertEqual(result["paired"]["belief"]["first"]["ci95"], [-182/3, -60.])

    def test_tracking_and_budget_controls_keep_their_own_forecasts_and_paths(self):
        streams = [trial(annotate(stream(0))), trial(mixed()), trial(annotate(stream(2)))]
        rows = streams[1]
        rows[0]["snapshot"]["trust"]["p"] = hot(1)
        result = evaluate([rows])
        tracked = result["tracking"]["all"]["policies"]
        self.assertEqual(tuple(tracked), ("trust", "flat", "cold", "raw", "revise", "switch"))
        self.assertEqual([s["error"] for s in tracked.values()], [n/180 for n in (1, 13, 170, 169, 0, 177)])
        self.assertEqual(result["calibration"]["policies"]["trust"]["brier"], 2/180)
        self.assertEqual(result["behavior"]["gradual"]["policies"]["trust"]["correct_count"], 2)
        self.assertEqual(result["timing"]["gradual"]["policies"]["trust"]["third"], 2.)
        for rows, tick in zip(streams, (89, 170, 90), strict=True):
            row = rows[tick]
            row.update(world(row["stream"]*180+tick, []), passed=False, runs=[], x=[[0]*32])
            for prices, limit in CONDITIONS.values():
                arms = {n: dict(path=[1], before=limit, confidence=.7, cause=2, prediction=2) for n in NAMES}
                arms["raw"].update(path=[], before=65)
                arms["cold"].update(path=[2])
                arms["eager"].update(path=[], before=19)
                row["runs"].append(dict(arms, prices=prices))
        streams[0][89]["runs"][0]["trust"].update(path=[0])
        streams[0][89]["runs"][1]["trust"].update(path=[2])
        report = summarize(streams)
        json.dumps(report, allow_nan=False)
        groups = report["groups"]
        self.assertEqual([groups[g]["costly"]["failures"] for g in ("all", "first", "late")], [3, 1, 2])
        self.assertEqual([groups["first"][k]["policies"]["trust"]["net"] for k in CONDITIONS], [1.8, .5, 3.88])
        all_paid = groups["all"]["costly"]
        self.assertAlmostEqual(all_paid["belief_minus_raw"]["net"]["delta"], 1.35)
        self.assertAlmostEqual(all_paid["belief_minus_cold"]["net"]["delta"], 2.85)
        self.assertEqual(all_paid["belief_minus_fixed"]["net"]["delta"], 0.)
        self.assertEqual(report["resources"]["costly"]["policies"]["trust"]["unhelpful_channels"], 1/3)
        self.assertEqual(report["exhaustion"]["costly"]["policies"]["eager"]["first"], 349/3)
        self.assertEqual(report["exhaustion"]["standard"]["policies"]["eager"]["first"], 180.)
        misses = report["opportunities"]["all"]["costly"]["policies"]
        self.assertEqual(tuple(misses), NAMES)
        self.assertEqual(misses["raw"]["missed_affordable_count"], 3)
        self.assertEqual(misses["eager"]["missed_affordable_count"], 0)
        self.assertEqual(report["tracking"]["ramp"]["ticks"], 6)
        self.assertEqual(report["mode"]["early_ticks"], 4)


if __name__ == "__main__":
    unittest.main()
