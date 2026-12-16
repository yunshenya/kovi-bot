"""Hand-scored paths for necessary combinations and the incremental second bill."""
import json
import unittest

from blind_data import CONDITIONS
from metrics import verify_outcomes
from pathway_data import NAMES
from pathway_metrics import FIELDS, classify, summarize
from test_blind_metrics import stream
from test_horizon_metrics import annotate
from test_pivot_metrics import incident


def trajectory(index, plan, required=(), *, names=NAMES):
    rows = annotate(stream(index))
    wallets = [dict.fromkeys(names, limit) for _, limit in CONDITIONS.values()]
    for tick, paths in sorted(plan.items()):
        row = rows[tick]
        incident(row, paths, names)
        if tick in required:
            # Leave only [0, 2] qualifying, in either order.
            traces = row["branches"]
            traces[2] = traces[3] = traces[0]
        for run, wallet in zip(row["runs"], wallets, strict=True):
            for name in names:
                choice = run[name]
                choice["before"] = wallet[name]
                wallet[name] -= sum(run["prices"][i] for i in choice["path"])
                choice["after"] = wallet[name]
    return rows


def scores(row):
    records, _ = classify(row["runs"][0], verify_outcomes(row), row["branches"])
    return {name: dict(zip(FIELDS, rec[-len(FIELDS):], strict=True))
            for name, rec in zip(NAMES, records, strict=True)}


