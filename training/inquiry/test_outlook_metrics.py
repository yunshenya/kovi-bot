"""Hand-scored first and second probes, equal-cost streams and future-only bills."""
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from outlook_data import NAMES
from outlook_metrics import outcomes, summarize
from test_blind_metrics import stream
from test_horizon_metrics import annotate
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
    model = {k: {"tables": np.zeros((6, 180, width), int)} for k, width in (("costly", 241), ("standard", 301))}
    return model, {key: np.zeros_like(v["tables"][0]) for key, v in model.items()}


def measure(*streams):
    return outcomes(streams, *tables(), draws([s[0]["stream"] for s in streams]))


class OutlookMetricsTests(unittest.TestCase):
    def test_payment_and_actual_gain_use_different_counterfactuals(self):
        rows = sequence(0, {89: {}, 90: dict(outlook=[0, 1], no_risk=[1, 0], no_option=[0],
                                              adaptive=[2, 0], pooled=[1], unit=[0, 2], legacy=[2])})
        report = summarize([rows], *tables())
        json.dumps(report, allow_nan=False)
        self.assertEqual(report["opportunities"]["late"]["costly"]["policies"]["no_option"]["missed_any"], 0.)
        self.assertIsNotNone(report["extension"]["late"])
        late = report["extension"]["late"]["costly"]["policies"]
        self.assertEqual([late[k]["realized_count"] for k in NAMES], [1, 1, 0, 0, 1, 1, 1, 0])
        self.assertEqual([late[k]["unrealized_count"] for k in NAMES], [0, 0, 1, 1, 0, 0, 0, 1])
        self.assertEqual([late[k]["missed_second"] for k in NAMES], [0, 0, 1, 0, 0, 0, 0, 1])
        self.assertEqual([late[k]["second_count"] for k in NAMES], [1, 1, 0, 0, 1, 0, 1, 0])
        self.assertIsNone(late["pooled"]["per_second"])
        # Identical final masks, different prefixes. Only the second fee is charged in this contrast.
        self.assertEqual([late[n]["second_net"] for n in ("outlook", "no_risk", "adaptive", "unit")],
                         [2.35, .8, 1.8, .5])
        overall = report["extension"]["all"]["costly"]
        self.assertEqual(overall["policies"]["outlook"]["second_net"], 1.175)
        self.assertEqual(overall["policies"]["outlook"]["per_second"], 2.35)
        self.assertEqual(overall["paired"]["no_risk"]["second_net"], dict(delta=.775, ci95=[.775]*2))
        self.assertEqual(overall["paired"]["no_option"]["unrealized"]["delta"], -.5)
        self.assertEqual(report["extension"]["late"]["standard"]["policies"]["outlook"]["second_net"], 2.88)

    def test_second_requires_two_future_hits_net_gain_and_post_first_cash(self):
        # Every purchase before the final failure costs 50 except one costing 65.
        # The opening balance of 85 buys observation plus exactly one cross-check.
        rows = sequence(0, {**{t: dict(outlook=[2], no_risk=[2]) for t in range(9)},
                            9: dict(outlook=[1], no_risk=[1]), 10: dict(no_risk=[0]),
                            90: dict(outlook=[0], no_risk=[0])})
        scores = measure(rows)["extension"]["late"]
        self.assertEqual(rows[90]["runs"][0]["outlook"]["after"], 65)
        for name, affordable in (("outlook", 1), ("no_risk", 0)):
            result = scores["costly"]["policies"][name]
            self.assertEqual((result["missed_second"], result["missed_affordable_second"]), (1, affordable))
            self.assertEqual(scores["larger"]["policies"][name]["missed_affordable_second"], 1)
        # Here a missed follow-up would gain just one future hit relative to the
        # actual first probe, despite gaining two relative to stopping.
        rows[90]["branches"][3] = rows[90]["branches"][2]
        self.assertEqual(measure(rows)["extension"]["late"]["costly"]["policies"]["outlook"]["missed_second"], 0)
        # +2 future, -1 retry for the 1.15 pair. Only the second leg has positive net at high prices.
        sample = sequence(3, {90: dict(outlook=[2], no_risk=[2, 1])})
        branches = sample[90]["branches"]
        sample[90]["branches"] = [branches[0]]*6+[branches[5]]
        costs = measure(sample)["extension"]["late"]
        high = costs["costly"]["policies"]
        self.assertEqual((high["outlook"]["unrealized"], high["outlook"]["missed_second"]), (0, 1))
        self.assertEqual((high["no_risk"]["realized"], high["no_risk"]["second_net"]), (0, .35))
        self.assertEqual(costs["standard"]["policies"]["no_risk"]["realized"], 1)

    def test_exact_spend_pairs_use_entire_stream_and_keep_unmatched_full_cohort(self):
        # Same total 70, different number of incidents and different timing.
        one = sequence(0, {89: dict(outlook=[2, 0]), 90: dict(no_risk=[0]), 99: dict(no_risk=[2])})
        two = sequence(4, {86: dict(outlook=[2], no_risk=[1], no_option=[2]), 100: {}})
        report = measure(one, two)
        eq = report["matched"]["all"]["costly"]
        self.assertEqual(eq["no_risk"], dict(streams=1, failures=3, total_stream_spend=.7,
                         delta=dict(net=2/3, retry=0., future=1/6, cost=0., missed_any=1/3, unrealized=-1/3)))
        self.assertEqual(eq["no_option"]["delta"]["net"], 0.)
        self.assertEqual(eq["no_option"]["failures"], 2)
        self.assertEqual(eq["no_option"]["total_stream_spend"], .5)
        self.assertEqual(eq["legacy"], dict(streams=0, failures=0, total_stream_spend=0., delta=None))
        first, late = [report["matched"][k]["costly"]["no_risk"] for k in ("first", "late")]
        self.assertEqual((first["streams"], late["streams"]), (1, 1))
        self.assertEqual(first["delta"]["cost"], .7)
        self.assertEqual(late["delta"]["cost"], -.35)
        self.assertEqual(late["delta"]["net"], .85)
        self.assertEqual(late["delta"]["missed_any"], 1.)
        full = report["extension"]["all"]["costly"]
        self.assertEqual(full["failures"], 5)
        self.assertEqual(full["paired"]["no_risk"]["realized"], dict(delta=0., ci95=[-.5, 1/3]))
        half = measure(sequence(0, {90: dict(outlook=[1])}))
        self.assertIsNone(half["extension"]["first"])
        self.assertIsNone(half["matched"]["first"])
        self.assertIsNone(half["risk"]["first"])

    def test_risk_excludes_present_bill_and_resets_between_streams(self):
        # At tick 89 future demand is 8*65 + 4*20 = 600. The bill is affordable
        # before buying the first observation, and excludes the current opportunity.
        ticks = [0, 89, *range(90, 98), 173, 174, 175, 179]
        rows = sequence(0, {t: dict(outlook=[0]) if t == 89 else {} for t in ticks})
        for t in ticks[-4:]:
            rows[t]["branches"][1] = rows[t]["branches"][2]
        rows[0]["bucket"], rows[89]["bucket"], rows[90]["bucket"] = 5, 4, 3
        model, pooled = tables()
        high = model["costly"]["tables"]
        high[5, 179, 120], high[4, 90, 120], high[3, 89, 116] = 7500, 5000, 2500
        pooled["costly"][179, 120], pooled["costly"][90, 120] = 5000, 2500
        model["standard"]["tables"][3, 89, 298] = 5000
        high[3, 89, 236] = 1250
        report = outcomes([sequence(1, {1: {}}), rows], model, pooled, draws([1, 0]))["risk"]
        first = report["first"]["costly"]
        self.assertEqual((first["failures"], first["events"], first["observed"]), (3, 1, 1/3))
        self.assertEqual((first["predicted"], first["pooled"]), (1.25/3, .75/3))
        self.assertEqual(first["brier_minus_pooled"], dict(delta=0., ci95=[0., 0.]))
        all_rows = report["all"]["costly"]
        self.assertEqual((all_rows["events"], all_rows["failures"]), (1, 15))
        self.assertEqual((all_rows["brier"], all_rows["pooled_brier"]), (.375/15, .3125/15))
        self.assertEqual(all_rows["brier_minus_pooled"], dict(delta=.0625/15, ci95=[.0625/15]*2))
        for quote, p in zip(CONDITIONS, (.25, .125, .5), strict=True):
            late = report["late"][quote]
            self.assertEqual(late["observed"], 0.)
            self.assertAlmostEqual(late["predicted"], p/12)
            self.assertAlmostEqual(late["brier"], p*p/12)


if __name__ == "__main__":
    unittest.main()
