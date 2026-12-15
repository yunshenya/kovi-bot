"""Hand-check resource accounting and chronological slices, independent of inference."""
import unittest

from blind_evaluate import accounting, groups, resources


def incident(t, path, signal=0):
    # With channels 0 and 1, only 1 improves the outcome when the other is held fixed.
    def branch(h):
        return dict(actions=[0]*h+[1]*(5-h), hits=h)
    return dict(tick=t, passed=False, x=[[0, 0, 0, signal, 1, 0]], wiring=list(range(4)),
                targets=[0]*5, branches=[branch(h) for h in [0, 1, 2, 2, 1, 2, 2]],
                runs=[dict(adaptive=dict(path=path, before=200))])


class ResourceTests(unittest.TestCase):
    def test_repeat_clock_uses_device_ticks_matching_symptoms_and_fixed_other_evidence(self):
        rows = [incident(85, [0, 1]), incident(86, [0], 1), incident(90, [1, 0]),
                incident(96, [1, 0]), incident(97, [0]), dict(tick=99, passed=True)]
        rows[4]["runs"][0]["adaptive"]["before"] = 20
        rows.insert(-1, incident(98, []))
        rows[-2]["runs"][0]["adaptive"]["before"] = 19
        self.assertEqual(resources(rows, 0, "adaptive"), [2.95, 8, 3, 1, 1, 5])
        with self.assertRaisesRegex(ValueError, "exceeded"):
            resources([incident(t, [0, 1]) for t in range(8)], 0, "adaptive")

    def test_accounting_weights_streams_including_no_failure_and_uses_paired_differences(self):
        a = incident(90, [0])
        for name in ("local", "slow", "reset", "greedy", "drift"):
            a["runs"][0][name] = dict(path=[1], before=65)
        a["stream"] = 0
        summary = accounting([[a], [dict(stream=4, tick=0, passed=True)]], 0)
        self.assertEqual(summary["policies"]["adaptive"]["spend"], .1)
        self.assertEqual(summary["policies"]["adaptive"]["max_spend"], .2)
        pair = summary["paired"]["local"]["spend"]
        self.assertEqual(pair, dict(delta=-.225, ci95=[-.45, 0.]))

    def test_early_excludes_initial_and_ramps_without_restarting_the_clock(self):
        rows = [dict(stream=2, tick=t, from_id=int(t >= 100), to_id=int(t >= 90)+int(t >= 100),
                     mix=1. if t < 100 else min(1., (t-100)/15)) for t in range(180)]
        cuts = dict(groups([rows]))
        self.assertEqual([r["tick"] for r in cuts["early"][0]], list(range(90, 96)))
        self.assertEqual(cuts["late"][0], rows[90:])
        self.assertEqual(cuts["rapid"], [rows])
        self.assertEqual(cuts["steady"], [])


if __name__ == "__main__":
    unittest.main()
