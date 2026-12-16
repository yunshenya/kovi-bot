"""Counterexamples for joint value learning, observation timing and reserve pricing."""
from copy import deepcopy
import unittest
from unittest.mock import patch

import numpy as np
import torch

from audit import PRICES
from drift_replay import weights
from pathway_budget import decide, inputs, positive, quotes
from pathway_data import FIT, ROOT
import pathway_focus as focus
from pathway_review import compare, forecasts, order_effect, unread
from pathway_replay import route, validate
from pathway_train import follow, opening_loss, outcomes, setup


class PathwayTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_frozen_policy_is_not_the_hindsight_best_pair(self):
        # First zero: the frozen rule selects 1, loses utility, and ignores a
        # better outcome from 2. First one: no second bid clears its price.
        hits = np.array([[[0, 1], [1, 1], [0, 1], [0, 0], [0, 2], [1, 4], [0, 3]]])
        quote = np.array([[[-1., .8, .5], [.2, -1., .5], [.2, .65, -1.]]])
        child = np.zeros((1, 3, 9))
        child[0, 0, [1, 4]] = [.7, 1.]
        child[0, 2, 1] = 1.
        y = outcomes(hits, np.array([120]), np.array([PRICES["costly"]]), quote, child)
        np.testing.assert_allclose(y[0, :, 0], [1., 0., 1.25])
        np.testing.assert_allclose(y[0, :, 1], [-3.05, 0., .6])
        np.testing.assert_allclose(y[0, 0, 3:5], [-1.25, 4.75])
        np.testing.assert_allclose(y[0, 0, 6:8], [-2.65, 2.5])
        np.testing.assert_allclose(y[0, :, 8], [1., 1., 1.])
        hits[0, 1, 1] = 3
        revised = outcomes(hits, np.array([120]), np.array([PRICES["costly"]]), quote, child)
        self.assertFalse(revised[..., 8].any())
        self.assertAlmostEqual(revised[0, 1, 7], .85-2.8)

    def test_gap_includes_stop_and_excludes_unaffordable_single(self):
        hits = np.zeros((1, 7, 2), int)
        hits[0, 2, 1] = 4
        hits[0, 5, 1] = 2
        price = np.array([[5, 50, 15]])
        quote = np.array([[[-1., -1., .2], [-1.]*3, [.1, -1., -1.]]])
        child = np.zeros((1, 3, 9))
        y = outcomes(hits, np.array([20]), price, quote, child)
        self.assertAlmostEqual(y[0, 0, 7], 1.8)
        hits[0, 2, 1] = 0
        quote.fill(-1.)
        self.assertFalse(outcomes(hits, np.array([19]), price, quote, child)[..., 8].any())

    def test_loss_excludes_impossible_followups_but_keeps_first(self):
        x = torch.zeros(2, 52)
        x[:, 48:51] = torch.tensor([[-1., .2, -1.], [-1., -1., -1.]])
        y = torch.ones(2, 9)
        y[0, [2, 4, 5, 7]] = 100.
        y[1, 1:] = 100.
        y[1, 0] = 2.
        y[0, 1] = -2.
        y[0, 6] = 3.
        net = lambda x: torch.zeros(len(x), 9)
        self.assertAlmostEqual(opening_loss(net, x, y).item(), (5+10+9)/7)
        self.assertAlmostEqual(opening_loss(net, x[1:], y[1:]).item(), 8/7)

    def test_proposals_use_empty_features_and_reprice_exact_balance(self):
        table = np.zeros((6, 180, 241), int)
        table[3, 90, [17, 13, 4]] = [49, 83, 123]
        a, b = quotes([20, 65, 50], np.array([85, 85]), table, np.array([3, 3]),
                      np.array([90, 89]), np.array([95, 95]), np.array([50, 50]))
        np.testing.assert_allclose(a[:, 0], [.392, .2])
        np.testing.assert_allclose(b[0, 0], [-1., .65*2.28, .5*2.28])
        np.testing.assert_allclose(b[0, 1], [.2*2.66, -1., -1.])
        np.testing.assert_allclose(b[0, 2], [.3, -1., -1.])
        empty = np.arange(96).reshape(2, 48)
        x = inputs(empty, b, 1.)
        np.testing.assert_array_equal(x[0, :, :3], np.eye(3))
        np.testing.assert_array_equal(x[:, 1, 3:48], empty[:, 3:])
        np.testing.assert_array_equal(x[..., 48:51], b)
        self.assertTrue((x[..., 51] == 1).all())

    def test_masked_ties_and_signed_opening(self):
        self.assertEqual(positive(np.array([[0., 1e-12, -1.], [2., 2.+5e-13, 1.]])).tolist(), [-1, 0])
        prices = [20, 65, 50]
        y = np.zeros((3, 3, 9))
        y[:, :, 0] = [.3, 1., .49]
        y[:, 0, 1] = -.2
        y[:, 2, 1] = .3
        cash = np.array([70, 50, 20])
        fees = np.tile(np.array([.2, 1., .5]), (3, 1))
        q = np.full((3, 3, 3), -1.)
        q[0, 2, 0] = .2
        q[0, 0, 2] = .5
        child = np.ones_like(y)
        child[:, 2, 2] = 99.
        child[0, 0, 2] = 0.
        end, choice = decide(prices, cash, fees, q, y, child, np.array([50, 100, 50]), np.array([0, 10, 5]))
        self.assertEqual(end.tolist(), [0, 50, 0])
        self.assertEqual(choice.tolist(), [5, 0, 1])

    def test_rare_pair_index_and_paid_masks(self):
        x = torch.zeros(1, 4, 40)
        x[0, 1:, :3] = torch.eye(3)
        hits = torch.zeros(1, 7, 2, dtype=torch.long)
        hits[0, 3] = torch.tensor([1, 2])
        data = ([{}], (x, hits, None, None))
        with patch("regret_train.extra", return_value=[0.]*8):
            u, y = focus.initial(data)
            a, b = focus.paid(data)
            _, labels = follow(data)
        self.assertFalse(u.any())
        self.assertEqual(y.tolist(), [[0, 0, 1]])
        self.assertEqual(b.tolist(), [[[0, 1, 0], [1, 0, 0], [0, 0, 0]]])
        self.assertEqual(labels[0, 0, :6].tolist(), [0, 3, 0, 0, 2, 0])
        net = lambda v: 10*v[:, :3]
        self.assertAlmostEqual(focus.loss(net, a[0], b[0]).item(), 204/6*np.log(2))
        self.assertAlmostEqual(focus.loss(net, u, y).item(), 102/3*np.log(2))

    def test_commitment_does_not_see_the_first_reading(self):
        prices = [20, 65, 50]
        curve = dict(option=50, buffer=5)
        q = [[-1., .9, .7], [.2, -1., .7], [.2, .9, -1.]]
        y = np.zeros((3, 9))
        y[:, 5:8] = -5.
        y[0] = [.24, .04, 100., 1.3, 1., 0., -.3, -.7, 0.]
        z = np.zeros(9)
        z[2], z[5] = .5, 1.
        def select(name, observed=lambda _: z):
            return route(curve, prices, 120, name, [.2, .65, .5], q, y.__getitem__, observed,
                         lambda i: [0., 2., -2.] if i is None else [0., 2., -2.])
        def forbidden(_):
            self.fail("committed policy read a lamp while selecting a route")
        self.assertEqual(select("single", forbidden), [])
        self.assertEqual(select("myopic", forbidden), [])
        self.assertEqual(select("commit", forbidden), [0, 1])
        self.assertEqual(select("fixed", forbidden), [0, 1])
        self.assertEqual(select("pathway"), [0, 2])
        self.assertEqual(select("pathway", lambda _: np.zeros(9)), [0])
        self.assertEqual(select("locked", forbidden), [0, 2])
        self.assertEqual(select("focused"), [0, 1])
        y[0, 4] = 1.15
        self.assertEqual(select("commit", forbidden), [0, 2])
        y[0, 1] = -1.
        self.assertEqual(select("pathway", forbidden), [])
        y[0, 8] = .15
        self.assertEqual(select("eager"), [0, 2])

    def test_order_effect_forces_only_the_first_step(self):
        hits = np.zeros((3, 7, 2), int)
        hits[:, 6, 1] = 2
        q = np.full((3, 3, 3), -1.)
        q[:2, 1, 2] = .5
        q[:2, 2, 1] = .65
        y = np.zeros((3, 3, 9))
        y[:, 1, 2] = .6
        y[1, 2, 1] = .3
        result = order_effect(hits, q, y, None, [[2], [], []])
        self.assertEqual(result["affordable"], 2)
        self.assertEqual(result["required"], 3)
        self.assertEqual(result["completed"], 0)
        self.assertEqual(result["forced_first_possible"], 2)
        self.assertEqual(result["exactly_one_start"], 2)
        self.assertEqual(result["recoverable_after_wrong_order"], 1)
        self.assertEqual(result["completions_by_order"][1][2], 2)
        self.assertEqual(result["completions_by_order"][2][1], 0)
        with self.assertRaises(ValueError):
            order_effect(hits, q, y, None, [[2, 1], [2, 1], []])

    def test_local_conditioning_keeps_the_opening_and_debits_only_the_difference(self):
        hits = np.zeros((4, 7, 2), int)
        hits[0, 3, 1] = 2
        hits[1, 5, 0] = 1
        stream, weights = np.array([0, 0, 1, 1]), np.eye(2)
        main = [[0, 1], [0], [0, 1], []]
        fixed = [[0], [0, 2], [0, 2], []]
        result = compare(main, fixed, hits, stream, weights)
        self.assertEqual([result[k] for k in ("add", "cancel", "redirect", "better", "worse")], [1, 1, 1, 1, 2])
        self.assertEqual([result[k] for k in ("spent", "net", "later")], [30, 70, 2])
        self.assertAlmostEqual(result["paired_net"]["delta"], .175)
        self.assertAlmostEqual(result["paired_net"]["ci95"][0], -.0625)
        result = compare([[0], [0], [0, 1], []], fixed, hits, stream, weights)
        self.assertEqual(result["redirect"], 1)
        with self.assertRaises(ValueError):
            compare(main, [[1], *fixed[1:]], hits, stream, weights)

    def test_forecast_scoring_uses_signed_chosen_returns_and_feasible_orders(self):
        hits = np.zeros((1, 7, 2), int)
        hits[0, 1, 0] = 1
        hits[0, 3, 1] = 2
        hits[0, 5, 1] = 4
        q = np.full((1, 3, 3), -1.)
        q[0, 0, 1] = .9
        root = np.zeros((1, 3, 9))
        root[0, 0, [0, 1, 3, 6]] = [.9, -.4, 1.9, .45]
        root[0, 0, 4] = 2.3
        root[0, 1, 0] = .25
        child = np.zeros_like(root)
        child[0, 0, 1] = 1.
        result = forecasts(hits, np.array([85]), root, child, q, np.array([0]), np.ones((2, 1)))
        joint = result["joint_vs_sum"]
        self.assertEqual(joint["count"], 1)
        self.assertAlmostEqual(joint["mse"], .36)
        self.assertAlmostEqual(joint["alternative_mse"], 1.35**2)
        self.assertAlmostEqual(result["pair_gap_vs_zero"]["actual"], .35)
        option = result["continuation_vs_fixed"]
        self.assertAlmostEqual(option["actual"], .6)
        self.assertAlmostEqual(option["mse"], 1.)
        self.assertAlmostEqual(option["paired_mse"]["delta"], .75)
        self.assertAlmostEqual(result["conditional_vs_unread"]["mse"], .25)

    def test_unread_averages_values_before_committing_not_actions(self):
        paths = [[0, 2], [], [1]]
        cost = np.full((3, 3, 3), -1.)
        cost[0, 0, 1:] = [.65, .5]
        cost[2, 1, 0] = .2
        p = np.array([[.9, .04, .03, .03], [.1, .2, .3, .4]])
        y = np.zeros((2, 4, 9))
        y[0, 0, 1] = .8
        y[0, 1:, 2] = 4.
        y[1, 0, 3] = 2.
        y[0, :, 0] = 99.
        plan, stats = unread(paths, cost, p, y)
        self.assertEqual(plan, [[0, 1], [], [1]])
        self.assertEqual((stats["purchased"], stats["sensitive"]), (2, 2))
        self.assertEqual([row["sensitive"] for row in stats["by_channel"]], [1, 1, 0])
        logit = np.full((2, 4, 3), -10.)
        logit[0, :, 2] = 0.
        plan, stats = unread(paths, cost, p, y, logit)
        self.assertEqual(plan, [[0, 2], [], [1]])
        self.assertEqual(stats["sensitive"], 1)

    def test_rejects_unrelated_models_and_wrong_calibration(self):
        model, info = weights(ROOT, FIT)
        source = model["source"]
        validate(model, info, source)
        for key, value in (("source", "0"*64), ("root", model["after"]), ("after", model["root"]),
                           ("costly", dict(model["costly"], scale=999))):
            with self.assertRaises(ValueError):
                validate(dict(model, **{key: value}), info, source)
        for field in ("unhelpful", "pair_realized", "net", "future", "early_exhausted"):
            changed = deepcopy(info)
            changed["trials"]["costly"][0]["cases"]["larger"][1][field] += 1
            with self.assertRaises(ValueError):
                validate(model, changed, source)


if __name__ == "__main__":
    unittest.main()
