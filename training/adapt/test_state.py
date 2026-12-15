"""Causality, symmetry and trainability of the T25 state correction."""
from copy import deepcopy
import unittest

import torch

from model import State, STEPS, WINDOW, features


def trajectory():
    history = [dict(signal=dict(value=t % 4, quality=.65 if t % 2 else .9),
                    sense=(t+1) % 4 if t % 3 else None,
                    outcome=dict(relay=(3*t) % 4, passed=t % 3 == 1)) for t in range(STEPS)]
    return dict(world=7, split="train", family="stable", targets=[0]*STEPS,
                prior=[[.1, .2, .3, .4] for _ in history], history=history)


class StateTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def setUp(self):
        self.addCleanup(torch.set_rng_state, torch.get_rng_state())
        torch.manual_seed(17)
        self.net = State()
        self.row = trajectory()
        self.x = features([self.row])

    def test_cutoff_and_hidden_metadata(self):
        other = dict(self.row, split="shift", family="rapid", world=99, targets=[3]*STEPS)
        torch.testing.assert_close(features([other]), self.x)
        changed = deepcopy(self.row)
        t = 6
        changed["history"][t].update(sense=3, outcome=dict(relay=1, passed=True))
        changed["history"][t+1]["signal"]["value"] = 0
        changed["prior"][t+1].reverse()
        after = features([changed])
        for a, b in zip(after, self.x, strict=True):
            torch.testing.assert_close(a[:t+1], b[:t+1])
        # The newly completed transition becomes visible exactly one step later.
        self.assertFalse(torch.equal(after[2][t+1, :, 0, 2:6], self.x[2][t+1, :, 0, 2:6]))

    def test_history_order_and_padding(self):
        prior, q, tokens, mask = self.x
        self.assertEqual(mask.sum(1).tolist(), [min(t, WINDOW) for t in range(STEPS)])
        torch.testing.assert_close(tokens[-1, 0, :, 6], torch.arange(1, WINDOW+1)/WINDOW)
        before = self.net(*self.x)
        padded = tokens.masked_fill(~mask[:, None, :, None], 100.)
        torch.testing.assert_close(self.net(prior, q, padded, mask), before)
        trimmed = self.net(prior[1:2], q[1:2], tokens[1:2, :, :1], mask[1:2, :1])
        torch.testing.assert_close(trimmed, before[1:2])
        h = self.row["history"]
        h[1], h[2] = h[2], h[1]
        after = self.net(*features([self.row]))
        self.assertFalse(torch.allclose(before[4], after[4], atol=1e-12, rtol=1e-10))
        torch.testing.assert_close(before[-1], after[-1])

    def test_empty_history_keeps_bayesian_prior(self):
        prior, q, tokens, mask = self.x
        logits = self.net(prior, q, tokens, torch.zeros_like(mask))
        torch.testing.assert_close(logits, prior.log(), atol=0, rtol=0)

    def test_lamp_permutation_relabels_hypotheses(self):
        rename = [2, 0, 3, 1]
        for p, e in zip(self.row["prior"], self.row["history"], strict=True):
            p[:] = [p[rename.index(i)] for i in range(4)]
            e["signal"]["value"] = rename[e["signal"]["value"]]
            e["outcome"]["relay"] = rename[e["outcome"]["relay"]]
            if e["sense"] is not None:
                e["sense"] = rename[e["sense"]]
        moved = features([self.row])
        torch.testing.assert_close(self.net(*moved)[:, rename], self.net(*self.x))

    def test_state_loss_reaches_attention(self):
        torch.nn.functional.cross_entropy(self.net(*self.x), torch.arange(STEPS) % 4).backward()
        for layer in (self.net.query, self.net.key, self.net.value, self.net.hidden, self.net.delta):
            grad = layer.weight.grad
            self.assertIsNotNone(grad)
            self.assertTrue(torch.isfinite(grad).all() and grad.abs().sum() > 0)


if __name__ == "__main__":
    unittest.main()
