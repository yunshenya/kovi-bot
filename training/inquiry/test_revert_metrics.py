"""Hand-computed temporary decisions, reversals and spending-matched counterfactuals."""
from copy import deepcopy
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from revert_data import NAMES, QUOTA
from revert_metrics import fixed, purchases, summarize, windows
from test_blind_metrics import hot, stream
from test_horizon_metrics import annotate, mixed
from test_pivot_metrics import incident
from test_trust_metrics import trial


def events(names, ages):
    return [dict(snapshot=dict(revert=dict(event=name, age=age, gain=(i-1)/8)))
            for i, (name, age) in enumerate(zip(names.split(), ages, strict=True))]


def sequence(rows, start, n, slots=(5, 4, 6, 0)):
    purchases_to_date = dict.fromkeys(QUOTA, 0)
    for r in rows:
        r["passed"] = True
    for i, r in enumerate(rows[start:start+n]):
        paths = {k: [2] for k, slot in zip(QUOTA, slots, strict=True) if i < 84 and i % 7 == slot}
        incident(r, paths, NAMES)
        for run, (prices, limit) in zip(r["runs"], CONDITIONS.values(), strict=True):
            for k in QUOTA:
                cash = limit-purchases_to_date[k]*prices[2]
                run[k].update(before=cash, after=cash-int(k in paths)*prices[2])
        for k in paths:
            purchases_to_date[k] += 1
    return rows


