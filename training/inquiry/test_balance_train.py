"""Small priced counterfactuals for the calibration and neural training paths."""
import unittest
from unittest.mock import patch

import torch

import balance_train as fit
from test_blind_budget import incident


class BalanceTrainingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_default_dtype(torch.float64)

    def test_successes_advance_the_prior_and_streams_reset_before_a_failure(self):
        model = dict(persistent=.25, dwell=3, hazard=.1,
                     emission=[[.25]*4, [.2, .5, .2, .1], [.25, .25, .4, .1]])
        ok = dict(expected=0, emitted=0, passed=True)
        failed = dict(incident(), tick=1, stream=0)
        rows = fit.examples([[ok, failed], [dict(failed, stream=1, tick=0)]], model)
        self.assertEqual([(r["stream"], r["tick"]) for r in rows], [(0, 1), (1, 0)])
        # A pass has likelihoods 1:2:1. Only 3/4 of the posterior can
        # move, with equal probability to each of the two alternatives.
        for r, p in zip(rows, [[.259375, .48125, .259375], [1/3]*3], strict=True):
            self.assertEqual(len(r["x"]), 7)
            for x, original in zip(r["x"], failed["x"], strict=True):
                self.assertEqual(x[:32], original)
                torch.testing.assert_close(torch.tensor(x[32:]), torch.tensor(p+[v*v for v in p]))

    def test_first_only_target_uses_actual_hits_and_excludes_bids_below_price_from_loss(self):
        p = torch.tensor([[.4, .5, .1]])
        x = fit.conditions(p, torch.tensor([.2, .65, .5]))
        torch.testing.assert_close(x, torch.tensor([[.4, .5, .1, .58, .2, .65, .5]]))
        scores = torch.tensor([[[.2, .9, .8]]])
        with patch.object(fit, "predict", return_value=[("costly", x, scores)]):
            inputs, targets = fit.training([incident()], None)
        torch.testing.assert_close(inputs, x)
        torch.testing.assert_close(targets, torch.tensor([[2.2, -.1, 1.8, 0., 1., 1.]]))
        value = fit.loss(lambda _: torch.tensor([[3., .4, .8]]), x, targets)
        self.assertAlmostEqual(value.item(), .625)

    def test_quote_projection_respects_both_thresholds_and_bills_actual_channels(self):
        scores = torch.zeros((1, 7, 3))
        scores[0, 0, 0] = .5
        scores[0, 1, :] = torch.tensor([2., 1.075, 0.])
        curve = fit.curve(scores, torch.tensor([[10, 10, 0]]), torch.tensor([20, 65, 50]))
        self.assertEqual(curve, [85 if k < 50 else 20 if k < 100 else 0 for k in fit.PREMIUM])

    def test_uncertainty_discounts_only_recent_matches_and_debits_no_surcharge(self):
        free = dict(premium=[0], costly=[1], events=1)
        def event(i, tick, certainty, price=.31):
            scores = [[price, 0., 0.]]+[[0.]*3]*6
            return (i, tick, (1, 0, 0), scores, [4, 0, 0], certainty, [2, 3, 0, 0, 0, 0, 0])

        rows = [event(0, 0, 1.), event(0, 5, 1.), event(0, 6, 1.), event(0, 7, .4),
                event(0, 8, .4, .30), event(1, 9, 1.)]
        # A purchase at tick 5 followed by skipping tick 6 would leave
        # the total unchanged. Pin the boundary before the two can cancel.
        self.assertEqual(fit.simulate(rows[:2], "costly", free, 0, 15),
                         dict(net=80, spend=20, probes=1, waste=0))
        self.assertEqual(fit.simulate(rows, "costly", free, 0, 15),
                         dict(net=320, spend=80, probes=4, waste=0))
        # With two readings the first adds nothing and the second adds
        # two hits. Repeated payments must fit the remaining account.
        entry = (0, 0, (0, 0, 0), [[1., 0., 0.], [0., 1., 0.]]+[[0.]*3]*5,
                 [0]*3, 1., [1, 1, 3, 3, 0, 0, 0])
        repeated = [(0, t, *entry[2:]) for t in range(9)]
        self.assertEqual(fit.simulate(repeated, "costly", free, 0, 0),
                         dict(net=805, spend=595, probes=14, waste=7))

    def test_curve_training_precedes_grid_and_both_caps_share_a_costly_policy(self):
        rows = [dict(incident(), stream=i, tick=0) for i in range(192)]
        features = torch.zeros(192, 7)
        scores = torch.zeros(192, 7, 3)
        columns = [(q, features, scores) for q in fit.QUOTES]
        def curve(gains, fees, prices):
            self.assertEqual(len(gains), 96)
            self.assertEqual(fees[0].tolist(), [0, 12, 100])
            return [10]*len(fit.PREMIUM)

        def simulation(events, quote, budget, scale, repeat):
            self.assertEqual([r[0] for r in events], list(range(96, 192)))
            # The two individual caps have different maximizers. The
            # optimum for their summed realized benefit is 75.
            target = {"costly": 0, "larger": 150, "standard": 50}[quote]
            return dict(net=10000-(scale-target)**2+repeat, waste=repeat//15)

        def correct(x):
            return torch.tensor([[-.1, .116, 1.2]]).expand(len(x), -1)

        with patch.object(fit, "examples", return_value=rows), patch.object(fit, "predict", return_value=columns), \
                patch.object(fit, "curve", side_effect=curve), patch.object(fit, "simulate", side_effect=simulation):
            policy, info = fit.calibrate(rows, None, None, correct)
        self.assertEqual(policy["costly"], dict(scale=75, repeat=35))
        self.assertEqual(policy["standard"], dict(scale=50, repeat=35))
        self.assertEqual(policy["budget"]["events"], 96*180)
        self.assertEqual(len(info["grid"]["costly"]), 36)
        self.assertEqual(info["selected"]["costly"]["objective"], 8800)


if __name__ == "__main__":
    unittest.main()
