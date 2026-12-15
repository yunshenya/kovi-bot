"""Hand-computed training labels, causal inputs and independent spending accounts."""
import unittest
from unittest.mock import patch

import numpy as np
import torch

import tempo_train as fit
from tempo_filter import advance, initial, predict
from tempo_replay import load, route


class TempoTrainingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def test_history_precedes_the_incident_and_resets_between_streams(self):
        speed = load()[2]["speed"]
        ok = dict(expected=1, emitted=1, passed=True)
        r = dict(expected=1, emitted=2, passed=False, echo=4, x=[[float(i)]*32 for i in range(7)],
                 wiring=list(range(4)), targets=[0]*5, tick=1, stream=0,
                 branches=[dict(actions=[0]*5, hits=5) for _ in range(7)])
        rows = [[ok, r], [dict(r, stream=1, tick=0), ok]]
        x, hits, order = fit.tensors(rows, speed)
        self.assertEqual(order.tolist(), [[0, 1], [1, 0]])
        self.assertEqual(hits.tolist(), [[[1, 4]]*7]*2)
        prior = initial(speed)
        for v, state in zip(x, [advance(speed, prior, 0), prior], strict=True):
            f = predict(speed, state)
            extra = [*f["p"], *f["mode"], f["rate"], 1-sum(a*a for a in f["p"])]
            expected = [[float(i)]*32+extra for i in (0, 1, 2, 4)]
            torch.testing.assert_close(v, torch.tensor(expected))

    def test_marginals_change_after_purchase_and_paid_cells_do_not_train(self):
        hits = torch.tensor([[[1, 1], [0, 3], [1, 2], [1, 4], [0, 1], [0, 2], [0, 0]]])
        targets = fit.targets(hits)
        self.assertEqual(targets[0].tolist(), [
            [1, 1, -1, 2, 1, 0, 1, 0, 0],
            [0, 2, -1, 0, 1, -1, 0, 0, 0],
            [2, 0, -3, 2, 0, -2, 1, 0, 0],
            [1, -1, 0, 1, -1, 0, 0, 0, 0],
        ])
        values = torch.tensor([[9., 1., 0., 6., 2., -1., -2., .25, 1.5]])
        loss = fit.loss(lambda _: values, torch.tensor([[1., 0., 0.]]), torch.zeros_like(values))
        self.assertAlmostEqual(loss.item(), (1+4+1+.0625+2.25)/6)
        self.assertEqual(fit.utility(values, 0).tolist(), [[9., 1., 0.]])
        self.assertEqual(fit.utility(values, 50).tolist(), [[12., 2.0625, -.25]])

    def test_cash_and_costs_persist_until_a_new_stream(self):
        order = np.array([(i, j) for i in (96, 97) for j in range(8)])
        scores = np.zeros((len(order), 4, 3))
        scores[:, 0, 2] = 1
        scores[:, 3] = [.1, 1., 5.]
        # Each wallet funds five pairs at 115 cents. Repeated evidence is unavailable.
        hits = np.zeros((len(order), 7, 2), dtype=int)
        hits[:, 6] = [0, 2]
        outcomes = fit.simulate(scores, hits, order, np.zeros(24), "costly")
        self.assertEqual(outcomes, [dict(net_cents=850, future=20, major=10, spent=1150, paid=10)]*8)

    def test_reserve_depends_on_remaining_horizon_and_is_never_charged(self):
        scores = np.zeros((3, 4, 3))
        scores[:, 0, 0] = [.29, .2+1e-13, .29]
        demand = np.array([90000]*7+[0]*17)  # First affordable reserve is 50% on the first device.
        order = np.array([[96, 0], [96, 178], [96, 179]])
        hits = np.zeros((3, 7, 2), dtype=int)
        hits[:, 0] = [1, 1]
        hits[:, 1] = [0, 2]
        results = fit.simulate(scores, hits, order, demand, "costly")
        for scale, record in zip(fit.SCALES, results, strict=True):
            count = 1+int(scale <= 75)
            self.assertEqual(record, dict(net_cents=-20*count, future=count, major=0, spent=20*count, paid=count))
        # 179 future devices fit the wallet here, 180 would cost too much.
        boundary = np.array([57800]*7+[0]*17)
        first = fit.simulate(scores[:1], hits[:1], order[:1], boundary, "costly")
        self.assertEqual([v["paid"] for v in first], [1]*8)
        full = np.pad(scores[0], ((0, 0), (0, 6)))
        self.assertEqual(route(full, [20, 65, 50], 20, 50, 0), [])
        self.assertEqual(route(full, [20, 65, 50], 20, 0, 0), [0])

    def test_calibration_separates_demand_from_policy_selection(self):
        # A third-channel observation unlocks channel zero only on demand streams.
        x = torch.zeros((3, 4, 9))
        x[0, 0, 2] = 1.
        x[0, 3, 0] = 1.
        x[1:, 0, 1] = 1.
        hits = torch.zeros(3, 7, 2, dtype=torch.long)
        order = np.array([[95, 0], [96, 1], [287, 179]])
        calls = []

        def trial(bids, results, ids, demand, key):
            self.assertEqual(ids.tolist(), [[96, 1], [287, 179]])
            self.assertEqual(demand[0], 14 if key == "standard" else 70)
            calls.append(key)
            return [dict(net_cents=100-s, future=int(s == 25), major=int(s == 50)*4)
                    for s in fit.SCALES]

        with patch.object(fit, "tensors", return_value=(x, hits, order)), patch.object(fit, "simulate", trial):
            policies, grid = fit.calibrate(range(288), None, [lambda v: v])
        self.assertEqual(len(calls), 15)
        for key in ("costly", "standard"):
            self.assertEqual(len(grid["ledger"][key]["trials"]), 40)
            self.assertEqual(policies["tempo"][key], dict(weight=15, scale=50))
            self.assertEqual(policies["net_only"][key], dict(weight=0, scale=0))


if __name__ == "__main__":
    unittest.main()