class RevertMetricsTests(unittest.TestCase):
    def test_undo_effect_and_rest_keep_opening_mode_and_distinct_errors(self):
        rows = events("idle skip open undo rest rest open keep undo", [0, 0, 0, 1, 2, 3, 0, 1, 2])
        # First undo is right, but the following two ticks lose a correct
        # judgment and change one wrong judgment to another. Last trial censored.
        signal = np.array([[0, 2, 1, 2, 0, 0, 0, 1, 1]])
        truth = np.array([[1, 2, 1, 0, 1, 2, 1, 1, 2]])
        guesses = np.array([[[1, 1, 1, 0, 1], [0, 0, 0, 0, 2], [1, 1, 0, 0, 1],
                             [0, 1, 0, 0, 0], [0, 1, 0, 0, 0], [0, 1, 0, 0, 0],
                             [2, 2, 1, 0, 2], [2, 2, 2, 0, 2], [1, 2, 1, 0, 1]]])
        g = windows([rows], guesses, truth, signal, draws([0]))
        for k, field in [("gradual", "skip"), ("abrupt", "undo"), ("abrupt", "rest"),
                         ("stable", "undo"), ("stable", "versus_hold")]:
            self.assertIsNotNone(g[k][field])
        self.assertEqual(g["gradual"]["skip"]["mean_gain"], 0.)
        self.assertEqual(g["gradual"]["skip"]["corrected"], 1)
        self.assertIsNone(g["gradual"]["versus_hold"])
        self.assertEqual(g["abrupt"]["undo"]["accuracy_delta"], dict(delta=1., ci95=[1., 1.]))
        self.assertEqual(g["abrupt"]["rest"], dict(ticks=2, changes=2, corrected=0, abandoned=1,
                                                   both_wrong=1, accuracy_delta=dict(delta=-.5, ci95=[-.5]*2)))
        self.assertEqual(g["abrupt"]["versus_hold"]["ticks"], 4)
        self.assertEqual(g["stable"]["versus_hold"]["ticks"], 3)
        self.assertEqual(g["stable"]["undo"]["abandoned"], 1)
        self.assertIsNone(g["stable"]["rest"])
        self.assertEqual(g["all"]["versus_hold"], dict(ticks=7, changes=4, corrected=1, abandoned=2,
                                                       both_wrong=1, accuracy_delta=dict(delta=-1/7, ci95=[-1/7]*2)))
        self.assertEqual(g["all"]["versus_trust"]["changes"], 2)
        self.assertEqual(g["all"]["versus_trust"]["accuracy_delta"]["delta"], 0.)
        self.assertEqual(g["all"]["open"]["mean_gain"], 3/8)
        self.assertEqual(g["all"]["open"]["abandoned"], 1)

    def test_sparse_trials_preserve_stream_pairing(self):
        rows = [events("open undo", [0, 1]), events("open keep", [0, 1])]
        signal = np.array([[0, 1], [2, 2]])
        truth = np.array([[1, 0], [1, 1]])
        guesses = np.array([[[1, 1, 0, 0, 1], [0, 1, 0, 0, 0]], [[0, 0, 1, 0, 0], [0, 0, 1, 0, 0]]])
        weights = draws([0, 4])
        report = windows(rows, guesses, truth, signal, weights)
        self.assertIsNotNone(report["all"]["undo"])
        self.assertIsNone(report["all"]["undo"]["accuracy_delta"])
        self.assertEqual(report["all"]["versus_trust"]["accuracy_delta"], dict(delta=-.25, ci95=[-1., .5]))
        self.assertEqual(report["all"]["versus_hold"]["accuracy_delta"], dict(delta=.25, ci95=[0., .5]))
        for i, fields, what in [(0, dict(gain=float("nan")), "invalid"), (1, dict(age=4), "invalid"),
                                (0, dict(age=1), "invalid"), (1, dict(age=0), "unpaired"),
                                (0, dict(event="skip"), "unpaired")]:
            bad = deepcopy(rows)
            bad[0][i]["snapshot"]["revert"].update(fields)
            with self.assertRaisesRegex(ValueError, what):
                windows(bad, guesses, truth, signal, weights)
        expired = [events("open keep keep keep keep", [0, 1, 2, 3, 4])]
        with self.assertRaisesRegex(ValueError, "invalid"):
            windows(expired, np.zeros((1, 5, 5), int), np.zeros((1, 5), int), np.zeros((1, 5), int), draws([0]))

    def test_full_quota_scores_the_entire_stream_and_paired_timing(self):
        rows = sequence(stream(0), 85, 90)
        # Only the experiment at t=90 succeeds on all four later moves. It
        # misses the retry, whereas stopping hits it and one later move.
        rows[90]["branches"][4] = dict(actions=[0, 3, 2, 0, 2], hits=4)
        report = fixed([rows])
        self.assertEqual((report["complete"], report["matched"], report["unequal_streams"]), (1, 1, []))
        self.assertIsNone(report["matched_groups"])
        self.assertEqual(report["complete_groups"], report["groups"])
        a, b, total = (report["groups"][k]["costly"] for k in ("first", "late", "all"))
        self.assertEqual([v["failures"] for v in (a, b, total)], [5, 85, 90])
        self.assertEqual([v["policies"]["quota"]["probes"] for v in (a, b, total)], [0, 12, 12])
        self.assertEqual(total["policies"]["quota"]["spend"], 6.)
        self.assertEqual(total["policies"]["quota"]["purchased"], 12/90)
        self.assertEqual(total["policies"]["early"]["cost"], 6/90)
        self.assertEqual(total["policies"]["quota"]["net"], (78*2+11+4-6)/90)
        self.assertEqual(total["policies"]["quota"]["retry"], 89/90)
        self.assertEqual(total["policies"]["quota"]["future"], 82/360)
        for k in ("early", "quota_hold", "quota_old"):
            self.assertEqual(total["paired"][k]["cost"], dict(delta=0., ci95=[0.]*2))
            self.assertEqual(total["paired"][k]["net"], dict(delta=3/90, ci95=[3/90]*2))
            self.assertEqual(total["paired"][k]["retry"]["delta"], -1/90)
            self.assertEqual(total["paired"][k]["future"]["delta"], 4/360)
        self.assertEqual(a["paired"]["early"]["net"]["delta"], 1.5/5)
        self.assertEqual(b["paired"]["early"]["net"]["delta"], 1.5/85)
        self.assertEqual(b["paired"]["quota_old"]["net"]["delta"], 3/85)
        self.assertEqual(report["groups"]["late"]["standard"]["paired"]["early"]["net"]["delta"], 190/8500)
        self.assertEqual(report["groups"]["all"]["larger"], total)

    def test_incomplete_groups_do_not_disappear_or_cancel_unequal_debits(self):
        # Both streams are incomplete. One has an equal-spend final group,
        # while the other ends before three policies have bought their test.
        a = sequence(stream(4), 90, 6, (5, 4, 1, 0))
        b = sequence(stream(8), 90, 1)
        result = fixed([a, b])
        self.assertEqual((result["complete"], result["matched"], result["unequal_streams"]), (0, 1, [8]))
        self.assertIsNone(result["complete_groups"])
        self.assertIsNone(result["groups"]["first"])
        all_rows = result["groups"]["all"]["costly"]
        self.assertEqual(all_rows["failures"], 7)
        self.assertEqual(all_rows["paired"]["early"]["net"], dict(delta=1.5/7, ci95=[0., 1.5]))
        only = result["matched_groups"]["all"]["costly"]
        self.assertEqual((only["streams"], only["failures"]), (1, 6))
        self.assertEqual(only["paired"]["early"]["net"], dict(delta=0., ci95=[0.]*2))
        self.assertIsNone(fixed([b])["matched_groups"])
        c = sequence(stream(0), 0, 84)
        mixed_set = fixed([a, b, c])
        self.assertEqual(mixed_set["complete"], 1)
        self.assertIsNotNone(mixed_set["complete_groups"])
        self.assertEqual(mixed_set["complete_groups"]["all"]["costly"]["failures"], 84)
        self.assertEqual(mixed_set["matched_groups"]["all"]["costly"]["failures"], 90)

    def test_experiment_debit_boundary_and_early_control(self):
        rows = sequence(stream(0), 0, 7)[:7]
        self.assertEqual(purchases(rows).sum(axis=0).tolist(), [1]*4)
        for i, k, update, error in [(0, "early", dict(path=[]), "payment"), (1, "quota", dict(after=0), "payment"),
                                     (1, "quota", dict(before=100), "payment"),
                                     (1, "quota", dict(path=[2]), "timing"), (6, "quota_old", dict(path=[1]), "payment")]:
            sample = deepcopy(rows)
            sample[i]["runs"][0 if error == "payment" else 2][k].update(update)
            with self.assertRaisesRegex(ValueError, error):
                purchases(sample)
        sample = deepcopy(rows)
        sample[0]["runs"][1]["prices"] = [20, 65, 51]
        with self.assertRaisesRegex(ValueError, "quote"):
            purchases(sample)
        for slots in ((5, 6, 7, 0), (5, 4, 6, 1)):
            with self.assertRaisesRegex(ValueError, "block"):
                purchases(sequence(stream(1), 0, 7, slots)[:7])
        repeated = sequence(stream(0), 0, 6, (2, 1, 4, 0))[:6]
        for run, (prices, _) in zip(repeated[-1]["runs"], CONDITIONS.values(), strict=True):
            run["quota"].update(path=[2], after=run["quota"]["before"]-prices[2])
        with self.assertRaisesRegex(ValueError, "block"):
            purchases(repeated)
        sample = sequence(stream(0), 0, 85)[:85]
        for i in range(82, 85):
            for run, (prices, limit) in zip(sample[i]["runs"], CONDITIONS.values(), strict=True):
                cash = limit-11*prices[2]
                run["quota"].update(path=[2] if i == 84 else [], before=cash,
                                    after=cash-prices[2] if i == 84 else cash)
        with self.assertRaisesRegex(ValueError, "outside quota"):
            purchases(sample)

    def test_whole_report_separates_beliefs_dynamic_and_fixed_purchases(self):
        streams = [trial(annotate(stream(0))), trial(annotate(stream(2))), trial(mixed())]
        for rows in streams:
            for r in rows:
                s = r["snapshot"]
                p = s["trust"]["p"]
                s.update(revert=dict(p=p, hold=p, age=0, event="idle", gain=0.),
                         review=dict(p=hot(1)), pivot=dict(p=hot(2)))
            sequence(rows, 85, 84)
            rows[90]["runs"][0]["revert"]["path"] = [1]
            rows[90]["runs"][0]["hold"]["path"] = [0]
        for i, event in enumerate(("open", "undo", "rest", "rest")):
            s = streams[0][i]["snapshot"]
            s["revert"].update(p=hot(0 if i else 2), hold=hot(2), age=i, event=event, gain=-.1 if i else .2)
        report = summarize(streams)
        json.dumps(report, allow_nan=False)
        self.assertEqual(report["windows"]["stable"]["undo"]["corrected"], 1)
        policies = report["tracking"]["all"]["policies"]
        self.assertEqual(tuple(policies), ("revert", "hold", "trust", "review", "pivot"))
        self.assertEqual([p["error"] for p in policies.values()], [n/540 for n in (1, 4, 0, 537, 530)])
        self.assertEqual(report["tracking"]["steady"]["policies"]["hold"]["false_switch"], 1/358)
        self.assertAlmostEqual(report["quotas"][180]["policies"]["hold"]["error"], 4/540)
        self.assertAlmostEqual(report["calibration"]["policies"]["hold"]["brier"], 8/540)
        self.assertEqual(report["timing"]["gradual"]["policies"]["trust"]["third"], 2.)
        self.assertEqual(report["behavior"]["gradual"]["policies"]["trust"]["correct_count"], 2)
        pair = report["groups"]["late"]["costly"]["paired"]["hold"]["net"]
        self.assertAlmostEqual(pair["delta"], 1.55/79)
        self.assertAlmostEqual(report["resources"]["costly"]["policies"]["hold"]["spend"], .6/3)
        self.assertEqual(report["fixed"]["groups"]["all"]["costly"]["policies"]["quota"]["spend"], 18.)


if __name__ == "__main__":
    unittest.main()
