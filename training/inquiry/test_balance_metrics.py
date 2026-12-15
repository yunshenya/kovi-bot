"""Hand-scored purchases, including interactions between the two readings."""
import json
import unittest
from unittest.mock import patch

from balance_metrics import summarize
from blind_data import CONDITIONS
from blind_evaluate import accounting, resources
from test_blind_evaluate import incident
from test_blind_metrics import hot, stream
from test_metrics import world


def event(rows, t, path):
    row = rows[t]
    result = world(180*row["stream"]+t, path)
    paths = dict(balanced=path, observer=[], pricing=[1], selective=[0], greedy=[2], slow=[0, 2])
    runs = []
    for prices, limit in CONDITIONS.values():
        choices = {k: dict(path=p, before=limit, prediction=2, confidence=.9, cause=2) for k, p in paths.items()}
        runs.append(dict(choices, prices=prices))
    row.update(result, passed=False, x=[[0]*32], runs=runs)


class BalanceMetricsTests(unittest.TestCase):
    def test_channel_and_purchase_counterfactuals_differ_even_without_repeats(self):
        pair = incident(5, [0, 1])
        # Each reading alone gets both hits. Removing both loses two hits.
        pair["branches"][1] = pair["branches"][2]
        other = incident(15, [2, 1])
        # Two singletons and stopping all hit once. The pair gains one
        # hit but costs 1.15. Neither individual reading is dispensable.
        other["branches"][0] = other["branches"][2] = other["branches"][4]
        for row, expected in ((pair, [2, 0]), (other, [0, 1]), (incident(16, []), [0, 0])):
            detail = resources([row], 0, "adaptive", detailed=True)
            self.assertEqual(detail[-2:], expected)
            self.assertEqual(detail[:-2], resources([row], 0, "adaptive"))
            self.assertEqual(detail[2:4], [0, 0])

    def test_exact_break_even_is_unhelpful_at_both_levels(self):
        rows = [incident(8, [0]), incident(9, [0, 1])]
        with patch.dict(CONDITIONS, costly=([100, 100, 100], 600)):
            self.assertEqual(resources(rows, 0, "adaptive", detailed=True), [3., 3, 1, 1, 0, 0, 3, 2])

    def test_details_sample_whole_streams_including_quiet_accounts(self):
        a = [incident(0, [0, 1]), incident(4, [0, 1])]
        for r in a:
            r["stream"] = 1
            r["runs"][0]["other"] = dict(path=[], before=600)
        streams = [a, [dict(stream=5, passed=True)], [dict(stream=2, passed=True)]]
        report = accounting(streams, 0, ("adaptive", "other"), detailed=True)
        p = report["policies"]["adaptive"]
        self.assertEqual((p["unhelpful_channels"], p["unhelpful"], p["unhelpful_purchases"]), (2/3, 1/3, 0.))
        self.assertEqual(report["paired"]["other"]["unhelpful_channels"], dict(delta=2/3, ci95=[0., 4/3]))

    def test_tracking_and_decision_contrasts_have_their_own_baselines(self):
        steady, rapid = stream(0), stream(2, (1, [1.]*5))
        for row in steady+rapid:
            row["passed"] = True
            row["snapshot"]["balanced"] = row["snapshot"]["adaptive"]
        steady[100]["snapshot"]["balanced"] = hot(2)
        for row in rapid[175:177]:
            row["snapshot"]["balanced"] = hot(0)
        event(steady, 90, [0, 1])
        event(rapid, 175, [1, 2])
        report = summarize([steady, rapid])
        json.dumps(report, allow_nan=False)
        tracking = report["tracking"]
        self.assertEqual(tuple(tracking["all"]["policies"]), ("balanced", "adaptive", "local", "slow"))
        self.assertEqual(tracking["steady"]["paired"]["adaptive"]["false_switch"]["delta"], 2/179)
        self.assertEqual(tracking["abrupt"]["paired"]["adaptive"]["delay"], dict(delta=2., ci95=[2., 2.]))
        costs = report["resources"]
        policies = ("balanced", "observer", "pricing", "selective", "greedy", "slow")
        self.assertEqual(tuple(costs["costly"]["policies"]), policies)
        self.assertEqual(costs["costly"]["policies"]["balanced"]["unhelpful_purchases"], .5)
        self.assertEqual(costs["standard"]["policies"]["balanced"]["unhelpful_purchases"], 0.)
        self.assertEqual(costs["larger"]["paired"]["selective"]["unhelpful_channels"]["delta"], -.5)
        groups = report["groups"]
        self.assertEqual(set(groups), {"all", "steady", "rapid", "early", "late"})
        self.assertEqual(groups["early"]["costly"]["policies"]["balanced"]["net"], 1.85)
        result = groups["all"]["costly"]
        self.assertEqual(tuple(result["policies"]), (*policies, "stop"))
        self.assertEqual(result["policies"]["balanced"]["waste"], .5)
        self.assertAlmostEqual(result["paired"]["selective"]["net"]["delta"], 1.2)
        stop = result["paired"]["stop"]["net"]
        self.assertEqual(stop["delta"], 1.)
        for bound in stop["ci95"]:
            self.assertAlmostEqual(bound, 1.)


if __name__ == "__main__":
    unittest.main()
