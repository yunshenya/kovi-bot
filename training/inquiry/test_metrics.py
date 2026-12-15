"""Hand-scored trajectories for sequential information purchases."""
import json
import unittest

from metrics import summarize, verify_outcomes


def world(world_id, path, family="jam"):
    # The correct commands under this permutation are [1, 3, 2, 0, 2].
    traces = [[1, 3, 0, 1, 0], [0, 0, 2, 0, 0], [1, 3, 2, 0, 0], [1, 3, 2, 0, 2],
              [1, 0, 0, 1, 0], [0, 3, 2, 0, 0], [1, 3, 2, 1, 0]]
    return dict(world=world_id, split="test", family=family, causes=2, prices=[2, 7, 21],
                wiring=[2, 0, 3, 1], targets=[0, 1, 3, 2, 3],
                branches=[dict(actions=a, hits=h) for a, h in zip(traces, [2, 2, 4, 5, 1, 3, 3], strict=True)],
                policies=dict(learned=path, stop=[], fixed=[1], mirror=path[::-1]))


class InquiryMetricsTests(unittest.TestCase):
    def test_mask_prices_and_future_exclude_retry(self):
        row = world(42, [2, 0])
        self.assertEqual(verify_outcomes(row), [(1, 1), (0, 2), (1, 3), (1, 4), (1, 0), (0, 3), (1, 2)])
        report = summarize([row])
        json.dumps(report, allow_nan=False)
        score = report["policies"]["learned"]
        self.assertEqual((score["net"], score["cost"], score["retry"], score["future"]), (2.77, .23, 0., .75))
        self.assertEqual(report["policies"]["stop"]["net"], 2.)
        self.assertEqual(report["policies"]["mirror"]["net"], 2.77)
        # Observation gives the same total hits as stopping. Its cost breaks the tie.
        contrast = summarize([world(43, [0])])["paired"]["stop"]
        self.assertEqual((contrast["net"]["delta"], contrast["harmed"]), (-.02, 1))

    def test_lengths_order_and_family_denominators(self):
        rows = [world(1, [2, 0]), world(2, [0, 1]), world(3, [2]), world(4, [], "swap")]
        report = summarize(rows)
        policy = report["policies"]["learned"]
        self.assertEqual(policy["steps"], [1, 1, 2])
        self.assertEqual(policy["actions"], dict(observe=2, cross=1, experiment=2))
        self.assertEqual(policy["first"], dict(observe=1, cross=0, experiment=2))
        self.assertEqual(policy["second"], dict(observe=1, cross=1, experiment=0))
        jam = report["families"]["jam"]
        self.assertEqual(jam["worlds"], 3)
        self.assertAlmostEqual(jam["net"]["learned"], (2.77+4.91+.79)/3)
        self.assertAlmostEqual(jam["future"]["learned"], 7/12)
        self.assertEqual(report["families"]["swap"]["future"]["fixed"], .75)

    def test_paired_bootstrap_scores_each_world_once(self):
        a, b = world(8, [1, 2]), world(3, [])
        b["branches"][2] = dict(hits=0, actions=[0, 0, 0, 1, 0])
        report = summarize([a, b])
        self.assertEqual(report, summarize([b, a]))
        self.assertEqual(report["paired"]["mirror"]["net"]["ci95"], [0., 0.])
        contrast = report["paired"]["fixed"]
        self.assertEqual(contrast["net"], dict(delta=.43, ci95=[-1.21, 2.07]))
        self.assertEqual(contrast["future"], dict(delta=0., ci95=[-.25, .25]))
        self.assertEqual(contrast["retry"], dict(delta=.5, ci95=[0., 1.]))
        self.assertEqual((contrast["improved"], contrast["harmed"]), (1, 1))
        self.assertEqual((contrast["improvement_examples"], contrast["harm_examples"]), ([3], [8]))

    def test_reject_unpaired_worlds_and_invalid_purchases(self):
        a, b = world(1, []), world(2, [])
        for rows in ([], [a, a], [a, dict(b, split="shift")], [a, dict(b, prices=[2, 8, 21])],
                     [dict(a, world=-1)], [dict(a, prices=[0, 7, 65536])], [a, dict(b, prices=[2., 7, 21])],
                     [dict(a, prices=[2, -1, 21])], [dict(a, prices=[2, 7.0, 21])], [dict(a, causes=0)],
                     [dict(a, passed=True)], [dict(a, policies=dict(learned=[]))],
                     [a, dict(b, policies=dict(learned=[], stop=[]))],
                     [dict(a, policies=dict(learned=[], stop=[0]))]):
            with self.subTest(rows=rows), self.assertRaises(ValueError):
                summarize(rows)
        for path in ([0, 0], [1, 2, 0], [True], [-1], [3]):
            with self.subTest(path=path), self.assertRaises(ValueError):
                summarize([world(1, path)])

    def test_check_all_executions_including_unchosen_branches(self):
        row = world(1, [])
        # The duplicate relay concerns an untried command, so the hit counts still agree.
        traces = [dict(actions=[1]*5, hits=1) for _ in range(7)]
        for change in (dict(wiring=[2, 0, 3, 3], branches=traces), dict(wiring=[2, False, 3, 1]), dict(targets=[0]*4),
                       dict(branches=row["branches"][:-1])):
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify_outcomes(dict(row, **change))
        for change in (dict(hits=4), dict(hits=3.), dict(actions=[3, 3, 2, 1, 0]), dict(actions=[1, 3, 2, 4, 0])):
            untouched = world(2, [])
            untouched["branches"][6].update(change)
            with self.subTest(change=change), self.assertRaises(ValueError):
                summarize([untouched])


if __name__ == "__main__":
    unittest.main()
