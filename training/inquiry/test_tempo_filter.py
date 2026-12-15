"""Compare the causal forecast with an independently constructed dense Markov chain."""
from hashlib import sha256
import json
from unittest.mock import patch
import unittest

import numpy as np

import tempo_filter as tf
import tempo_sensitivity as study

MODEL = dict(emission=[[.45 if i == j else .05 for i in range(12)] for j in range(3)],
             persistent=.3, hazard=.15, ramp=.55, floor=.35, fixed=.65)
EVENTS = [0, 0, 3, 5, 0, 1, 6, 2, 2, 2, 8, 10, 7, 4, 1, 11, 1, 1, 1, 9, 0, 2, 2, 1, 2]


def receipt(k):
    return dict(expected=0, emitted=int(k == 1 or k >= 7), passed=k < 2,
                echo=None if k < 2 else (k-2) % 5)


def dense():
    # Flatten to 96 joint hypotheses. Each row explicitly lists its
    # destinations, independent of the two compact ramp-bank rotations.
    chain = np.zeros((96, 96))
    context = np.tile(np.eye(3), (32, 1))
    mode = np.eye(3)[[0]*6+[1]*18+[2]*72]
    for a in range(3):
        chain[a, a], chain[a, a+3] = .999, .001
        chain[a+3, a], chain[a+3, a+3] = .001/3, .85-.001/3
        for stage in range(6, 24, 3):
            chain[stage+a, stage+a+3 if stage < 21 else a+3] = 1.
        for b in range(3):
            if a == b:
                continue
            chain[3+a, 6+b] = .075*.45
            lane = 24+36*((b-a) % 3-1)+a
            chain[3+a, lane] = .075*.55
            for i in range(12):
                k = lane+i*3
                context[k, [a, b]] = [(12-i)/12, i/12]
                chain[k, k+3 if i < 11 else 3+b] = 1.
    mass = np.array([.1]*3+[.7/3]*3+[0.]*90)
    p = fixed = np.full(3, 1/3)
    for symbol in EVENTS:
        q, m = mass @ context, mass @ mode
        rate = 1-.65*(m[0]+m[2]/2)*(q @ q)
        p, fixed = (1-rate)*p+rate*q, .35*fixed+.65*q
        yield dict(p=p, mode=m, rate=rate, fixed=fixed)
        posterior = mass*(context @ np.array(MODEL["emission"])[:, symbol])
        mass = (posterior/posterior.sum()) @ chain


