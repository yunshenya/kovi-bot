"""Independent oracles for time ordering, selective updates and spending targets."""
import unittest
from unittest.mock import patch

import numpy as np
import torch

import horizon_budget
import lead_filter
import pivot_filter as pf
import pivot_observer as observer
import pivot_train as train
import revise_filter
import switch_filter
import tempo_filter
from train import Head, export, setup
import trust_filter
import trust_replay


class PivotTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_recent_keeps_only_five_preceding_receipts_in_reverse_order(self):
        rng = np.random.default_rng(13)
        emission = rng.dirichlet(np.ones(12), 3)
        obs = np.array([range(12), range(11, -1, -1)])
        history = observer.recent(emission, obs)
        for i, row in enumerate(obs.tolist()):
            state = pf.initial()
            revision = dict(emission=emission.tolist())
            for j, symbol in enumerate(row):
                raw = emission[:, row[max(0, j-5):j][::-1]].T
                expected = np.zeros((5, 3))
                expected[:len(raw)] = np.log(3*raw/raw.sum(1)[:, None])
                np.testing.assert_allclose(state, expected.ravel(), atol=1e-14)
                np.testing.assert_allclose(history[i, j], expected.ravel(), atol=1e-14)
                state = pf.advance(revision, state, symbol)
        for invalid in (-1, False, 12, 2.):
            with self.assertRaisesRegex(ValueError, "invalid pivot receipt"):
                pf.advance(revision, state, invalid)

    def test_batch_matches_causal_predictions_before_receipt_and_policy_input(self):
        _, _, old, horizon, gate, revision, trust, _ = trust_replay.load()
        parents = (old, horizon, gate, revision, trust)
        rng = np.random.default_rng(901)
        obs = rng.integers(0, 12, (2, 18))
        x = observer.features(parents, obs)
        changed = obs.copy()
        changed[0, 9:] = (changed[0, 9:]+5) % 12
        alt = observer.features(parents, changed)
        torch.testing.assert_close(alt[0, :10], x[0, :10], atol=0, rtol=0)
        torch.testing.assert_close(alt[1], x[1], atol=0, rtol=0)
        torch.manual_seed(122)
        model = dict(net=export(Head(4)), threshold=.35, temperature=1.15)
        rows = [[dict(passed=k < 2, expected=0, emitted=int(k == 1 or k >= 7),
                      echo=None if k < 2 else (k-2) % 5) for k in stream] for stream in obs.tolist()]
        with patch.object(train, "examples", side_effect=lambda _, values: values):
            policy = train.batch(rows, parents, model)
        for i, stream in enumerate(obs.tolist()):
            a, b = tempo_filter.initial(old["speed"]), lead_filter.initial(horizon["lead"])
            c, d = switch_filter.initial(), revise_filter.initial()
            e, f = trust_filter.initial(), pf.initial()
            for j, symbol in enumerate(stream):
                speed = tempo_filter.predict(old["speed"], a)
                lead = lead_filter.predict(horizon["lead"], b, speed)
                prior = switch_filter.predict(gate, c, speed, lead)
                rev = revise_filter.predict(revision, d, speed, lead, prior)
                current = trust_filter.predict(trust, e, rev, prior, lead)
                np.testing.assert_allclose(pf.inputs(f, current, rev, prior, lead), x[i, j].numpy(), atol=1e-13)
                out = pf.predict(model, f, current, rev, prior, lead)
                np.testing.assert_allclose(out["p"], policy[i][j]["p"], atol=1e-13)
                np.testing.assert_allclose(lead["mode"], policy[i][j]["mode"], atol=1e-13)
                self.assertAlmostEqual(lead["rate"], policy[i][j]["rate"])
                a = tempo_filter.advance(old["speed"], a, symbol)
                b = lead_filter.advance(horizon["lead"], b, speed, symbol)
                c = switch_filter.advance(c, lead, prior, symbol)
                d = revise_filter.advance(revision, d, prior, symbol)
                e = trust_filter.advance(trust, e, rev, symbol)
                f = pf.advance(revision, f, symbol)

    def test_gate_interpolates_log_odds_and_preserves_untempered_fast_control(self):
        net = Head(4)
        with torch.no_grad():
            net.output.weight.zero_()
            net.output.bias.copy_(torch.tensor([.3, -.7, .4, np.log(3.)]))
        model = dict(net=export(net), threshold=.65, temperature=.85)
        p = [.25, .7, .05]
        out = pf.predict(model, pf.initial(), dict(p=p, temperature=1.), dict(raw=p),
                         dict(p=p, future=p), dict(mode=p, rate=.3))
        amount = 1/(1+np.exp(-1.2))
        self.assertAlmostEqual(out["risk"], .75)
        self.assertAlmostEqual(out["blend"], amount)
        for key, blend, t in (("fast", 1., 1.), ("p", amount, .85)):
            weights = (p*np.exp(np.array([.3, -.7, .4])*blend))**(1/t)
            np.testing.assert_allclose(out[key], weights/weights.sum(), atol=1e-14)

    def test_loss_targets_prior_mistakes_and_four_ticks_after_each_change(self):
        truth = torch.tensor([[0, 0, 1, 1, 1, 1, 1, 0, 2, 2]])
        changed = observer.opening(truth)
        self.assertEqual(changed.int().tolist(), [[0, 0, 1, 1, 1, 1, 0, 1, 1, 1]])
        p = np.array([.6, .3, .1])
        x = torch.tensor(np.tile(p, (1, 10, 1)))
        residual = np.array([.1, .4, -.9])
        out = torch.tensor(np.tile([*residual, np.log(4.)], (1, 10, 1)))
        fast = p*np.exp(residual)
        fast /= fast.sum()
        ce = -sum(np.log(fast[k])*(2.5 if active else 1) for k, active in
                  zip(truth[0].tolist(), changed[0].tolist(), strict=True))/10
        risk = -(3*np.log(.2)+7*np.log(.8))/10
        want = ce+.7*risk+.01*np.mean(residual**2)
        self.assertAlmostEqual(observer.loss(lambda _: out, x, truth, changed).item(), want)

    def test_calibration_scores_only_held_streams_on_both_views(self):
        rng = np.random.default_rng(824)
        views = []
        for n in (13, 9):
            x = torch.tensor(rng.dirichlet(np.ones(3), (4, n)))
            y = torch.tensor(rng.integers(0, 3, (4, n)))
            y[2] = 0
            views.append((x, y, observer.opening(y)))
        torch.manual_seed(31)
        net = Head(4)
        with patch.object(observer, "DEV", 2):
            model, grid = observer.calibrate(net, [(torch.nn.functional.pad(x, (0, 29)), y, active)
                                                   for x, y, active in views])
        scores = []
        for trial in grid:
            total = 0.
            for x, y, changed in views:
                p, labels = x[2:].numpy(), y[2:].numpy()
                delta = net(torch.nn.functional.pad(x[2:], (0, 29))).detach().numpy()
                risk = 1/(1+np.exp(-delta[..., 3:]))
                blend = 1/(1+np.exp(12*(trial["threshold"]-risk)))
                w = (p*np.exp(blend*delta[..., :3]))**(1/trial["temperature"])
                q = w/w.sum(-1, keepdims=True)
                errors = q.argmax(-1) != labels
                flips = np.diff(q[0].argmax(-1)) != 0
                nll = -np.log(np.take_along_axis(q, labels[..., None], -1)).mean()
                total += errors.mean()+.15*errors[changed[2:].numpy()].mean()+.35*flips.mean()+.15*nll
            scores.append(total/2)
            self.assertAlmostEqual(trial["score"], total/2)
        self.assertEqual(len(scores), 152)
        best = grid[np.argmin(scores)]
        self.assertEqual((model["threshold"], model["temperature"]), (best["threshold"], best["temperature"]))

    def test_values_preserve_whole_stream_split_and_unseen_demand(self):
        order = np.array([[0, 0], [703, 17], [704, 0], [863, 8]])
        x = torch.zeros(4, 4, 40)
        x[:, :, 3] = torch.tensor(order[:, :1])
        hits = torch.zeros(4, 7, 2)
        hits[1, 1, :] = torch.tensor([1, 2])
        with patch.object(train, "fit", return_value=(None, {})) as fit:
            train.estimators(x, hits, order)
        self.assertEqual([call.args[2] for call in fit.call_args_list], [17, 43, 97])
        training, held, _ = fit.call_args.args
        self.assertEqual(training[0][::4, 3].tolist(), [0, 703])
        self.assertEqual(held[0][::4, 3].tolist(), [704, 863])
        self.assertEqual(training[1][4, ::3].tolist(), [3., 2., 1.])
        self.assertIs(fit.call_args.kwargs["objective"], train.loss)
        self.assertEqual(fit.call_args.kwargs["width"], 9)

    def test_prices_rank_both_halves_equally_and_exclude_demand(self):
        order = np.array([[0, 1], [127, 5], [128, 0], [639, 11]])
        values = torch.zeros(4, 4, 9)
        values[:, 0, 0] = torch.arange(4)

        def replay(scores, hits, ids, reserve, condition, *, count):
            self.assertEqual(count, 512)
            self.assertEqual(ids[:, 0].tolist(), [128, 639])
            self.assertEqual(reserve.tolist(), [0., 1.])
            return [dict(first=dict(net=i, future=1), late=dict(net=1, future=2))
                    for i in range(30)]

        with patch.object(horizon_budget, "table", side_effect=lambda a, _: a[:, 0]), \
                patch.object(horizon_budget, "simulate", side_effect=replay):
            _, log = horizon_budget.calibrate(values, np.zeros(4), order, count=512, score=pf.objective)
        self.assertEqual(log["costly"]["selected"]["score"], 2*161)
        self.assertEqual(log["standard"]["flat"]["score"], 180)


if __name__ == "__main__":
    unittest.main()
