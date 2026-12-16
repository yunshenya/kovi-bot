"""Small trajectories with known complementary, replaceable and unaffordable routes."""
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from metrics import verify_outcomes
from sequence_data import NAMES
from sequence_metrics import FIELDS, classify, midpoint, summarize
from test_blind_metrics import stream
from test_horizon_metrics import annotate
from test_pivot_metrics import incident
from trust_metrics import exhaustion


def trajectory(index, plan, required=()):
    rows = annotate(stream(index))
    for tick, paths in plan.items():
        incident(rows[tick], paths, NAMES)
        # By default [1], [0, 1] and [0, 2] qualify. Remove the only direct solution.
        if tick in required:
            traces = rows[tick]["branches"]
            traces[2] = traces[0]
    for q, (prices, limit) in enumerate(CONDITIONS.values()):
        for name in NAMES:
            balance = limit
            for tick in sorted(plan):
                c = rows[tick]["runs"][q][name]
                c["before"] = balance
                balance -= sum(prices[k] for k in c["path"])
                c["after"] = balance
    return rows


def scores(row, balances=None):
    run = row["runs"][0]
    for name, balance in (balances or {}).items():
        choice = run[name]
        choice.update(before=balance, after=balance-sum(run["prices"][k] for k in choice["path"]))
    records, _ = classify(run, verify_outcomes(row), row["branches"])
    return {name: dict(zip(FIELDS, rec[-len(FIELDS):], strict=True))
            for name, rec in zip(NAMES, records, strict=True)}


