"""Independent examples with two-channel alternatives and binding suffix budgets."""
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from metrics import verify_outcomes
from regret_data import NAMES
from regret_metrics import loss, offers, option, outcomes, prepend, risk, summarize
from test_blind_metrics import stream
from test_horizon_metrics import annotate
from test_metrics import world
from test_pivot_metrics import incident


def sequence(index, plan):
    rows = annotate(stream(index))
    for t, paths in plan.items():
        incident(rows[t], paths, NAMES)
        rows[t]["bucket"] = 0
    for q, (prices, limit) in enumerate(CONDITIONS.values()):
        for k in NAMES:
            cash = limit
            for t in sorted(plan):
                c = rows[t]["runs"][q][k]
                c["before"] = cash
                cash -= sum(prices[j] for j in c["path"])
                c["after"] = cash
    return rows


def tables():
    return {key: dict(tables=np.zeros((6, 180, width), int), values=np.zeros((6, 180, width), int))
            for key, width in (("costly", 241), ("standard", 301))}


class RegretTests(unittest.TestCase):
    def test_frontier_counts_one_eligible_route_per_device(self):
        hits = verify_outcomes(world(0, []))
        items = offers(hits, [20, 65, 50])
        self.assertEqual(items, {2: (65, 235), 3: (85, 365), 5: (70, 130)})
        self.assertNotIn(5, offers(hits, [50, 65, 50]))  # equal total net is insufficient
        self.assertNotIn(6, offers(hits, [4, 12, 10]))  # net positive, only one later hit
        previous = np.zeros(35, int)
        added = prepend(previous, items, 5)
        self.assertFalse(previous.any())
        self.assertEqual(added.tolist(), [0]*13+[235]*4+[365]*18)
        self.assertEqual(prepend(added, items, 5).tolist(), [0]*13+[235]*4+[365]*9+[470]*4+[600]*4+[730])

    def test_loss_prices_all_affordable_and_only_the_first_paid_probe(self):
        # The opening balance is 85. On the next device the best eligible
        # learning value is 365 at 85, 235 at 65 and zero at 20 or 35.
        rows = sequence(0, {89: dict(regret=[0, 1]), 90: {}})
        c = rows[89]["runs"][0]["regret"]
        c.update(before=85, after=0)
        rows[90]["runs"][0]["regret"].update(before=0, after=0)
        rows[89]["bucket"] = 4
        model = tables()
        values = model["costly"]["values"][4, 90]
        values[7:], values[13:], values[17:] = 50, 250, 350
        values[14:17] = 260
        report = outcomes([rows], model, tables(), draws([0]))["loss"]
        first = report["first"]["costly"]
        x = first["purchased"]
        self.assertIsNotNone(x)
        self.assertEqual((x["count"], x["predicted"], x["observed"]), (1, 1., 1.3))
        self.assertEqual((x["mae"], x["zero_mae"], x["mse"], x["zero_mse"]), (.3, 1.3, .09, 1.69))
        self.assertEqual(x["mae_minus_zero"], dict(delta=-1., ci95=[-1., -1.]))
        self.assertEqual(x["mse_minus_zero"], dict(delta=-1.6, ci95=[-1.6, -1.6]))
        a = first["affordable"]
        self.assertEqual((a["count"], a["predicted"], a["observed"]), (3, 2.5, 860/300))
        self.assertEqual(a["mae"], 110/300)
        self.assertEqual(a["mse"], (30**2+15**2+65**2)/30000)
        self.assertIsNone(report["late"]["costly"]["affordable"])
        self.assertEqual(report["all"]["costly"], first)
        self.assertEqual(report["first"]["larger"]["purchased"]["observed"], 0.)
        # No future opportunity on a separate stream, even with the exact price in hand.
        other = sequence(1, {1: dict(regret=[0])})
        other[1]["runs"][0]["regret"].update(before=85, after=65)
        other[1]["runs"][1]["regret"].update(before=20, after=0)
        sample = outcomes([rows, other], model, tables(), draws([0, 1]))
        self.assertEqual(sample["loss"]["all"]["larger"]["purchased"]["count"], 2)
        self.assertEqual(sample["loss"]["all"]["costly"]["purchased"]["observed"], .65)
        values[17] = 100
        with self.assertRaises(ValueError):
            outcomes([rows], model, tables(), draws([0]))

    def test_risk_comparison_excludes_present_and_conditions_on_lowered_scores(self):
        # Before paying 20 at tick 89, 8*65 + 4*20 future demand fits exactly.
        ticks = [0, 89, *range(90, 98), 173, 174, 175, 179]
        rows = sequence(0, {t: dict(regret=[0]) if t == 89 else {} for t in ticks})
        for t in ticks[-4:]:
            rows[t]["branches"][1] = rows[t]["branches"][2]
        rows[0]["bucket"], rows[89]["bucket"], rows[90]["bucket"] = 5, 4, 3
        model, old = tables(), tables()
        old["costly"]["tables"][5, 179, 120] = 7500
        old["costly"]["tables"][4, 90, 120] = 5000
        model["costly"]["tables"][5, 179, 120] = 5000
        model["costly"]["tables"][4, 90, 120] = 2500
        model["costly"]["tables"][3, 89, 116] = 2500
        model["costly"]["tables"][3, 89, 236] = 1250
        model["standard"]["tables"][3, 89, 298] = 5000
        report = outcomes([sequence(1, {1: {}}), rows], model, old, draws([1, 0]))["risk"]
        a = report["all"]["costly"]
        self.assertEqual((a["all"]["events"], a["all"]["observed"]), (1, 1/15))
        self.assertEqual((a["all"]["raw_brier"], a["all"]["brier"]), (.3125/15, .375/15))
        self.assertEqual(a["all"]["brier_minus_raw"], dict(delta=.0625/15, ci95=[.0625/15]*2))
        b = a["lowered"]
        self.assertEqual((b["failures"], b["observed"], b["raw"], b["calibrated"]), (2, .5, .625, .375))
        self.assertEqual(b["brier_minus_raw"], dict(delta=0., ci95=[0., 0.]))
        self.assertEqual(a["other"]["failures"], 13)
        self.assertEqual(report["first"]["costly"]["all"]["failures"], 3)
        for quote, p in zip(CONDITIONS, (.25, .125, .5), strict=True):
            late = report["late"][quote]
            self.assertIsNone(late["lowered"])
            self.assertEqual(late["all"]["observed"], 0.)
            self.assertAlmostEqual(late["all"]["calibrated"], p/12)
        for field in (model, old):
            for bad in (10001, -1):
                field["costly"]["tables"][5, 179, 120] = bad
                with self.assertRaises(ValueError):
                    outcomes([rows], model, old, draws([0]))
            field["costly"]["tables"][5, 179, 120] = 5000

    def test_joint_value_requires_a_changed_first_probe_at_equal_cash(self):
        first = dict(before=85, path=[0, 1])
        other = dict(before=85, path=[0])
        example = dict(regret=first, no_option=other)
        items = {3: (85, 365)}
        self.assertEqual(option(example, items), (1, 0, 0, 0, 0, 1, 1))
        self.assertEqual(option(example, items | {2: (65, 235)})[-2:], (0, 0))
        first.update(before=80, path=[])
        other.update(before=80)
        self.assertEqual(option(example, items), (1, 1, 0, 0, 0, 0, 0))
        self.assertEqual(option(example, {}), (1, 1, 0, 0, 0, 0, 0))
        plan = {89: dict(regret=[0, 1], no_option=[1, 0], unit=[2]),
                90: dict(regret=[0, 1], no_option=[2], unit=[2, 0]),
                91: dict(regret=[2], no_option=[0, 1], unit=[0, 1])}
        rows = sequence(0, plan)
        for t in plan:
            # Here only the pair [0, 1] qualifies, never a single reading.
            b = rows[t]["branches"]
            rows[t]["branches"] = [b[0]]*3+[b[3]]+[b[0]]*3
        # Reverse the second stream with the same opening balance.
        other = sequence(1, {91: dict(regret=[0], no_option=[1])})
        report = summarize([rows, other], tables(), tables())
        json.dumps(report, allow_nan=False)
        self.assertEqual(report["option"]["all"]["costly"],
                         dict(same_cash=3, different_first=3, saved=1, lost=1, second=2,
                              pair_only=3, pair_realized=2))
        self.assertEqual(report["option"]["late"]["costly"]["different_first"], 2)
        group = report["extension"]["late"]["costly"]
        self.assertEqual((group["policies"]["regret"]["second_count"],
                          group["policies"]["regret"]["realized_count"]), (1, 1))
        self.assertEqual(group["paired"]["unit"]["second"]["delta"], -1/3)
        self.assertEqual(report["matched"]["all"]["costly"]["no_option"]["streams"], 1)
        self.assertEqual(report["matched"]["all"]["costly"]["no_option"]["failures"], 3)
        self.assertEqual(report["opportunities"]["all"]["costly"]["policies"]["direct"]["missed_any_count"], 4)
        self.assertEqual(report["loss"]["late"]["costly"]["purchased"]["count"], 3)
        self.assertEqual(report["groups"]["all"]["costly"]["failures"], 4)

    def test_sparse_groups_with_missing_denominators_have_no_interval(self):
        batch = np.array([[1, 1], [2, 0], [0, 2]])
        z = np.zeros((2, 6), int)
        self.assertIsNone(loss(z, batch))
        self.assertIsNone(risk(z, batch))
        z[0] = (1, 1, 7500, 2500, 2500**2, 7500**2)
        self.assertIsNone(risk(z, batch)["brier_minus_raw"])
        z[1] = (1, 0, 0, 0, 0, 0)
        self.assertEqual(risk(z, batch)["brier_minus_raw"], dict(delta=.25, ci95=[.0125, .4875]))
        z[1] = 0
        z[0] = (1, 50, 200, 150, 150**2, 200**2)
        self.assertIsNone(loss(z, batch)["mae_minus_zero"])
        self.assertIsNone(loss(z, batch)["mse_minus_zero"])


if __name__ == "__main__":
    unittest.main()
