"""Check counterfactual labels, calibrated bids and the independent budget replay."""
from itertools import product
import unittest
from unittest.mock import patch

import numpy as np
import torch

from blind_data import CONDITIONS
from drift_replay import weights
from regret_budget import curves, objective, simulate, suffixes
from regret_data import FIT, GRID, PARAMS, ROOT, extra
import regret_replay as replay
import regret_review as review
import regret_train as trainer
from train import setup


class RegretTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_evidence_and_rare_prefix_warmup(self):
        c = dict(raw=2, emitted=3, state=[.6, .2, .15, .05], last=1, original=[2, 0, 1, 3],
                 initial=0, test=1)
        self.assertEqual(extra(c), [.6, .2, .15, 0., 0., 1., 0., 1.])
        inputs = trainer.augment(torch.zeros(1, 4, 40), [dict(c, test=2)])
        self.assertEqual(inputs[0, :, 40:].tolist(), [[.2, .2, .15, 0., 0., 0., 1., 1.]]*4)
        x, y = torch.zeros(4, 48), torch.zeros(4, 9)
        x[:, 3] = torch.arange(4)
        x[1:, 0] = 1
        y[:2, 8] = 1  # only row 1 is a valuable paid prefix
        y[2, 5] = 1
        visits = []
        loss = trainer.loss

        def record(net, batch, target):
            if torch.is_grad_enabled():
                visits.append(sorted(batch[:, 3].tolist()))
            return loss(net, batch, target)

        with patch.object(trainer, "loss", record), patch.object(trainer, "EPOCHS", 5):
            _, log = trainer.train((x, y), (x, y), 17)
        self.assertEqual((log["rare"], log["epoch"]), (1, 5))
        self.assertEqual(visits, [[0, 1, 1, 1, 1, 2, 3]]*4+[[0, 1, 2, 3]])

    def test_frontier_matches_exhaustive_strict_suffix(self):
        labels = np.array([[1, 2, 5, 3], [3, 1, 4, 2]])
        order = np.array([[0, 0], [0, 2], [0, 3], [1, 0], [1, 1], [1, 3]])
        hits = np.zeros((6, 7, 2), int)
        hits[:, 0] = (1, 1)
        hits[1, [1, 3]] = [(0, 3), (1, 4)]
        hits[2, [1, 4]] = [(0, 2), (1, 3)]
        hits[4, 6] = (0, 3)  # two later hits but five-step gain below cost
        hits[5, 2] = (0, 4)
        menus = [[], [(20, 180), (85, 365)], [(50, 250)], [], [], [(65, 285)]]
        rows = list(suffixes(hits, order, labels, [20, 65, 50], 29))
        self.assertEqual([v[0] for v in rows], [0, 1, 2, 3])
        for left, states, bills, values in rows:
            tick = 3-left
            ids = order[order[:, 1] == tick, 0]
            self.assertEqual(states.tolist(), labels[ids, tick].tolist())
            for stream, bill, frontier in zip(ids, bills, values, strict=True):
                future = [m for (s, t), m in zip(order, menus, strict=True) if s == stream and t > tick and m]
                self.assertEqual(bill, sum(min(m)[0] for m in future))
                paths = list(product(*[[(0, 0)]+m for m in future]))
                for k, value in enumerate(frontier):
                    best = max(sum(v for _, v in p) for p in paths if sum(c for c, _ in p) <= 5*k)
                    self.assertEqual(value, best)

    def test_shrink_uses_conditional_counts_and_pooled_value(self):
        labels = np.tile(np.array([0, 0, 1, 2, 3, 4])[:, None], (1, 180))
        labels[-1, 0] = 5  # state 5 exists, but has no samples with one tick left
        order = np.argwhere(labels >= 0)
        hits = np.zeros((len(order), 7, 2), int)
        hits[179, 1] = (1, 2)
        hits[359, 2] = (0, 2)
        raw = np.full((6, 180, 14), 1234)
        raw[:, 0] = 0
        try:
            risk, value, counts = curves([(hits, order, labels)], [20, 65, 50], 65, raw)
        except ValueError as exc:
            self.fail(str(exc))
        self.assertEqual([c[1] for c in counts], [2, 1, 1, 1, 1, 0])
        for state, n in ((0, 2), (1, 1), (5, 0)):
            for k in range(14):
                total = 380*(k >= 4)+235*(k >= 13)
                count = ((k < 4)+(k < 13)) if state == 0 else 0
                self.assertEqual(risk[state, 1, k], int((24*1234+10000*count)/(24+n)+.5))
                self.assertEqual(value[state, 1, k], int((4*total+(total if state == 0 else 0))/(24+n)+.5))
        self.assertFalse(value[:, 0].any())

    def test_distinct_reserves_and_two_stage_repricing(self):
        prices, _ = CONDITIONS["costly"]
        zero = np.zeros((6, 180, 241), int)
        curve = dict(tables=zero, values=zero.copy(), weight=0, risk=50, option=100, scale=100, loss=30)
        model = dict(costly=curve)
        old = dict(costly=dict(tables=zero, scale=100))
        outlook = dict(costly=dict(tables=zero+10000, risk=25, scale=100))
        row = dict(bucket=0, tick=10)
        with patch.object(replay.joint_replay, "predictions", return_value=[]), \
                patch.object(replay.prior, "verify_accounts") as verify:
            replay.verify_stream([], [dict(policy={})]*4, None, old, outlook, model)
        reserve = verify.call_args.kwargs["premium"]
        self.assertEqual(reserve(row, "no_option", prices, 169, 70), 0)
        self.assertEqual(reserve(row, "uncalibrated", prices, 169, 70), 50)
        scores = np.zeros((4, 9))
        scores[0, 0], scores[1, 2] = .25, .65
        possible = np.zeros((3, 4, 9))
        possible[0, :, 2] = .9
        run = dict(prices=prices)
        curve["values"][0, 169, 10:] = 60
        curve["values"][0, 169, 14:] = 90
        for name, path in (("regret", [0]), ("no_loss", [0, 2]), ("uncalibrated", []),
                           ("no_option", []), ("direct", [])):
            run[name] = dict(before=70)
            self.assertEqual(replay.route(model, outlook, old, row, run, name, np.full((3, 4), .25),
                                          scores, possible), path)
        scores[0, 0], scores[1, 2] = .4, .7
        for name, path in (("no_option", [0, 2]), ("direct", [0])):
            self.assertEqual(replay.route(model, outlook, old, row, run, name, np.full((3, 4), .25),
                                          scores, possible), path)

    def test_grid_matches_scalar_accounts_in_both_halves(self):
        rng = np.random.default_rng(683)
        labels = rng.integers(0, 6, (4, 180))
        order = np.argwhere(rng.random(labels.shape) < .13)
        n = len(order)
        hits = rng.integers([0, 0], [2, 5], (n, 7, 2))
        observed = rng.normal(.08, .48, (n, 4, 9))
        later = rng.normal(.03, .4, (n, 3, 4, 9))
        prob = rng.dirichlet(np.ones(4), (n, 3))
        risks = rng.integers(0, 10001, (6, 180, 241))
        values = np.cumsum(rng.integers(0, 30, risks.shape), axis=-1)
        old = dict(tables=rng.integers(0, 301, risks.shape), scale=80)
        grid = GRID[::13]
        result = simulate((prob, torch.tensor(observed), torch.tensor(later)), hits, order, labels,
                          old, (risks, values), "costly", grid=grid)
        prices, limit = CONDITIONS["costly"]
        costs = [sum(p for i, p in enumerate(prices) if m & (1 << i)) for m in range(7)]
        for params, actual in zip(grid, result, strict=True):
            model = dict(costly=dict(tables=risks, values=values, **dict(zip(PARAMS, params, strict=True))))
            cash = [limit]*len(labels)
            sums = np.zeros((2, 4), int)
            for k, (s, t) in enumerate(order):
                row = dict(tick=t, bucket=labels[s, t])
                run = dict(prices=prices, regret=dict(before=cash[s]))
                path = replay.route(model, None, dict(costly=old), row, run, "regret", prob[k], observed[k], later[k])
                end = sum(1 << i for i in path)
                cash[s] -= costs[end]
                diff = hits[k]-hits[k, 0]
                net = [100*sum(v)-c for v, c in zip(diff, costs, strict=True)]
                eligible = [d[1] >= 2 and r > 0 for d, r in zip(diff, net, strict=True)]
                sums[int(t >= 90)] += net[end], diff[end, 1], costs[end], any(eligible) and not eligible[end]
            self.assertEqual(actual, [dict(zip(("net", "future", "spent", "unrealized"), part, strict=True))
                                      for part in sums.tolist()])
            a, b = [v+50*(h-u) for v, h, _, u in sums]
            self.assertEqual(objective(dict(costly=actual)), a+b+min(a, b))

    def test_frozen_future_replays_the_policy_including_unrewarded_costs(self):
        order = np.array([[0, 0], [0, 89], [0, 90], [0, 179], [1, 0], [1, 179]])
        after = np.tile(np.arange(4), (len(order), 1))
        path = np.zeros_like(after)
        reward = np.zeros((len(order), 7), int)
        for k, payment, value in [(1, 1, 100), (2, 2, 0), (3, 1, 300), (5, 1, 70)]:
            after[k, payment:] -= payment
            path[k, payment:] = 1
            reward[k, 1] = value
        values = np.full_like(after, -1)
        for rows, suffix in review.continuations(order, after, path, reward, 2):
            values[rows] = suffix
        self.assertEqual(values.tolist(), [[0, 100, 400, 100], [0, 300, 0, 300], [0, 300, 300, 300],
                                          [0]*4, [0, 70, 70, 70], [0]*4])
        observed = values[0, 1:]-values[0, :-1]
        actual = review.stats(np.array([100, 0, 100]), observed)
        expected = dict(count=3, negative=1, zero=0, observed=1/3, predicted=2/3,
                        mae=7/3, zero_mae=7/3, mse=25/3, zero_mse=19/3)
        for key, v in expected.items():
            self.assertAlmostEqual(actual[key], v)

    def test_second_only_uses_actual_channel_order_and_rechecks_actions(self):
        def row(path, values):
            return dict(wiring=[1, 0, 2, 3], targets=[0]*5,
                        branches=[dict(actions=[v]*5) for v in values],
                        runs=[dict(regret=dict(path=path), prices=[20, 65, 50])])

        rows = [row([1, 0], [0, 0, 1, 1, 0, 0, 0]), row([1, 2], [0, 0, 1, 0, 2, 0, 2]),
                row([0, 1], [0, 0, 2, 3, 0, 0, 0]), row([0], [0]*7)]
        self.assertEqual(review.second_only(rows, 0), dict(count=3, same_actions=1, combined_minus_second=3.5))

    def test_frozen_curves_and_selection_are_audited(self):
        model, info = weights(ROOT, FIT)
        source = model["source"]
        try:
            replay.validate(model, info, source)
        except ValueError as exc:
            self.fail(str(exc))
        table = model["costly"]["tables"][0]
        values = model["standard"]["values"][1]
        changes = [(model, "source", "a"*64), (model["costly"], "risk", 401),
                   (table[0], 0, 1), (table[1], 0, 10001), (table[2], -1, 1),
                   (values[1], 0, 1), (values[20], 15, 120000),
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