class TempoFilterTests(unittest.TestCase):
    def test_receipt_codes_and_fitted_distribution_validation(self):
        self.assertTrue(tf.valid(MODEL))
        self.assertEqual([tf.symbol(receipt(k)) for k in range(12)], list(range(12)))
        for k in (-1, 12, 1., True):
            with self.assertRaises(ValueError):
                tf.advance(MODEL, tf.initial(MODEL), k)
        for change in (dict(unknown=1), dict(hazard=.17), dict(ramp=.3), dict(floor=0.),
                       dict(fixed=True), dict(fixed=0.5), dict(persistent=.0), dict(persistent=1.),
                       dict(emission=MODEL["emission"][:2])):
            self.assertFalse(tf.valid(dict(MODEL, **change)))
        for row in ([1/11]*11, [0.]+[1/11]*11, [.05]*12, [float("nan")]+[.05]*11):
            self.assertFalse(tf.valid(dict(MODEL, emission=MODEL["emission"][:2]+[row])))

    def test_scalar_and_batch_forecasts_match_dense_past_only_filter(self):
        state = tf.initial(MODEL)
        streams = [[receipt(k) for k in events] for events in (EVENTS, EVENTS[::-1])]
        trace = tf.predict_all(streams, MODEL)
        self.assertEqual(len(trace), 2)
        for i, expected in enumerate(dense()):
            for actual in (tf.predict(MODEL, state), trace[0][i]):
                self.assertEqual(set(actual), set(expected))
                for key in expected:
                    np.testing.assert_allclose(actual[key], expected[key], atol=1e-13, rtol=0.)
            state = tf.advance(MODEL, state, EVENTS[i])
        self.assertEqual(trace[0][0], trace[1][0])
        self.assertNotEqual(trace[0][1], trace[1][1])

    def test_mode_labels_censored_recovery_and_switch_penalty(self):
        def segment(a, b, mix):
            return [dict(from_id=a, to_id=b, mix=f) for f in mix]
        stream = (segment(0, 0, [1]*3)+segment(0, 1, [1]*7)+segment(1, 2, [0, .3, .7, 1, 1, 1])
                  +segment(2, 0, [1]*2))
        streams = [stream, segment(1, 1, [1]*18)]
        z, ramp = tf._labels(streams)
        self.assertEqual(z[0].tolist(), [0]*3+[1]*6+[0]+[2]*3+[0]*3+[1]*2)
        self.assertEqual(ramp[0].tolist(), [False]*10+[True]*6+[False]*2)
        labels = np.array([[tf.regime(r) for r in s] for s in streams])
        guesses = np.eye(3)[[[0]*5+[1]*8+[2]*5, [1]*10+[2]*8]]
        q = tf._quality(guesses, np.eye(3)[z], labels, z, ramp)
        self.assertEqual(q["delay"], 3.)  # delays 4 and 2 (unresolved last two)
        self.assertEqual(q["drift_delay"], 3.)
        self.assertEqual(q["error"], 13/36)
        self.assertEqual(q["drift_error"], 1/6)
        self.assertEqual(q["switch"], 1/17)
        self.assertEqual(q["recall"], [1.]*3)
        self.assertAlmostEqual(q["brier"], (24+2*.7**2+2*.3**2)/36)
        always = tf._quality(guesses, np.eye(3)[z*0], labels, z, ramp)
        self.assertEqual(always["recall"], [1., 0., 0.])
        self.assertAlmostEqual(always["objective"]-q["objective"], .10)
        self.assertAlmostEqual(q["objective"], q["brier"]+.25*13/36+.3/6+.3/17+.018*6)

    def test_learning_excludes_mixed_and_validation_observations(self):
        def row(a, b, mix, k):
            return dict(receipt(k), from_id=a, to_id=b, mix=mix)
        stable = [row(0, 0, 1., 0)]*180
        changing = [row(0, 1, .3, 1)]*30+[row(0, 1, 1., 2)]*150
        validation = [row(2, 2, 1., 3+i % 3) for i in range(180)]

        def forecast(model, x):
            self.assertEqual(x.shape[0], 128)
            self.assertEqual(x[0].tolist(), ([3, 4, 5]*60 if x.shape[1] == 180 else [3, 4]*60))
            return (model["hazard"], model["ramp"])

        def score(p, m, y, z, ramp):
            self.assertTrue((y[:, :, 2] == 1.).all())
            return dict(objective=abs(p[0]-.12)+abs(m-.55)+abs(p[1]-.64)+(len(y[0]) == 120))

        streams = [stable]*160+[changing]*480+[validation]*128
        with patch.object(tf, "_filter", side_effect=forecast), patch.object(tf, "_quality", side_effect=score), \
                patch.object(tf, "_blend", side_effect=lambda p, m, a, f: ((p, f or a), None)):
            model, log = tf.fit(streams)
        self.assertEqual((model["hazard"], model["ramp"], model["floor"], model["fixed"]), (.12, .55, .6, .65))
        self.assertEqual(model["persistent"], .25)
        self.assertEqual(log["pure"], 160*180+480*150)
        self.assertEqual(len(log["grid"]), 100)
        self.assertAlmostEqual(log["selected"]["objective"], .54)
        counts = np.ones((3, 12))
        counts[0, 0], counts[1, 2] = 1+160*180, 1+480*150
        np.testing.assert_allclose(model["emission"], counts/counts.sum(-1, keepdims=True))
        for bad in (streams[:-1], streams[:-1]+[validation[:-1]]):
            with self.assertRaisesRegex(ValueError, "unexpected tempo sample"):
                tf.fit(bad)


