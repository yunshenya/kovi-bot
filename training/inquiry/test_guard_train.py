"""Hand-calculated practice outcomes for the purchase and attribution guards."""
import unittest

import guard_train as guard


def node(right, trust):
    # Class 2 overlaps class 6, but only the complete set is correct.
    posterior = [0.]*15
    posterior[5 if right else 1] = 1.
    return dict(gain=[0., .25, .21], trust=trust, posterior=posterior)


def world(i, family, conflict=False):
    # Distinct IDs ending in slot zero receive the standard quote.
    scores = [node(False, .75) for _ in range(7)]
    scores[6] = node(True, .90)
    run = dict(prices=[4, 12, 10], option=[0., .125, 0.], decision=dict(path=[1, 2]))
    return dict(world=4*i, family=family, causes=6, x=[[0., 0., 0., float(conflict)]],
                scores=scores, runs=[run], branches=[dict(hits=n) for n in [2, 0, 1, 0, 0, 0, 3]])


def model(permit):
    grid = [[False]*4 for _ in range(3)]
    grid[1][1] = permit
    return dict(reserve=.25, allow=grid)


class GuardTests(unittest.TestCase):
    def test_quote_cycles_by_world_id_excluding_novel_price(self):
        row = dict(runs=["standard", "cheap", "costly", "scarce", "novel"])
        ids = [7, 8, 12, 2, 1, 9, (3 << 32)+3]
        self.assertEqual([guard.selected(dict(row, world=i)) for i in ids],
                         ["scarce", "standard", "standard", "costly", "cheap", "cheap", "scarce"])

    def test_first_surplus_uses_positive_option_reserve_and_exact_edges(self):
        r = world(0, "jam")
        run = guard.selected(r)
        # .25 + .125 - .25*(1-.75) - .12 = .1925.
        self.assertEqual(guard.group(r, run, .25), (1, 1))
        self.assertTrue(guard.allowed(r, run, model(True)))
        run["option"][1] = -.6
        for gain, bucket in [(.21, 0), (.22, 1), (.37, 2), (.62, 3)]:
            r["scores"][0]["gain"][1] = gain
            self.assertEqual(guard.group(r, run, 0.), (1, bucket))
        asymmetric = model(False)
        asymmetric["allow"][1][2] = True
        self.assertTrue(guard.allowed(r, run, asymmetric))
        r["scores"][0]["gain"][1] = .12
        with self.assertRaisesRegex(ValueError, "nonpositive"):
            guard.group(r, run, 0.)
        run["decision"]["path"] = []
        self.assertIsNone(guard.group(r, run, .25))
        self.assertFalse(guard.allowed(r, run, model(True)))

    def test_lower_bounds_require_support_and_sample_variance(self):
        self.assertIsNone(guard.lower([1.]*29))
        self.assertEqual(guard.lower([1.]*30), 1.)
        # Using population variance instead gives +.0001752 and would allow purchase.
        self.assertAlmostEqual(guard.lower([.95]*20+[-1.05]*10), -.0046654427389915)
        self.assertIsNone(guard.wilson(29, 29))
        self.assertIsNotNone(guard.wilson(30, 30))
        self.assertAlmostEqual(guard.wilson(30, 28), .8172707302095977)
        self.assertAlmostEqual(guard.wilson(30, 27), .7744836077886771)

    def test_both_families_must_gain_after_paying_for_the_full_path(self):
        rows = [world(i, "jam" if i < 30 else "ring") for i in range(60)]
        grid, report = guard.fit_purchase(rows, .25)
        self.assertEqual(grid, model(True)["allow"])
        # Mask 6 gains one hit over stopping. Mask 2 alone loses one.
        self.assertEqual(report[5], dict(first=1, bin=1, n=[30, 30], lower=[.78, .78]))
        limited, counts = guard.fit_purchase(rows[:-1], .25)
        self.assertFalse(limited[1][1])
        self.assertEqual(counts[5]["lower"], [.78, None])
        for r in rows[30:]:
            r["branches"][6]["hits"] = 2
        failed, counts = guard.fit_purchase(rows, .25)
        self.assertFalse(failed[1][1])
        self.assertEqual(counts[5]["lower"], [.78, -.22])
        for r in rows:
            r["family"] = "ring" if r["family"] == "jam" else "jam"
        self.assertFalse(guard.fit_purchase(rows, .25)[0][1][1])

    def test_diagnosis_requires_both_wilson_bounds_within_each_conflict_group(self):
        rows = []
        for conflict in (False, True):
            for family in ("normal", "fading"):
                for i in range(30):
                    r = world(len(rows), family, conflict)
                    r["scores"][6] = node(family == "normal" or i < (27 if conflict else 28), .90)
                    rows.append(r)
        # Keeping this error yields 28/31, below the Wilson requirement.
        extra = world(len(rows), "fading")
        extra["scores"][6] = node(False, .69)
        thresholds, report = guard.fit_acceptance([*rows, extra], model(True))
        self.assertEqual(thresholds, [.70, 1.])
        self.assertEqual(report[0]["n"], [30, 30])
        self.assertAlmostEqual(report[0]["lower"][1], .8172707302095977)
        self.assertIsNone(report[1])
        for r in rows:
            r["family"] = "fading" if r["family"] == "normal" else "normal"
        self.assertEqual(guard.fit_acceptance(rows, model(True))[0], [.50, 1.])

    def test_blocked_probes_revert_to_root_trust_and_prediction(self):
        rows = [world(i, "swap" if i < 30 else "fading_ring") for i in range(61)]
        for i, r in enumerate(rows):
            r["scores"][0] = node(i < 58, .61 if i < 60 else .60)
            r["scores"][6] = node(False, .95)
        # A blocked reading contributes neither its prediction nor its confidence.
        self.assertEqual(guard.fit_acceptance(rows, model(False))[0], [.61, 1.])
        self.assertEqual(guard.fit_acceptance(rows[:59], model(False))[0], [1., 1.])


if __name__ == "__main__":
    unittest.main()