class SequenceMetricsTests(unittest.TestCase):
    def test_qualifying_pair_requires_affordable_continuation_from_chosen_first(self):
        row = trajectory(0, {0: dict(sequence=[0, 2], no_bonus=[0], no_preview=[1, 2], single=[1],
                                     wait_only=[2], residual=[1], regret=[2], outlook=[0, 1])}, [0])[0]
        # [0, 2] costs 70. After buying [1], finishing with [0] requires 85 at opening.
        costs = dict(sequence=70, no_bonus=70, no_preview=115, single=70, wait_only=70,
                     residual=85, stacked=69, realize=70, regret=69, outlook=85)
        v = scores(row, costs)
        self.assertTrue(all(r["pair_required"] for r in v.values()))

        def marked(field):
            return {name for name, record in v.items() if record[field]}

        self.assertEqual(marked("pair_unaffordable"), {"stacked", "regret"})
        self.assertEqual(marked("missed_unaffordable"), {"stacked"})
        self.assertEqual(marked("missed_affordable"), {"realize", "adaptive", "rare"})
        self.assertEqual(marked("paid_unrealized"), {"no_bonus", "no_preview", "single", "wait_only",
                                                    "residual", "regret"})
        self.assertEqual(marked("pair_started"), {"sequence", "no_bonus", "no_preview", "wait_only",
                                                 "residual", "outlook"})
        self.assertEqual(marked("pair_followed"), {"sequence", "no_preview", "outlook"})
        for field in ("pair_success", "pair_realized", "both_needed"):
            self.assertEqual(marked(field), {"sequence", "outlook"})
        row["branches"] = [row["branches"][0]]*7
        for record in scores(row).values():
            self.assertFalse(any(record[k] for k in ("pair_required", "pair_started", "paid_unrealized",
                                                     "missed_unaffordable", "pair_success")))

    def test_ordered_substitutes_are_distinct_from_pair_necessity(self):
        row = trajectory(0, {0: dict(sequence=[0, 1], no_bonus=[1, 0], no_preview=[0, 2],
                                     single=[1], realize=[2, 1], adaptive=[1, 2])})[0]
        v = scores(row)
        for name, expected in {
            "sequence": (1, 0, 1, 0), "no_bonus": (1, 1, 0, 0), "no_preview": (1, 0, 0, 1),
            "single": (0, 0, 0, 0), "realize": (0, 0, 1, 0), "adaptive": (0, 1, 0, 0),
        }.items():
            self.assertEqual(tuple(v[name][k] for k in ("pair_success", "first_sufficient",
                                                       "second_sufficient", "both_needed")), expected)
        self.assertEqual({k for k, row in v.items() if row["second_also_success"]}, {"sequence"})
        self.assertFalse(any(r["pair_required"] or r["pair_started"] or r["second_replaces_pair"]
                             for r in v.values()))
        self.assertEqual((v["no_preview"]["pair_realized"], v["no_preview"]["single_realized"]), (0, 1))
        traces = row["branches"]
        traces[3] = dict(actions=[1, 3, 2, 0, 3], hits=4)  # Same score as [1], different commands.
        self.assertFalse(scores(row)["sequence"]["second_replaces_pair"])
        traces[3] = traces[2]
        traces[6] = traces[4]  # Same as [2], but neither qualifies.
        result = scores(row)
        self.assertTrue(result["sequence"]["second_replaces_pair"])
        self.assertFalse(result["no_bonus"]["second_replaces_pair"])
        self.assertTrue(result["adaptive"]["same_as_second"])
        self.assertFalse(result["adaptive"]["second_replaces_pair"])

    def test_paired_rates_resample_unequal_whole_streams_across_the_midpoint(self):
        a = trajectory(0, {89: dict(sequence=[0, 2], regret=[0], outlook=[1], adaptive=[2]),
                           90: dict(sequence=[0, 1], realize=[1])}, [89])
        b = trajectory(4, {0: dict(sequence=[2, 1], realize=[1]), 91: dict(sequence=[1], realize=[2, 0]),
                           179: dict(sequence=[0], rare=[1])}, [91])
        report = summarize([a, b])
        json.dumps(report, allow_nan=False)
        self.assertNotIn("pricing", report)
        for phase, n, delta in (("all", 5, 0), ("first", 2, .5), ("late", 3, -1/3)):
            for q in CONDITIONS:
                s = report["selection"][phase][q]
                self.assertEqual(s["failures"], n)
                self.assertEqual(set(s["policies"]), set(NAMES))
                interval = s["paired"]["realize"]["pair_realized"]
                self.assertAlmostEqual(interval["delta"], delta)
                if phase == "all":
                    self.assertEqual(s["policies"]["sequence"]["pair_realized_count"], 1)
                    self.assertEqual(s["policies"]["rare"]["single_direct_count"], 1)
                    self.assertAlmostEqual(s["paired"]["rare"]["single_direct"]["delta"], -.2)
                    np.testing.assert_allclose(interval["ci95"], [-1/3, .5])
                for name, policy in s["policies"].items():
                    op = report["opportunities"][phase][q]["policies"][name]
                    ext = report["extension"][phase][q]["policies"][name]
                    self.assertEqual(op["missed_any_count"],
                                     policy["missed_unaffordable_count"]+policy["missed_affordable_count"])
                    self.assertEqual(ext["unrealized_count"], op["missed_any_count"]+policy["paid_unrealized_count"])
                    self.assertEqual(policy["pair_required_count"], 2 if phase == "all" else 1)
                    self.assertEqual(policy["pair_success_count"]+policy["single_direct_count"], ext["realized_count"])
        group = report["groups"]["first"]["costly"]
        self.assertEqual(set(group["paired"]), {*NAMES[1:], "stop"})
        for k, value in (("regret", .775), ("outlook", 1.), ("adaptive", 1.425)):
            self.assertIn(f"realize_minus_{k}", group)
            self.assertAlmostEqual(group[f"realize_minus_{k}"]["net"]["delta"], value)

    def test_midpoint_uses_last_payment_even_without_another_first_half_failure(self):
        plan = {i: dict(realize=[0]) for i in range(29)}
        for i in (*range(8), 89):
            plan.setdefault(i, {})["sequence"] = [1]
        plan[90] = dict(realize=[0])
        a = trajectory(0, plan)
        b = trajectory(4, {90: dict(sequence=[1])})
        weights = draws([0, 4])
        result = midpoint([a, b], weights)
        # One account has 15 cents, another has exactly the cheapest price of 20.
        # The second stream has no failure until after the midpoint.
        costly = result["costly"]
        self.assertEqual(costly["streams"], 2)
        self.assertEqual(costly["policies"]["sequence"],
                         dict(left_cents=307.5, left_cents_count=615, depleted=.5, depleted_count=1))
        self.assertEqual(costly["policies"]["realize"]["depleted_count"], 0)
        self.assertEqual(costly["paired"]["realize"]["depleted"], dict(delta=.5, ci95=[0., 1.]))
        self.assertEqual(costly["paired"]["realize"]["left_cents"], dict(delta=-2.5, ci95=[-5., 0.]))
        self.assertEqual(exhaustion([a, b], 0, weights, NAMES)["policies"]["sequence"]["early_count"], 0)
        for key, balance in (("larger", 1200-585/2), ("standard", 600-108/2)):
            self.assertEqual(result[key]["policies"]["sequence"]["left_cents"], balance)

    def test_depletion_cannot_remove_pair_opportunities(self):
        plan = {i: dict(sequence=[1]) for i in range(9)}
        plan.update({89: {}, 90: {}})
        result = summarize([trajectory(0, plan, [89, 90])])
        self.assertEqual(result["exhaustion"]["costly"]["policies"]["sequence"]["first"], 89)
        for q, short in (("costly", 2), ("larger", 0), ("standard", 0)):
            self.assertEqual(result["midpoint"][q]["policies"]["sequence"]["depleted_count"], int(short > 0))
            arm = result["selection"]["all"][q]["policies"]["sequence"]
            self.assertEqual(arm["pair_required_count"], 2)
            self.assertEqual(arm["pair_only_count"], 2-short)
            self.assertEqual(arm["pair_unaffordable_count"], short)
            self.assertEqual(arm["missed_unaffordable_count"], short)
            self.assertEqual(arm["single_direct_count"], 9)


if __name__ == "__main__":
    unittest.main()
