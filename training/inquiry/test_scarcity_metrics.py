"""Hand-scored budgets and opportunities before and after a slot is spent."""
import json
import unittest

from blind_data import CONDITIONS
from scarcity_data import DYNAMIC, NAMES, QUOTA
from scarcity_metrics import fixed_outcomes, pricing, summarize
from test_blind_metrics import hot, stream
from test_horizon_metrics import annotate
from test_pivot_metrics import incident


def sequence(index, start, n, slots=(3, 1, 6, 0)):
    rows = annotate(stream(index))
    paid = dict.fromkeys(QUOTA, 0)
    for t, r in enumerate(rows[start:start+n]):
        paths = {k: [2] for k, slot in zip(QUOTA, slots, strict=True) if t < 84 and t % 7 == slot}
        incident(r, paths, NAMES)
        r["branches"] = [r["branches"][0]]*7
        r["snapshot"]["joint"] = dict(p=hot(0))
        for run, (prices, limit) in zip(r["runs"], CONDITIONS.values(), strict=True):
            for k in QUOTA:
                cash = limit-paid[k]*prices[2]
                run[k].update(before=cash, after=cash-int(k in paths)*prices[2])
            for k in DYNAMIC:
                run[k].update(premium=0, after=limit)
        for k in paths:
            paid[k] += 1
    return rows


def opportunity(row, mask=4):
    # Retry succeeds either way. The following four hit three times instead of one.
    row["branches"][mask] = dict(actions=[1, 3, 2, 0, 0], hits=4)


