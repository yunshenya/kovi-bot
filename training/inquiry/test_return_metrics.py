"""Hand-scored visits, including off-by-one recovery and clustered deletions."""
from copy import deepcopy
import json
import unittest

from return_metrics import summarize


def one_hot(k):
    return [float(i == k) for i in range(3)]


def sequence(stream=3, lengths=(30,)*6):
    route = [0, 1, 2, 0, 1, 0]
    phases = (["repeat"]*3 if stream % 4 == 0 else ["gradual", "replace", "repeat"])
    rows, last = [], [0, 1, 2]
    for site, phase, n in zip(route, ["first"]*3+phases, lengths, strict=True):
        source = last[site]
        target = (source+1) % 3 if phase in ("replace", "gradual") else source
        last[site] = target
        for t in range(n):
            available = phase != "first"
            memory = dict(selected=one_hot(target), fresh=one_hot(source), fixed=one_hot(0),
                          soft=[.5, .5, 0.], old=one_hot(source) if available else None,
                          weight=.5, active=available, erased=False)
            rows.append(dict(stream=stream, tick=len(rows), site=site, phase=phase, from_id=source,
                             to_id=target, mix=min(t/19, 1.) if phase == "gradual" else 1., memory=memory))
    return rows


class ReturnMetricsTests(unittest.TestCase):
    def test_current_mixture_and_three_consecutive_hits_after_midpoint(self):
        rows = sequence()
        # Local ticks 10 and 11 match, tick 12 breaks the run, then 13..15 match.
        rows[102]["memory"]["selected"] = one_hot(0)
        result = summarize([rows])
        json.dumps(result, allow_nan=False)
        p = result["gradual"]["policies"]
        self.assertAlmostEqual(p["selected"]["brier"], 2*(2470-7**2+12**2)/(19**2*30))
        self.assertAlmostEqual(p["fresh"]["brier"], (2*2470/19**2+20)/30)
        self.assertEqual((p["selected"]["error"], p["fresh"]["error"]), (11/30, 20/30))
        self.assertEqual((p["selected"]["delay"], p["fresh"]["delay"]), (5, 20))
        self.assertEqual((p["selected"]["censored"], p["fresh"]["censored"]), (0, 1))
        self.assertEqual(result["repeat"]["policies"]["selected"]["delay"], 2)
        self.assertEqual(result["repeat"]["policies"]["soft"]["error"], 1.)
        self.assertEqual(result["repeat"]["policies"]["soft"]["brier"], .5)
        self.assertEqual(result["replace"]["paired"]["fresh"]["brier"]["delta"], -2.)
        self.assertEqual(result["replace"]["paired"]["fixed"]["error"]["delta"], -1.)
        self.assertEqual(result["repeat"]["paired"]["soft"]["delay"]["delta"], -28.)
        rows[100]["mix"] = .5
        tied = summarize([rows])["gradual"]["policies"]
        self.assertEqual(tied["selected"]["error"], 11/30)
        self.assertEqual(tied["fresh"]["delay"], 20)

    def test_first_activation_late_restart_retention_and_false_erasure(self):
        rows = sequence()
        # Shadow copy persists after dropping a previously restarted memory.
        for r in rows[152:]:
            r["memory"].update(active=False, weight=.99, erased=r["tick"] == 152)
        for r in rows[120:125]:
            r["memory"]["weight"] = .499
        for r in rows[90:120]:
            r["memory"].update(weight=.1, active=r["tick"] < 107, erased=r["tick"] == 107)
        result = summarize([rows])
        self.assertEqual(result["first"]["memory"]["available"], 0)
        self.assertEqual(result["first"]["visits"], 3)
        self.assertEqual(result["gradual"]["memory"]["erased"], 1)
        self.assertEqual(result["replace"]["memory"]["retained"], 1)
        self.assertEqual(result["replace"]["memory"]["late_restart"], 1)
        self.assertEqual(result["repeat"]["memory"]["false_erased"], 1)
        self.assertEqual((result["all_returns"]["visits"], result["all_returns"]["ticks"]), (3, 90))
        self.assertEqual(result["all_returns"]["memory"],
                         dict(available=3, restarted=1, late_restart=1, restart_ticks=27,
                              retained=1, erased=2, false_erased=1))

    def test_confirmation_counts_only_genuine_losses_and_uses_the_matching_action(self):
        from return_evaluate import promote

        rows = sequence()
        for r in rows:
            t, m = r["tick"], r["memory"]
            m.update(erased=t in (92, 121, 151), selected=m["fresh"])
            r["confirmed"] = dict(active=m["active"] and t not in range(97, 120), erased=t == 97,
                                  suspended=t in (121, 151, 152, 155), resumed=t in (122, 153, 156),
                                  selected=one_hot(r["to_id"]))
        rows[121]["runs"] = [dict(selected="immediate", confirmed="delayed")]
        promote([rows])
        run = rows[121]["runs"][0]
        self.assertEqual(rows[121]["memory"]["single"], one_hot(1))
        self.assertEqual(rows[121]["memory"]["selected"], one_hot(2))
        self.assertEqual((run["selected"], run["single"]), ("delayed", "immediate"))
        report = summarize([rows], ("selected", "single"))
        self.assertEqual(report["replace"]["paired"]["single"]["error"]["delta"], -1.)
        m = report["all_returns"]["memory"]
        self.assertEqual((m["suspended"], m["resumed"], m["reactivated"]), (4, 3, 2))
        self.assertEqual((m["valid"], m["stale"]), (1, 2))
        self.assertEqual((m["single_discarded_valid"], m["selected_discarded_valid"]), (1, 0))
        self.assertEqual((m["single_retained_stale"], m["selected_retained_stale"]), (0, 1))

    def test_bootstrap_resamples_whole_streams_within_strata(self):
        # The three complete misses in stream 0 are always sampled together.
        # Stream 3 contributes one unchanged return to every bootstrap draw.
        a = sequence(0)
        b = sequence(4, (28, 28, 28, 34, 30, 32))
        for r in a[90:]:
            r["memory"]["selected"] = one_hot(2)
        q = summarize([a, b, sequence(3)])["repeat"]
        self.assertEqual((q["streams"], q["ticks"], q["visits"]), (3, 216, 7))
        self.assertEqual(q["policies"]["selected"]["censored"], 3)
        paired = q["paired"]["fresh"]
        self.assertEqual(paired["error"], dict(delta=90/216, ci95=[0., 180/210]))
        self.assertEqual(paired["brier"], dict(delta=180/216, ci95=[0., 360/210]))
        self.assertEqual(paired["delay"], dict(delta=84/7, ci95=[0., 168/7]))
        self.assertEqual(paired["miss_rate"], dict(delta=3/7, ci95=[0., 6/7]))
        self.assertIsNone(summarize([a, b])["gradual"])

    def test_reject_duplicate_disordered_or_invalid_streams(self):
        rows = sequence()
        for sequences in ([], [rows, rows], [rows[:-1]], [rows[::-1]]):
            with self.assertRaises(ValueError):
                summarize(sequences)
        for t, field, value in ((84, "site", 3), (59, "tick", 60), (60, "stream", 4), (98, "phase", "first"),
                                (96, "mix", -.1), (103, "mix", 0.), (108, "to_id", 3)):
            bad = deepcopy(rows)
            bad[t][field] = value
            with self.subTest(t=t, field=field), self.assertRaises(ValueError):
                summarize([bad])
        for values in ([0., .5, .49], [.6, .6, -.2], [0., float("nan"), 1.], [.5, .5]):
            rows[150]["memory"]["fresh"] = values
            with self.assertRaises(ValueError):
                summarize([rows])
        bad = sequence()
        bad[150]["memory"]["erased"] = bad[165]["memory"]["erased"] = True
        with self.assertRaisesRegex(ValueError, "erase"):
            summarize([bad])


if __name__ == "__main__":
    unittest.main()
