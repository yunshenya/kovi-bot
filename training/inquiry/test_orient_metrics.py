"""Hand-scored opportunities, including absent, unaffordable and competing pairs."""
import json
import unittest

from blind_data import CONDITIONS
from metrics import verify_outcomes
from orient_data import NAMES
from orient_metrics import FIELDS, classify, summarize
from test_pathway_metrics import trajectory


def scores(row, prices, **balances):
    run = row["runs"][0]
    run["prices"] = prices
    for name in NAMES:
        choice = run[name]
        cash = balances.get(name, 600)
        choice.update(before=cash, after=cash-sum(prices[k] for k in choice["path"]))
    records, _ = classify(run, verify_outcomes(row), row["branches"])
    return {name: dict(zip(FIELDS, rec[-len(FIELDS):], strict=True))
            for name, rec in zip(NAMES, records, strict=True)}


class OrientMetricsTests(unittest.TestCase):
    def test_compare_actual_pair_with_every_single_before_considering_budget(self):
        paths = dict(orient=[0, 1], reverse=[1, 0], blind=[0, 2], single=[1], eager=[1, 2])
        row = trajectory(0, {0: paths}, names=NAMES)[0]
        # [0, 2] beats both of its components, but loses to [1] even if [1]
        # is unavailable. Only [0, 1] beats that external alternative.
        values = scores(row, [20, 90, 50], orient=110, blind=70, single=109, no_rare=110)
        self.assertTrue(all(v["rare_offered"] and not v["pair_required"] for v in values.values()))
        self.assertEqual({k for k, v in values.items() if v["rare_realized"]}, {"orient", "reverse"})
        self.assertEqual({k for k, v in values.items() if not v["rare_affordable"]}, {"blind", "single"})
        self.assertEqual({k for k, v in values.items() if v["rare_missed"]}, set(NAMES)-{"orient", "reverse"})
        self.assertEqual({k for k, v in values.items() if v["rare_missed_affordable"]},
                         set(NAMES)-{"orient", "reverse", "blind", "single"})

    def test_stop_breaks_ties_and_two_profitable_pairs_offer_one_opportunity(self):
        paths = dict(orient=[0, 2], symmetric=[0, 1], reverse=[2, 1])
        row = trajectory(0, {0: paths}, [0], names=NAMES)[0]
        # [1, 2] beats every single but loses to stop. [0, 2] ties stop.
        tied = scores(row, [20, 30, 80])
        self.assertTrue(tied["reverse"]["beats_single"])
        for v in tied.values():
            self.assertFalse(any(v[k] for k in FIELDS if k.startswith("rare_")))
        # Both [0, 1] and [0, 2] now beat stop. Either is a valid realization.
        row["branches"][3] = row["branches"][5]
        v = scores(row, [20, 65, 50], orient=70, no_rare=69)
        self.assertTrue(v["orient"]["rare_affordable"])
        self.assertFalse(v["no_rare"]["rare_affordable"])
        self.assertEqual({k for k, r in v.items() if r["rare_realized"]}, {"orient", "symmetric"})
        self.assertTrue(all(r["rare_offered"] == 1 for r in v.values()))

    def test_conversion_resamples_the_shared_opportunity_denominator_including_empty_draws(self):
        a = trajectory(0, {89: dict(orient=[0, 2]), 90: dict(orient=[1, 0])}, [89], names=NAMES)
        b = trajectory(4, {89: dict(pathway=[2, 0]), 90: dict(pathway=[0, 2]), 179: {}}, [89, 90], names=NAMES)
        b[179]["branches"] = [b[179]["branches"][0]]*7
        report = summarize([a, b])
        json.dumps(report, allow_nan=False)
        for q in CONDITIONS:
            full = report["selection"]["all"][q]
            self.assertEqual(full["failures"], 5)
            self.assertEqual(set(full["paired"]), set(NAMES[1:]))
            v = full["policies"]["orient"]
            self.assertIn("pair_conversion", v)
            self.assertIn("rare_conversion", v)
            self.assertEqual((v["pair_required_count"], v["rare_offered_count"]), (3, 4))
            self.assertEqual((v["pair_completed_count"], v["rare_realized_count"]), (1, 2))
            self.assertEqual((v["pair_conversion"], v["rare_conversion"]), (1/3, .5))
            contrast = full["paired"]["pathway"]
            self.assertEqual(contrast["pair_completed"], dict(delta=-.2, ci95=[-2/3, .5]))
            self.assertEqual(contrast["pair_conversion"], dict(delta=-1/3, ci95=[-1., 1.]))
            self.assertEqual(contrast["rare_conversion"], dict(delta=0., ci95=[-1., 1.]))
            self.assertEqual(report["selection"]["first"][q]["paired"]["pathway"]["pair_conversion"]["delta"], 0.)
            late = report["selection"]["late"][q]
            self.assertEqual(late["policies"]["pathway"]["pair_conversion"], 1.)
            self.assertIsNone(late["paired"]["pathway"]["pair_conversion"])
            self.assertEqual(late["paired"]["pathway"]["rare_conversion"]["ci95"], [-1., 1.])
            group = report["groups"]["all"][q]
            self.assertIn("pathway_minus_sequence", group)
            self.assertEqual(set(group["paired"]), {*NAMES[1:], "stop"})
            self.assertEqual(set(report["midpoint"][q]["paired"]), set(NAMES[1:]))
        self.assertEqual(report["midpoint"]["costly"]["policies"]["orient"]["left_cents"], 565.)

    def test_exhaustion_and_absent_opportunities_are_not_successes(self):
        plan = {tick: dict(orient=[1]) for tick in range(9)}
        plan[90] = dict(sequence=[0, 2])
        rows = trajectory(0, plan, [90], names=NAMES)
        for row in rows[:9]:
            row["branches"] = [row["branches"][0]]*7
        result = summarize([rows])
        json.dumps(result, allow_nan=False)
        for q in CONDITIONS:
            first = result["selection"]["first"][q]
            for key in ("pair_conversion", "rare_conversion"):
                self.assertIsNone(first["policies"]["orient"][key])
                self.assertIsNone(first["paired"]["sequence"][key])
                self.assertEqual(result["selection"]["all"][q]["paired"]["sequence"][key],
                                 dict(delta=-1., ci95=[-1., -1.]))
            p = result["selection"]["all"][q]["policies"]["orient"]
            self.assertEqual(p["rare_offered_count"], 1)
            self.assertEqual(p["rare_affordable_count"], int(q != "costly"))
            self.assertEqual(p["rare_missed_count"], 1)
            self.assertEqual(p["rare_missed_affordable_count"], int(q != "costly"))
            self.assertEqual(p["pair_unaffordable_count"], int(q == "costly"))

    def test_selective_minus_flipped_keeps_the_ordered_arms_and_their_denominators(self):
        forward = dict(selective=[0, 2], flipped=[2])
        backward = dict(selective=[0], flipped=[2, 0])
        a = trajectory(0, {0: {}, 89: forward, 90: backward}, [89, 90], names=NAMES)
        b = trajectory(4, {89: forward, 90: backward, 179: backward}, [89, 90, 179], names=NAMES)
        a[0]["branches"] = [a[0]["branches"][0]]*7
        report = summarize([a, b])
        key = "selective_minus_flipped"
        for phase, net, future, converted, waste in (("first", 1.2, .5, 1., -2/3),
                                                    ("late", -.5, -.25, -1., 1.),
                                                    ("all", .35, .125, -.2, 1/6)):
            for section in ("groups", "extension", "selection"):
                self.assertIn(key, report[section][phase]["costly"])
            g = report["groups"][phase]["costly"][key]
            self.assertAlmostEqual(g["net"]["delta"], net)
            self.assertAlmostEqual(g["future"]["delta"], future)
            s = report["selection"][phase]["costly"][key]
            for field in ("pair_conversion", "rare_conversion"):
                self.assertIn(field, s)
                self.assertAlmostEqual(s[field]["delta"], converted)
            self.assertAlmostEqual(s["unhelpful"]["delta"], waste)
            self.assertAlmostEqual(report["extension"][phase]["costly"][key]["second"]["delta"], -waste)
        for q in CONDITIONS:
            interval = report["selection"]["all"][q][key]["pair_conversion"]["ci95"]
            self.assertAlmostEqual(interval[0], -1/3)
            self.assertEqual(interval[1], 0.)


if __name__ == "__main__":
    unittest.main()