class ScarcityMetricsTests(unittest.TestCase):
    def test_waiting_and_forfeiting_a_slot_are_distinct(self):
        rows = sequence(0, 88, 7)
        for tick in (88, 91, 92):
            opportunity(rows[tick])
        opportunity(rows[89], 2)  # Cross-check qualifies, repeat does not.
        rows[89]["branches"][4] = dict(actions=[1, 3, 2, 1, 0], hits=3)  # Repeat makes only one future gain.
        report = fixed_outcomes([rows])
        self.assertIsNone(report["matched_groups"])
        self.assertIsNone(report["complete_groups"])
        all_rows = report["groups"]["all"]["costly"]
        self.assertEqual([p["missed_slot_count"] for p in all_rows["policies"].values()], [1, 1, 3, 0])
        for metric in ("missed_any", "missed_affordable"):
            self.assertEqual([p[metric] for p in all_rows["policies"].values()], [3/7, 3/7, 4/7, 3/7])
        self.assertEqual(all_rows["paired"]["previous"]["missed_slot"], dict(delta=-2/7, ci95=[-2/7]*2))
        first, late = [report["groups"][phase]["standard"] for phase in ("first", "late")]
        self.assertEqual(first["policies"]["fixed"]["missed_slot"], .5)
        self.assertEqual(late["policies"]["fixed"]["missed_slot"], 0.)
        self.assertEqual(late["policies"]["fixed"]["missed_any"], 1/5)
        self.assertEqual(late["paired"]["previous"]["missed_any"]["delta"], -1/5)

    def test_cash_and_slot_limits_match_complete_and_truncated_streams(self):
        full = sequence(0, 6, 85)
        for t in (77, 80, 83, 84):
            opportunity(full[t+6])
        partial = sequence(4, 90, 7)
        opportunity(partial[90])
        uneven = sequence(8, 90, 1)
        opportunity(uneven[90])
        report = fixed_outcomes([full, partial, uneven])
        groups = report["complete_groups"]
        for quote, counts in (("costly", [1, 1, 2, 0]), ("larger", [3, 4, 3, 3]), ("standard", [3, 4, 3, 3])):
            policies = groups["all"][quote]["policies"].values()
            self.assertEqual([p["missed_affordable_count"] for p in policies], counts)
            self.assertEqual([p["missed_slot_count"] for p in policies], [1, 1, 2, 0])
            self.assertEqual([p["missed_any_count"] for p in policies], [3, 4, 3, 3])
        self.assertEqual(groups["late"]["larger"]["policies"]["fixed_pool"]["missed_slot"], 0.)
        self.assertEqual(groups["late"]["larger"]["policies"]["fixed_pool"]["missed_any"], 1.)
        matched = report["matched_groups"]["all"]["costly"]
        self.assertEqual((matched["streams"], matched["failures"]), (2, 92))
        self.assertEqual(matched["paired"]["early"]["missed_slot"], dict(delta=2/92, ci95=[1/85, 1/7]))
        self.assertEqual(report["groups"]["all"]["costly"]["policies"]["fixed"]["missed_any"], 5/93)
        self.assertIsNone(report["groups"]["first"]["costly"]["paired"]["early"]["missed_slot"])
        self.assertIsNone(fixed_outcomes([uneven])["groups"]["first"])

    def test_same_cash_comparison_preserves_order_and_unaffordable_quotes(self):
        rows = sequence(0, 88, 4)
        rows[88]["snapshot"]["joint"]["p"] = hot(2)
        rows[89]["snapshot"]["joint"]["p"] = [.75, .25, 0.]
        rows[89]["snapshot"]["horizon"]["mode"] = [.5, .5, 0.]
        rows[90]["snapshot"]["joint"]["p"] = [.74, .26, 0.]
        rows[91]["snapshot"]["horizon"]["mode"] = hot(1)
        for tick, cash, price, path, other in ((88, 125, 10, [0], [0]), (89, 105, 0, [1, 0], [0, 1]),
                                               (90, 20, 80, [0], []), (91, 0, 130, [], [])):
            run = rows[tick]["runs"][0]
            run["adaptive"].update(before=cash, after=cash-sum(run["prices"][j] for j in path),
                                   premium=price, path=path)
            opening = cash if tick != 91 else 20
            run["pooled"].update(before=opening, after=opening-sum(run["prices"][j] for j in other), path=other)
            run["unit"].update(before=0, after=0)
        prices = pricing([rows])
        self.assertIsNone(prices["first"]["uncertain"]["costly"])
        self.assertIsNone(prices["late"]["confident"]["standard"])
        first, late = (prices["all"][group]["costly"] for group in ("confident", "uncertain"))
        self.assertEqual(first["pooled_same_cash"], dict(failures=2, different_premium=1, different_path=1))
        self.assertEqual(first["policies"]["adaptive"], dict(mean_premium=5., affordable=2,
                                                             affordable_premium=5., probes=3, spend=1.05))
        self.assertEqual(late["pooled_same_cash"], dict(failures=1, different_premium=1, different_path=1))
        self.assertEqual(late["policies"]["adaptive"], dict(mean_premium=105., affordable=1,
                                                            affordable_premium=80., probes=1, spend=.2))
        self.assertEqual(late["policies"]["pooled"]["mean_premium"], 0.)
        self.assertEqual(prices["first"]["confident"]["larger"]["policies"]["adaptive"]["probes"], 0)
        self.assertIsNone(late["policies"]["unit"]["affordable_premium"])
        self.assertEqual(prices["late"]["uncertain"]["larger"]["policies"]["adaptive"]["spend"], 0.)

    def test_dynamic_and_fixed_accounts_share_the_opportunity_definition(self):
        rows = sequence(0, 87, 7)
        opportunity(rows[90])
        for r in rows[90:94]:
            run = r["runs"][0]
            if r["tick"] == 90:
                run["adaptive"].update(path=[2], after=550)
                run["pooled"].update(path=[0], after=580)
            else:
                run["adaptive"].update(before=550, after=550)
                run["pooled"].update(before=580, after=580)
        report = summarize([rows])
        json.dumps(report, allow_nan=False)
        after = report["groups"]["late"]["costly"]
        self.assertEqual(tuple(after["policies"]), (*DYNAMIC, "stop"))
        self.assertAlmostEqual(after["paired"]["flat"]["net"]["delta"], 1.5/4)
        self.assertAlmostEqual(after["pooled_minus_flat"]["net"]["delta"], -.2/4)
        self.assertEqual(report["pricing"]["late"]["confident"]["costly"]["failures"], 4)
        missed = report["opportunities"]["all"]["costly"]["policies"]
        fixed = report["fixed"]["groups"]["all"]["costly"]["policies"]
        for k in ("missed_affordable", "missed_any"):
            self.assertEqual(missed["adaptive"][k], fixed["fixed"][k])
            self.assertEqual(missed["unit"][k], fixed["early"][k])
            self.assertEqual(missed["unit"][k], 1/7)


if __name__ == "__main__":
    unittest.main()
