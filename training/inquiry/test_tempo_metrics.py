"""Hand-priced opportunities and labelled transition boundaries."""
import json
import unittest

import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from tempo_data import NAMES
from tempo_metrics import minimum_price, modes, opportunities, summarize, tracking
from test_blind_metrics import hot, stream
from test_metrics import world


def sample():
    steady = stream(0)
    mixed = stream(3, (1, [0., .5, .9, 1., 1.]), (2, [1.]*8))
    for row in steady+mixed:
        row["passed"] = True
        s = row["snapshot"]
        s["balanced"] = hot(0)
        s["tempo"] = dict(p=s["adaptive"], fixed=hot(1), mode=hot(0), rate=.2 if row["stream"] else .1)
    for start, pred, rate in [(167, [1, 2, 0], .6), (172, [0, 1, 1, 1, 1, 1], .8)]:
        for i, k in enumerate(pred, start):
            mixed[i]["snapshot"]["tempo"].update(mode=hot(k), rate=rate)
    mixed[171]["snapshot"]["tempo"]["mode"] = hot(2)
    return [steady, mixed]


def failure(row, cash):
    # The least expensive branch gaining two future hits buys just channel 1.
    row.update(world(180*row["stream"]+row["tick"], []), passed=False, x=[[0]*32], runs=[])
    for prices, limit in CONDITIONS.values():
        policies = {name: dict(path=[0], before=limit, confidence=.8, cause=2, prediction=2) for name in NAMES}
        policies["tempo"].update(path=[], before=cash)
        policies["balanced"].update(path=[], before=60)
        row["runs"].append(dict(policies, prices=prices))


