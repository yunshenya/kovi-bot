"""Small deterministic checks of P4 targets, gradients and feature scaling."""
import math
import unittest

import torch

from data import TASKS
from heads import Batch, loss, output, primary, standardize


def batch(task, *targets):
    rows = [dict(x=[0.] * TASKS[task][0], family="fixture", rule=0., target=y)
            for y in targets]
    return Batch(task, [(1, rows)])


class HeadTests(unittest.TestCase):
    def setUp(self):
        self.addCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_default_dtype(torch.float64)

    def test_arrival_loss_stops_at_event_or_censoring(self):
        # Same first, other first, interrupted, queued, and first event after 2s.
        prefixes = [[2, 0], [1], [2, 2], [], [2, 2, 2, 2, 0]]
        b = batch("T02", *(dict(bins=p + [None] * (8 - len(p))) for p in prefixes))
        self.assertEqual(b.observed.tolist(), [True, True, False, False, True])
        self.assertEqual(b.truth.tolist(), [1., 0., 0., 0., 0.])
        z = torch.zeros(len(prefixes), 24, requires_grad=True)
        loss(b, z, slice(None)).backward()
        for grad, prefix in zip(z.grad.reshape(-1, 8, 3), prefixes, strict=True):
            self.assertEqual(grad[len(prefix):].count_nonzero().item(), 0)
            for t, actor in enumerate(prefix):
                self.assertLess(grad[t, actor].item(), 0.)
        self.assertEqual(loss(b, z[3:4], slice(3, 4)).item(), 0.)

    def test_two_second_probability_requires_joint_survival(self):
        # Any first arrival, including a different speaker, ends the risk set.
        p = torch.tensor([[.2, .3, .5] * 4 + [.8, .1, .1] * 4])
        y = output("T02", p.log())
        torch.testing.assert_close(y, p)
        self.assertAlmostEqual(primary("T02", y).item(), .2 * (1 + .5 + .25 + .125))

    def test_route_ipw_and_success_only_auxiliary_heads(self):
        statuses = ["Pass", "Fail", "Switched", "Aborted", "Unknown", "Fault"]
        b = batch("T21", *(dict(status=s, propensity=.75 if s == "Fail" else .5,
                                elapsed=23, cost=12) for s in statuses))
        z = torch.zeros(len(statuses), 4, requires_grad=True)
        loss(b, z, slice(None)).backward()
        # Sigmoid(0) = .5. The two observed rows have normalized weights .6 and .4.
        torch.testing.assert_close(z.grad[:, 0], torch.tensor([-.3, .2, 0., 0., 0., 0.]))
        self.assertEqual(z.grad[0, 1:].count_nonzero().item(), 3)
        self.assertEqual(z.grad[1:, 1:].count_nonzero().item(), 0)
        self.assertEqual(loss(b, z[2:], slice(2, None)).item(), 0.)

    def test_practice_improvement_is_net_of_cost(self):
        b = batch("T27", dict(practiced=.625, control=.5, cost=.25),
                  dict(practiced=.75, control=.5, cost=.125))
        self.assertEqual(b.truth.tolist(), [-.125, .125])
        z = torch.zeros(2, 1, requires_grad=True)
        loss(b, z, slice(None)).backward()
        torch.testing.assert_close(z.grad[:, 0], torch.tensor([.125, -.125]))

    def test_scaling_uses_only_observed_training_values(self):
        def messages(*sizes):
            b = batch("T02", *(dict(bins=[None] * 8) for _ in sizes))
            for row, size in zip(b.raw, sizes, strict=True):
                if size is not None:
                    row[5], row[37] = size, 1.
            return b

        train, held = messages(0, 3, None), messages(15, 1, None)
        stats = standardize({"test": held, "train": train})
        # The two observed log lengths are 0 and log(4). A missing zero is distinct.
        self.assertAlmostEqual(stats["mean"][5], math.log(2))
        self.assertAlmostEqual(stats["scale"][5], math.log(2))
        self.assertEqual(stats["max"][5], 3.)
        torch.testing.assert_close(train.x[:, 5], torch.tensor([-1., 1., 0.]))
        torch.testing.assert_close(held.x[:, 5], torch.tensor([1., 0., 0.]))
        self.assertEqual(train.x[:, 37].tolist(), [1., 1., 0.])
        self.assertEqual(held.raw[:, 5].tolist(), [15., 1., 0.])

    def test_binary_flags_are_not_centered(self):
        for task, label, flags in (
                ("T02", dict(bins=[None] * 8), [0, 1, 2, 3, 4, 6, 7, 11, 20, 26, 28, 29]),
                ("T21", dict(status="Fail", propensity=.5), [3, 4, 5])):
            train = batch(task, label, label)
            train.raw[0, flags] = 1.
            train.raw[:, train.raw.size(1)//2:] = 1.
            standardize({"train": train})
            torch.testing.assert_close(train.x[:, flags], train.raw[:, flags])


if __name__ == "__main__":
    unittest.main()
