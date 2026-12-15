"""Controlled sequential decisions with hand-computable scores."""
from copy import deepcopy
import json
import unittest

from metrics import summarize


def decision(action, correct=3, review=0, initial=None):
    return dict(initial=action if initial is None else initial, action=action,
                confidence=.75, state=[1., 0., 0., 0.], review=review, passed=action == correct)


def world(i, adaptive=3, bayes=3):
    return dict(world=i, split="test", family="stable", targets=[0]*16, maps=[[2, 3, 1, 0] for _ in range(16)],
                policies={k: [decision(a) for _ in range(16)]
                          for k, a in (("adaptive", adaptive), ("bayes", bayes))})


class MetricsTests(unittest.TestCase):
    def test_tracker_is_paired_against_each_original_policy(self):
        row = world(6, adaptive=2, bayes=3)
        row["policies"].update(tracker=[decision(3, review=1)]*16,
                               fixed_mix=[decision(2, review=1)]*16,
                               sensor=[decision(2)]*16)
        paired = summarize([row])["tracker_minus"]
        self.assertAlmostEqual(paired["adaptive"]["net"]["delta"], .92)
        self.assertAlmostEqual(paired["bayes"]["net"]["delta"], -.08)
        self.assertEqual(paired["fixed_mix"]["net"]["ci95"], [1., 1.])

    def test_charge_every_review_and_score_the_committed_forecast(self):
        row = world(8)
        trace = row["policies"]["adaptive"]
        trace[:4] = [decision(3, initial=2, review=1), decision(2, initial=3, review=2),
                     decision(2), decision(3, review=5)]
        trace[2]["state"] = [.1, .9, 0., 0.]
        trace[0]["confidence"] = 1.
        report = summarize([row])
        json.dumps(report, allow_nan=False)
        scores = report["policies"]["adaptive"]
        self.assertEqual(scores["completion"], 14/16)
        self.assertAlmostEqual(scores["net"], (14-.08*3)/16)
        self.assertEqual(scores["initial_accuracy"], 14/16)
        self.assertAlmostEqual(scores["initial_brier"], (14*.25**2 + 1 + .75**2)/16)
        self.assertEqual(scores["state_accuracy"], 15/16)
        self.assertAlmostEqual(scores["state_brier"], 2*.9**2/16)
        self.assertEqual((scores["review_rate"], scores["sense_rate"], scores["test_rate"]), (3/16, 1/16, 2/16))
        self.assertEqual((scores["corrected"], scores["spoiled"]), (1, 1))
        self.assertEqual(scores["failure_examples"], [8])
        self.assertIsNone(scores["recovery"]["immediate"])
        self.assertIsNone(scores["recovery"]["mean_wait_recovered"])
        self.assertAlmostEqual(report["paired"]["bayes"]["net"]["delta"], (-2-.08*3)/16)

    def test_pair_whole_worlds_and_keep_cost_only_wins(self):
        a, b = world(5, 3, 2), world(3, 2, 3)
        a["family"] = "burst"
        for row in (a, b):
            row["policies"]["costly"] = [dict(d, review=1) for d in row["policies"]["adaptive"]]
        report = summarize([a, b])
        self.assertEqual(report, summarize([b, a]))
        self.assertEqual((report["worlds"], report["steps"]), (2, 32))
        self.assertEqual(report["families"]["burst"]["policies"]["adaptive"]["net"], 1.)
        diff = report["paired"]["bayes"]
        self.assertEqual(diff["completion"]["ci95"], [-1., 1.])
        self.assertEqual((diff["win_examples"], diff["loss_examples"]), ([5], [3]))
        costly = report["paired"]["costly"]
        self.assertEqual(costly["completion"]["ci95"], [0., 0.])
        self.assertEqual(costly["net"]["ci95"], [.08, .08])
        self.assertEqual((costly["wins"], costly["losses"]), (2, 0))

    def test_recovery_stops_at_next_change_or_horizon(self):
        row = world(1)
        row["targets"] = [0]*2 + [1]*4 + [2]*10
        row["maps"][5] = row["maps"][15] = [3, 2, 0, 1]
        for t, (mapping, target) in enumerate(zip(row["maps"], row["targets"], strict=True)):
            correct = mapping.index(target)
            for trace in row["policies"].values():
                trace[t] = decision(correct if t in (4, 6) else (correct+1)%4, correct)
        # Changes at 2, 5, 6 (both), 15. The success at 6 cannot also resolve 5.
        recovery = summarize([row])["policies"]["adaptive"]["recovery"]
        self.assertEqual(recovery, dict(changes=4, immediate=.25, recovered=2,
                                        unrecovered=2, mean_wait_recovered=1.))

    def test_reject_bad_verdict_probabilities_and_pairing(self):
        ref = world(0)
        for change in (dict(passed=False), dict(passed=1), dict(initial=3.), dict(action=4),
                       dict(review=6), dict(initial=1), dict(confidence=float("nan")),
                       dict(state=[1., .1, 0., 0.])):
            row = deepcopy(ref)
            row["policies"]["bayes"][15].update(change)
            with self.subTest(change=change), self.assertRaises(ValueError):
                summarize([row])
        missing = world(1)
        missing["policies"]["adaptive"].pop()
        duplicate_lamp = world(2)
        duplicate_lamp["maps"][0] = [2, 2, 1, 0]
        for other in (ref, missing, duplicate_lamp, dict(world(3), split="shift"),
                      dict(world(4), policies={"bayes": []})):
            with self.assertRaises(ValueError):
                summarize([ref, other])


if __name__ == "__main__":
    unittest.main()
