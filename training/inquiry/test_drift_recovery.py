"""Two hand-built return segments, one beginning with a successful receipt."""
from copy import deepcopy
from math import exp, tanh
import unittest

import torch

from drift_data import QUOTES
from drift_recovery import recovery
from drift_train import packed
from test_metrics import world
from train import Head


def model():
    # The first belief and local success rate jointly suppress observations.
    gain, option, cause = Head(3, 38), Head(3, 38), Head(15, 38)
    with torch.no_grad():
        for net in (gain, option, cause):
            for p in net.parameters():
                p.zero_()
        gain.hidden.weight[0, 32] = gain.hidden.weight[1, 36] = gain.hidden.weight[2, 0] = 1.
        gain.output.bias[0] = .11
        gain.output.weight[0, :2] = torch.tensor([-.08, -.09])
        gain.output.weight[2, 2] = .25
        option.hidden.weight[0, 0] = 1.
        option.output.weight[0, 0] = .3
        cause.hidden.weight[0, 2] = 1.
        cause.output.weight[1, 0] = 8.
    return dict(gain=packed(gain), option=packed(option), cause=packed(cause),
                reserve=.06, temperature=2., threshold=.55)


def streams():
    def event(i, j, passed, b):
        prior = dict(belief=[b, 1-b, 0., 0.], local=[b, .5], learning=False, trust=.3+b)
        r = dict(stream=i, passed=passed, phase="stable" if j == 0 else "return", prior=prior)
        if not passed:
            r.update(world(i*10+j, []))
            r["x"] = [[float(m >> k & 1) for k in range(3)]+[0.]*29 for m in range(7)]
            r["runs"] = [dict(prices=price,
                              dynamic=dict(path=[], prediction=1, confidence=1/15, cause=None),
                              reset=dict(path=[1], prediction=2, confidence=.8, cause=2))
                         for price in QUOTES.values()]
        return r

    return [[event(1, 0, True, .3), event(1, 1, True, .1), event(1, 2, False, .5), event(1, 3, False, .5)],
            [event(5, 0, True, .3), event(5, 1, False, .5), event(5, 2, True, .1)]]


class RecoveryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def test_brier_includes_successes_and_freezes_each_first_return_prior(self):
        data = streams()
        before = deepcopy(data)
        result = recovery(data, model())
        self.assertEqual(data, before)
        self.assertEqual((result["streams"], result["events"]), (2, 5))
        p = result["prior"]
        for name, total in [("dynamic", 2.64), ("frozen", 1.36), ("reset", 1.4)]:
            self.assertAlmostEqual(p[name], total/5)
        self.assertAlmostEqual(p["paired"]["frozen"]["delta"], 1.28/5)
        low, high = p["paired"]["frozen"]["ci95"]
        self.assertAlmostEqual(low, .32/2)
        self.assertAlmostEqual(high, .96/3)

    def test_frozen_history_reprices_second_probe_and_rescores_final_cause(self):
        quotes = recovery(streams(), model())["schedules"]
        report = quotes["standard"]
        self.assertEqual(report["failures"], 3)
        # The two low-prior cases buy observation then experiment at standard
        # prices, only observation at novel prices, and nothing at high cost.
        diff = report["paired"]["frozen"]
        self.assertAlmostEqual(diff["net"]["delta"], -2*.86/3)
        self.assertAlmostEqual(diff["future"]["delta"], -1/3)
        self.assertAlmostEqual(diff["error"]["delta"], 2/3)
        self.assertAlmostEqual(report["policies"]["frozen"]["coverage"], 2/3)
        peak = 1/(1+14/exp(4*tanh(1.)))
        self.assertAlmostEqual(diff["brier"]["delta"], 2*((1/15)**2-(1-peak)**2)/3)
        self.assertAlmostEqual(report["paired"]["reset"]["net"]["delta"], -1.88)
        self.assertAlmostEqual(quotes["novel"]["paired"]["frozen"]["net"]["delta"], .02)
        self.assertEqual(quotes["costly"]["policies"]["frozen"]["stopped"], 1.)
        data = streams()
        data[1][1]["runs"][0]["dynamic"]["path"] = [2]
        with self.assertRaisesRegex(ValueError, "inference or path mismatch"):
            recovery(data, model())


if __name__ == "__main__":
    unittest.main()
