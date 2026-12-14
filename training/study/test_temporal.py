"""CPU checks for T02 causal inference and the two attention ablations."""
import math
import unittest

import torch

from attention import VARIANTS
from temporal import Attention, STEPS, sequential


class TemporalTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        torch.set_num_threads(1)

    def setUp(self):
        self.addCleanup(torch.set_default_dtype, torch.get_default_dtype())
        self.addCleanup(torch.set_rng_state, torch.get_rng_state())
        self.enterContext(torch.no_grad())
        torch.set_default_dtype(torch.float64)
        torch.manual_seed(17)
        self.x = torch.randn(2, STEPS, 64)

    def test_all_prefixes_match_the_full_sequence(self):
        for name in ("attention", "gru"):
            model = VARIANTS[name]().eval()
            full = model(self.x)
            self.assertEqual(full.shape, (2, 24, 24))
            for end in range(1, STEPS + 1):
                torch.testing.assert_close(model(self.x[:, :end]), full[:, :end])

    def test_future_and_other_groups_cannot_change_predictions(self):
        for name in ("attention", "gru"):
            model = VARIANTS[name]().eval()
            rows = self.x.flatten(0, 1)
            full = sequential(model, rows)
            for start in (0, STEPS):
                changed = rows.clone()
                changed[start + 7:start + STEPS] *= -5
                y = sequential(model, changed)
                torch.testing.assert_close(y[:start + 7], full[:start + 7])
                torch.testing.assert_close(y[start + STEPS:], full[start + STEPS:])
                self.assertFalse(torch.allclose(y, full))

    def test_history_reaches_current_token_only_when_enabled(self):
        changed = self.x.clone()
        changed[:, 0] *= -5
        attention = VARIANTS["attention"]().eval()
        self.assertFalse(torch.allclose(attention(self.x)[:, -1], attention(changed)[:, -1]))
        local = VARIANTS["self_only"]().eval()
        torch.testing.assert_close(local(self.x)[:, 1:], local(changed)[:, 1:])

    def test_sinusoidal_positions_and_order_ablation(self):
        model = VARIANTS["attention"]().eval()
        for t in (0, 1, 23):
            for i in range(8):
                angle = t / (10000 ** (2 * i / 16))
                self.assertAlmostEqual(model.pe[t, 2 * i].item(), math.sin(angle))
                self.assertAlmostEqual(model.pe[t, 2 * i + 1].item(), math.cos(angle))
        # At the final token, one position-free block sees a multiset of predecessors.
        permuted = self.x.clone()
        permuted[:, :-1] = self.x[:, :-1].flip(1)
        plain = VARIANTS["no_position"]().eval()
        self.assertEqual(plain.pe.count_nonzero().item(), 0)
        torch.testing.assert_close(plain(self.x)[:, -1], plain(permuted)[:, -1])
        self.assertFalse(torch.allclose(model(self.x)[:, -1], model(permuted)[:, -1]))

    def test_independent_heads_scale_by_key_depth_before_mixing(self):
        model = Attention(positions=False).eval()
        for layer in (model.project, model.qkv):
            layer.weight.zero_()
            layer.bias.zero_()
        # Two tokens. Each head has a unit query. Only token 0 has keys or values.
        model.project.weight[0, 0] = 1
        model.qkv.bias[[0, 8]] = 1
        model.qkv.weight[16, 0] = 2
        model.qkv.weight[24, 0] = -1
        values = torch.arange(1., 17.)
        model.qkv.weight[32:, 0] = values
        context = []
        model.mix.register_forward_pre_hook(lambda _, args: context.append(args[0]))
        tokens = torch.zeros(1, 2, 64)
        tokens[0, 0, 0] = 1
        model(tokens)
        # Softmax([a, 0]) gives token 0 weight 1/(1+exp(-a)), per 8-D head.
        left = 1 / (1 + math.exp(-2 / math.sqrt(8)))
        right = 1 / (1 + math.exp(1 / math.sqrt(8)))
        torch.testing.assert_close(context[0][0, 0], values)
        torch.testing.assert_close(context[0][0, 1], values * torch.tensor([left] * 8 + [right] * 8))


if __name__ == "__main__":
    unittest.main()
