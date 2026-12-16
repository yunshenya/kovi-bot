"""Ordered gains, withheld lamps, operating points and paired decision checks."""
from copy import deepcopy
import unittest

import numpy as np
import torch

from audit import PRICES
from drift_replay import weights
from orient_budget import choose, continuation, directed, objective, rare
from orient_data import FIT, ORDERS, ROOT
from orient_priority import cutoffs, loss as priority_loss, required
from orient_replay import opening, priority_order, priority_weights, route, validate
from orient_review import detection, forecasting, reference, triggered
from orient_train import child_loss, child_targets, hurdle, labels, root_loss, root_targets, setup, support, tagged
from pathway_budget import quotes


P = PRICES["costly"]


def scene():
    return torch.tensor([[[0, 1], [1, 1], [0, 1], [1, 3], [0, 2], [0, 2], [1, 1]]])


def receipt():
    curve = dict(penalty=10, scale=100, early=0, boost=4)
    root = np.zeros(21)
    root[0] = .7
    paid = np.zeros((3, 12))
    paid[0, 1] = .9
    blind = np.zeros((3, 3))
    blind[0, 2] = .6
    table = np.zeros((6, 180, 241), int)
    policy = dict(costly=dict(tables=table, scale=100))
    return [dict(costly=curve), dict(costly=1.), policy, dict(bucket=0, tick=100), P, 120,
            "orient", root, paid, np.array([0., 0., 0., 1., .5, 0.]), blind]


class OrderTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_real_price_stopping_and_third_single_set_the_hurdle(self):
        hits = scene()
        single, delta, gain = labels(hits, P)
        self.assertEqual(single[0, 0].tolist(), [1, 0])
        self.assertEqual(delta[0, 0, 1].tolist(), [0, 2])
        self.assertEqual(delta[0, 1, 0].tolist(), [1, 2])
        self.assertAlmostEqual(gain[0, 0, 1].item(), 1.35)
        self.assertAlmostEqual(gain[0, 1, 0].item(), 1.35)
        hits[0, 4] = torch.tensor([1, 3])
        self.assertFalse(labels(hits, P)[2].any())
        hits[0, [1, 2, 4]] = 0
        self.assertAlmostEqual(labels(hits, P)[2][0, 0, 1].item(), 2.15)
        target = child_targets(hits, P)
        self.assertEqual(target[0, 0, [1, 4, 7]].tolist(), [4., 3., 1.])
        self.assertAlmostEqual(target[0, 0, 10].item(), 2.15)

    def test_order_requires_the_frozen_followup_not_an_oracle(self):
        hits = scene()
        paid = np.zeros((1, 3, 12))
        paid[0, 0, 0] = 100.
        paid[0, 0, 1] = .5
        paid[0, 0, 4] = .5
        paid[0, 1, 0] = .2
        self.assertFalse(root_targets(hits, P, paid)[:, 9:15].any())
        paid[0, 0, 10] = .1
        y = root_targets(hits, P, paid)
        self.assertEqual(y[0, :9].tolist(), [1, 0, 1, 0, 0, 1, 1, 0, 1])
        self.assertEqual(y[0, 9:15].tolist(), [1, 0, 0, 0, 0, 0])
        self.assertAlmostEqual(y[0, 15].item(), 1.35)
        paid[0, 1, 0] += .01
        labels_both = root_targets(hits, P, paid)
        record = support(torch.cat((y[:, 9:15], labels_both[:, 9:15])))
        self.assertEqual(record["positives"], [2, 0, 1, 0, 0, 0])
        self.assertEqual(record["one_way"], [1, 0, 0, 0, 0, 0])
        paid[0, 0, 2] = .9
        self.assertFalse(root_targets(hits, P, paid)[0, 9])

    def test_priority_requires_all_three_conditions(self):
        hits = scene()
        reached = torch.tensor([[1., 1., 0., 0., 0., 0.]])
        self.assertEqual(required(hits, P, reached).tolist(), [[1, 0, 0, 0, 0, 0]])
        hits[0, 4, 1] = 3
        self.assertFalse(required(hits, P, reached).any())
        hits[0, 4, 1] = 1
        hits[0, 3] = torch.tensor([0, 2])
        self.assertFalse(required(hits, P, reached).any())
        self.assertAlmostEqual(priority_loss(lambda x: x, torch.zeros_like(reached), reached).item(),
                               204/6*np.log(2))

    def test_gain_loss_ignores_losses_and_repeated_channels(self):
        logits = torch.zeros(1, 3)
        y = torch.tensor([[1., 0., 1.]])
        gain = torch.tensor([[3., 4., 8.]])
        mask = torch.tensor([[True, True, False]])
        score = hurdle(logits, torch.ones(1, 3), y, gain, mask)
        self.assertAlmostEqual(score.item(), 33/2*np.log(2)+1)
        no_hits = hurdle(logits, gain, 0*y, gain+1., mask)
        self.assertAlmostEqual(no_hits.item(), np.log(2))
        x = torch.zeros(1, 49)
        x[0, 2] = 1
        t = torch.zeros(1, 12)
        t[0, [2, 5, 8, 11]] = 100.
        t[0, 4] = 2.
        self.assertAlmostEqual(child_loss(lambda _: torch.zeros_like(t), x, t).item(), 1+np.log(2))

    def test_pairwise_order_contrast_only_when_exactly_one_works(self):
        x = torch.zeros(1, 49)
        y = torch.zeros(1, 21)
        y[0, 9] = 1
        high, low = torch.zeros_like(y), torch.zeros_like(y)
        high[0, 9] = low[0, 11] = 2
        a, b = (root_loss(lambda _: v, x, y) for v in (high, low))
        self.assertAlmostEqual((b-a).item(), ((32-1)*(np.log(2)-np.log1p(np.exp(-2)))+2)/6+.025*2)
        y[0, 11] = 1
        both = root_loss(lambda _: high, x, y)
        self.assertAlmostEqual(both.item(), (32*np.log1p(np.exp(-2))+36*np.log(2))/6)

    def test_cutoffs_are_device_maxima_per_tariff(self):
        from unittest.mock import patch
        x = torch.cat((tagged(torch.zeros(2, 48), True), tagged(torch.ones(2, 48), False)))
        raw = np.array([[1., 2.], [-2., 4.], [0., -3.], [5., -1.]])
        with patch("orient_priority.predict", return_value=raw):
            thresholds = cutoffs([], x)
        self.assertAlmostEqual(thresholds["costly"], 3.99)
        self.assertAlmostEqual(thresholds["standard"], 4.975)
        self.assertEqual(priority_order([1., 1.+1e-13, 0., 0., 0., 0.], 1., P, 85), (0, 1))
        self.assertIsNone(priority_order([1., .9, 0., 0., 0., 0.], .8, P, 70))
        self.assertIsNone(priority_order([.99, .1, 0., 0., 0., 0.], 1., P, 85))

    def test_direction_is_not_a_symmetric_pair_bonus(self):
        y = np.zeros(21)
        y[15:] = [.33, .66, .99, 1.32, 1.65, 1.98]
        y[6:9] = [-1., .5, 1.5]
        np.testing.assert_allclose(directed(y), [[0., .01, .02], [.03, 0., .04], [.05, .06, 0.]])
        np.testing.assert_allclose(rare(np.log(32.), np.array([-1., 1., 10.])), [0., .5, 2.5])
        curve = dict(penalty=10)
        def bids(mode, cash=115):
            return opening(y, P, cash, mode, curve, 4)
        np.testing.assert_allclose(bids("orient"), [-.02, .11, .24])
        np.testing.assert_allclose(bids("reverse"), [.1, .19, .16])
        np.testing.assert_allclose(bids("symmetric"), [.04, .15, .2])
        np.testing.assert_allclose(bids("myopic"), [-.1, -.05, 0.])
        np.testing.assert_allclose(bids("orient", 70), [-.02, -.05, .2])

    def test_precommitment_and_nominal_followup(self):
        args = receipt()
        def run(name):
            args[6] = name
            return route(*args)
        self.assertEqual(run("orient"), [0, 1])
        self.assertEqual(run("blind"), [0, 2])
        self.assertEqual(run("single"), [0])
        args[8][0, 1] = 0
        self.assertEqual(run("blind"), [0, 2])
        self.assertEqual(run("orient"), [0])
        args[2]["costly"]["tables"][0, 79, 11] = 300
        args[8][1, 2] = .4
        args[8][1, 11] = .4
        args[8][2, 1] = .7
        self.assertEqual(run("selective"), [1, 2])
        self.assertEqual(run("flipped"), [2, 1])
        args[8][1, 0] = .9
        self.assertEqual(run("selective"), [1, 0])
        args[5] = 110
        self.assertEqual(run("selective"), [0])
        self.assertEqual(run("flipped"), [0])

    def test_batched_bids_follow_debited_cash_and_selected_prefix(self):
        p = [20, 65, 50]
        cash = np.array([[85, 85], [70, 85]])
        table = np.zeros((6, 180, 241), int)
        table[1, 90, 13] = 200
        start, q = quotes(p, cash, table, np.array([0, 1]), 90, np.array([[100], [100]]), np.zeros((2, 1), int))
        root = np.zeros((2, 21))
        root[:, 0] = .19
        root[:, 15] = .33
        child = np.zeros((2, 3, 12))
        child[:, 0, 1] = .55
        child[:, 0, 4] = .2
        child[:, 0, 10] = .66
        child[:, 1, 2] = 10.
        np.testing.assert_allclose(continuation(child[0, 0], 4), [0., .68, 0.])
        first, second = choose(p, cash, start, q, root, child, np.zeros((2, 1)), np.array([[4], [12]]))
        self.assertEqual(first.tolist(), [[0, 0], [-1, 0]])
        self.assertEqual(second.tolist(), [[1, -1], [-1, -1]])

    def test_reference_uses_realized_followup_for_both_labels(self):
        hits = np.repeat(scene().numpy(), 2, axis=0)
        child = np.zeros((2, 3, 12))
        child[0, 0, 1] = .7
        child[1, 1, 0] = .21
        gain, necessary = reference(child, hits)
        self.assertEqual(necessary.tolist(), [[True, False, False, False, False, False],
                                           [False, False, True, False, False, False]])
        np.testing.assert_allclose(gain, 1.35*necessary)
        child[1, 1, 2] = 1.
        self.assertFalse(reference(child, hits)[1][1].any())

    def test_average_precision_groups_ties_and_separates_directions(self):
        scores = np.array([[4.+1e-13, 3.], [4., 2.], [1., 1.]])
        labels = np.array([[True, False], [False, False], [True, False]])
        result = detection(scores, labels)
        self.assertEqual(result, detection(scores[::-1], labels[::-1]))
        self.assertEqual(result["base_rate"], 2/6)
        self.assertIsNotNone(result["average_precision"])
        self.assertAlmostEqual(result["average_precision"], (.5+2/6)/2)
        self.assertAlmostEqual(result["by_order"][0], (.5+2/3)/2)
        self.assertIsNone(result["by_order"][1])

    def test_ranking_uses_one_way_cases_and_frozen_counts(self):
        gain = np.zeros((3, len(ORDERS)))
        gain[0, 0] = gain[1, 2] = 1.
        gain[2, [0, 2]] = .5
        y = np.zeros((3, 27))
        y[:, 9:15] = np.log(32.)
        y[:, 15:21] = 2*gain
        y[1, 17] = 1.8
        stream = np.array([0, 1, 1])
        weights = np.array([[1, 1], [2, 0], [0, 2]])
        counts = [1, 0, 2, 0, 0, 0]
        first = forecasting(y[:1], gain[:1], counts, stream[:1], np.ones((3, 1)))
        self.assertEqual(first["ranking"]["fixed_correct"], 0)
        result = forecasting(y, gain, counts, stream, weights)
        self.assertEqual(result["positives"], 4)
        self.assertAlmostEqual(result["probability"], .5)
        self.assertAlmostEqual(result["mse"], .01/18)
        self.assertAlmostEqual(result["detection"]["average_precision"], 4/18)
        self.assertLess(result["mse"], result["symmetric_mse"])
        self.assertEqual(result["top"], dict(count=1, profitable=1, reverse_profitable=0))
        rank = result["ranking"]
        self.assertEqual((rank["only_one"], rank["correct"], rank["fixed_correct"]), (2, 2, 1))
        self.assertEqual(rank["against_fixed"]["delta"], .5)
        np.testing.assert_allclose(rank["against_fixed"]["ci95"], [.025, .975])

    def test_trigger_distinguishes_unaffordable_and_same_evidence(self):
        hits = np.repeat(scene().numpy(), 4, axis=0)
        paths = dict(selective=[[0, 1], [0, 1], [], []], flipped=[[1], [1, 0], [], []])
        chosen = np.array([0, 0, 2, -1])
        possible = np.array([True, True, False, False])
        target = np.zeros((4, 6), bool)
        target[0, 0] = target[2, 2] = target[3, 5] = True
        def measure():
            return triggered(paths, chosen, possible, hits, target, np.arange(4), np.ones((3, 4)))
        result = measure()
        self.assertEqual((result["above"], result["affordable"], result["hits"]), (3, 2, 2))
        self.assertEqual(result["selective"], dict(second=2, realized=2, rare=2, unhelpful=0, spent=170, net=430))
        self.assertEqual(result["flipped"], dict(second=1, realized=1, rare=1, unhelpful=1, spent=150, net=150))
        diff = result["change"]
        self.assertEqual((diff["net"], diff["later"], diff["first_changed"], diff["evidence_changed"]), (280, 2, 2, 1))
        self.assertAlmostEqual(diff["paired_net"]["delta"], .7)
        per_row = {name: value[:1] for name, value in paths.items()}
        one = triggered(per_row, chosen[:1], possible[:1], hits[:1], target[:1], np.arange(1), np.ones((3, 1)))
        self.assertEqual(one["change"]["first_changed"], 1)
        paths["flipped"][-1] = [0]
        with self.assertRaises(ValueError):
            measure()

    def test_record_rejects_wrong_price_grid_parent_and_objective(self):
        model, info = weights(ROOT, FIT)
        source = model["source"]
        validate(model, info, source)
        priority_weights(info)
        with self.assertRaises(ValueError):
            priority_weights(dict(info, model="0"*64))
        with self.assertRaises(ValueError):
            validate(model, info, "0"*64)
        with self.assertRaises(ValueError):
            validate(dict(model, standard=dict(model["standard"], boost=5)), info, source)
        trial = info["trials"]["costly"][0]
        self.assertEqual(trial["score"], objective(trial["cases"]))
        for field in ("net", "rare", "pair_realized", "unhelpful", "future", "early_exhausted"):
            mutated = deepcopy(info)
            mutated["trials"]["costly"][0]["cases"]["larger"][1][field] += 1
            with self.assertRaises(ValueError):
                validate(model, mutated, source)


if __name__ == "__main__":
    unittest.main()
