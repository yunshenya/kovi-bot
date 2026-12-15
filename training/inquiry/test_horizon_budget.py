"""Differential tests against exhaustive small wallets and scalar purchases."""
from functools import lru_cache
import unittest
from unittest.mock import patch

import numpy as np
import torch

import even_train
import horizon_budget as budget
import horizon_train
from blind_data import CONDITIONS
from tempo_replay import route


class HorizonTests(unittest.TestCase):
    def test_empirical_values_match_exhaustive_wait_or_buy(self):
        prices = [2, 4, 6]
        # One pass, one worthless incident, three differently priced offers,
        # and a second, smaller offer on the same channel.
        bids = np.array([[0, 0, 0], [7, 5, 1], [3, 12, 0], [1, 1, 18], [4, 0, 0]])/100

        @lru_cache(None)
        def value(left, cash):
            if left == 0:
                return 0.
            wait = value(left-1, cash)
            cases = [wait, wait]
            for price, reward in ((2, 5), (4, 8), (6, 12), (2, 2)):
                take = value(left-1, cash-price)+reward if cash >= price else wait
                cases.append(max(take, wait))
            return sum(cases)/6

        values = budget.continuation(bids, prices, 6, 12, 5)
        oracle = [[value(t, b) for b in range(0, 13, 2)] for t in range(6)]
        np.testing.assert_allclose(values, oracle, atol=1e-12)

    def test_budget_table_uses_passes_and_median_channel_span(self):
        # A single certain 20-cent channel is worth 60 cents after paying.
        with patch.object(budget, "DEMAND", 1):
            offers = np.repeat([[.8, 0, 0]], 90, axis=0)
            result = budget.table(offers, "costly")
        self.assertEqual(result.shape, (180, 241))
        self.assertEqual(result[0].sum(), 0)
        self.assertEqual(result[1, [0, 3, 4, 10, 13, 14]].tolist(), [0, 0, 150, 60, 60, 0])
        self.assertEqual(result[2, 4], 225)

    def test_parallel_accounts_match_independent_conditional_purchases(self):
        rng = np.random.default_rng(719)
        order = np.array([(i, j) for i in (128, 129, 132) for j in (0, 1, 4, 8, 24, 45, 69, 87, 89, 90, 91, 110, 144, 179)])
        scores = rng.uniform(-.6, 2., (len(order), 4, 3))
        scores[0, 0] = [.20+1e-13, .65, -.5]
        scores[1, 0] = [1.2, 1.65, 1.5]
        full = np.pad(scores, ((0, 0), (0, 0), (0, 6)))
        hits = rng.integers([0, 0], [2, 5], size=(len(order), 7, 2))
        table = rng.integers(0, 152, size=(180, 241))
        table[0] = 0
        prices, limit = CONDITIONS["costly"]

        def scalar(scales, constant=None):
            accounts = {}
            parts = {k: dict(net=0, future=0, spent=0, paid=0) for k in ("first", "late")}
            for i, (s, tick) in enumerate(order):
                cash = accounts.setdefault(s, limit)
                rate = int(table[179-tick, cash//5])*scales[int(tick >= 90)]//100 if scales else constant
                path = route(full[i], prices, cash, rate, 0)
                cost = sum(prices[k] for k in path)
                accounts[s] -= cost
                diff = hits[i, sum(1 << k for k in path)]-hits[i, 0]
                part = parts["first" if tick < 90 else "late"]
                part["net"] += 100*sum(diff)-cost
                part["future"] += diff[1]
                part["spent"] += cost
                part["paid"] += int(bool(path))
            return parts

        expected = [scalar([s, s]) for s in budget.SCALES]+[scalar(None, f) for f in budget.FLAT]
        self.assertEqual(budget.simulate(scores, hits, order, table, "costly"), expected)
        pairs = [(85, 70), (100, 175)]
        self.assertEqual(budget.simulate(scores, hits, order, table, "costly", pairs=pairs),
                         [scalar(p) for p in pairs])
        order[1] = order[0]
        with self.assertRaisesRegex(ValueError, "coordinates"):
            budget.simulate(scores, hits, order, table, "costly")

    def test_half_scores_use_separate_counts_and_break_ties_on_total(self):
        def ledger(a, b, c, d):
            return dict(first=dict(net=a, future=b), late=dict(net=c, future=d))

        records = [ledger(0, 2, 800, 0), ledger(120, 0, 140, 2), ledger(100, 1, 200, 1)]
        pairs = [(40, 85), (70, 110), (85, 70)]
        best, scores = even_train.select(pairs, records, [10, 20])
        self.assertEqual([r["minimum"] for r in scores], [10., 12., 12.5])
        self.assertEqual([r["total"] for r in scores], [50., 24., 27.5])
        self.assertEqual((best["first"], best["late"]), (85, 70))
        records[1] = ledger(125, 0, 400, 0)
        self.assertEqual(even_train.select(pairs, records, [10, 20])[0]["first"], 70)
        self.assertEqual(budget.objective({"costly": records[2]}), 450)

    def test_training_and_reserve_calibration_use_disjoint_streams(self):
        order = np.array([[0, 0], [127, 1], [128, 0], [383, 12], [511, 179], [512, 13]])
        x = torch.zeros(6, 4, 40)
        x[:, :, 3] = torch.tensor(order[:, :1])
        with patch.object(horizon_train, "fit", return_value=(None, {})) as fit:
            horizon_train.train((x, torch.zeros(6, 7, 2), order))
        self.assertEqual(fit.call_count, 3)
        training, valid, _ = fit.call_args.args
        self.assertEqual(training[0][::4, 3].tolist(), [0, 127, 128, 383, 511])
        self.assertEqual(valid[0][:, 3].tolist(), [512]*4)
        bids = torch.zeros(4, 4, 9, dtype=torch.float64)
        bids[:, 0, 0] = torch.arange(4)
        bids[:, 0, 3] = 1.

        def trial(scores, hits, ids, reserve, condition, *, count):
            self.assertEqual(count, 256)
            self.assertEqual(ids[:, 0].tolist(), [128, 383])
            self.assertAlmostEqual(reserve[0], scores[0, 0, 0]-2)
            cases = []
            for i in range(len(budget.SCALES)+len(budget.FLAT)):
                r = dict(net=int(100*reserve[0])+i, future=0)
                cases.append(dict(first=r, late=r))
            return cases

        with patch.object(budget, "table", side_effect=lambda a, _: a[:, 0]) as tables, \
                patch.object(budget, "simulate", side_effect=trial):
            policies, _ = budget.calibrate(bids, np.zeros((4, 7, 2)), order[:4])
        self.assertTrue(all(len(call.args[0]) == 2 for call in tables.call_args_list))
        self.assertEqual(policies["costly"], dict(weight=100, scale=250, flat=800, table=[1., 2.]))


if __name__ == "__main__":
    unittest.main()
