"""Guard the prefix boundary, signed loss, price contrasts and policy replay."""
import unittest

import numpy as np
import torch

from blind_data import CONDITIONS
from drift_replay import weights
from realize_budget import FIELDS, objective, simulate
from realize_data import FIT, GRID, PARAMS, ROOT
from realize_replay import route, validate
from realize_review import comparison, continuation_report, fixed_wallet, synergy
from realize_train import loss, targets
from realize_value import accumulate, bins, differences, smooth
from train import setup


class RealizeTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_synergy_requires_beating_every_single(self):
        hits = torch.tensor([[[1, 1], [0, 1], [1, 2], [0, 3], [1, 1], [0, 4], [1, 2]]])
        y = targets(hits)
        self.assertEqual(y[0, 0].tolist(), [-1, 1, 0, 0, 1, 0, 0, 1, 0, 0, 0, 0])
        self.assertEqual(y[0, 1].tolist(), [0, 2, 3, 0, 2, 3, 0, 1, 1, 0, 0, 1])
        self.assertEqual(y[0, 3, 9:].tolist(), [1, 0, 0])
        x = torch.zeros(1, 48)
        x[0, 0] = 1
        self.assertAlmostEqual(loss(lambda _: torch.ones(1, 12), x, y[:, 1]).item(), 11/8)
        result = synergy(y.numpy(), hits)
        self.assertEqual((result["count"], result["positive"], result["brier"]), (6, 2, 0.))
        hits[0, 0] = torch.tensor([1, 4])
        self.assertFalse(targets(hits)[..., 9:].any())

    def test_signed_suffix_bins_shrink_without_clipping(self):
        self.assertEqual([bins(k) for k in (0, 1, 10, 11, 179)], [0, 1, 1, 2, 18])
        suffix = np.array([[0, 100, 0, 41], [0, 0, 0, 0], [0, 0, 200, 100]])
        change = differences(suffix, [1, 3, 2])
        self.assertEqual(change[0].tolist(), [[0, 0, 0], [100, 0, 0], [-100, 0, 0], [41, 41, -59]])
        counts = np.zeros((3, 2), int)
        sums = np.zeros((3, 2, 4, 3, 3), int)
        states = np.array([0, 0, 1])
        accumulate(counts, sums, states, 0, np.zeros_like(change))
        accumulate(counts, sums, states, 1, change)
        try:
            values, signs = smooth(counts, sums)
        except ValueError as exc:
            self.fail(str(exc))
        self.assertEqual(counts.tolist(), [[2, 2], [1, 1], [0, 0]])
        self.assertFalse(values[:, 0].any())
        for state in range(3):
            local = change[states == state]
            for j in range(4):
                for i in range(3):
                    v, all_values = local[:, j, i], change[:, j, i]
                    mean = (sum(v)+96*all_values.mean())/(len(v)+96)
                    self.assertEqual(values[state, 1, j, i], np.sign(mean)*int(abs(mean)+.5))
                    for k, sign in enumerate([1, -1]):
                        rate = (sum(sign*v > 0)+96*(sign*all_values > 0).mean())/(len(v)+96)
                        self.assertEqual(signs[state, 1, j, i, k], int(rate*1000+.5))

    def test_charges_and_direct_substitute(self):
        prices, _ = CONDITIONS["costly"]
        base = np.full((6, 180, 241), 50)
        signed = np.zeros((6, 19, 241, 3), int)
        old = dict(costly=dict(tables=base, scale=100))
        model = dict(costly=dict(weight=0, wait=0, value=100, penalty=0, pair=100, option=100, losses=signed))
        signed[1, 1, 14, 0] = 15
        signed[1, 1, 10, 2] = -20
        prob = np.full((3, 4), .25)
        scores, simulated = np.zeros((4, 12)), np.zeros((3, 4, 12))

        def path(name):
            run = {"prices": prices, name: dict(before=70)}
            return route(model, old, dict(tick=169, bucket=1), run, name, prob, scores, simulated)

        scores[0, 0] = .32
        self.assertEqual([path(n) for n in ("stacked", "wait_only", "value_only", "neither")],
                         [[], [0], [], [0]])
        scores[0, 0] = .28
        self.assertEqual(path("wait_only"), [])
        scores[0, 0] = .32
        simulated[0, :, 2] = .41
        scores[1, 2] = .42
        self.assertEqual(path("realize"), [])
        self.assertEqual(path("no_pair"), [0, 2])
        simulated[0, :, 11] = 1
        self.assertEqual(path("realize"), [0])
        scores[1, 11] = 1
        self.assertEqual(path("realize"), [0, 2])
        self.assertEqual(path("single"), [])
        scores[0, 2] = .70
        self.assertEqual(path("realize"), [2])

    def test_fixed_wallet_is_local_and_compares_both_single_prices(self):
        prices, _ = CONDITIONS["costly"]
        old = dict(costly=dict(tables=np.full((6, 180, 241), 50), scale=100))
        table = np.zeros((6, 19, 241, 3), int)
        table[0, 1, 4, 0] = 15
        model = dict(costly=dict(weight=0, wait=100, value=0, penalty=0, pair=100, option=50, losses=table))
        scores = np.zeros((4, 4, 12))
        scores[:, 0, 0] = [.40, .40, .40, .55]
        bids = np.full((4, 3, 4), .25), scores, np.zeros((4, 3, 4, 12))
        hits = torch.zeros((4, 7, 2), dtype=torch.int64)
        hits[:, 1, 1] = torch.tensor([2, 1, 0, 3])
        run = {k: dict(before=0, path=[]) for k in ("stacked", "wait_only", "value_only", "neither")}
        run["realize"] = dict(before=20)
        rows = [dict(tick=t, runs=[run]) for t in range(170, 174)]
        try:
            result = fixed_wallet(rows, np.zeros(4, int), bids, hits, model, old)
        except ValueError as exc:
            self.fail(str(exc))
        self.assertEqual(result, dict(stopped=3, both_positive_fees=3, both_helped=2,
                                      both_important=1, both_unhelpful=1))

    def test_calibration_matches_independent_wallets(self):
        rng = np.random.default_rng(907)
        labels = rng.integers(0, 6, (4, 180))
        order = np.argwhere(rng.random(labels.shape) < .12)
        n = len(order)
        hits = rng.integers([0, 0], [2, 5], (n, 7, 2))
        now = rng.normal(.16, .49, (n, 4, 12))
        future = rng.normal(.11, .43, (n, 3, 4, 12))
        prob = rng.dirichlet(np.ones(4), (n, 3))
        table = rng.integers(-20, 80, (6, 19, 241, 3))
        old = dict(tables=rng.integers(0, 201, (6, 180, 241)), scale=80)
        grid = GRID[::23]
        result = simulate((prob, now, future), hits, order, labels, old, table, "costly", grid)
        prices, limit = CONDITIONS["costly"]
        costs = [sum(p for i, p in enumerate(prices) if m & (1 << i)) for m in range(7)]
        for params, actual in zip(grid, result, strict=True):
            model = dict(costly=dict(losses=table, **dict(zip(PARAMS, params, strict=True))))
            cash = [limit]*len(labels)
            sums = np.zeros((2, 5), int)
            for k, (s, t) in enumerate(order):
                row = dict(tick=t, bucket=labels[s, t])
                run = dict(prices=prices, realize=dict(before=cash[s]))
                path = route(model, dict(costly=old), row, run, "realize", prob[k], now[k], future[k])
                end = sum(1 << i for i in path)
                cash[s] -= costs[end]
                diff = hits[k]-hits[k, 0]
                net = [100*sum(v)-c for v, c in zip(diff, costs, strict=True)]
                eligible = [d[1] >= 2 and r > 0 for d, r in zip(diff, net, strict=True)]
                sums[int(t >= 90)] += (net[end], diff[end, 1], costs[end], any(eligible) and not eligible[end],
                                       end > 0 and net[end] <= 0)
            self.assertEqual(actual, [dict(zip(FIELDS, v, strict=True)) for v in sums.tolist()])
            a, b = [v+50*h-25*u-10*w for v, h, _, u, w in sums]
            self.assertEqual(objective(dict(costly=actual)), a+b+min(a, b))

    def test_controller_continues_after_real_payment(self):
        # Only 20 cents left. Paying now displaces the last learning opportunity.
        order = np.array([[0, 89], [0, 90]])
        choices = [dict(before=20, after=0, path=[0]), dict(before=0, after=0, path=[])]
        after = np.array([[0, 1, 2, 3, 0]]*2)
        paths = np.array([[0, 0, 0, 0, 1]]*2)
        reward = np.array([[0, 500], [0, 300]])
        estimates = np.full((1, 19, 5, 3), 200)
        directions = np.zeros((*estimates.shape, 2), int)
        directions[..., 0] = 900
        old = np.zeros((1, 180, 5), int)
        old[..., -1] = 500
        try:
            result = continuation_report(choices, (after, paths), reward, order, np.zeros(2, int),
                                         np.ones((3, 1), int), estimates, directions, old)
        except ValueError as exc:
            self.fail(str(exc))
        for key in ("purchased", "affordable"):
            item = result[key]
            self.assertIsNotNone(item)
            self.assertEqual((item["count"], item["observed"], item["predicted"]), (1, 3., 2.))
            self.assertAlmostEqual(item["direction_brier"], .02)
            self.assertEqual(item["mse_minus_old"]["ci95"], [-3., -3.])
        self.assertIsNone(comparison([], None, None, None, None, None))

    def test_rejects_bad_signed_quotes_and_wrong_selection(self):
        model, info = weights(ROOT, FIT)
        source = model["source"]
        table = model["costly"]["losses"][0]
        try:
            validate(model, info, source)
        except ValueError as exc:
            self.fail(str(exc))
        changes = [(model, "source", "a"*64), (model["costly"], "wait", 120),
                   (table[0][-1], 1, 1), (table[1][0], 0, 1), (table[1][-1], 1, -125301),
                   (info["trials"]["standard"][1], "score", -100),
                   (info["trials"], "costly", info["trials"]["costly"][:-1])]
        for obj, key, corrupt in changes:
            saved = obj[key]
            try:
                obj[key] = corrupt
                with self.assertRaises(ValueError, msg=str(key)):
                    validate(model, info, source)
            finally:
                obj[key] = saved


if __name__ == "__main__":
    unittest.main()
