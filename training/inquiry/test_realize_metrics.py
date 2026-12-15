"""Hand-scored alternatives, prices and paired inference on synthetic streams."""
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from metrics import verify_outcomes
from outlook_metrics import MATCHED
from realize_data import NAMES
from realize_metrics import OVERLAP, SELECTION, classify, outcomes, pricing, selection, summarize
from test_blind_metrics import stream
from test_horizon_metrics import annotate
from test_pivot_metrics import incident


def sequence(index, plan):
    rows = annotate(stream(index))
    for tick, paths in plan.items():
        incident(rows[tick], paths, NAMES)
    for q, (prices, limit) in enumerate(CONDITIONS.values()):
        for name in NAMES:
            cash = limit
            for t in sorted(plan):
                c = rows[t]["runs"][q][name]
                c["before"] = cash
                cash -= sum(prices[j] for j in c["path"])
                c["after"] = cash
    return rows


class RealizeTests(unittest.TestCase):
    def test_affordability_and_realized_paths_include_the_third_single(self):
        row = sequence(0, {0: dict(realize=[2, 0], regret=[0, 1], single=[1],
                                   value_only=[1, 2], wait_only=[0])})[0]
        run = row["runs"][0]

        def views():
            arms, _ = classify(run, verify_outcomes(row), row["branches"])
            return {n: dict(zip(SELECTION, v[-len(SELECTION):], strict=True))
                    for n, v in zip(NAMES, arms, strict=True)}

        # [2,0] has net 2.30. Single [1] scores 3.35 and is outside the pair.
        run["realize"]["before"] = 70
        run["neither"]["before"] = 65
        run["outlook"]["before"] = 64
        v = views()
        self.assertEqual(v["realize"], dict(purchased=1, unhelpful=0, unhelpful_cost=0, missed_affordable=0,
                                            pair_only=0, pair_realized=0, single_available=1, single_realized=1,
                                            single_direct=0, beats_single=0, synergy=0, same_as_second=0,
                                            net_over_single=-105))
        self.assertEqual(v["regret"]["net_over_single"], 80)
        self.assertEqual((v["regret"]["beats_single"], v["regret"]["synergy"]), (1, 1))
        self.assertEqual(v["single"]["single_direct"], 1)
        self.assertEqual(v["wait_only"]["unhelpful_cost"], 20)
        self.assertEqual((v["wait_only"]["single_realized"], v["wait_only"]["single_direct"]), (0, 0))
        self.assertEqual(v["value_only"]["unhelpful_cost"], 115)
        self.assertEqual((v["neither"]["single_available"], v["neither"]["missed_affordable"]), (1, 1))
        self.assertEqual((v["outlook"]["single_available"], v["outlook"]["missed_affordable"]), (0, 0))
        self.assertEqual((v["outlook"]["purchased"], v["outlook"]["unhelpful"]), (0, 0))
        row["branches"][2] = row["branches"][0]
        v = views()
        self.assertEqual((v["realize"]["pair_only"], v["realize"]["pair_realized"]), (1, 1))
        self.assertEqual((v["value_only"]["pair_only"], v["value_only"]["pair_realized"]), (1, 0))
        self.assertEqual((v["neither"]["pair_only"], v["neither"]["missed_affordable"]), (0, 0))
        self.assertEqual(v["regret"]["single_realized"], 0)
        run["prices"] = [20, 65, 35]  # [1,2] costs exactly its gain
        self.assertEqual(views()["value_only"]["unhelpful_cost"], 100)
        row["branches"] = [row["branches"][0]]*7
        self.assertEqual(views()["neither"]["missed_affordable"], 0)

    def test_identical_actions_are_stricter_than_identical_hits(self):
        row = sequence(0, {0: dict(realize=[0, 1], regret=[1, 0], adaptive=[2, 0])})[0]
        row["branches"][3] = row["branches"][2]
        row["branches"][5] = row["branches"][0]  # two hits like [0], different actions
        data, _ = classify(row["runs"][0], verify_outcomes(row), row["branches"])
        v = {n: dict(zip(SELECTION, d[-len(SELECTION):], strict=True)) for n, d in zip(NAMES, data, strict=True)}
        self.assertTrue(v["realize"]["same_as_second"])
        self.assertFalse(v["regret"]["same_as_second"])
        self.assertFalse(v["adaptive"]["same_as_second"])
        self.assertEqual((v["realize"]["synergy"], v["realize"]["net_over_single"]), (0, -20))
        for m in (1, 2, 4):
            row["branches"][m] = row["branches"][4]
        data, _ = classify(row["runs"][0], verify_outcomes(row), row["branches"])
        # Two hits beat every one-hit single but tie the two-hit stop.
        record = dict(zip(SELECTION, data[NAMES.index("adaptive")][-len(SELECTION):], strict=True))
        self.assertEqual((record["beats_single"], record["synergy"]), (1, 0))

    def test_overlap_requires_equal_opening_balances_and_first_channel(self):
        row = sequence(0, {0: dict(wait_only=[1], value_only=[1, 0], neither=[1, 2])})[0]
        run = row["runs"][0]

        def overlap():
            return classify(run, verify_outcomes(row), row["branches"])[1]

        self.assertEqual(overlap(), (1, 1, 1, 1, 1, 0))
        for name in ("stacked", "wait_only", "value_only", "neither"):
            run[name]["before"] -= 5
            self.assertEqual(overlap(), (0,)*6)
            run[name]["before"] += 5
        run["stacked"]["path"] = [1]
        self.assertEqual(overlap(), (1, 1, 0, 0, 0, 0))
        run["stacked"]["path"] = []
        run["value_only"]["path"] = [1, 2]
        self.assertEqual(overlap(), (1, 1, 1, 0, 0, 0))
        run["wait_only"]["path"] = [1, 2]
        self.assertEqual(overlap(), (1, 1, 1, 0, 0, 1))
        run["neither"]["path"] = [2]
        self.assertEqual(overlap(), (1, 0, 0, 0, 0, 0))
        for name in ("wait_only", "value_only", "neither"):
            run[name]["path"] = []
        self.assertEqual(overlap(), (1, 0, 0, 0, 0, 0))

    def test_four_arm_contrasts_use_paired_failure_counts(self):
        sizes = np.array([1, 3])
        batch = np.array([[1, 1], [2, 0], [0, 2]])
        keys = MATCHED+SELECTION
        data = np.zeros((2, len(NAMES), len(keys)), int)
        for k, field in enumerate(("net", "future", "cost", "missed_affordable", "missed_any", "unrealized",
                                   "retry", "unhelpful")):
            for name, v in zip(("stacked", "wait_only", "value_only", "neither"), (11, 7, 3, 5), strict=True):
                data[0, NAMES.index(name), keys.index(field)] = (k+1)*v
        report = pricing(data, sizes, batch, np.arange(len(OVERLAP)))
        self.assertEqual(report["overlap"]["both_unhelpful"], 5)
        for name, delta in (("interaction", 6), ("stacked_minus_wait_only", 4), ("stacked_minus_value_only", 8)):
            for k, unit in dict(net=100, future=4, cost=100, missed_affordable=1, missed_any=1,
                                unrealized=1, retry=1, unhelpful=1).items():
                a = data[0, NAMES.index("stacked"), keys.index(k)]*delta/(11*unit)
                self.assertAlmostEqual(report[name][k]["delta"], a/4)
                np.testing.assert_allclose(report[name][k]["ci95"], [.025*a, .975*a])
        sub = data[:, :, len(MATCHED):]
        sub[0, NAMES.index("regret"), SELECTION.index("purchased")] = 10
        sub[0, NAMES.index("regret"), SELECTION.index("unhelpful")] = 2
        sub[0, NAMES.index("regret"), SELECTION.index("unhelpful_cost")] = 40
        rates = selection(sub, sizes, batch)
        self.assertIsNone(rates["policies"]["realize"]["unhelpful_per_purchase"])
        self.assertEqual(rates["policies"]["regret"]["unhelpful_per_purchase"], .2)
        self.assertEqual(rates["policies"]["regret"]["unhelpful_cost"], .1)
        np.testing.assert_allclose(rates["paired"]["regret"]["unhelpful"]["ci95"], [-1.95, -.05])
        self.assertIsNone(selection(sub, np.array([1, 0]), batch)["paired"]["regret"]["unhelpful"])

    def test_both_halves_reconcile_with_resource_and_stop_counts(self):
        a = sequence(0, {89: dict(realize=[1, 2], regret=[0], single=[1], value_only=[1],
                               wait_only=[1], neither=[1]), 90: dict(realize=[0], regret=[2, 1])})
        b = sequence(1, {179: dict(realize=[0], adaptive=[1])})
        report = summarize([a, b])
        json.dumps(report, allow_nan=False)
        for phase, n in (("first", 1), ("late", 2), ("all", 3)):
            for q in CONDITIONS:
                sel = report["selection"][phase][q]
                self.assertEqual(sel["failures"], n)
                for name, v in sel["policies"].items():
                    op = report["opportunities"][phase][q]["policies"][name]
                    self.assertEqual(v["missed_affordable_count"], op["missed_affordable_count"])
                    if phase == "all":
                        resources = report["resources"][q]["policies"][name]
                        self.assertEqual(v["unhelpful_count"], 2*resources["unhelpful_purchases"])
                self.assertEqual(report["pricing"][phase][q]["overlap"]["stacked_stopped"], int(phase != "late"))
        self.assertEqual(report["selection"]["first"]["costly"]["policies"]["realize"]["unhelpful_count"], 1)
        self.assertEqual(report["selection"]["first"]["standard"]["policies"]["realize"]["unhelpful_count"], 0)
        self.assertEqual(report["extension"]["first"]["costly"]["policies"]["realize"]["second_count"], 1)
        eq = report["matched"]["first"]["costly"]["regret"]
        self.assertEqual((eq["streams"], eq["failures"]), (1, 1))
        self.assertIsNotNone(eq["delta"])
        self.assertEqual(eq["delta"]["cost"], .95)
        self.assertAlmostEqual(report["groups"]["first"]["costly"]["paired"]["single"]["net"]["delta"], -1.5)
        self.assertEqual(report["matched"]["all"]["costly"]["regret"]["total_stream_spend"], 1.35)
        self.assertIsNone(outcomes([b], draws([1]))["selection"]["first"])
        b[179]["runs"].reverse()
        with self.assertRaises(ValueError):
            outcomes([b], draws([1]))


if __name__ == "__main__":
    unittest.main()
