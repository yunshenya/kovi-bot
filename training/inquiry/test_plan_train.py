"""Hand-scored counterfactuals for the two-stage planner. No data or weights needed."""
import math
import unittest

import torch

import plan_train as plan


def world(cause=6):
    x = [[float(mask >> j & 1) for j in range(3)] + [0.]*29 for mask in range(7)]
    # After the first probe its own predicted score is deliberately largest.
    for mask, scores in ((0, [.03, .18, .04]), (1, [.90, .14, .18]),
                         (2, [.07, .90, .08]), (4, [.04, .12, .90])):
        x[mask][3:6] = scores
    for mask, row in enumerate(x):
        row[6] = .5
        row[16] = mask/6
        row[17+mask] = 1.
    x[3][6], x[5][6] = .25, 1.
    return dict(x=x, causes=cause, branches=[dict(hits=n) for n in (1, 3, 4, 5, 2, 1, 0)])


def gain(x):
    return x[..., 3:6]


class PlanTrainingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def test_marginal_compares_the_current_set_with_its_children(self):
        sample = world()
        x, changes = plan.marginal([sample])
        self.assertEqual(x.tolist(), [sample["x"][i] for i in (0, 1, 2, 4)])
        self.assertEqual(changes.tolist(), [[2, 3, 1], [0, 2, -2], [1, 0, -4], [-1, -2, 0]])

    def test_ties_stop_and_second_probe_excludes_the_first(self):
        net = torch.tensor([[0., 1e-12, -.1], [.1, .1, 0.], [0., .2, .2+5e-13], [-.1, 0., 2e-12]])
        self.assertEqual(plan.buy(net).tolist(), [0, 1, 2, 4])
        x = plan.encode([world()])
        self.assertEqual(plan.second(gain, x, torch.tensor([.04, .12, .10])).tolist(), [[4, 1, 0]])

    def test_opportunity_keeps_harmful_followups_and_hides_their_results(self):
        a, b = world(), world(2)
        b["branches"][5]["hits"] = 5
        b["x"][1][5] = 0.  # After observation, switch to the cross-check.
        x, y = plan.opportunities([a, b], gain)
        self.assertEqual(x.shape, (8, 32))
        # This head sees the price and the original evidence only.
        torch.testing.assert_close(x[::2], x[1::2])
        for i, cents in enumerate(plan.PRICES.values()):
            self.assertEqual(x[2*i].tolist(), [c/100 for c in cents] + a["x"][0][3:])
        # For a at standard prices the second experiment loses two hits.
        # Its realized loss includes only the extra .10, not the first .04.
        torch.testing.assert_close(y[::2], torch.tensor([
            [-2.10, .96, 0.], [-2.02, .99, -2.03], [0., 0., 0.], [0., .98, -1.02]]))
        self.assertAlmostEqual(y[1, 0].item(), 1.88)

    def test_reliability_supervises_exact_causes_only_after_prediction(self):
        a, b = world(), world(5)
        b["branches"][0]["hits"] = 4
        weight = torch.tensor(math.log(14), requires_grad=True)
        x, y = plan.reliability([a, b], lambda z: (z[..., 17:]*weight).softmax(-1))
        self.assertFalse(x.requires_grad)
        torch.testing.assert_close(x[:7], x[7:])
        torch.testing.assert_close(x[:7, :17], plan.encode([a])[0, :, :17])
        expected = torch.full((7, 15), 1/28)
        expected[range(7), range(7)] = .5
        torch.testing.assert_close(x[:7, 17:], expected)
        self.assertEqual(y.shape, (14, 1))
        self.assertEqual(y.nonzero().tolist(), [[5, 0], [11, 0]])

    def test_platt_matches_two_observed_frequencies_and_rejects_inversion(self):
        logits = torch.tensor([-1.]*4+[1.]*4, requires_grad=True)
        labels = torch.tensor([1., 0., 0., 0., 1., 1., 0., 0.])
        # The target log odds at -1 and +1 are -log(3) and zero.
        slope, intercept = plan.platt(logits, labels)
        self.assertAlmostEqual(slope, math.log(3)/2, delta=1e-4)
        self.assertAlmostEqual(intercept, -math.log(3)/2, delta=1e-4)
        self.assertIsNone(logits.grad)
        with self.assertRaisesRegex(ValueError, "unstable"):
            plan.platt(logits, 1-labels)

    def test_realized_path_pays_once_and_uses_final_confidence(self):
        seen = []

        def option(x):
            seen.append(x[0].tolist())
            return torch.tensor([[.10, -.80, 0.]]).expand(len(x), -1)

        runs = list(plan.choices([world()], gain, option, lambda x: x[..., 17:],
                                 lambda x: x[..., 6:7], 2., -1.))
        self.assertEqual(seen, [[c/100 for c in cents]+world()["x"][0][3:] for cents in plan.PRICES.values()])
        # At standard prices observation wins on option value. It leads to
        # an experiment. At low prices cross-check wins, then observation.
        for run, score, net, logit, correct in [(runs[0], .09, -.14, 1., 1.), (runs[1], .15, 3.96, -.5, 0.)]:
            expected = [score, .5, net, 1/(1+math.exp(-logit)), correct, 0.]
            torch.testing.assert_close(torch.stack(run).flatten(), torch.tensor(expected))
        self.assertEqual(runs[2][2].item(), 0.)  # At high prices both purchases stop.

    def test_reserve_prices_uncertainty_and_prefers_the_smallest_tied_margin(self):
        score = torch.tensor([.01, .024, .06, .06])
        p = torch.tensor([.5, .5, .7, .5])
        outcome = torch.tensor([-4., -1., 2., 1.])
        reserve, grid = plan.guard([(score, p, outcome), (score, p, torch.zeros_like(outcome))])
        self.assertEqual(reserve, .05)
        self.assertEqual(grid, {0: -.25, 2: .25, 5: .375, 10: .375, 15: .25, 20: 0., 30: 0., 50: 0.})
        self.assertEqual(plan.guard([(score, p, outcome.abs())])[0], 0.)

    def test_cutoff_cycles_prices_after_reserve_and_requires_support(self):
        def batch(n):
            # Even worlds stop at the reserve boundary. Odd worlds buy.
            index = torch.arange(n)
            high = torch.full((n,), .8)
            zeros, ones = torch.zeros(n), torch.ones(n)
            initial = ((index % 2 == 0) & (index < 96)).double()
            final = ((index % 2 == 1) & (index < 64)).double()
            after = torch.where((index % 2 == 1) & (index >= 80), .62, high)
            return [((1-high)*.1, high, zeros, zeros, zeros, initial),
                    (ones, high, zeros, after, final, zeros)]

        # At .63, 60 stopped worlds and 40 purchases remain. 48 + 32 are right.
        self.assertEqual(plan.cutoff(batch(120), .1), (.63, dict(worlds=120, accepted=100, correct=80)))
        self.assertEqual(plan.cutoff(batch(118), .1), (1., dict(worlds=118, accepted=0, correct=0)))


if __name__ == "__main__":
    unittest.main()
