"""Hand-scored regime transitions, truncated ramps and clustered changes."""
from copy import deepcopy
import json
import unittest

from blind_metrics import summarize


def hot(i):
    return [float(j == i) for j in range(3)]


def stream(index, *changes):
    """Initial regime 0 fills the space before the supplied tail segments."""
    length = 180-sum(len(mix) for _, mix in changes)
    rows, source = [], 0
    for target, mix in ((0, [1]*length), *changes):
        for weight in mix:
            observed = target if weight >= .5 else source
            forecasts = dict(adaptive=hot(observed), local=hot(observed), slow=hot(source),
                             reset=[.5, .5, 0.])
            rows.append(dict(stream=index, tick=len(rows), from_id=source, to_id=target,
                             mix=weight, snapshot=forecasts))
        source = target
    return rows


class BlindMetricsTests(unittest.TestCase):
    def test_gradual_midpoint_streak_and_false_switches_across_segments(self):
        rows = stream(3, (1, [0., .25, .5, .75]+[1.]*6))
        # A premature switch and correction, then two right, one wrong, three right.
        rows[170]["snapshot"]["adaptive"] = hot(1)
        rows[174]["snapshot"]["adaptive"] = hot(0)
        report = summarize([rows])
        json.dumps(report, allow_nan=False)
        self.assertIsNone(report["steady"])
        self.assertIsNone(report["abrupt"])
        self.assertIsNone(report["rapid"])
        g = report["gradual"]
        self.assertEqual((g["ticks"], g["changes"], g["stable_pairs"]), (10, 1, 9))
        p = g["policies"]
        self.assertEqual(p["adaptive"], dict(error=.2, brier=4.75/10, delay=5., censored=0,
                                             miss_rate=0., false_switch=4/9))
        self.assertEqual((p["local"]["delay"], p["local"]["false_switch"]), (2, 0.))
        self.assertEqual((p["reset"]["error"], p["slow"]["error"]), (.8, .8))
        self.assertEqual(g["paired"]["local"]["delay"], dict(delta=3., ci95=[3., 3.]))
        self.assertEqual(g["paired"]["reset"]["miss_rate"]["delta"], -1.)
        all_rows = report["all"]
        self.assertEqual((all_rows["ticks"], all_rows["changes"], all_rows["stable_pairs"]), (180, 1, 178))
        self.assertEqual(all_rows["policies"]["adaptive"]["false_switch"], 4/178)

    def test_truncated_changes_and_steady_stream_have_distinct_denominators(self):
        steady = stream(0)
        steady[-1]["snapshot"]["adaptive"] = hot(2)
        rapid = stream(2, (1, [1]*5), (2, [1]*2))
        for r in rapid[-5:-2]:
            r["snapshot"]["adaptive"] = hot(0)
        tail = stream(3, (1, [0., .25]))
        tail[-1]["snapshot"]["adaptive"] = hot(1)
        report = summarize([steady, rapid, tail])
        s = report["steady"]
        self.assertEqual((s["ticks"], s["changes"], s["stable_pairs"]), (180, 0, 179))
        self.assertEqual(s["policies"]["adaptive"]["false_switch"], 1/179)
        self.assertIsNone(s["policies"]["adaptive"]["delay"])
        self.assertIsNone(s["paired"]["local"]["miss_rate"])
        r = report["rapid"]
        self.assertEqual((r["streams"], r["ticks"], r["changes"]), (1, 180, 2))
        self.assertEqual(r["policies"]["adaptive"]["delay"], 3.5)
        self.assertEqual(r["policies"]["adaptive"]["censored"], 2)
        self.assertEqual(r["policies"]["local"]["censored"], 1)
        self.assertEqual(report["abrupt"]["ticks"], 7)
        self.assertEqual(report["abrupt"]["paired"]["local"]["miss_rate"]["delta"], .5)
        g = report["gradual"]
        self.assertEqual((g["ticks"], g["changes"]), (2, 0))
        self.assertEqual(g["policies"]["adaptive"]["error"], .5)
        self.assertIsNone(g["policies"]["adaptive"]["miss_rate"])
        self.assertIsNone(g["paired"]["local"]["delay"])
        self.assertEqual(report["all"]["policies"]["adaptive"]["error"], 5/540)

    def test_whole_stream_resampling_preserves_strata_and_change_counts(self):
        a = stream(1, (1, [1]*5), (2, [1]*4))
        for r in a[-9:]:
            r["snapshot"]["adaptive"] = hot(0)
        b = stream(5, (2, [1]*5))
        c = stream(3, (1, [1]*10))
        # Both misses in A enter a draw together. C has its own stratum.
        g = summarize([a, b, c])["abrupt"]
        self.assertIsNotNone(g)
        self.assertEqual((g["streams"], g["ticks"], g["changes"], g["stable_pairs"]), (3, 24, 4, 20))
        self.assertEqual(g["policies"]["slow"]["censored"], 4)
        p = g["paired"]["local"]
        self.assertEqual(p["error"], dict(delta=9/24, ci95=[0., 18/28]))
        self.assertEqual(p["brier"], dict(delta=18/24, ci95=[0., 36/28]))
        self.assertEqual(p["delay"], dict(delta=5/4, ci95=[0., 10/5]))
        self.assertEqual(p["miss_rate"], dict(delta=2/4, ci95=[0., 4/5]))

    def test_reject_missing_disordered_and_impossible_forecasts(self):
        rows = stream(3, (1, [0., .25, .5, 1.]), (2, [1.]*6))
        for batch in ([], [rows, rows], [rows[:-1]], [rows[::-1]]):
            with self.assertRaises(ValueError):
                summarize(batch)
        for t, key, value in ((7, "tick", 8), (34, "stream", 1), (170, "mix", .1),
                              (171, "mix", -.01), (172, "mix", .1), (173, "mix", .9),
                              (174, "mix", 1.1), (175, "to_id", 3), (174, "from_id", 2)):
            bad = deepcopy(rows)
            bad[t][key] = value
            with self.subTest(t=t, key=key, value=value), self.assertRaises(ValueError):
                summarize([bad])
        for p in ([.1, .1, .79], [-.1, .7, .4], [.5, .5], [0., 1., float("nan")]):
            rows[100]["snapshot"]["local"] = p
            with self.assertRaises(ValueError):
                summarize([rows])


if __name__ == "__main__":
    unittest.main()
