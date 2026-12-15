"""Synthetic streams and an exact tiny latent-path enumeration for the filter."""
from itertools import product
import json
from math import log
import unittest

import drift_filter as drift


MODEL = dict(initial=[.5, .3, .2],
             transition=[[.7, .2, .1], [.2, .5, .3], [.1, .1, .8]],
             emission=[[.1, .6, .1, .2], [.4, .1, .3, .2], [.5, .1, .3, .1]])


class FilterTests(unittest.TestCase):
    def test_predict_before_receipt_then_condition_before_transition(self):
        prior = MODEL["initial"].copy()
        self.assertAlmostEqual(drift.trust(MODEL, prior), .5*.8+.3*.3+.2*.2)
        # Receipt 2 yields unnormalised state weights [.05, .09, .06].
        prediction = drift.step(MODEL, prior, 2)
        self.assertEqual(prior, [.5, .3, .2])
        for p, expected in zip(prediction, [.295, .305, .40], strict=True):
            self.assertAlmostEqual(p, expected)
        # Two continuations with the same prefix must have the same prior.
        after_success = drift.step(MODEL, prediction, 1)
        after_failure = drift.step(MODEL, prediction, 0)
        self.assertGreater(drift.trust(MODEL, after_success), drift.trust(MODEL, after_failure))
        for invalid in (-1, 4):
            with self.assertRaises(ValueError):
                drift.step(MODEL, prior, invalid)

    def test_training_statistics_match_all_latent_paths_per_stream(self):
        import numpy as np

        # Different first and last symbols expose accidental cross-stream transitions.
        events = np.array([[1, 0, 3], [2, 3, 0]])
        a, t, e = map(np.asarray, (MODEL["initial"], MODEL["transition"], MODEL["emission"]))
        starts, moves, emitted = np.zeros(3), np.zeros((3, 3)), np.zeros((3, 4))
        score = 0.
        for x, y, z in events:
            mass = {(i, j, k): a[i]*e[i, x]*t[i, j]*e[j, y]*t[j, k]*e[k, z]
                    for i, j, k in product(range(3), repeat=3)}
            total = sum(mass.values())
            score += log(total)
            for (i, j, k), probability in mass.items():
                p = probability/total
                starts[i] += p
                moves[i, j] += p
                moves[j, k] += p
                emitted[i, x] += p
                emitted[j, y] += p
                emitted[k, z] += p
        stats = drift._expectations(events, a, t, e)
        for actual, exact in zip(stats, (score, starts, moves, emitted), strict=True):
            np.testing.assert_allclose(actual, exact, rtol=1e-12, atol=1e-12)

    def test_fit_positive_ordered_states_and_causal_recovery(self):
        # Symbol 3 never occurs. It must still have a valid predictive likelihood.
        events = [[1]*24 + middle*24 + [1]*24 for middle in ([0, 0], [2, 2], [1, 0], [1, 1])]*6
        model = drift.fit(events)
        json.dumps(model, allow_nan=False)
        self.assertEqual(model, drift.fit(events))
        for vector in (model["initial"], *model["transition"], *model["emission"]):
            self.assertGreater(min(vector), 0.)
            self.assertAlmostEqual(sum(vector), 1.)
        rates = [e[1]+e[3] for e in model["emission"]]
        self.assertEqual(rates, sorted(rates, reverse=True))
        self.assertEqual(len(rates), 4)
        self.assertTrue(.45 < rates[1] < .55)
        self.assertGreater(model["initial"][0], .9)
        self.assertGreater(min(model["transition"][i][i] for i in range(4)), .9)
        for events_in_stream in events[:2]:
            belief = model["initial"]
            history = []
            for receipt in events_in_stream:
                history.append(drift.trust(model, belief))
                belief = drift.step(model, belief, receipt)
            self.assertGreater(history[24], .9)
            self.assertLess(history[35], .1)
            self.assertLess(history[72], .1)
            self.assertGreater(history[-1], .9)

    def test_asymmetric_streams_learn_the_forward_direction(self):
        # Ends do not reconnect to starts. A transposed transition matrix
        # can still be predictive on an out-and-back training schedule.
        model = drift.fit([[1]*24 + [0]*24 + [2]*24 + [3]*24]*20)
        modes = [row.index(max(row)) for row in model["emission"]]
        self.assertEqual(set(modes), {0, 1, 2, 3})
        first, second, third, last = (modes.index(v) for v in (1, 0, 2, 3))
        t = model["transition"]
        self.assertGreater(t[first][second], 10*t[second][first])
        self.assertGreater(t[second][third], 10*t[third][second])
        self.assertGreater(t[third][last], 10*t[last][third])
        self.assertLess(t[last][first], .005)

    def test_invalid_training_streams(self):
        for events in ([], [[]], [[0]*95], [[0]*97], [[-1]*96], [[4]*96], [[1.5]*96], [[True]*96]):
            with self.subTest(events=events), self.assertRaises(ValueError):
                drift.fit(events)


if __name__ == "__main__":
    unittest.main()
