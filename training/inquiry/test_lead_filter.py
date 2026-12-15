"""Independent history, unrolled-loss and calibration checks for the lead observer."""
from copy import deepcopy
import unittest
from unittest.mock import patch

import numpy as np
import torch

import lead_filter as lead
import tempo_filter as tf
from test_tempo_filter import MODEL, EVENTS, receipt


def fixture():
    hidden = dict(weight=np.eye(32).tolist(), bias=[0.]*32)
    w = [[((i*11+j*3) % 17-8)/13 for j in range(32)] for i in range(7)]
    return dict(net=dict(hidden=hidden, output=dict(weight=w, bias=[0.]*7)),
                jump=.3, ramp=-.25, shift=-.5, fixed=.6)


def history():
    q = np.array([[1/3]*3, [.7, .2, .1], [.4, .2, .4], [.15, .5, .35], [.1, .25, .65]])
    m = np.array([[1, 0, 0], [.5, .2, .3], [.2, .1, .7], [.25, .6, .15], [.12, .8, .08]])
    f = np.column_stack([q, m, (q*q).sum(1), [0, 1, 0, 1, 0]])
    groups = [f]
    # Direct exponential weights on each prefix instead of a recurrence.
    for a in (.3, .085, .025):
        averages = []
        for i in range(len(q)):
            weights = np.r_[(1-a)**i, a*(1-a)**np.arange(i-1, -1, -1)]
            averages.append(weights @ np.vstack([f[0], f[:i]]))
        groups.append(averages)
    return np.column_stack(groups)


def dense(x, offsets):
    logits = np.tanh(x) @ np.array(offsets["net"]["output"]["weight"]).T
    q = x[:, :3]*np.exp(logits[:, 3:6])
    q /= q.sum(1)[:, None]
    m = np.exp(logits[:, :3]+[0., offsets["jump"], offsets["ramp"]])
    m /= m.sum(1)[:, None]
    alpha = .05+.95/(1+np.exp(-logits[:, 6]-offsets["shift"]))
    p = fixed = np.ones(3)/3
    for v, mode, r in zip(q, m, alpha, strict=True):
        p = (1-r)*p+r*v
        fixed = (1-offsets["fixed"])*fixed+offsets["fixed"]*v
        yield dict(p=p, mode=mode, fixed=fixed, rate=r), v


class LeadTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        torch.set_num_threads(1)

    def test_fitted_parameter_and_symbol_domains(self):
        model = fixture()
        self.assertTrue(lead.valid(model))
        for key in ("jump", "ramp", "shift", "fixed", "extra"):
            self.assertFalse(lead.valid(dict(model, **{key: .33})))
        for key in ("hidden", "output"):
            bad = deepcopy(model)
            bad["net"][key]["weight"][0][1] = float("nan")
            self.assertFalse(lead.valid(bad))
            bad = deepcopy(model)
            bad["net"][key]["bias"].pop()
            self.assertFalse(lead.valid(bad))
        with self.assertRaisesRegex(ValueError, "reference"):
            lead.predict_all([[receipt(0)]], model, MODEL)
        for s in (True, -1, 12):
            with self.assertRaisesRegex(ValueError, "bad lead receipt"):
                lead.advance(model, lead.initial(model), dict(fixed=[1/3]*3, mode=[1., 0., 0.]), s)

    def test_explicit_prefixes_and_independent_gains(self):
        x = history()
        symbols = np.array([[1, 6, 7, 0, 11]])
        actual = lead.features(x[None, :, :3], x[None, :, 3:6], symbols)
        np.testing.assert_allclose(actual[0], x, atol=1e-14, rtol=0)
        model = fixture()
        state = lead.initial(model)
        for i, (expected, _) in enumerate(dense(x, model)):
            f = dict(fixed=x[i, :3].tolist(), mode=x[i, 3:6].tolist(), p=[.2, .5, .3])
            actual = lead.predict(model, state, f)
            for k in expected:
                np.testing.assert_allclose(actual[k], expected[k], atol=1e-13, rtol=0)
            state = lead.advance(model, state, f, int(symbols[0, i]))

    def test_batch_and_scalar_agree_without_stream_or_future_leakage(self):
        speed = dict(MODEL, fixed=1.)
        rows = [[receipt(s) for s in sequence] for sequence in (EVENTS, EVENTS[::-1])]
        model = fixture()
        batch = lead.predict_all(rows, model, speed)
        for stream, forecasts in zip(rows, batch, strict=True):
            state, tempo = lead.initial(model), tf.initial(speed)
            for r, got in zip(stream, forecasts, strict=True):
                raw = tf.predict(speed, tempo)
                for k, v in lead.predict(model, state, raw).items():
                    np.testing.assert_allclose(got[k], v, atol=1e-12, rtol=0.)
                state = lead.advance(model, state, raw, tf.symbol(r))
                tempo = tf.advance(speed, tempo, tf.symbol(r))

    def test_recurrent_loss_includes_motion_and_no_fixed_rate_target(self):
        x = history()
        y = np.eye(3)[[2, 2, 1, 1, 0]]
        z = np.array([0, 1, 2, 2, 1])
        model = dict(fixture(), jump=0., ramp=0., shift=0.)
        w = torch.tensor(np.array(model["net"]["output"]["weight"]).T, requires_grad=True)
        predictions = list(dense(x, model))
        p = np.array([f["p"] for f, _ in predictions])
        q = np.array([v for _, v in predictions])
        ce = np.average([-np.log(f["mode"][k]) for (f, _), k in zip(predictions, z, strict=True)],
                        weights=[1, 2, 4, 4, 2])
        reference = (ce+.6*((p-y)**2).sum()+.45/4*(np.diff(p-y, axis=0)**2).sum()
                     +.04*((q-x[:, :3])**2).sum())
        actual = lead.loss(lambda v: v.tanh() @ w, *(torch.tensor(v[None]) for v in (x, y, z)))
        self.assertAlmostEqual(actual.item(), reference, places=12)
        actual.backward()
        self.assertTrue(torch.all(w.grad.abs().sum(0) > 0))

    def test_alarm_tradeoff_and_separate_fixed_rate_search(self):
        z = np.array([[0, 0, 1, 1, 2, 2]])
        early = np.array([[False]*4+[True, False]])
        m = np.eye(3)[[0, 2, 1, 1, 2, 0]][None]
        score = lead.mode_score(m, z, early)
        self.assertEqual(score["recall"], [.5, 1., .5])
        self.assertEqual((score["false"], score["early"]), (.25, 1.))
        self.assertAlmostEqual(score["utility"], 2/3+.15-.125-.2*2/3)

        # A high ramp bias gains early recall at the price of a false alarm.
        f = torch.zeros((2, 6, 32), dtype=torch.float64)
        f[:, :, :3] = 1/3
        f[:, :, 3:6] = torch.tensor(np.eye(3)[z])
        f[:, -1, :3] = torch.tensor([.8, .1, .1], dtype=f.dtype)
        f[:, :, 6:9] = f[:, :, 3:6]
        f[:, 0, 8] = .7
        f[:, 4, 6] = 1.34
        other = f.clone()
        other[:, 0, 3:6] = torch.tensor([0., 0., 1.])
        def quality(p, mode, y, labels, g):
            self.assertEqual(len(p), 1)
            rate = (p[0, -1, 0]-1/3)/(.8-1/3)
            return dict(objective=float(abs(rate-.75)))
        traces = [(v, f[:, :, :3], torch.tensor(z.repeat(2, 0)), early.repeat(2, 0), early.repeat(2, 0))
                  for v in (f, other)]
        with patch.object(lead, "TRAIN", 1), patch.object(tf, "_quality", side_effect=quality):
            best, grid = lead.calibrate(lambda v: v[:, :, 6:13], traces)
        self.assertEqual(best, dict(jump=.3, ramp=.125, shift=1., fixed=.75))
        self.assertEqual(len(grid["modes"]), 36)
        self.assertFalse(grid["modes"][-1]["eligible"])


if __name__ == "__main__":
    unittest.main()
