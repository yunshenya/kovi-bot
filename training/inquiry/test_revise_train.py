"""Independent checks on what can be learned from completed receipts."""
import unittest
from unittest.mock import patch

import numpy as np
import torch

from audit import PRICES
from blind_data import CONDITIONS
from horizon_budget import simulate
from revise_evaluate import crossed
from test_blind_metrics import hot, stream
from test_metrics import world
import lead_filter
import revise_filter as rf
import revise_train as train
import switch_filter
import switch_replay
import tempo_filter


class RevisionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        train.setup()

    def test_receipt_frequencies_preserve_mixture_and_smooth_unseen(self):
        y = np.array([[[1., 0., 0.], [.25, .75, 0.]], [[0., 1., 0.], [1., 0., 0.]]])
        obs = np.array([[1, 1], [11, 0]])
        counts = np.ones((3, 12))
        counts[0, 0], counts[0, 1], counts[1, 1], counts[1, 11] = 2., 2.25, 1.75, 2.
        np.testing.assert_allclose(train.emissions(y, obs), counts/np.array([14.25, 13.75, 12.])[:, None])

    def test_surprise_uses_original_forecast_and_only_earlier_receipts(self):
        rng = np.random.default_rng(241)
        obs = rng.integers(0, 12, (3, 12))
        emission = rng.dirichlet(np.ones(12), size=3)
        p = rng.dirichlet(np.ones(3), size=obs.shape)
        batch = train.feedback(emission, p, obs)
        alt = obs.copy()
        alt[1, 4:] = (alt[1, 4:]+1) % 12
        changed = train.feedback(emission, p, alt)
        np.testing.assert_array_equal(batch[1, :5], changed[1, :5])
        np.testing.assert_array_equal(batch[[0, 2]], changed[[0, 2]])
        model = dict(emission=emission.tolist())
        for i, stream in enumerate(obs):
            state = rf.initial()
            evidence = emission[:, stream].T
            surprise = -np.log((evidence*p[i]).sum(1))
            errors = np.log(evidence)+surprise[:, None]
            for j, k in enumerate(stream.tolist()):
                weights = [rate*(1-rate)**np.arange(j-1, -1, -1) for rate in (.4, .08)]
                want = [*(errors[j-1] if j else [0.]*3), *(weights[0] @ errors[:j]),
                        *(weights[1] @ errors[:j]), *(w @ surprise[:j] for w in weights)]
                np.testing.assert_allclose(batch[i, j], want, atol=1e-14)
                np.testing.assert_allclose(state, want, atol=1e-14)
                state = rf.advance(model, state, dict(instant=p[i, j].tolist()), k)
        for bad in (False, 3., -1, 12):
            with self.assertRaisesRegex(ValueError, "invalid revision receipt"):
                rf.advance(model, state, dict(instant=[1/3]*3), bad)

    def test_frozen_prefix_agrees_with_training_and_blind_control(self):
        _, _, old, horizon, gate, _ = switch_replay.load()
        gate = dict(gate, bias=1.)  # Also exercise nonzero dependence on the abrupt-change signal.
        rng = np.random.default_rng(212)
        obs = rng.integers(0, 12, (2, 90))
        emission = rng.dirichlet(np.ones(12), 3)
        model = dict(temperature=.85, emission=emission.tolist())
        net = train.frozen({k: dict(weight=rng.normal(0, .1, (n, 32)), bias=rng.normal(0, .1, n))
                            for k, n in (("hidden", 32), ("output", 3))}, 3)
        model["net"] = train.export(net)
        x, rate = train.features((old, horizon, gate), emission, obs)
        blank = x.clone()
        blank[..., 21:] = 0
        raw = train.logits(net, x)
        expected = dict(raw=raw.softmax(-1), p=(raw/.85).softmax(-1),
                        blind=(train.logits(net, blank)/.85).softmax(-1))
        for i, seq in enumerate(obs):
            a, b = tempo_filter.initial(old["speed"]), lead_filter.initial(horizon["lead"])
            c, d = switch_filter.initial(), rf.initial()
            for j, symbol in enumerate(seq.tolist()):
                t = tempo_filter.predict(old["speed"], a)
                h = lead_filter.predict(horizon["lead"], b, t)
                g = switch_filter.predict(gate, c, t, h)
                np.testing.assert_allclose(rf.inputs(d, t, h, g), x[i, j].numpy(), atol=1e-13)
                self.assertAlmostEqual(rate[i, j].item(), h["rate"])
                result = rf.predict(model, d, t, h, g)
                for key, value in expected.items():
                    np.testing.assert_allclose(result[key], value[i, j].detach().numpy(), atol=1e-13)
                self.assertEqual(np.argmax(result["hard"]), np.argmax(g["p"]))
                if j == 0:
                    # Force a disagreement even when a learned fixture is unanimous.
                    altered = dict(g, p=[0., 1., 0.], future=[1., 0., 0.])
                    self.assertEqual(np.argmax(rf.predict(model, d, t, h, altered)["hard"]), 1)
                a = tempo_filter.advance(old["speed"], a, symbol)
                b = lead_filter.advance(horizon["lead"], b, t, symbol)
                c = switch_filter.advance(c, h, g, symbol)
                d = rf.advance(model, d, g, symbol)

    def test_loss_penalizes_repeating_an_invalid_previous_choice(self):
        x = torch.zeros(1, 4, 32)
        x[:, :, 6:9] = torch.tensor([.6, .3, .1])
        x[:, :, 12:15] = torch.eye(3)[[1, 0, 2, 1]]
        delta = torch.tensor([.1, -.2, .5])
        target = torch.tensor([[1, 0, 0, 1]])
        p = np.exp(delta.numpy())*[.6, .3, .1]
        p /= p.sum()
        nll = -np.log(p[[1, 0, 0, 1]]).mean()
        self.assertAlmostEqual(train.loss(lambda _: delta, x, target).item(), nll+.2*(p[1]+p[2])/3)

    def test_temperature_is_chosen_only_from_calibration_streams(self):
        x = torch.zeros(4, 5, 32)
        x[:, :, 6:9] = torch.tensor([.7, .2, .1])
        y = torch.tensor([[1]*5, [2]*5, [0, 0, 0, 1, 0], [0, 0, 1, 0, 2]])
        with patch.object(train, "DEV", 2):
            selected, records = train.temperatures(lambda _: 0., [(x, y), (x[:, :2], y[:, :2])])
        scores = {}
        for row in records:
            t = row["temperature"]
            p = np.array([.7, .2, .1])**(1/t)
            p /= p.sum()
            losses = [-np.log(p[labels.numpy()]).mean() for labels in (y[2:], y[2:, :2])]
            np.testing.assert_allclose(row["losses"], losses)
            scores[t] = sum(losses)/2
        self.assertEqual(len(records), 10)
        self.assertEqual(selected, min(scores, key=scores.get))

    def test_crossed_separates_pricing_and_temperature_within_each_half(self):
        streams = [stream(0), stream(1, (1, [0., .5, 1.]))]
        for rows, tick in zip(streams, (89, 90), strict=True):
            for r in rows:
                p = hot(1 if r["mix"] >= .5 and r["to_id"] == 1 else 0)
                r.update(passed=True, snapshot=dict(revise=dict(p=p, raw=[.1, .8, .1]),
                                                     switch=dict(p=hot(2)), horizon=dict(p=hot(0))))
            row = rows[tick]
            row.update(world(row["stream"]*180+tick, []), passed=False, runs=[], x=[[0]*32])
            for prices, limit in CONDITIONS.values():
                paths = dict(raw=[0], fixed=[1], raw_scaled=[], revise=[2], switch=[], horizon=[0, 1])
                arms = {k: dict(path=v, before=limit, confidence=.7, cause=2, prediction=2) for k, v in paths.items()}
                row["runs"].append(dict(arms, prices=prices))
        streams[1][90]["runs"][0]["raw_scaled"].update(before=0)
        streams[1][90]["runs"][0]["revise"].update(path=[])
        report = crossed(streams)
        groups = report["groups"]
        self.assertAlmostEqual(groups["all"]["costly"]["paired"]["fixed"]["net"]["delta"], -1.55)
        self.assertAlmostEqual(groups["first"]["costly"]["fixed_minus_revise"]["net"]["delta"], 2.85)
        self.assertAlmostEqual(groups["first"]["standard"]["fixed_minus_revise"]["net"]["delta"], 2.98)
        self.assertAlmostEqual(groups["late"]["costly"]["fixed_minus_revise"]["net"]["delta"], 1.35)
        contrast = groups["first"]["costly"]["raw_scaled_minus_revise"]
        self.assertEqual(contrast["future"], dict(delta=.25, ci95=[.25, .25]))
        self.assertEqual(groups["late"]["costly"]["unaffordable"]["policies"]["raw_scaled"]["empty"], 1.)
        cal = report["calibration"]["policies"]
        self.assertEqual([cal[k]["high_wrong_count"] for k in ("raw", "fixed", "switch", "horizon")], [358, 0, 360, 2])

    def test_quotes_use_current_confidence_and_separate_balances(self):
        model = dict(standard=[85, 95], costly=[55, 150])
        for k, a, b in (("standard", 85, 95), ("costly", 55, 150)):
            self.assertEqual(rf.percent(model, [.1, .799, .101], PRICES[k]), a)
            self.assertEqual(rf.percent(model, [.1, .1, .8], PRICES[k]), b)
        # One stream, four incidents. Both halves contain both confidence bins.
        order = np.array([[0, 2], [0, 3], [0, 105], [0, 119]])
        scores = np.zeros((4, 4, 3))
        scores[:, 0, 0] = .4
        hits = np.zeros((4, 7, 2), dtype=int)
        hits[:, 1, 1] = [1, 2, 3, 4]
        table = np.full((180, 241), 100)
        table[60, 116] = 0  # Only a wallet with one earlier purchase sees this.
        bins = np.array([1, 0, 0, 1])

        def replay(groups):
            return simulate(scores, hits, order, table, "costly", pairs=[(55, 150), (150, 55)],
                            start=0, count=1, buckets=groups)

        a, b = replay(bins)
        self.assertEqual([a[k]["future"] for k in ("first", "late")], [2, 3])
        self.assertEqual([b[k]["future"] for k in ("first", "late")], [1, 4])
        for bad in (bins[:2], bins.astype(float), bins+1, bins-1):
            with self.assertRaisesRegex(ValueError, "buckets"):
                try:
                    replay(bad)
                except IndexError:
                    self.fail("invalid confidence group reached the price lookup")


if __name__ == "__main__":
    unittest.main()
