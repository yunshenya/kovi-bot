"""Guard temporal alignment, conditional returns, gradient paths and replay."""
from copy import deepcopy
import math
import unittest

import torch

import joint_replay as replay
import joint_train as train
from train import setup


class JointTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        setup()

    def test_future_stops_at_each_stream_boundary(self):
        truth = torch.eye(3)[[[0, 1, 1, 2, 0], [2, 2, 2, 2, 2]], :]
        y = train.horizons(truth)
        self.assertEqual(y[0].tolist(), [[0, 2/3, 1/3], [1/3]*3, [.5, 0, .5], [1, 0, 0], [0]*3])
        self.assertEqual(y[1].tolist(), [[0, 0, 1]]*4+[[0]*3])
        self.assertEqual(train.horizons(truth[:, :1]).sum(), 0.)

    def test_increments_are_relative_to_the_paid_prefix(self):
        hits = torch.tensor([[[0, 1], [1, 2], [0, 3], [1, 0], [1, 4], [0, 2], [1, 3]]])
        self.assertEqual(train.increments(hits)[0].tolist(), [
            [1, 0, 1, 1, 2, 3], [0, 0, -1, 0, -2, 0],
            [1, 0, 1, -3, 0, 0], [-1, 0, 0, -2, -1, 0]])

    def test_only_returns_lose_their_observer_gradient(self):
        torch.manual_seed(37)
        net = train.Joint()
        z = torch.rand(4, 32)+.1
        truth = torch.eye(3)[[0, 1, 2, 0]]
        x = torch.rand(4, 4, 32)
        x[..., :3] = torch.cat((torch.zeros(1, 3), torch.eye(3)))
        y = torch.randn(4, 4, 6)
        failed = torch.tensor([True, False, True, True])
        later = truth.roll(-1, 0)
        later[-1] = 0.

        def gradients(detached, targets):
            net.zero_grad(set_to_none=True)
            loss = train.objective(net, (z, truth, later, failed, x, targets), detached)
            loss.backward()
            return torch.cat([loss.detach().view(1), *(p.grad.flatten() for p in net.action.parameters())]), \
                torch.cat([p.grad.flatten() for p in net.observer.parameters()])

        action, joint = gradients(False, y)
        other, stopped = gradients(True, y)
        torch.testing.assert_close(action, other, atol=1e-14, rtol=0.)
        self.assertGreater((joint-stopped).norm().item(), 1e-5)
        self.assertTrue(torch.equal(stopped, gradients(True, -y)[1]))
        self.assertGreater((joint-gradients(False, -y)[1]).norm().item(), 1e-5)
        ignored = y.clone()
        ignored[~failed] += 100
        ignored[x[..., :3].bool().repeat(1, 1, 2)] += 100
        a, b = gradients(False, ignored)
        self.assertTrue(torch.equal(a, action) and torch.equal(b, joint))
        # Independent expansion of all terms, including soft expert supervision.
        p, now, future = net.beliefs(z)
        t = truth[failed, None]
        v, posterior, experts = net.values(x[failed], p[failed])
        loss = -(truth*now.log()+.5*later*future.log()).sum()/4
        loss -= .15*(t*posterior.log()).sum()/12
        for j, used in enumerate((-1, 0, 1, 2)):
            for k in range(6):
                if k % 3 != used:
                    loss += (v[:, j, k]-y[failed, j, k]).square().sum()/18
                    error = experts[:, j, :, k]-y[failed, j, k, None]
                    loss += (error.square()*truth[failed]).sum()/72
        self.assertAlmostEqual(action[0].item(), loss.item(), places=12)
        expected = torch.autograd.grad(loss, net.observer.parameters())
        torch.testing.assert_close(joint, torch.cat([g.flatten() for g in expected]), atol=1e-14, rtol=0.)

    def test_signed_mixture_updates_both_horizons(self):
        net = train.Joint()
        with torch.no_grad():
            for param in net.parameters():
                param.zero_()
            net.observer.output.bias.copy_(torch.tensor([2., 1., 1., 1., 2., 3.]).log())
            net.action.output.bias[:3].copy_(torch.tensor([1., 2., 4.]).log())
            net.action.output.bias[3:].copy_(torch.arange(-10., 8.))
        x = torch.zeros(1, 32)
        x[0, :3] = torch.tensor([.5, .25, .25])
        p, now, later = net.beliefs(x)
        torch.testing.assert_close(now, torch.tensor([[4., 1., 1.]])/6)
        torch.testing.assert_close(later, torch.tensor([[2., 2., 3.]])/7)
        torch.testing.assert_close(p, (4*now+later)/5)
        weights = p*torch.tensor([1., 2., 4.])
        weights /= weights.sum()
        expected = weights @ torch.arange(-10., 8.).view(3, 6)
        v, posterior, _ = net.values(x[:, None], p)
        torch.testing.assert_close(posterior[:, 0], weights)
        torch.testing.assert_close(v[:, 0], expected)
        params = dict(observer=train.export(net.observer), action=train.export(net.action))
        scalar = replay.prediction(params, x[0].tolist())
        torch.testing.assert_close(torch.tensor(scalar["p"]), p[0])
        for weight in (1, 3):
            bid = replay.bid(params, x[0].tolist(), scalar["p"], weight)
            torch.testing.assert_close(torch.tensor(bid), expected[0, :3]+weight*expected[0, 3:])

    def test_cost_intervention_changes_only_the_score(self):
        original = {name: (key, weight) for names, key, weight in replay.arms(False) for name in names}
        cost = {name: (key, weight) for names, key, weight in replay.arms(True) for name in names}
        self.assertEqual(original, {name: ("detached" if "detached" in name else "joint", 3)
                                    for name in (*replay.DYNAMIC[:-1], *replay.QUOTA[:-1])})
        self.assertEqual(cost, dict(unit=("joint", 1), unit_detached=("detached", 1),
                                    unit_prior=("joint", 1), unit_blind=("joint", 1), joint=("joint", 3)))

    def test_wallet_boundaries_and_second_choice(self):
        cuts = [1, 2, 3, 4, 5, 6]
        for n, price, free, expected in ((0, 5.99, True, []), (7, 6, True, [2]), (12, .99, True, []),
                                         (4, 2, True, [2]), (6, -1, True, [2]), (13, 9, False, [])):
            row = dict(ordinal=n, available={"slot"} if free else set())
            self.assertEqual(replay.choose(row, {}, "slot", [[8, 0, price]], cuts), expected)
        bids = [[.5, 1., .4], [6, 1, 0], [.4, 9, .8], [0, 0, 1]]
        for cash, premium, expected in ((100, 0, [1, 2]), (69, 0, [1]), (49, 0, [0]),
                                        (100, 100, [0]), (100, 150, []), (19, 0, [])):
            run = dict(prices=[20, 50, 50], joint=dict(before=cash, premium=premium))
            self.assertEqual(replay.choose({}, run, "joint", bids, cuts), expected)

    def test_mismatched_lineage_and_incomplete_fits(self):
        model, info = replay.weights(replay.ROOT, replay.FIT)
        source = model["source"]
        replay.validate(model, info, source)
        for key in ("joint", "detached"):
            for field, value in (("epoch", 0), ("validation", -1), ("scores", [0.]*32),
                                 ("cutoffs", [1.]*6)):
                meta = deepcopy(info)
                meta["runs"][key][field] = value
                with self.assertRaises(ValueError):
                    replay.validate(model, meta, source)
            meta = deepcopy(info)
            run = meta["runs"][key]
            run.update(epoch=1, validation=0., scores=[0.]*6)
            with self.assertRaises(ValueError):
                replay.validate(model, meta, source)
            run["scores"].append(0.)
            try:
                replay.validate(model, meta, source)
            except ValueError as exc:
                self.fail(f"rejected a complete early stop: {exc}")
            run["scores"].append(0.)
            with self.assertRaises(ValueError):
                replay.validate(model, meta, source)
            broken = deepcopy(model)
            broken[key]["action"]["output"]["bias"][0] = math.inf
            with self.assertRaises(ValueError):
                replay.validate(broken, info, source)
        for field in ("source", "balance", "domain", "format"):
            with self.assertRaises(ValueError):
                replay.validate({**model, field: "bad"}, info, source)


if __name__ == "__main__":
    unittest.main()
