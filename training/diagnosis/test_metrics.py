"""Hand-calculated diagnostic, behavioral and cost contrasts."""
import json
import unittest

from metrics import summarize


def world(i, cause=1, predicted=1, choice=1):
    return dict(world=i, split="test", family="normal", passed=cause == 0, causes=cause,
                minimal=[cause] if cause else [], prob=[.2, .4, .6, .8], prediction=predicted,
                policies=dict(learned=choice, keep=0, mirror=choice),
                branches=[dict(hits=h, cost=c) for h, c in [(2, 16), (4, 8), (1, 32), (2, 0), (0, 0)]])


class DiagnosisMetricsTests(unittest.TestCase):
    def test_retry_uses_its_own_decision_and_one_step(self):
        row = world(3)
        row["retry_plan"] = dict(policies=dict(learned=2, keep=0))
        row["retry"] = [dict(hits=int(i == 2), cost=8 if i in (2, 3) else 0) for i in range(5)]
        score = summarize([row], retry=True)["failed"]["policies"]
        self.assertEqual(score["learned"], dict(completion=1., net=.92))
        self.assertEqual(score["keep"], dict(completion=0., net=0.))
        for invalid in (dict(hits=2, cost=8), dict(hits=1, cost=16)):
            row["retry"][2] = invalid
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                summarize([row], retry=True)

    def test_failure_denominator_and_future_costs(self):
        passed = world(2, 0, 0, 0)
        passed["branches"][0] = dict(hits=4, cost=0)
        report = summarize([world(1), passed])
        json.dumps(report, allow_nan=False)
        self.assertEqual(report["failed"]["worlds"], 1)
        self.assertEqual(report["all"]["worlds"], 2)
        self.assertEqual(report["failed"]["policies"]["learned"], dict(completion=1., net=.98))
        self.assertEqual(report["all"]["policies"]["keep"], dict(completion=.75, net=.73))
        self.assertAlmostEqual(report["failed"]["paired"]["keep"]["net"]["delta"], .52)
        self.assertAlmostEqual(report["all"]["paired"]["keep"]["net"]["delta"], .26)
        self.assertIsNone(summarize([passed])["failed"])

    def test_pair_complete_worlds_including_cost_only_improvements(self):
        rows = [world(3, choice=3), world(2, choice=2), world(1)]
        rows[1]["family"] = "jam"
        report = summarize(rows)
        self.assertEqual(report, summarize(rows[::-1]))
        diff = report["failed"]["paired"]["keep"]
        self.assertEqual(diff["completion"]["ci95"], [-.25, .5])
        self.assertEqual((diff["improved"], diff["harmed"]), (2, 1))
        self.assertEqual((diff["improvement_examples"], diff["harm_examples"]), ([1, 3], [2]))
        self.assertEqual(report["failed"]["paired"]["mirror"]["net"]["ci95"], [0., 0.])
        self.assertEqual(report["families"]["jam"]["net"]["learned"], .17)
        self.assertEqual(report["families"]["normal"]["choices"]["audit"], 1)

    def test_overlapping_causes_unknown_and_multiple_predictions(self):
        rows = [world(1, 1, 0), world(2, 2, 3), world(3, 4, 4), world(4, 8, 8), world(5, 3, 1, 4)]
        rows[4]["minimal"] = [1, 2]
        report = summarize(rows)
        d = report["diagnosis"]
        self.assertEqual((d["exact"], d["multiple_exact"]), (.4, 0.))
        self.assertEqual((d["multiple_worlds"], d["alternative_repairs"]), (1, 1))
        self.assertAlmostEqual(d["macro_f1"], (.5 + 2/3 + 1 + 1)/4)
        sensor = d["per_cause"]["sensor"]
        self.assertEqual((sensor["support"], sensor["precision"], sensor["recall"]), (2, 1., .5))
        self.assertAlmostEqual(sensor["brier"], (2*.6**2 + 3*.4**2)/5)
        self.assertEqual(d["single_confusion"]["noise"]["unknown"], 1)
        self.assertEqual(d["single_confusion"]["sensor"]["multiple"], 1)
        self.assertEqual(report["causes"]["multiple"]["choices"]["rethink"], 1)

    def test_reject_unpaired_invalid_or_nonminimal_evidence(self):
        a, b = world(1), world(2)
        for other in (a, dict(b, split="shift"), dict(b, minimal=[2]), dict(b, causes=3, minimal=[1, 3]),
                      dict(b, minimal=[1, 1]), world(2, 0, 0, 1), dict(b, prob=[.7, .6, float("nan"), .2]),
                      dict(b, policies=dict(learned=1, keep=0)), world(2, choice=5),
                      dict(b, branches=[dict(hits=2, cost=7)]*5)):
            with self.assertRaises(ValueError):
                summarize([a, other])


if __name__ == "__main__":
    unittest.main()