class TempoMetricsTests(unittest.TestCase):
    def test_ramp_does_not_include_the_settled_tail_or_reclassify_it_as_abrupt(self):
        streams = sample()
        weights = draws([0, 3])
        mode, ramp = modes(streams, weights)
        self.assertEqual(tuple(mode["order"]), ("stable", "abrupt", "gradual"))
        self.assertEqual(mode["confusion"], [[350, 0, 1], [1, 5, 0], [1, 1, 1]])
        self.assertEqual(mode["brier"], 8/360)
        self.assertEqual(mode["always_stable_brier"], 18/360)
        self.assertEqual(mode["by_mode"]["gradual"]["brier"], 4/3)
        self.assertEqual(mode["accuracy"], 356/360)
        self.assertEqual(mode["always_stable"], 351/360)
        self.assertEqual(mode["paired_accuracy"], dict(delta=5/360, ci95=[5/360]*2))
        self.assertAlmostEqual(mode["macro_recall"], (350/351+5/6+1/3)/3)
        self.assertEqual(mode["always_stable_macro_recall"], 1/3)
        self.assertAlmostEqual(mode["steady_only_rate"], .1)
        self.assertAlmostEqual(mode["by_mode"]["gradual"]["mean_rate"], .6)
        self.assertAlmostEqual(mode["by_mode"]["abrupt"]["mean_rate"], .8)
        self.assertEqual(mode["by_mode"]["gradual"]["mean_prediction"], [1/3]*3)
        self.assertEqual(np.flatnonzero(ramp[1]).tolist(), [167, 168, 169])
        scores = tracking(streams, ramp, weights)
        self.assertEqual(scores["gradual"]["ticks"], 5)
        self.assertEqual(scores["ramp"]["ticks"], 3)
        values = scores["ramp"]["policies"]
        self.assertEqual(tuple(values), ("tempo", "fixed", "balanced", "adaptive", "slow"))
        self.assertEqual([v["error_count"] for v in values.values()], [0, 1, 2, 0, 2])
        self.assertEqual(scores["ramp"]["paired"]["balanced"]["error"], dict(delta=-2/3, ci95=[-2/3]*2))
        self.assertIn("mode", streams[1][168]["snapshot"]["tempo"])
        streams[1][168]["snapshot"]["tempo"]["mode"] = [.25, 0., .75]
        self.assertEqual(modes(streams, weights)[0]["by_mode"]["gradual"]["brier"], 4.125/3)

    def test_rate_and_mode_probabilities_validate_before_argmax(self):
        for k, value in (("mode", [1, 1, 0]), ("mode", [-1, 1, 1]), ("rate", -.1), ("rate", 1.01),
                         ("rate", float("nan"))):
            streams = sample()
            streams[0][14]["snapshot"]["tempo"][k] = value
            with self.subTest(k=k, value=value), self.assertRaisesRegex(ValueError, "invalid"):
                modes(streams, draws([0, 3]))

    def test_future_gain_excludes_retry_but_net_includes_it_and_both_prices(self):
        prices = [20, 65, 50]
        # Extra retry and one future hit are not a two-step improvement.
        hits = [(0, 1), (1, 2)]+[(0, 1)]*5
        self.assertIsNone(minimum_price(hits, prices))
        # Gaining two future hits but losing a retry is worth one point.
        hits = [(1, 1)]*6+[(0, 3)]
        for cost in (50, 35):
            self.assertIsNone(minimum_price(hits, [20, 65, cost]))
        self.assertEqual(minimum_price(hits, [20, 65, 34]), 99)
        hits[6] = (1, 3)
        self.assertEqual(minimum_price(hits, prices), 115)
        hits[2] = (1, 4)
        hits[4] = (1, 3)
        self.assertEqual(minimum_price(hits, prices), 50)

    def test_both_miss_rates_share_the_full_failure_denominator_and_paired_draws(self):
        first, second = sample()
        failure(first[89], 65)
        failure(second[89], 64)
        failure(second[90], 1)
        second[89]["runs"][0]["balanced"]["path"] = [0]
        # Repeating the second stream changes the denominator.
        sampled = np.array([[1, 1]]*10+[[0, 2]]*10)
        report = opportunities([first, second], sampled)
        a = report["all"]["costly"]
        self.assertEqual(a["failures"], 3)
        self.assertEqual(a["policies"]["tempo"], dict(missed_affordable=1/3, missed_any=1.,
                                                      missed_affordable_count=1, missed_any_count=3))
        self.assertEqual(a["paired"]["balanced"]["missed_affordable"], dict(delta=1/3, ci95=[0., 1/3]))
        self.assertAlmostEqual(a["paired"]["balanced"]["missed_any"]["delta"], 1/3)
        self.assertEqual(a["paired"]["balanced"]["missed_any"]["ci95"], [1/3, .5])
        self.assertEqual(report["all"]["standard"]["policies"]["tempo"]["missed_affordable_count"], 2)
        self.assertEqual(report["first"]["costly"]["failures"], 2)
        self.assertEqual(report["first"]["costly"]["policies"]["tempo"]["missed_affordable"], .5)
        self.assertEqual(report["late"]["costly"]["policies"]["tempo"]["missed_any"], 1.)
        failure(second[91], 65)
        more = opportunities([first, second], sampled)["late"]["costly"]
        self.assertEqual(more["failures"], 2)
        self.assertEqual(more["policies"]["tempo"]["missed_any_count"], 2)

    def test_full_output_preserves_old_missed_and_treats_the_first_ninety_separately(self):
        streams = sample()+[stream(2)]
        for row in streams[2]:
            row.update(passed=True)
            row["snapshot"].update(tempo=dict(p=hot(0), mode=hot(0), fixed=hot(0), rate=0.), balanced=hot(0))
        for rows, tick in zip(streams, [89, 172, 90], strict=True):
            failure(rows[tick], 20)
        streams[0][89]["runs"][0]["tempo"]["path"] = [0]
        result = summarize(streams)
        json.dumps(result, allow_nan=False)
        groups = result["groups"]
        self.assertEqual(tuple(groups["all"]["costly"]["policies"]), (*NAMES, "stop"))
        self.assertEqual(groups["first"]["costly"]["failures"], 1)
        self.assertEqual(groups["first"]["costly"]["policies"]["tempo"]["net"], 1.8)
        self.assertEqual(groups["first"]["standard"]["policies"]["tempo"]["net"], 2.)
        self.assertEqual(groups["all"]["costly"]["policies"]["tempo"]["missed"], 2/3)
        self.assertEqual(result["tracking"]["abrupt"]["changes"], 1)
        self.assertEqual(result["opportunities"]["all"]["costly"]["policies"]["tempo"]["missed_any_count"], 2)
        self.assertEqual(result["resources"]["costly"]["policies"]["tempo"]["unhelpful_channels"], 1/3)


if __name__ == "__main__":
    unittest.main()
