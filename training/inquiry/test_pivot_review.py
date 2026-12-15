"""Independent checks of disagreement labels, quotas and the selective fallback."""
import unittest
from unittest.mock import patch

import torch

import pivot_filter as pf
import pivot_review as review
from train import Head, export, setup


class ReviewTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_order_features_by_role_without_moving_mode_or_rate(self):
        original = torch.arange(4*32).double().reshape(4, 32)
        original[:, :3] = torch.tensor([[.1, .7, .2], [.2, .3, .5], [.6, .3, .1], [.2, .2, .6]])
        candidate = torch.tensor([[.5, .3, .2], [.4, .5, .1], [.1, .2, .7], [.3, .3, .4]])
        old = original.clone()
        actual = review.aligned(old, candidate)
        self.assertTrue(torch.equal(original, old))
        torch.manual_seed(78)
        net = Head(1)
        model = dict(net=export(net), threshold=.1)
        for i, order in enumerate(([1, 0, 2], [2, 1, 0], [0, 2, 1], [2, 0, 1])):
            x, q = original[i], candidate[i]
            expected = torch.cat((x[:3][order], q[order], x[6:9][order], x[9:12][order], x[12:17],
                                  x[17:].reshape(5, 3)[:, order].flatten()))
            torch.testing.assert_close(actual[i], expected)
            raw = x.tolist()
            result = pf.review(model, raw, raw[:3], q.tolist())
            self.assertAlmostEqual(result["advantage"], net(expected).item())
            self.assertEqual(raw, x.tolist())

    def test_labels_exclude_agreement_preserve_ties_and_split_by_stream(self):
        x = torch.zeros(4, 4, 32)
        x[..., 0] = 1.
        x[..., 16] = torch.arange(4)[:, None]
        q = torch.eye(3)[torch.tensor([1, 2, 1, 0])].repeat(4, 1, 1)
        truth = torch.tensor([[1, 0, 2, 0]]).repeat(4, 1)
        with patch.object(review, "TRAIN", 2), patch.object(review, "DEV", 3):
            parts = list(review.pools([(x, q, truth), (x[:, 1:], q[:, 1:], truth[:, 1:])]))
        for (samples, gain), streams in zip(parts, ([0, 1], [2], [3]), strict=True):
            self.assertEqual(samples[:, 16].tolist(), [v for v in streams for _ in range(3)] +
                             [v for v in streams for _ in range(2)])
            self.assertEqual(gain.flatten().tolist(), [1, -1, 0]*len(streams)+[-1, 0]*len(streams))
            self.assertTrue(torch.all(samples[:, 4] == 1))
            value = review.loss(lambda _: torch.full_like(gain, .25), samples, gain)
            self.assertAlmostEqual(value.item(), (.75**2+2*1.25**2+2*.25**2)/5)

    def test_accept_only_distinct_forecast_at_or_above_margin(self):
        net = Head(1)
        with torch.no_grad():
            net.output.weight.zero_()
            net.output.bias.fill_(.05)
        model = dict(net=export(net), threshold=.05)
        p, q = [.6, .3, .1], [.1, .3, .6]
        x = p+[0.]*29
        self.assertEqual(pf.review(model, x, p, q)["p"], q)
        self.assertEqual(pf.review(model, x, p, [.5, .4, .1])["p"], p)
        self.assertEqual(pf.review(dict(model, threshold=.1), x, p, q)["p"], p)

    def test_margin_maximizes_net_corrections_including_rejected_samples(self):
        values = torch.tensor([-.1, 0., .05, .1, .2])
        gain = torch.tensor([-1., -1., 0., 1., 1.])
        grid = review.calibrate(values, gain)
        self.assertEqual([v["accepted"] for v in grid], [5, 5, 5, 4, 4, 3, 2, 1, 1])
        self.assertEqual([v["gain"] for v in grid], [0, 0, 0, 1, 1, 2, 2, 1, 1])
        self.assertEqual(pf.choose_margin(grid), .05)
        self.assertEqual(pf.choose_margin(review.calibrate(values, gain*0)), 0.)
        with self.assertRaisesRegex(ValueError, "invalid disagreement"):
            review.calibrate(values, gain[:, None])


if __name__ == "__main__":
    unittest.main()
