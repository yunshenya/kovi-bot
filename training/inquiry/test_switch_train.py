"""Independent tests of the training targets, causal inputs and switching policy."""
import unittest
from unittest.mock import patch

import numpy as np
import torch

import lead_filter
from switch_evaluate import ablate
import switch_filter as gate
from switch_timing import analyze
import switch_train as train
import tempo_filter
from test_lead_filter import fixture
from test_tempo_filter import EVENTS, MODEL


class SwitchTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        train.setup()

    def test_future_labels_and_loss_stop_at_stream_end(self):
        y = np.eye(3)[[[0, 1, 1, 2, 1, 0], [2, 2, 2, 2, 2, 2]]]
        target = train.targets(y)
        np.testing.assert_array_equal(target[:, :, 0], y)
        np.testing.assert_allclose(target[0, :, 1], [[0, .75, .25], [.25, .5, .25], [1/3]*3,
                                                      [.5, .5, 0], [1, 0, 0], [0, 0, 0]])
        np.testing.assert_array_equal(target[1, -1, 1], [0, 0, 0])
        x = torch.tensor([.5, .2, .3]+[0.]*29).expand(2, 6, 32)
        raw = torch.tensor([.1, .2, .5, .3, -.7, .4]).repeat(2, 6, 1).requires_grad_()
        value = train.loss(lambda _: raw, x, torch.from_numpy(target))
        w = np.exp(raw.detach().numpy().reshape(2, 6, 2, 3))*[.5, .2, .3]
        p = w/w.sum(-1, keepdims=True)
        self.assertAlmostEqual(value.item(), -(np.log(p)*target).sum()/22)
        value.backward()
        expected = (p*target.sum(-1, keepdims=True)-target)/22
        np.testing.assert_allclose(raw.grad.numpy().reshape(expected.shape), expected, atol=1e-14)

    def test_only_completed_receipts_enter_inputs(self):
        speed, lead = dict(MODEL, fixed=1.), fixture()
        obs = np.array([EVENTS, EVENTS[::-1]])
        x = train.features(speed, lead, obs).numpy()
        changed = obs.copy()
        changed[0, 4:] = 11
        alt = train.features(speed, lead, changed).numpy()
        np.testing.assert_array_equal(x[0, :5], alt[0, :5])
        np.testing.assert_array_equal(x[1], alt[1])
        for k, seq in enumerate(obs):
            a, b, c = tempo_filter.initial(speed), lead_filter.initial(lead), gate.initial()
            for j, event in enumerate(seq.tolist()):
                t = tempo_filter.predict(speed, a)
                h = lead_filter.predict(lead, b, t)
                np.testing.assert_allclose(x[k, j], gate.inputs(c, t, h), atol=1e-14)
                np.testing.assert_allclose(x[k, j, 14:26], np.eye(12)[seq[j-1]] if j else np.zeros(12))
                for i, rate in enumerate((.4, .1)):
                    coeff = rate*(1-rate)**np.arange(j-1, -1, -1)
                    want = (1-rate)**j/3+coeff @ x[k, :j, 3:6]
                    np.testing.assert_allclose(x[k, j, 26+i*3:29+i*3], want)
                a = tempo_filter.advance(speed, a, event)
                b = lead_filter.advance(lead, b, t, event)
                c = gate.advance(c, h, None, event)
        for invalid in (-1, 12, False, 3.):
            with self.assertRaises(ValueError):
                gate.advance(c, h, None, invalid)

    def test_switch_requires_strict_margin_and_independent_confirmation(self):
        instant = [[.7, .2, .1], [.15, .51, .34], [.15, .51, .34],
                   [.1, .8, .1], [.6, .2, .2], [.3, .3, .4]]
        future = instant[:4]+[[.1, .1, .8], [0., 0., 1.]]
        sudden = [0., 0., 1., .5, 0., 0.]
        for params, expected in [((.36, 0., 1.), [0, 0, 1, 1, 0, 0]),
                                 ((.36, .75, 0.), [0, 0, 0, 1, 2, 2])]:
            model = dict(zip(gate.PARAMETERS, params, strict=True))
            previous = None
            arrays = [np.asarray([v]) for v in (instant, future, sudden)]
            winners, twice = train.decisions(*arrays, params)
            for i, (p, f, a) in enumerate(zip(instant, future, sudden, strict=True)):
                previous = gate.decide(model, previous, p, f, a)
                for key, data, choice in (("p", winners, expected[i]), ("confirm", twice, [0, 0, 1, 1, 1, 1][i])):
                    want = p.copy()
                    if p.index(max(p)) != choice:
                        want[choice] = max(p)+.02
                    np.testing.assert_allclose(data[0, i], np.array(want)/sum(want))
                    np.testing.assert_allclose(previous[key], data[0, i])
        self.assertEqual(gate.top([.4, .4, .2]), 0)

    def test_penalty_is_conditional_on_previous_rule_still_working(self):
        guess = np.eye(3)[[[0, 1, 0, 1, 2, 2]]]
        truth = np.eye(3)[[[0, 0, 0, 0, 1, 2]]]
        with patch.object(tempo_filter, "_quality", return_value=dict(objective=.3)):
            score = train.quality(guess, None, truth, None, None)
        self.assertAlmostEqual(score["abandon"], 3/4)
        self.assertAlmostEqual(score["objective"], .675)

    def test_timing_separates_first_hit_from_recovery_and_scores_disagreements(self):
        def phase(a, b, events):
            result = []
            for mix, active, instant in events:
                p = np.eye(3).tolist()
                snap = dict(switch=dict(p=p[active], instant=p[instant]))
                result.append(dict(from_id=a, to_id=b, mix=mix, snapshot=snap))
            return result

        rows = phase(0, 0, [(1, 0, 0)])
        rows += phase(0, 1, [(1, 0, 1), (1, 1, 0), (1, 1, 1), (1, 1, 1), (1, 0, 1), (1, 2, 0)])
        rows += phase(1, 2, [(0, 2, 1), (.49, 1, 1), (.5, 1, 2), (1, 1, 2)])
        rows += phase(2, 0, [(0, 2, 2)])  # Censored before the new rule dominates.
        changes, overrides = analyze(rows)
        self.assertEqual(changes["abrupt"], [[[1, 3, 2, 0, 0], [0, 4, 2, 0, 0]]])
        self.assertEqual(changes["gradual"], [[[2, 2, 0, 1, 1], [0, 2, 0, 0, 1]]])
        self.assertEqual(overrides, dict(hold=[0, 4, 0], replace=[1, 1, 1]))

    def test_ablation_keeps_own_commitments(self):
        model = dict(weight=.75, threshold=.2, bias=0., net={})
        t = dict(p=[.4, .35, .25], mode=[.8, .1, .1])
        h = dict(t, rate=.4)
        rows = []
        for i, p in enumerate(([.65, .2, .15], [.35, .45, .2])):
            s = dict(p=[0., 0., 1.], instant=p, future=[0., 0., 1.])
            rows.append(dict(stream=0, tick=i, mix=1., to_id=1, from_id=1, snapshot=dict(switch=s, tempo=t, horizon=h)))
        cold = [[.1, .8, .1], [.35, .3, .35]]

        def infer(_, features):
            np.testing.assert_allclose(features[14:], [0.]*12+[1/3]*6)
            q = cold.pop(0)
            return [0.]*3+np.log(np.array(q)/t["p"]).tolist()

        with patch.object(gate, "forward", side_effect=infer):
            result = ablate(rows, model)
        for r in result:
            self.assertEqual([gate.top(r["snapshot"][k]) for k in ("switch", "present", "cold")], [2, 0, 1])


if __name__ == "__main__":
    unittest.main()
