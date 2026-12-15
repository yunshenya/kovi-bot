"""Executable constraints for pre-payment planning and future-only risk."""
from collections import defaultdict
from fractions import Fraction
import unittest

import numpy as np
import torch

from audit import features
from blind_data import CONDITIONS
from drift_replay import joined, weights
from outlook_budget import demand_curves, opportunities, plan, predictions, risk_table, simulate
from outlook_data import FIT, GRID, PARAMS, ROOT, flags, symbols
import outlook_replay as replay
from outlook_review import compare, select
from outlook_train import examples, loss
from train import setup


class OutlookTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_inputs_and_labels_are_separate(self):
        c = dict(raw=2, emitted=3, state=[.7, 0., .1, .2], last=1, original=[1, 3, 2, 0], test=0)
        self.assertEqual(symbols(c), ((2, 3, 0, 1), (2, 3, 0, 1), (1, 2, 3, 0)))
        self.assertEqual(symbols(dict(c, raw=3, last=3, test=1)), ((3, 0, 1, 2),)*3)
        self.assertEqual(flags(dict(c, test=1)), [0., 1., 0.])
        self.assertEqual(flags(dict(c, test=2)), [1., 0., 0.])
        self.assertEqual(flags(dict(c, test=3)), [0., 0., 1.])
        rows = [[dict(context=dict(c, test=2), passed=False, readings=r) for r in ([1, 2, 3], [3, 0, 1])]]
        source = torch.arange(320.).reshape(2, 4, 40)
        source[:, 0, :3] = 0
        x, y = examples(rows, source)
        self.assertEqual(y.tolist(), [[3, 0, 1], [1, 2, 3]])
        self.assertEqual(x[:, :3].tolist(), [[1., 0., 0.]]*2)
        self.assertTrue(torch.equal(x[:, 3:], source[:, 0, 3:]))
        self.assertFalse(source[:, 0, :3].any())
        logits = torch.arange(24.).square().reshape(2, 3, 4)/40
        expected = -logits.log_softmax(2).gather(2, y.unsqueeze(-1)).mean()
        self.assertAlmostEqual(loss(lambda _: logits.flatten(1), x, y).item(), expected.item())

    def test_risk_matches_exhaustive_future_paths(self):
        motion = np.array([[3, 1], [2, 2]])
        bills = np.array([[7, 1, 0, 0], [1, 0, 3, 4]])
        try:
            table = risk_table(bills/8, motion/4, 6, steps=5)
        except ValueError as exc:
            self.fail(f"valid transition rejected: {exc}")
        for start in range(2):
            paths = {(start, 0): 1}
            for left in range(5):
                for cash in range(6):
                    over = sum(n for (_, total), n in paths.items() if total > cash)
                    self.assertEqual(table[start, left, cash], int(Fraction(over*10000, 32**left)+Fraction(1, 2)))
                more = defaultdict(int)
                for (s, total), n in paths.items():
                    for dest, prob in enumerate(motion[s].tolist()):
                        for cost, count in enumerate(bills[dest].tolist()):
                            more[dest, total+cost] += n*prob*count
                paths = more

    def test_bills_count_successes_and_cheapest_important_branch(self):
        labels = np.tile(np.arange(6), (2, 30))
        order = np.array([[0, i] for i in range(6)])
        hits = np.zeros((6, 7, 2), int)
        hits[:, 0] = (1, 1)
        hits[0, [1, 2]] = (0, 3)
        hits[1, 6] = (0, 3)  # two-channel cost exceeds the gain
        hits[2, 3] = (0, 3)
        hits[3, 1] = (1, 2)
        hits[4, 4] = (1, 3)
        hits[5, 6] = (1, 3)
        prices, limit = CONDITIONS["costly"]
        _, minimum = opportunities(hits, prices)
        self.assertEqual(minimum.tolist(), [20, 0, 85, 0, 50, 115])
        try:
            curve, pooled, log = demand_curves((hits, order, labels), prices, limit)
        except ValueError as exc:
            self.fail(f"valid demand rejected: {exc}")
        for i, cost in enumerate(minimum):
            if cost:
                self.assertEqual(log["counts"][i][cost//5], 1)
        self.assertEqual([sum(row) for row in log["counts"]], [60]*6)
        self.assertEqual([row[0] for row in log["counts"]], [59, 60, 59, 60, 59, 59])
        self.assertEqual(pooled[1, [0, 4, 10, 17, 23]].tolist(), [111, 83, 56, 28, 0])
        self.assertGreater(curve[1, 1, 10], curve[0, 1, 10])

    def test_option_uses_hypotheses_then_only_the_paid_reading(self):
        prices = [20, 65, 50]
        cash = np.array([[70, 69, 70, 70, 70, 70]])
        zero = np.zeros_like(cash)
        post = np.array([[0, 0, 0, 0, 100, 0]])
        actual = np.zeros((6, 4, 3))
        actual[:, 0, 0] = .1
        actual[:, 1, 2] = .8
        actual[2, 1, 2] = 0.
        actual[:, 1, 0] = 10.
        actual[:, 2, 2] = 20.
        future = np.zeros((6, 3, 4, 3))
        future[:, 0, 2, 2] = 1.
        future[:, 0, :, 0] = 10.
        prob = np.full((6, 3, 4), .25)
        prob[3, 0] = [.2, .3, .2, .3]  # exactly zero net, prefer stopping
        prob[5, 0] = [.1, .3, .3, .3]
        option = np.array([[100, 100, 100, 100, 100, 50]])
        left, chosen = plan(prices, cash, zero, [post, zero, zero], option, prob, actual, future)
        self.assertEqual(chosen.tolist(), [[5, 0, 1, 0, 0, 0]])
        self.assertEqual(left.tolist(), [[0, 69, 50, 70, 70, 70]])
        # A possible second purchase changes the first decision only if both fit.
        rates = [[[0]*241 for _ in range(180)]]*6
        model = dict(costly=dict(tables=rates, weight=0, risk=50, option=100, scale=100))
        old = dict(costly=dict(tables=rates, scale=80))
        for amount, expected in ((70, [0, 2]), (65, [])):
            run = dict(prices=prices, outlook=dict(before=amount))
            observed = np.pad(actual[0], ((0, 0), (0, 6)))
            possible = np.pad(future[0], ((0, 0), (0, 0), (0, 6)))
            path = replay.route(model, old, dict(tick=0, bucket=0), run, "outlook", prob[0], observed, possible)
            self.assertEqual(path, expected)

    def test_calibration_matches_scalar_wallets(self):
        rng = np.random.default_rng(577)
        labels = rng.integers(0, 6, (4, 180))
        order = np.argwhere(rng.random(labels.shape) < .13)
        n = len(order)
        hits = rng.integers([0, 0], [2, 5], (n, 7, 2))
        observed = rng.normal(.08, .48, (n, 4, 9))
        later = rng.normal(.03, .4, (n, 3, 4, 9))
        prob = rng.dirichlet(np.ones(4), (n, 3))
        risks = rng.integers(0, 10001, (6, 180, 241))
        old = dict(tables=rng.integers(0, 301, risks.shape), scale=80)
        grid = GRID[::7]
        result = simulate((prob, torch.tensor(observed), torch.tensor(later)), hits, order, labels,
                          old, risks, "costly", grid=grid)
        prices, limit = CONDITIONS["costly"]
        costs = [sum(p for i, p in enumerate(prices) if m & (1 << i)) for m in range(7)]
        for params, actual in zip(grid, result, strict=True):
            model = dict(costly=dict(tables=risks, **dict(zip(PARAMS, params, strict=True))))
            cash = [limit]*len(labels)
            sums = [0]*5
            for k, (s, t) in enumerate(order):
                row = dict(tick=t, bucket=labels[s, t])
                run = dict(prices=prices, outlook=dict(before=cash[s]))
                path = replay.route(model, dict(costly=old), row, run, "outlook", prob[k], observed[k], later[k])
                end = sum(1 << i for i in path)
                cash[s] -= costs[end]
                diff = hits[k]-hits[k, 0]
                net = [100*sum(v)-c for v, c in zip(diff, costs, strict=True)]
                eligible = [d[1] >= 2 and r > 0 for d, r in zip(diff, net, strict=True)]
                miss = t >= 90 and any(eligible)
                delta = (net[end], diff[end, 1], costs[end], miss and not path, miss and not eligible[end])
                sums = [a+b for a, b in zip(sums, delta, strict=True)]
            self.assertEqual(actual, dict(zip(("net", "future", "spent", "late_missed", "late_unrealized"),
                                              sums, strict=True)))

    def test_simulated_readings_are_independent_of_unseen_branches(self):
        _, _, old, model, *_ = replay.load()
        c = dict(raw=1, emitted=2, state=[.7, .1, .1, .1], last=3, original=[3, 0, 1, 2], test=1,
                 initial=0, confidence=.7, quality=.85, expired=True, last_raw=1, last_pass=True, successes=3)
        x = [features(c, [0, 1, 3], m) for m in range(7)]
        r = dict(context=c, states=dict(outlook=[.1, .7, .2]), x=x,
                 snapshot=dict(horizon=dict(mode=[.3, .2, .5], rate=.37)))
        expected = replay.scalar(r, [joined(h) for h in old["heads"]], [joined(h) for h in model["heads"]])
        h = [.1, .7, .2, .3, .2, .5, .37, .46]
        inputs = torch.tensor([[x[m]+h for m in (0, 1, 2, 4)]])
        actual = predictions(model, old, [c], inputs)
        for result, reference in zip(actual, expected, strict=True):
            np.testing.assert_allclose(result[0], reference, rtol=0, atol=1e-13)
        inputs[:, 1:, :32] = 1.
        changed = predictions(model, old, [c], inputs)
        for index in (0, 2):
            np.testing.assert_array_equal(actual[index], changed[index])
        self.assertFalse(torch.equal(actual[1], changed[1]))

    def test_review_uses_only_six_points_and_paired_denominators(self):
        def trial(net, future, missed, unrealized):
            item = dict(net=net, future=future, late_missed=missed, late_unrealized=unrealized)
            return dict(params=net, cases=dict(costly=item, larger=dict(item, net=10*net)))

        trials = [trial(49, 0, 0, 0), trial(99, 0, 1, 1), trial(1, 1, 0, 0),
                  trial(101, 0, 0, 1), trial(52, 0, 0, 1)]
        self.assertEqual(select(trials), 1)
        data = np.zeros((2, 4, 3, 6), int)
        data[1, 1, 0] = [300, 1, 3, 100, 0, 1]
        data[1, 1, 1] = [150, 0, 2, 50, 1, 1]
        data[0, 3, 2] = [100, 1, 0, 0, 0, 0]
        result = compare(data, np.array([[2, 1, 1, 1], [1, 1, 3, 2]]))
        self.assertEqual(result["all"]["failures"], 12)
        self.assertEqual(result["first"]["paired"]["adaptive"]["net"]["delta"], -.2)
        diff = result["all"]["paired"]["outlook"]
        for key, value in zip(("net", "retry", "future", "spent", "missed_any", "unrealized"),
                              (1.5, 1, .25, .5, -1, 0), strict=True):
            self.assertEqual(diff[key], dict(delta=value/12, ci95=[value/12]*2))
        self.assertEqual(result["late"]["policies"]["tight"]["net"], 3/7)

    def test_replay_requires_frozen_risk_and_traces(self):
        model, info = weights(ROOT, FIT)
        source = model["source"]
        try:
            replay.validate(model, info, source)
        except ValueError as exc:
            self.fail(f"frozen calibration rejected: {exc}")
        table = model["costly"]["tables"][0]
        changes = [(model, "source", "a"*64), (model["costly"], "risk", 401),
                   (model["heads"][0]["output"], "bias", [0.]*9),
                   (table[0], 0, 1), (table[1], 0, 10001), (table[2], -1, 1),
                   (info["pooled"]["standard"][0], 0, 1),
                   (info["trials"]["standard"][1], "score", -100),
                   (info["trials"], "costly", info["trials"]["costly"][:-1])]
        for obj, key, corrupt in changes:
            saved = obj[key]
            try:
                obj[key] = corrupt
                with self.assertRaises(ValueError, msg=str(key)):
                    replay.validate(model, info, source)
            finally:
                obj[key] = saved


if __name__ == "__main__":
    unittest.main()
