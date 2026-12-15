"""Independent oracles for causal history, trust calibration and pacing."""
import unittest
from unittest.mock import patch

import numpy as np
import torch

from audit import PRICES
from horizon_budget import simulate
import lead_filter
import revise_filter
import revise_replay
import switch_filter
import tempo_filter
import trust_filter as tf
import trust_train as train


class TrustTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        train.setup()

    def test_history_uses_only_completed_forecasts_and_receipts(self):
        rng = np.random.default_rng(921)
        obs = rng.integers(0, 12, (2, 12))
        emission = rng.dirichlet(np.ones(12), 3)
        raw = rng.dirichlet(np.ones(3), obs.shape)
        x = train.history(emission, raw, obs)
        changed = obs.copy()
        changed[1, 5:] = (changed[1, 5:]+1) % 12
        alt = train.history(emission, raw, changed)
        np.testing.assert_array_equal(x[1, :6], alt[1, :6])
        np.testing.assert_array_equal(x[0], alt[0])
        model = dict(emission=emission.tolist())
        for i, stream in enumerate(obs.tolist()):
            state = tf.initial()
            q, e = raw[i], emission[:, stream].T
            m, u = (e*q).sum(-1), e.sum(-1)/3
            signals = np.column_stack((np.log(e)-np.log(u[:, None]), q, -np.log(m),
                                       np.log(m)-np.log(u), q.max(-1), (q*q).sum(-1)))
            initial = np.array([0., 0., 0., 1/3, 1/3, 1/3, 0., 0., 0., 0.])
            for j, symbol in enumerate(stream):
                expected = [(1-r)**j*initial + r*(1-r)**np.arange(j-1, -1, -1) @ signals[:j]
                            for r in (.4, .06)]
                np.testing.assert_allclose(state, expected, atol=1e-14)
                np.testing.assert_allclose(x[i, j], np.ravel(expected), atol=1e-14)
                state = tf.advance(model, state, dict(raw=q[j]), symbol)
        for bad in (False, 1., -1, 12):
            with self.assertRaisesRegex(ValueError, "invalid trust receipt"):
                tf.advance(model, state, dict(raw=q[-1]), bad)

    @torch.no_grad()
    def test_frozen_features_and_cold_temperature_match_scalar_replay(self):
        _, _, old, horizon, gate, revision, _ = revise_replay.load()
        obs = np.random.default_rng(401).integers(0, 12, (2, 25))
        x, rate = train.features((old, horizon, gate, revision), obs)
        torch.manual_seed(25)
        net = train.Head(4)
        model = dict(net=train.export(net), emission=revision["emission"], scale=1.2, flat=.9)
        blank = x.clone()
        blank[..., 12:] = torch.tensor(tf.BASE*2)
        logits, t = train.predict(net, x)
        cold, temp = train.predict(net, blank)
        expected = dict(p=(logits/(1.2*t)).softmax(-1), flat=(logits/.9).softmax(-1),
                        cold=(cold/(1.2*temp)).softmax(-1), temperature=1.2*t.squeeze(-1))
        for i, stream in enumerate(obs.tolist()):
            a, b = tempo_filter.initial(old["speed"]), lead_filter.initial(horizon["lead"])
            c, d, state = switch_filter.initial(), revise_filter.initial(), tf.initial()
            for j, symbol in enumerate(stream):
                speed = tempo_filter.predict(old["speed"], a)
                h = lead_filter.predict(horizon["lead"], b, speed)
                g = switch_filter.predict(gate, c, speed, h)
                rev = revise_filter.predict(revision, d, speed, h, g)
                np.testing.assert_allclose(tf.inputs(state, rev, g, h), x[i, j].numpy(), atol=1e-13)
                self.assertAlmostEqual(rate[i, j].item(), h["rate"])
                result = tf.predict(model, state, rev, g, h)
                for key, value in expected.items():
                    np.testing.assert_allclose(result[key], value[i, j].numpy(), atol=1e-13)
                a = tempo_filter.advance(old["speed"], a, symbol)
                b = lead_filter.advance(horizon["lead"], b, speed, symbol)
                c = switch_filter.advance(c, h, g, symbol)
                d = revise_filter.advance(revision, d, g, symbol)
                state = tf.advance(model, state, rev, symbol)

    def test_loss_only_penalizes_movement_when_the_rule_is_unchanged(self):
        p = np.array([[.6, .1, .3], [.3, .4, .3], [.2, .7, .1]])
        res = np.array([.2, .4, .1])
        x = torch.tensor(p[None])
        out = torch.tensor(np.tile([*res, .3], (1, 3, 1)))
        weights = (p*np.exp(res))**np.exp(-.5*np.tanh(.3))
        q = weights/weights.sum(1)[:, None]
        expected = (-np.log(q[range(3), [0, 0, 1]]).mean()+.125*((q[1]-q[0])**2).sum()
                    +.02*(res**2).mean())
        actual = train.loss(lambda _: out, x, torch.tensor([[0, 0, 1]]))
        self.assertAlmostEqual(actual.item(), expected, places=13)

    def test_temperature_calibration_uses_held_streams_and_both_views(self):
        rng = np.random.default_rng(14)
        views = [(torch.tensor(rng.dirichlet(np.ones(3), (4, n))),
                  torch.tensor(rng.integers(0, 3, (4, n)))) for n in (24, 18)]

        def net(x):
            return torch.cat((x, x[..., :1]), -1)

        with patch.object(train, "DEV", 2):
            selected, trials = train.temperatures(net, views)
        for key in ("scale", "flat"):
            scores = []
            for s, record in zip(tf.SCALES, trials[key], strict=True):
                total = 0.
                for (x, y), view in zip(views, record["views"], strict=True):
                    q = x[2:].numpy().reshape(-1, 3)
                    temp = np.exp(.5*np.tanh(q[:, :1])) if key == "scale" else 1.
                    a = (q*np.exp(q))**(1/(s*temp))
                    p = a/a.sum(1)[:, None]
                    labels = y[2:].numpy().ravel()
                    gaps = p.max(1)-(p.argmax(1) == labels).astype(float)
                    high = gaps[p.max(1) >= .8].mean()
                    nll = -np.log(p[range(len(p)), labels]).mean()
                    total += nll+.1*abs(gaps.mean())+.25*max(0., high)
                    self.assertAlmostEqual(view["high_gap"], high)
                scores.append(total/2)
                self.assertAlmostEqual(record["score"], total/2)
            self.assertEqual(selected[key], tf.SCALES[np.argmin(scores)])
        self.assertAlmostEqual(tf.calibration_score([dict(nll=.4, gap=-.2, high_gap=-.1)]), .42)

    def test_selection_requires_late_protection_for_each_wallet(self):
        def row(net, future, empty):
            return dict(net=net, future=future, empty=empty)
        base = {k: dict(first=row(0, 0, 1), late=row(0, 0, 3)) for k in ("a", "b")}
        candidate = {k: dict(first=row(-15, 0, 1), late=row(-10, 1, 2)) for k in base}
        record = tf.ranked(candidate, base)
        self.assertEqual(record, dict(eligible=True, gains=[-30, 80], score=20))
        for phase, bad in (("first", row(30, 1, 2)), ("late", row(50, 1, 3)), ("late", row(-51, 1, 2))):
            cases = dict(candidate, a=dict(candidate["a"], **{phase: bad}))
            self.assertFalse(tf.ranked(cases, base)["eligible"])
        grid = [dict(plan=[100, 100, 100], eligible=True, score=40),
                dict(plan=[100, 100, 125], eligible=False, score=50)]
        self.assertEqual(tf.select(grid), [100, 100, 0])
        grid.extend(dict(plan=v, **record) for v in ([85, 95, 110], [100, 95, 110], [100, 95, 105]))
        self.assertEqual(tf.select(grid), [100, 95, 105])

    def test_rates_account_for_half_limit_and_current_device(self):
        model = dict(standard=[98, 110, 125], costly=[85, 95, 150])
        price = PRICES["costly"]
        self.assertEqual(tf.percent(model, price, 600, 305, 90), 85)
        self.assertEqual(tf.percent(model, price, 600, 300, 89), 95)
        self.assertEqual(tf.percent(model, price, 1200, 300, 89), 150)
        self.assertEqual(tf.percent(model, price, 600, 300, 90), 150)
        self.assertEqual(tf.percent(model, PRICES["standard"], 600, 298, 89), 125)
        self.assertEqual(tf.percent(model, PRICES["standard"], 600, 600, 89), 110)

    def test_pacing_uses_opening_balance_and_counts_only_unaffordable_failures(self):
        order = np.array([[0, tick] for tick in (*range(32), 90, 179)])
        scores = np.zeros((len(order), 4, 3))
        scores[:, 0, 0] = .43
        hits = np.zeros((len(order), 8, 2), dtype=int)
        hits[:, 1] = [1, 1]
        reserve = np.full((180, 121), 100)
        result = simulate(scores, hits, order, reserve, "costly", pairs=[(100, 100), (100, 100)],
                          floors=[0, 150], start=0, count=1)

        def ledger(paid, empty):
            return dict(net=180*paid, future=paid, spent=20*paid, paid=paid, empty=empty)

        self.assertEqual(result[0], dict(first=ledger(30, 2), late=ledger(0, 2)))
        self.assertEqual(result[1], dict(first=ledger(6, 0), late=ledger(2, 0)))
        # At the first device and at tick 6 after a single purchase, cash
        # exactly matches the remaining time fraction. No surcharge applies.
        exact = simulate(scores[:2], hits[:2], order[[0, 6]], reserve, "costly",
                         pairs=[(100, 100)], floors=[150], start=0, count=1)
        self.assertEqual(exact[0]["first"], ledger(2, 0))
        with self.assertRaisesRegex(ValueError, "wrong pacing floor count"):
            simulate(scores, hits, order, reserve, "costly", pairs=[(100, 100)], floors=[], start=0, count=1)


if __name__ == "__main__":
    unittest.main()
