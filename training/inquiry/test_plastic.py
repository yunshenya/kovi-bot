"""Transition-matrix oracle and split/clock tests for the duration filter."""
import unittest
from unittest.mock import patch

import numpy as np

import plastic

MODEL = dict(emission=[[.7, .1, .1, .1], [.1, .6, .2, .1], [.1, .2, .1, .6]],
             persistent=.4, dwell=3, hazard=.13)
SYMBOLS = [0, 3, 1, 1, 2, 2, 1, 1, 0, 2, 3, 3, 3, 3, 3]


class PlasticTests(unittest.TestCase):
    def test_model_guards_and_receipt_range(self):
        self.assertTrue(plastic.valid(MODEL))
        for kwargs in [dict(hazard=.11), dict(persistent=0.), dict(persistent=1.),
                       dict(persistent=float("nan")), dict(dwell=3.), dict(dwell=5),
                       dict(emission=MODEL["emission"][:2]), dict(unknown=True)]:
            self.assertFalse(plastic.valid(dict(MODEL, **kwargs)))
        for row in [[.1]*4, [.5, .4, .1, 0.], [.2, .6, .2], [.1, .6, .3, float("nan")]]:
            self.assertFalse(plastic.valid(dict(MODEL, emission=MODEL["emission"][:2]+[row])))
        for k in (-1, 4):
            with self.assertRaises(ValueError):
                plastic.advance(MODEL, plastic.initial(MODEL), k)

    def test_joint_posterior_against_dense_markov_chain(self):
        for dwell in (3, 6, 9):
            m = dict(MODEL, dwell=dwell)
            n = dwell+2
            dense = np.zeros((n, 3, n, 3))
            for k in range(3):
                dense[0, k, 0, k] = .999
                dense[0, k, 1, k] = .001
                dense[1, k, 0, k] = .001/3
                dense[1, k, 1, k] = 1-.001/3-.13
                for r in range(3):
                    if r != k:
                        dense[1, k, -1, r] = .065
                for i in range(2, n):
                    dense[i, k, i-1, k] = 1.
            state = plastic.initial(m)
            mass = np.zeros((n, 3))
            mass[0] = .4/3
            mass[1] = .6/3
            for k in SYMBOLS:
                np.testing.assert_allclose(state, mass, rtol=0, atol=1e-13)
                np.testing.assert_allclose(plastic.predict(m, state), mass.sum(0), rtol=0, atol=1e-13)
                posterior = mass*np.asarray(m["emission"])[:, k]
                mass = np.einsum("ij,ijkl->kl", posterior/posterior.sum(), dense)
                state = plastic.advance(m, state, k)

    def test_pre_receipt_score_excludes_ramp_and_counts_censored_tail(self):
        receipts = np.array([SYMBOLS, [1]*15])
        labels = np.eye(3)[[[0]*2+[1]*7+[2]*4+[0]*2, [0]*15]]
        labels[0, 9] = [0., .4, .6]
        q = plastic._quality(MODEL, receipts, labels)
        # First stream forecasts 00 22 11111111 222. The first abrupt
        # change recovers at tick 6, the ramp is excluded, the tail costs 2.
        self.assertEqual(q["delay"], (4+2)/2)
        self.assertEqual(q["switch"], 1/14)
        self.assertEqual(q["error"], 21/30)
        forecasts = []
        for events in receipts:
            s = plastic.initial(MODEL)
            for k in events:
                forecasts.append(plastic.predict(MODEL, s))
                s = plastic.advance(MODEL, s, k)
        self.assertAlmostEqual(q["brier"], np.square(forecasts-labels.reshape(-1, 3)).sum()/30)
        with self.assertRaises(ValueError):
            plastic._quality(MODEL, receipts[:1], labels[:1])

    def test_fit_keeps_mixed_and_calibration_events_out_of_counts(self):
        def row(a, b, mix, k):
            return dict(from_id=a, to_id=b, mix=mix, expected=0, emitted=k//2, passed=bool(k % 2))
        steady = [row(0, 0, 1., 0)]*180
        change = [row(0, 1, .3, 3)]*30+[row(0, 1, 1., 1)]*90+[row(1, 2, 1., 2)]*60
        held = [row(2, 2, 1., k % 4) for k in range(180)]
        streams = [steady]*192+[change]*320+[held]*128
        def score(m, x, y):
            self.assertEqual(x.shape[0], 128)
            indices = [i for i in range(180) if x.shape[1] == 180 or i % 3 != 2]
            self.assertEqual(x[0].tolist(), [i % 4 for i in indices])
            self.assertTrue((y[:, :, 2] == 1.).all())
            return dict(brier=abs(m["hazard"]-.16), error=abs(m["dwell"]-6)/10,
                        switch=.03, delay=3. if x.shape[1] == 180 else 6.)

        with patch.object(plastic, "_quality", side_effect=score):
            m, log = plastic.fit(streams)
        self.assertEqual((m["dwell"], m["hazard"], m["persistent"]), (6, .16, 192/512))
        self.assertEqual(log["pure"], 192*180+320*150)
        self.assertEqual(len(log["grid"]), 15)
        for q in log["grid"]:
            self.assertAlmostEqual(q["objective"], abs(q["hazard"]-.16)+.025*abs(q["dwell"]-6)
                                   +.3*.03+.035*4.5)
        counts = np.ones((3, 4))
        counts[[0, 1, 2], [0, 1, 2]] += [192*180, 320*90, 320*60]
        np.testing.assert_allclose(m["emission"], counts/counts.sum(axis=1, keepdims=True))
        with self.assertRaisesRegex(ValueError, "unexpected observer sample"):
            plastic.fit(streams[:-1])


if __name__ == "__main__":
    unittest.main()
