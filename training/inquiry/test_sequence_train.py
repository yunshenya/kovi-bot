"""Counterexamples for score leakage, duplicate charging and committed follow-ups."""
import unittest

import numpy as np
import torch

from blind_data import CONDITIONS
from drift_replay import weights
from sequence_budget import FIELDS, objective, simulate, utility
from sequence_data import FIT, GRID, PARAMS, ROOT
import sequence_rare
from sequence_replay import charges, premium, rare_weights, route, validate
from sequence_review import forecast_quality, local, value_errors
from sequence_train import loss, setup, targets
from sequence_value import risk_state


def snapshot(tick, rate=.8, bucket=0):
    return dict(tick=tick, bucket=bucket, snapshot=dict(horizon=dict(rate=rate)))


def policies():
    prior = dict(costly=dict(tables=np.zeros((6, 180, 241), int), scale=100))
    curve = dict(weight=25, bonus=100, option=100, blend=25, early=25,
                 losses=np.zeros((12, 19, 241, 3), int))
    return dict(costly=curve), prior


class SequenceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_targets_separate_redundancy_and_required_pairs(self):
        # Pair 6 gains one hit but costs 1.15, while pair 3 costs only .85.
        hits = torch.tensor([[[1, 0], [0, 1], [1, 0], [0, 2], [1, 0], [1, 3], [0, 2]],
                             [[0, 1], [0, 1], [1, 3], [1, 3], [1, 2], [1, 4], [0, 2]]])
        y = targets(hits)
        self.assertEqual(y[0, 1].tolist(), [0, 1, 3, 0, 1, 2, 0, 1, 3, 0, 0, 0, 0, 1, 1, 0, 0, 0])
        self.assertEqual(y[0, 2, 12:15].tolist(), [1, 0, 0])
        self.assertEqual(y[1, 0, 9:].tolist(), [0, 1, 0, 0, 0, 0, 0, 0, 0])
        self.assertEqual(y[1, 1, 6:9].tolist(), [0, 0, 1])
        self.assertFalse(y[1, :, 12:15].any())
        self.assertEqual(y[1, 1, 15:].tolist(), [0, 1, 0])
        self.assertFalse(y[1, 2, 15:].any())
        scores = np.zeros((2, 4, 21))
        scores[:, :, :18] = y.numpy()
        scores[0, 1, 19] = 9
        scores[1, 1, 8] = 10
        quality = forecast_quality(scores, hits)
        self.assertEqual(quality["top_percent"], dict(count=1, sequence=1, rare=1))
        self.assertEqual(quality["necessary"]["positive"], 4)
        self.assertEqual(quality["necessary"]["mse"], 0)
        self.assertEqual(quality["direct"]["count"], 6)
        self.assertEqual(quality["substitute"]["positive"], 1)

    def test_supervision_depends_on_paid_prefix(self):
        x = torch.zeros(2, 48)
        x[1, 1] = 1
        y = torch.zeros(2, 18)
        y[0, [0, 4, 10]] = torch.tensor([1., 2., 3.])
        y[1, [2, 6, 14, 15]] = torch.tensor([2., 2., 3., 4.])
        # Invalid input/output cells must contribute exactly zero.
        y[0, [7, 12, 17]] = y[1, [1, 7, 10, 13, 16, 11]] = 100.
        zero = lambda data: torch.zeros(len(data), 18)
        self.assertAlmostEqual(loss(zero, x, y).item(), (9/5+9/3+29/2)/6)
        self.assertAlmostEqual(loss(zero, x[:1], y[:1]).item(), (5/3+9/3)/6)
        self.assertAlmostEqual(loss(zero, x[1:], y[1:]).item(), (4/2+29/2)/6)

    def test_rare_detector_excludes_unpaid_and_repeat(self):
        x = torch.zeros(1, 4, 40)
        x[0, 1:, :3] = torch.eye(3)
        context = dict(state=[.1, .7, .1, .1], raw=0, last=1, emitted=2, test=0, initial=2, original=[3, 2, 1, 0])
        hits = torch.zeros(1, 7, 2, dtype=torch.long)
        hits[0, 5, 1] = 2
        paid, target = sequence_rare.pairs([([context], (x, hits, None, None))])
        self.assertTrue(torch.equal(paid[:, :3], torch.eye(3)))
        self.assertEqual(target.tolist(), [[0, 0, 1], [0, 0, 0], [1, 0, 0]])
        logits = torch.eye(3)*50
        self.assertAlmostEqual(sequence_rare.loss(lambda _: logits, paid, target).item(), 204*np.log(2)/6)

    def test_marginal_charge_and_early_cut(self):
        model, old = policies()
        curve = model["costly"]
        prices, _ = CONDITIONS["costly"]
        old["costly"]["tables"][:] = 51
        self.assertEqual([risk_state(2, v) for v in (.79, .80, .81)], [2, 8, 8])
        for name, pair in (("sequence", (75, 25)), ("wait_only", (100, 0)),
                           ("residual", (0, 100)), ("stacked", (100, 100))):
            self.assertEqual(charges(curve, name), pair)
        self.assertEqual([premium(model, old, snapshot(t), "sequence", prices, 70) for t in (89, 90)], [63, 38])
        scores = np.zeros((2, 18))
        scores[:, [0, 3, 6, 9, 12, 15]] = [.1, .4, .2, 1.1, .3, .75]
        np.testing.assert_allclose(utility(scores, 25, 250, np.array([[0], [20]]))[:, 0], [.45, 1.075])

    def test_intervene_on_second_choice_only(self):
        model, old = policies()
        prices, _ = CONDITIONS["costly"]
        table = model["costly"]["losses"]
        table[6, 1, 10, 2] = -40
        row = snapshot(169)
        prob = np.full((3, 4), .25)
        now, simulated = np.zeros((4, 21)), np.zeros((3, 4, 21))
        now[0, 0] = .17
        now[1, 2] = .38
        now[1, 14] = .03
        simulated[0, 0, 2] = .6

        def path(name="sequence", fixed=False):
            run = dict(prices=prices, **{name: dict(before=70)})
            return route(model, old, row, run, name, prob, now, simulated, commit_second=fixed)

        self.assertEqual(path(), [0, 2])
        self.assertEqual(path(fixed=True), [0])
        self.assertEqual(path("no_bonus"), [0])
        self.assertEqual(path("single"), [])
        self.assertEqual(path("no_preview"), [])
        self.assertEqual(path("wait_only"), [])
        self.assertEqual(path("residual"), [0, 2])
        self.assertEqual(path("rare"), [0, 2])
        now[1, 2] = 0.
        self.assertEqual(path(), [0])
        self.assertEqual(path("rare"), [0, 2])
        row["tick"] -= 1
        self.assertEqual(path(), [])

    def test_local_fixed_and_adaptive_paths_keep_equal_cash(self):
        model, old = policies()
        prob = np.full((2, 3, 4), .25)
        now, later = np.zeros((2, 4, 21)), np.zeros((2, 3, 4, 21))
        now[:, 0, 0] = 1.
        now[0, 1, 2] = 1.
        later[1, 0, :, 2] = 1.
        hits = torch.zeros(2, 7, 2, dtype=torch.long)
        hits[0, 5, 1] = 2
        rows = []
        for path in ([0, 2], [0]):
            run = {k: dict(before=0, path=[]) for k in ("wait_only", "residual", "stacked", "single", "rare")}
            run["sequence"] = dict(before=70, path=path)
            rows.append(dict(**snapshot(130), runs=[run]))
        result = local(rows, (prob, now, later), np.zeros(2, int), hits, model, old)
        self.assertEqual(result["conditioned_on_reading"], dict(add=1, skip=1, redirect=0, better=2, worse=0))
        self.assertEqual(result["accounts"]["sequence"]["net"], 110)
        self.assertEqual(result["accounts"]["commit_second"]["net"], -90)

    def test_cash_only_keeps_real_prices_and_removes_reserves(self):
        model, old = policies()
        old["costly"]["tables"][:] = 200
        model["costly"]["losses"][:] = 200
        prob = np.full((4, 3, 4), .25)
        now = np.zeros((4, 4, 21))
        now[:, 0, 0] = [.21, .19, .21, .24]
        now[:, 1, 2] = [.51, .51, .49, .56]
        hits = torch.zeros(4, 7, 2, dtype=torch.long)
        hits[:, 5, 1] = 2
        run = {k: dict(before=0, path=[]) for k in ("wait_only", "residual", "stacked", "single", "rare")}
        run["sequence"] = dict(before=70, path=[])
        rows = [dict(**snapshot(89), runs=[run]) for _ in range(4)]
        record = local(rows, (prob, now, np.zeros((4, 3, 4, 21))), np.zeros(4, int), hits, model, old)
        self.assertEqual(record["necessary"]["sequence"], dict(stopped=4, failed=0, success=0))
        self.assertEqual(record["necessary"]["cash_only"], dict(stopped=1, failed=1, success=2))
        self.assertEqual(record["accounts"]["cash_only"]["spent"], 160)

    def test_forecast_excludes_current_and_replays_future_cost(self):
        model, old = policies()
        # Two failures in the same stream with exactly one cheap purchase left.
        order = np.array([[0, 89], [0, 90]])
        history = torch.zeros(2, 4, 40)
        history[0, 0, 38] = .8
        data = history, torch.zeros(2, 7, 2, dtype=torch.long), order, np.zeros((1, 180), int)
        data[1][0, 1, 1], data[1][1, 1, 1] = 4, 2
        model["costly"]["losses"][6, 9, 4, 0] = 100
        old["costly"]["tables"][0, 90, 4] = 40
        scores = np.zeros((2, 4, 21))
        scores[:, 0, 0] = 1.
        prediction = np.full((2, 3, 4), .25), scores, np.zeros((2, 3, 4, 21))
        choices = [dict(before=20, after=0, path=[0]), dict(before=0, after=0, path=[])]
        rows = [dict(runs=[dict(sequence=c)]) for c in choices]
        result = value_errors(rows, prediction, model, old, data, 1)
        self.assertEqual(result["loss"]["count"], 1)
        self.assertAlmostEqual(result["loss"]["observed"], 2.8)
        self.assertAlmostEqual(result["loss"]["predicted"], 1.)
        self.assertAlmostEqual(result["blend"]["predicted"], .31)
        self.assertAlmostEqual(result["wait"]["predicted"], .08)
        self.assertLess(result["blend"]["mse_minus_wait"]["ci95"][1], 0.)

    def test_rejects_changed_fit_and_detector_parent(self):
        model, info = weights(ROOT, FIT)
        source = model["source"]
        validate(model, info, source)
        rare_weights(info["model"])
        with self.assertRaises(ValueError):
            rare_weights("a"*64)
        for obj, key, corrupt in ((model, "source", "b"*64), (model["standard"], "bonus", 0),
                                  (info["trials"]["costly"][1], "score", -10),
                                  (info["forecasts"]["standard"]["directions"], 0, -1),
                                  (model["costly"]["losses"][11][0][-1], 1, 1)):
            saved = obj[key]
            try:
                obj[key] = corrupt
                with self.assertRaises(ValueError):
                    validate(model, info, source)
            finally:
                obj[key] = saved

    def test_balances_follow_ordered_routes_and_midpoint(self):
        # Same evidence, two wallets. Only device 90 pays the early premium.
        x = torch.zeros(2, 4, 40)
        data = x, torch.zeros(2, 7, 2, dtype=torch.long), np.array([[0, 89], [1, 90]]), np.zeros((2, 180), int)
        model, prior = policies()
        scores = np.zeros((2, 4, 18))
        scores[:, 0, 0] = .22
        pred = np.full((2, 3, 4), .25), scores, np.zeros((2, 3, 4, 18))
        halves, = simulate(pred, data, prior["costly"], model["costly"]["losses"], "costly", [(0, 25, 50, 0, 25)])
        self.assertEqual([h["spent"] for h in halves], [0, 20])
        rng = np.random.default_rng(913)
        labels = rng.integers(0, 6, (5, 180))
        order = np.argwhere(rng.random(labels.shape) < .38)
        n = len(order)
        x = torch.zeros(n, 4, 40)
        x[:, 0, 38] = torch.tensor(rng.choice([.7, .8], n))
        hits = rng.integers([0, 0], [2, 5], (n, 7, 2))
        now = rng.normal(.16, .49, (n, 4, 18))
        future = rng.normal(.11, .43, (n, 3, 4, 18))
        prob = rng.dirichlet(np.ones(4), (n, 3))
        table = rng.integers(-20, 80, (12, 19, 241, 3))
        old = dict(tables=rng.integers(0, 201, (6, 180, 241)), scale=80)
        grid = GRID[::13]
        data = x, torch.tensor(hits), order, labels
        result = simulate((prob, now, future), data, old, table, "costly", grid)
        prices, limit = CONDITIONS["costly"]
        costs = [sum(p for i, p in enumerate(prices) if m & (1 << i)) for m in range(7)]
        for params, actual in zip(grid, result, strict=True):
            model = dict(costly=dict(losses=table, **dict(zip(PARAMS, params, strict=True))))
            cash = [limit]*len(labels)
            sums = np.zeros((2, 7), int)
            for k, (s, t) in enumerate(order):
                row = snapshot(t, x[k, 0, 38].item(), labels[s, t])
                run = dict(prices=prices, sequence=dict(before=cash[s]))
                path = route(model, dict(costly=old), row, run, "sequence", prob[k], now[k], future[k])
                end = sum(1 << i for i in path)
                cash[s] -= costs[end]
                diff = hits[k]-hits[k, 0]
                net = [100*sum(v)-c for v, c in zip(diff, costs, strict=True)]
                ok = [d[1] >= 2 and r > 0 for d, r in zip(diff, net, strict=True)]
                sums[int(t >= 90)] += (net[end], diff[end, 1], costs[end], any(ok) and not ok[end],
                                       end > 0 and net[end] <= 0, ok[end] and not any(ok[j] for j in (1, 2, 4)),
                                       bool(path) and cash[s] < min(prices) and t < 90)
            self.assertEqual(actual, [dict(zip(FIELDS, v, strict=True)) for v in sums.tolist()])
            a, b = [v+50*h-25*u-10*w+100*(p-e) for v, h, _, u, w, p, e in sums]
            self.assertEqual(objective(dict(costly=actual)), a+b+min(a, b))


if __name__ == "__main__":
    unittest.main()
