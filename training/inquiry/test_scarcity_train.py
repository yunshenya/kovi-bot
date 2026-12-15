"""Independently enumerate small conditional wallets and test the frozen replay boundary."""
from copy import deepcopy
from fractions import Fraction
from functools import lru_cache
import unittest

import numpy as np

from blind_data import CONDITIONS
from joint_replay import choose
import scarcity_budget as budget
from scarcity_data import FLAT, SCALES, state
import scarcity_replay as replay


class ScarcityTests(unittest.TestCase):
    def test_forecast_confidence_and_ties(self):
        stable = [.5, .5, 0.]
        self.assertEqual(state([.1, .75, .15], stable), 1)
        self.assertEqual(state([.1, .749, .151], stable), 4)
        self.assertEqual(state([.4, .4, .2], stable), 3)
        self.assertEqual(state([.01, .01, .98], [0., 0., 1.]), 5)
        self.assertEqual(state([.8, .1, .1], [.1, .8, .1]), 3)

    def test_distinct_clocks_never_cross_streams(self):
        labels = np.zeros((2, 180), int)
        labels[0, [3, 7, 19, 179]] = [1, 3, 1, 2]
        labels[1, [0, 1, 11]] = [5, 4, 2]
        order = np.array([[0, 0], [0, 3], [0, 7], [0, 179], [1, 0], [1, 1], [1, 11]])
        states, counts, calendar, failed = budget.schedule(labels, order)
        self.assertEqual(states.tolist(), [0, 1, 3, 2, 5, 4, 2])
        self.assertEqual(counts.tolist(), [353, 2, 2, 1, 1, 1])
        for matrix, sequences in ((calendar, labels), (failed, [[0, 1, 3, 2], [5, 4, 2]])):
            expected = np.ones((6, 6))
            for sequence in sequences:
                for x, y in zip(sequence, sequence[1:]):
                    expected[x, y] += 1
            np.testing.assert_allclose(matrix, expected/expected.sum(1)[:, None])
        for invalid in (order[::-1], order[:4], np.vstack((order, order[-1]))):
            with self.assertRaises(ValueError):
                budget.schedule(labels, invalid)

    def test_prices_equal_exhaustive_conditional_wait_or_buy(self):
        prices = [2, 4, 6]
        bids = np.array([[9, 0, 0], [0, 18, 0], [0, 0, 12], [2, 3, 1],
                         [6, 11, 0], [3, 1, 1], [3, 2, 14]])/100
        states = np.array([0, 1, 2, 3, 4, 5, 0])
        counts = np.array([3, 1, 1, 2, 2, 1])
        transition = np.roll(np.eye(6), 1, axis=1)
        tables = budget.tables(bids, states, counts, transition, prices, 12, steps=5)
        groups = [[(2, 7), (6, 8), None], [(4, 14)], [(6, 6)], [None, None],
                  [(4, 7), None], [(2, 1)]]
        groups.append(sum(groups, []))

        @lru_cache(None)
        def value(s, left, cash):
            if not left:
                return Fraction(0)
            future = (s+1) % 6 if s < 6 else 6
            skip = value(future, left-1, cash)
            returns = []
            for offer in groups[future]:
                if offer is None or cash < offer[0]:
                    returns.append(skip)
                else:
                    returns.append(max(skip, offer[1]+value(future, left-1, cash-offer[0])))
            return sum(returns)/len(returns)

        expected = np.zeros_like(tables)
        for s, left, i in np.ndindex(7, 5, 7):
            b = i*2
            span = min(b, 4)
            if b:
                delta = value(s, left, b)-value(s, left, b-span)
                expected[s, left, i] = int(100*delta/span+Fraction(1, 2))
        np.testing.assert_array_equal(tables, expected)

    def test_waits_use_the_next_failure_and_force_the_last_slot(self):
        scores = np.array([0., 2., 0., 4., 0., 6., 0., 8., 0., 10., 0., 12.])
        states = np.arange(6).repeat(2)
        transition = np.roll(np.eye(6), 1, axis=1)
        try:
            cuts = budget.waits(scores, states, transition)
        except ValueError as exc:
            self.fail(f"rejected a valid cycle of failure states: {exc}")
        np.testing.assert_allclose(cuts[:, 0], [2., 3., 4., 5., 6., 1., 3.5])
        for t in range(1, 6):
            for s in range(7):
                nxt = (s+1) % 6 if s < 6 else 6
                offers = scores[states == nxt] if s < 6 else scores
                self.assertAlmostEqual(cuts[s, t], sum(max(v, cuts[nxt, t-1]) for v in offers)/len(offers))
        rule = replay.fixed_rule([list(range(1, 7))]*6+[[8]*6])
        sample = [0., 0., 5., 0., 0., 1.5, 0., 0., 2.]
        row = dict(bucket=3, ordinal=7, available={"fixed", "fixed_pool"})
        self.assertEqual(rule(row, "fixed", sample), [2])
        self.assertEqual(rule(row, "fixed_pool", sample), [])
        sample[2] -= .01
        self.assertEqual(rule(row, "fixed", sample), [])
        row["ordinal"] = 12
        self.assertEqual(rule(row, "fixed", [0.]*9), [])
        row["ordinal"] = 13
        self.assertEqual(rule(row, "fixed", [0.]*9), [2])
        row["available"].clear()
        self.assertEqual(rule(row, "fixed", sample), [])

    def test_calibration_accounts_use_posted_cost_and_all_opportunities(self):
        rng = np.random.default_rng(83)
        order = np.array([(i, j) for i in range(2) for j in (*range(24), 179)])
        labels = rng.integers(0, 6, (2, 180))
        table = rng.integers(0, 301, (7, 180, 121))
        bids = rng.random((len(order), 4, 3))*1.7
        hits = rng.integers([0, 0], [2, 5], (len(order), 7, 2))
        actual = budget.simulate(bids, hits, order, labels, table, "costly")
        prices, limit = CONDITIONS["costly"]
        costs = [sum(c for i, c in enumerate(prices) if m & (1 << i)) for m in range(7)]
        for j, setting in enumerate((*SCALES, *FLAT)):
            expected = dict(net=0, future=0, spent=0, missed=0)
            wallets = [limit, limit]
            for (stream, tick), offers, outcomes in zip(order, bids, hits, strict=True):
                cash = wallets[stream]
                rate = table[labels[stream, tick], 179-tick, cash//5]*setting//100 if j < len(SCALES) else setting
                run = dict(prices=prices, trial=dict(before=cash, premium=rate))
                path = choose({}, run, "trial", offers, [])
                m = sum(1 << k for k in path)
                wallets[stream] -= costs[m]
                delta = outcomes-outcomes[0]
                net = [100*sum(v)-c for v, c in zip(delta, costs, strict=True)]
                expected["net"] += net[m]
                expected["future"] += delta[m, 1]
                expected["spent"] += costs[m]
                expected["missed"] += int(not path and any(v[1] >= 2 and n > 0 for v, n in zip(delta, net, strict=True)))
            self.assertEqual(actual[j], expected)

    def test_replay_rejects_price_and_calibration_tampering(self):
        model, log = replay.weights(replay.ROOT, replay.FIT)
        prices = [20, 65, 50]
        curve = model["costly"]
        for name, expected in (("adaptive", 1), ("pooled", 2), ("flat", 65), ("greedy", 0), ("fixed", 0)):
            curve["tables"][3][90][110] = 2
            curve["tables"][6][90][110] = 3
            self.assertEqual(replay.rate(model, None, {"bucket": 3}, name, prices, 90, 550), expected)
        trials = log["trials"]["costly"]

        def validate(c, t):
            replay.validate_curve(c, t, 241, ("costly", "larger"))

        try:
            validate(curve, trials)
        except ValueError as exc:
            self.fail(f"rejected a valid calibration grid: {exc}")
        for field in ("flat", "scale", "weight"):
            with self.assertRaises(ValueError):
                validate(dict(curve, **{field: -1}), trials)
        for field in ("dynamic", "objective"):
            altered = deepcopy(trials)
            altered[0][field] += 1
            with self.assertRaises(ValueError):
                validate(curve, altered)
        for left, i, value in ((0, 8, 1), (66, 0, 1), (90, 12, 4001)):
            row = curve["tables"][6][left]
            saved = row[i]
            row[i] = value
            with self.assertRaises(ValueError):
                validate(curve, trials)
            row[i] = saved


if __name__ == "__main__":
    unittest.main()
