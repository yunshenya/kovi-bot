"""Regression probes for causal labels, the lockout period and matched timing."""
from copy import deepcopy
import unittest
from unittest.mock import patch

import numpy as np
import torch

import revert_filter as rf
import revert_replay as replay
import revert_train as train
from train import setup


class RevertTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_window_roles_and_censored_targets(self):
        x = torch.arange(3*5*32).reshape(3, 5, 32).double()
        base = torch.tensor([[2]*5, [2, 0, 1, 2, 1], [0]*5])
        q = torch.eye(3)[base]
        x[..., :3] = q
        q[1, 0] = torch.eye(3)[1]
        q[1, 4] = torch.eye(3)[0]
        q[2, 0] = torch.eye(3)[2]
        saved = x.clone()
        truth = torch.tensor([[2]*5, [0, 1, 0, 2, 0], [2]*5])
        w, = train.partition([(x, q, truth)], 1, 2)
        samples, labels = train.examples([w])
        self.assertEqual(w["tick"].tolist(), [0, 4])
        self.assertEqual(w["same"][0].tolist(), [False, False, True, False])
        self.assertEqual(w["early"][0].tolist(), [False, True, True, True])
        self.assertEqual(labels.tolist(), [[0], [1], [0], [-1], [1]])
        for age, row in enumerate(samples):
            a, b, c = [2, 1, 0] if age < 4 else [1, 0, 2]
            v, p = saved[1, age], q[1, age]
            expected = torch.cat((v[:3], p, v[6:12])).reshape(4, 3)[:, [a, b, c]].flatten()
            expected = torch.cat((expected, v[12:15], torch.tensor([(age % 4)/3]), v[16:17],
                                  v[17:].reshape(5, 3)[:, [a, b, c]].flatten()))
            torch.testing.assert_close(row, expected)
            self.assertEqual(rf.inputs(v.tolist(), p.tolist(), a, b, age % 4), expected.tolist())
        self.assertTrue(torch.equal(x, saved))
        events = list(train.proposals(lambda u: u[..., 15:16], [w]))
        self.assertEqual(events[0][:3], (0, 0, 2))
        self.assertEqual(events[1], (0, 4, 2, [(0., False, 1, True)]))
        self.assertIsNone(events[2])

    def test_recovery_uses_continuing_base_and_fixed_target(self):
        model = dict(net=None, open=[.1, .2, .3], keep=.05)
        state = None
        x = [0.]*32
        x[13] = 1.
        candidate = [.1, .6, .3]
        for age, (base, score, event) in enumerate([
            ([.6, .3, .1], .2, "open"), ([.1, .6, .3], -.5, "keep"),
            ([.1, .2, .7], -.1, "undo"), ([.8, .1, .1], .9, "rest"),
        ]):
            x[:3] = base
            q = candidate if not age else [.3, .2, .5]
            with patch.object(rf, "forward", return_value=[score]) as net:
                result, state = rf.step(model, state, x, q)
                net.assert_called_once_with(None, rf.inputs(x, q, 0, 1, age))
            self.assertEqual((result["event"], result["age"], result["target"]), (event, age, 1))
            self.assertEqual(result["hold"].index(max(result["hold"])), 1)
            self.assertEqual(result["p"], base if age >= 2 else result["hold"])
        self.assertIsNone(state)
        with patch.object(rf, "forward", return_value=[.19]):
            entry, after = rf.step(model, None, x, candidate)
        self.assertEqual(entry["event"], "skip")
        self.assertIsNone(after)
        self.assertEqual(rf.step(model, None, x, x[:3])[0]["event"], "idle")

    def test_overlaps_and_irreversible_withdrawal_in_calibration(self):
        first = (.1, False, 1, True)
        start = (1, 0, 2, [first, (-.5, True, 0, False), (0., False, -1, False), (-.1, False, -1, True)])
        limits = [.1, 2., .1]
        self.assertEqual(train.simulate([start, None, start], 0., limits)["opens"], 2)
        self.assertEqual(train.simulate([start, (2, 0, 2, [first])], 0., limits)["opens"], 2)
        events = [start, (1, 3, 2, [first]), (1, 4, 0, [first]), (2, 0, 2, [first]), None, start]
        self.assertEqual(train.simulate(events, 0., [.1, 2., .1]),
                         dict(opens=4, undone=2, net=2, weighted=6))
        self.assertEqual(train.simulate(events, .01, [.2, 2., .1]),
                         dict(opens=3, undone=2, net=3, weighted=6))

    def test_calibration_audit_checks_candidates_and_winner(self):
        def score(keep, limits):
            return dict(opens=5, undone=3, net=int(keep == -.1), weighted=int(keep == .2)+limits.count(.1))

        for rank, best in ((rf.quality, .2), (rf.equal_quality, -.1)):
            grid = rf.sweep(score, rank)
            chosen = dict(open=[.1]*3, keep=best)
            self.assertEqual(len(grid), 252)
            self.assertEqual([grid[j]["open"] for j in [0, 12, 24]],
                             [[-.2, 2., 2.], [.1, -.2, 2.], [.1, .1, -.2]])
            winner = max(grid, key=rank)
            self.assertEqual(winner["keep"], best)
            replay.validate_grid(chosen, grid, [2, 4, 2], rank)
            for key, value in (("keep", 1.), ("open", [0.]*3), ("undone", 6), ("net", -21), ("weighted", -22)):
                damaged = deepcopy(grid)
                if key == "net":
                    damaged[0]["weighted"] = -1
                damaged[0][key] = value
                with self.assertRaises(ValueError):
                    replay.validate_grid(chosen, damaged, [2, 4, 2], rank)
            for wrong, trials in ((dict(chosen, keep=.1), grid), (chosen, grid[:-1]), (chosen, grid+grid)):
                with self.assertRaises(ValueError):
                    replay.validate_grid(wrong, trials, [2, 4, 2], rank)

    def test_wait_value_and_exact_timing(self):
        cuts = train.continuation(np.array([-2., 2.]))
        self.assertEqual(cuts, [0., 1., 1.5, 1.75, 1.875, 1.9375])
        for bad in ([], [float("nan")], [[1.]]):
            with self.assertRaises(ValueError):
                train.continuation(np.array(bad))
        take = replay.quota_rule(cuts)
        row = dict(ordinal=7, available={"early", "quota"})
        scores = [-8., -7., 1., -5., -4., 1.875, -2., -1., 0.]
        self.assertEqual(take(row, "quota", scores), [2])
        scores[2] -= .01
        self.assertEqual(take(row, "quota", scores), [])
        self.assertEqual(take(row, "early", scores), [2])
        row["ordinal"] = 8
        self.assertEqual(take(row, "quota", scores), [2])
        row["ordinal"] = 12
        self.assertEqual(take(row, "quota", [-9.]*9), [])
        row["ordinal"] = 13
        self.assertEqual(take(row, "quota", [-9.]*9), [2])
        row["available"].clear()
        self.assertEqual(take(row, "quota", scores), [])


if __name__ == "__main__":
    unittest.main()
