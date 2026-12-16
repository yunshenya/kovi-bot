"""Hand-priced counterfactuals for launch, loss, continuation and alert ablations."""
from copy import deepcopy
import unittest

import numpy as np
import torch

from audit import PRICES
from drift_replay import weights
from launch_budget import scores
from launch_data import FIT, NAMES, ROOT
from launch_evaluate import summarize
from launch_replay import quotes, route, validate
from launch_review import diagnose
from launch_train import inputs, objective, offer, outcomes
from test_pathway_metrics import trajectory
from train import setup

P = PRICES["costly"]
CURVE = dict(loss=110, future=50, floor=10)


def scene():
    hits = np.array([[[0, 1], [1, 1], [0, 1], [1, 3], [0, 2], [0, 2], [1, 1]]])
    follow = np.array([[[-1., .78, .6], [.20, -1., .50], [.205, .65, -1.]]])
    bids = np.array([[[10., .79, .6], [.20, 10., .5], [.21, .65, 10.]]])
    return hits, follow, bids


def decision(name, y, cash=120, logits=None, paid=None, opening=0):
    q = [v if cash >= cost else -1. for v, cost in zip([.65, .5, .2, .5, .2, .65],
                                                       [85, 70, 85, 115, 70, 115], strict=True)]
    child = np.zeros((3, 12)) if paid is None else paid
    blind = np.zeros((3, 3))
    blind[0, 2] = .51
    return route(CURVE, 1., P, cash, opening, name, y, q, child,
                 [0., 0., 0., 1., .1, 0.] if logits is None else logits, blind)


class LaunchTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_labels_use_actual_payment_and_signed_increment(self):
        hits, follow, bids = scene()
        y = outcomes(hits, P, follow, bids)
        np.testing.assert_allclose(y[0, 0], [1, 2.15, 0, .8, 1.35, 2, .13])
        np.testing.assert_allclose(y[0, 1], [0, 0, .65, -.65, 0, 0, 0])
        np.testing.assert_allclose(y[0, 2], [1, .30, 0, .5, -.2, 1, .005])
        follow[0, 0, 1] = -1.
        np.testing.assert_allclose(outcomes(hits, P, follow, bids)[0, 0], [1, .8, 0, .8, 0, 0, 0])

    def test_quotes_use_post_debit_wallet_and_direction(self):
        table = np.zeros((6, 180, 241), int)
        table[2, 80, 13] = 41
        table[2, 80, 4] = 60
        follow = offer(P, np.array([85]), table, np.array([2]), 80)
        x = inputs(np.zeros((1, 48)), True, follow)
        expected = [.78, .6, .26, -1., .2, -1.]
        np.testing.assert_allclose(x[0, 48:], [1., *expected])
        base = dict(costly=dict(tables=table, scale=100))
        np.testing.assert_allclose(quotes(base, dict(tick=99, bucket=2), P, 85), expected)

    def test_loss_masks_unaffordable_actions_and_absent_outcomes(self):
        y = torch.zeros((1, 3, 8))
        y[0, :2, 7] = 1
        y[0, 0, :3] = torch.tensor([1, 2, 99])
        y[0, 1, 1:3] = torch.tensor([88, 3])
        y[0, 2, :7] = 50
        y[0, 0, 4] = -2
        def evaluate():
            return objective(lambda x: torch.zeros(1, 21), None, y).item()
        self.assertAlmostEqual(evaluate(), np.log(2)+.25*13+.5)
        y[0, 0, 7] = 0
        self.assertAlmostEqual(evaluate(), np.log(2)+.25*9)

    def test_net_not_double_charged_before_launch(self):
        y = np.array([[np.log(3.), 2., .8, .4, -.2, .6, .05], [0., 0., 0., 0., 1., 0., 1.]])
        v = scores(y, .2, np.array([True, False]), 110, 50, 10)
        np.testing.assert_allclose(v, [.69, -.3])
        y = np.zeros((3, 7))
        y[0] = [np.log(3.), 2., .8, .4, -.2, .6, .05]
        self.assertEqual(decision("launch", y, opening=444), [0])
        self.assertEqual(decision("launch", y, opening=446), [])
        self.assertEqual(decision("no_extra", y, opening=446), [0])
        self.assertEqual(decision("optimistic", y, opening=446), [0])

    def test_gate_precedes_order_and_reading(self):
        y = np.zeros((3, 7))
        self.assertEqual(decision("runner_up", y), [])
        self.assertEqual(decision("ungated", y), [0])
        self.assertEqual(decision("ungated", y, cash=15), [])
        y[:, 3] = [.8, .5, .2]
        child = np.zeros((3, 12))
        child[0, 1] = .66
        self.assertEqual(decision("launch", y, paid=child), [0, 1])
        self.assertEqual(decision("blind", y, paid=child), [0, 2])
        self.assertEqual(decision("runner_up", y), [1])
        self.assertEqual(decision("myopic", y, paid=child), [0, 1])
        self.assertEqual(decision("single", y, paid=child), [0])
        self.assertEqual(decision("launch", y, cash=80, paid=child), [0])
        y[0, 2] = 3.
        self.assertEqual(decision("launch", y), [1])
        self.assertEqual(decision("myopic", y), [0])

    def test_alert_veto_falls_back_and_never_forces_second(self):
        y = np.zeros((3, 7))
        y[0, 3] = 1
        y[1, 2] = .50
        self.assertEqual(decision("screened", y), [1])
        y[1, 2] = .51
        self.assertEqual(decision("screened", y), [0])
        self.assertEqual(decision("alert", y), [1])
        self.assertEqual(decision("flipped", y), [2])
        self.assertEqual(decision("flipped", y, cash=110), [0])
        self.assertEqual(decision("alert", y, logits=[0.]*6), [0])
        child = np.zeros((3, 12))
        child[1, 0] = .21
        self.assertEqual(decision("alert", y, paid=child), [1, 0])

    def test_diagnostics_count_what_the_actual_followup_can_reach(self):
        hits, follow, bids = scene()
        y = np.zeros((1, 3, 7))
        y[0, 0, 4] = .5
        y[0, 1, 2] = 3.
        def report(first, chosen):
            return diagnose(hits, follow, bids, y, np.array([first]), np.array([120]), np.array([chosen]),
                            np.array([0]), np.ones((3, 1)))
        try:
            a = report(0, 3)
            stopped = report(-1, 0)
        except ValueError as err:
            self.fail(f"valid branch rejected: {err}")
        self.assertEqual(a["necessary"], dict(affordable=1, reachable=1, completed=1, one_way=1, missed_at_gate=0))
        self.assertAlmostEqual(a["launched"]["net"], 2.15)
        self.assertAlmostEqual(a["continued"]["extra"], 1.35)
        self.assertAlmostEqual(a["continued"]["predicted_net"], .25)
        self.assertAlmostEqual(a["affordable"]["predicted_downside"], .5)
        self.assertAlmostEqual(a["affordable"]["loss"], .65)
        self.assertEqual(stopped["necessary"]["missed_at_gate"], 1)
        self.assertEqual(stopped["missed_gate"], dict(any_reachable_positive=1, all_reachable_nonpositive=0))
        y[0, 0, 4] = 0.
        y[0, 2, 3] = 1.
        self.assertEqual(report(-1, 0)["missed_gate"], dict(any_reachable_positive=0, all_reachable_nonpositive=1))
        with self.assertRaises(ValueError):
            report(0, 1)
        bids[0, 0, 1] = 0
        self.assertEqual(report(-1, 0)["necessary"]["reachable"], 0)

    def test_comparisons_keep_distinct_wallets_and_denominators(self):
        paths = dict(launch=[0, 2], alert=[0], screened=[0, 2], flipped=[2])
        rows = trajectory(0, {0: paths, 90: dict(alert=[0, 2])}, [0, 90], names=NAMES)
        result = summarize([rows])
        rates = result["selection"]["all"]["costly"]
        self.assertIn("screened_minus_alert", rates)
        self.assertIn("alert_minus_flipped", rates)
        self.assertEqual(rates["policies"]["launch"]["pair_conversion"], .5)
        self.assertEqual(rates["paired"]["sequence"]["pair_conversion"]["delta"], .5)
        self.assertEqual(rates["screened_minus_alert"]["pair_conversion"]["delta"], 0.)
        self.assertEqual(rates["alert_minus_flipped"]["pair_conversion"]["delta"], .5)
        self.assertEqual(result["selection"]["late"]["costly"]["screened_minus_alert"]["pair_conversion"]["delta"], -1.)

    def test_model_rejects_changed_parent_and_calibration(self):
        model, info = weights(ROOT, FIT)
        validate(model, info, model["source"])
        with self.assertRaises(ValueError):
            validate(model, info, "0"*64)
        with self.assertRaises(ValueError):
            validate(dict(model, boost=12), info, model["source"])
        bad = deepcopy(info)
        bad["trials"]["costly"][0]["cases"]["larger"][1]["unhelpful"] += 1
        with self.assertRaises(ValueError):
            validate(model, bad, model["source"])
        with self.assertRaises(ValueError):
            validate(dict(model, costly=dict(model["costly"], loss=0)), info, model["source"])


if __name__ == "__main__":
    unittest.main()