class TempoSensitivityTests(unittest.TestCase):
    def test_marginal_echo_and_independent_gate_interventions(self):
        x = np.array([[2, 7, 1, 0, 6, 11, 0], [5, 9, 1, 0, 4, 8, 0]])
        e = [[((k-j) % 12+1)/78 for k in range(12)] for j in range(3)]
        model = dict(MODEL, emission=e)
        p, _ = study.controls(model, x)
        np.testing.assert_allclose(*p["no_echo"])
        self.assertFalse(np.allclose(*p["tempo"]))
        rows = [r[:2]+[sum(r[2:7])/5]*5+[sum(r[7:])/5]*5 for r in e]
        masked = dict(model, emission=rows)
        for i, events in enumerate(x):
            state, marginal = tf.initial(model), tf.initial(masked)
            a = b = np.full(3, 1/3)
            for j, k in enumerate(events):
                raw, m = tf._components(state[0])
                a = a + (np.array(raw)-a)*(1-.65*np.dot(raw, raw))
                b = b + (np.array(raw)-b)*(.35+.65*(m[1]+m[2]/2))
                for name, expected in zip(study.NAMES, (state[1], marginal[1], a, b, state[2]), strict=True):
                    np.testing.assert_allclose(p[name][i, j], expected, atol=1e-13, rtol=0.)
                state = tf.advance(model, state, int(k))
                marginal = tf.advance(masked, marginal, int(k))

    def test_stream_digest_forecast_parity_and_mixed_ticks(self):
        rows = [dict(receipt(EVENTS[i % len(EVENTS)]), tick=i, stream=0,
                     from_id=1, to_id=1+int(i >= 22), mix=[0., .3, .5][i-22] if 22 <= i < 25 else 1.)
                for i in range(180)]
        for r, f in zip(rows, tf.predict_all([rows], MODEL)[0], strict=True):
            r["snapshot"] = dict(tempo=f)
        lines = [(json.dumps(r)+"\n").encode() for r in rows]
        with patch.object(study, "STREAMS", 1), patch.object(study.subprocess, "Popen") as launch:
            run = launch.return_value.__enter__.return_value
            run.stdout, run.returncode = lines, 0
            streams, digest = study.read("lab", 12)
            launch.assert_called_once_with(["lab", "tempo-test", "12", "1"], stdout=study.subprocess.PIPE)
            self.assertEqual(digest, sha256(b"".join(lines)).hexdigest())
            run.stdout = lines[:-1]
            with self.assertRaisesRegex(ValueError, "incomplete"):
                study.read("lab", 12)
            run.stdout = lines[:5]+lines[6:]
            with self.assertRaisesRegex(ValueError, "order"):
                study.read("lab", 12)
            run.stdout = [json.dumps(dict(rows[0], echo=3)).encode()]+lines[1:]
            with self.assertRaisesRegex(ValueError, "echo"):
                study.read("lab", 12)
            run.stdout, run.returncode = lines, 1
            with self.assertRaisesRegex(ValueError, "incomplete"):
                study.read("lab", 12)
        result = study.evaluate(MODEL, streams)
        mixed = result["tracking"]["ramp"]
        self.assertEqual(mixed["ticks"], 3)
        for k in study.NAMES:
            guesses = [np.argmax(r["snapshot"][k]) for r in streams[0][22:25]]
            self.assertEqual(mixed["error"][k], np.mean(np.array(guesses) != [1, 1, 2]))
        self.assertAlmostEqual(mixed["paired"]["no_echo"]["delta"], 1/3)
        np.testing.assert_allclose(mixed["paired"]["fixed"]["ci95"], [1/3, 1/3])
        for k in ("p", "rate", "fixed", "mode"):
            f = streams[0][-1]["forecast"]
            with patch.dict(f, {k: np.array(f[k])+.001}), self.assertRaisesRegex(ValueError, "Rust"):
                study.evaluate(MODEL, streams)


if __name__ == "__main__":
    unittest.main()