class PathwayMetricsTests(unittest.TestCase):
    def test_necessary_pair_lost_at_exactly_one_stage_including_unaffordable_purchases(self):
        paths = dict(pathway=[0, 2], single=[0], commit=[0, 1], fixed=[1], no_reserve=[1],
                     eager=[1, 2], rare=[2, 0], realize=[2, 1], outlook=[2], adaptive=[0])
        row = trajectory(0, {0: paths}, [0])[0]
        run = row["runs"][0]
        for name in NAMES:
            cash = dict(myopic=69, no_reserve=69, adaptive=69, commit=85, eager=115, realize=115).get(name, 70)
            run[name].update(before=cash, after=cash-sum(run["prices"][k] for k in paths.get(name, [])))
        values = scores(row)
        expected = dict(pair_unaffordable={"myopic", "no_reserve", "adaptive"},
                        pair_skipped={"sequence", "focused", "locked"},
                        pair_wrong_first={"fixed", "eager"}, pair_abandoned={"single", "outlook"},
                        pair_wrong_second={"commit", "realize"}, pair_completed={"pathway", "rare"})
        for field, arms in expected.items():
            self.assertEqual({k for k, v in values.items() if v[field]}, arms, field)
        self.assertEqual({k for k, v in values.items() if v["pair_paid"]}, set(paths))
        # A direct solution exists, even for scoring a wallet that cannot afford it.
        run["myopic"].update(before=64, after=64)
        row["branches"][2] = row["branches"][5]
        for v in scores(row).values():
            self.assertFalse(any(v[k] for k in (*expected, "pair_paid")))

    def test_second_bill_compares_against_stopping_after_the_actual_first_reading(self):
        paths = dict(pathway=[0, 1], commit=[1, 0], fixed=[1, 2], myopic=[2, 1], single=[1])
        row = trajectory(0, {0: paths})[0]
        row["branches"][3] = row["branches"][2]
        values = scores(row)
        # [1, 0] beats buying nothing but wastes its second payment.
        # [2, 1] has negative total gain but the second payment helps.
        self.assertFalse(values["commit"]["unhelpful"])
        self.assertTrue(values["myopic"]["unhelpful"])
        for name, expected in {"pathway": (65, 0, 0), "commit": (20, 1, 20), "fixed": (50, 1, 50),
                               "myopic": (65, 0, 0), "single": (0, 0, 0), "sequence": (0, 0, 0)}.items():
            self.assertEqual(tuple(values[name][k] for k in ("second_cost", "unhelpful_second",
                                                             "unhelpful_second_cost")), expected, name)
        # A second observation worth exactly its price has zero incremental net.
        row["runs"][0]["prices"] = [20, 65, 100]
        row["runs"][0]["eager"].update(path=[0, 2], after=480)
        self.assertTrue(scores(row)["eager"]["unhelpful_second"])

    def test_phase_contrasts_keep_all_initial_failures_and_resample_whole_streams(self):
        a = trajectory(0, {89: dict(pathway=[0, 2], sequence=[0], commit=[0, 1], rare=[2], realize=[1]),
                           90: dict(pathway=[1, 2], sequence=[1], commit=[2, 1])}, [89])
        b = trajectory(4, {89: dict(pathway=[0, 1], sequence=[1, 0], adaptive=[1]),
                           90: dict(sequence=[0, 2]), 179: dict(pathway=[1])}, [90])
        report = summarize([a, b])
        json.dumps(report, allow_nan=False)
        for phase, count, delta in (("all", 5, 0.), ("first", 2, .5), ("late", 3, -1/3)):
            for q in CONDITIONS:
                s = report["selection"][phase][q]
                self.assertEqual(s["failures"], count)
                self.assertEqual(set(s["paired"]), set(NAMES[1:]))
                self.assertEqual(s["paired"]["sequence"]["pair_completed"]["delta"], delta)
                for v in s["policies"].values():
                    self.assertEqual(v["pair_required_count"], sum(v[k+"_count"] for k in
                                     ("pair_unaffordable", "pair_skipped", "pair_wrong_first",
                                      "pair_abandoned", "pair_wrong_second", "pair_completed")))
        high = report["selection"]["all"]["costly"]
        self.assertEqual(high["paired"]["sequence"]["pair_completed"]["ci95"], [-1/3, .5])
        self.assertEqual(high["paired"]["sequence"]["second_cost"], dict(delta=.19, ci95=[-5/300, .5]))
        self.assertEqual(high["policies"]["pathway"]["purchased_count"], 4)
        self.assertEqual(high["policies"]["pathway"]["second_cost"], .33)
        self.assertEqual(high["policies"]["pathway"]["unhelpful_second_cost"], .1)
        self.assertEqual(report["selection"]["all"]["standard"]["policies"]["pathway"]["second_cost"], .064)
        self.assertEqual(set(report["midpoint"]["costly"]["paired"]), set(NAMES[1:]))
        mid = report["midpoint"]["costly"]["policies"]
        self.assertEqual((mid["pathway"]["left_cents"], mid["sequence"]["left_cents"]), (522.5, 547.5))
        g = report["groups"]["all"]["costly"]
        self.assertEqual(set(g["paired"]), {*NAMES[1:], "stop"})
        for name in ("rare", "realize", "outlook", "adaptive"):
            self.assertIn("sequence_minus_"+name, g)
            self.assertAlmostEqual(g["sequence_minus_"+name]["net"]["delta"],
                                   g["policies"]["sequence"]["net"]-g["policies"][name]["net"])

    def test_focused_contrast_recomputes_differences_on_the_same_resampled_streams(self):
        a = trajectory(0, {89: dict(focused=[2, 0], locked=[0, 1]), 90: {}}, [89])
        b = trajectory(4, {89: {}, 90: dict(locked=[0, 2]), 179: {}}, [90])
        report = summarize([a, b])
        for phase, delta in (("all", 0.), ("first", .5), ("late", -1/3)):
            for q in CONDITIONS:
                for section in ("selection", "groups", "extension"):
                    self.assertIn("focused_minus_locked", report[section][phase][q])
                s = report["selection"][phase][q]["focused_minus_locked"]
                self.assertEqual(s["pair_completed"]["delta"], delta)
        # One stream gains 1.15 over two failures. The other loses .30 over three.
        g = report["groups"]["all"]["costly"]["focused_minus_locked"]
        self.assertAlmostEqual(g["net"]["delta"], .17)
        for value, expected in zip(g["net"]["ci95"], (-.1, .575), strict=True):
            self.assertAlmostEqual(value, expected)
        s = report["selection"]["all"]["costly"]["focused_minus_locked"]
        self.assertEqual(s["pair_completed"]["ci95"], [-1/3, .5])
        self.assertEqual(s["unhelpful_second_cost"], dict(delta=-.13, ci95=[-.325, 0.]))
        e = report["extension"]["all"]["costly"]["focused_minus_locked"]
        self.assertEqual(e["second_net"], dict(delta=.39, ci95=[-1/6, 1.225]))


if __name__ == "__main__":
    unittest.main()
