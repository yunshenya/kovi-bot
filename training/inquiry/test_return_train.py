"""Small site revisits with analytic posteriors, gate losses and discard decisions."""
import math
import unittest
from unittest.mock import patch

import torch

import return_train as train
from test_plan_train import world


def fresh(x):
    # Symbols 1 and 2 add mass to distinct regimes.
    return torch.stack((torch.ones_like(x[:, 0]), 1+x[:, 1], 1+x[:, 2]), -1).log()


def encounters():
    groups = [(2, [1, 2]), (0, [0]), (1, [1]), (2, [2, 2, 2]), (0, [0]), (2, [0])]
    return [dict(world(i+1), site=site, passed=bool(v % 2), expected=0, emitted=v//2,
                 from_id=0, to_id=2, mix=.25)
            for i, (site, symbols) in enumerate(groups) for v in symbols]


class ReturnTrainingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def test_only_the_last_visit_at_this_site_supplies_the_archive(self):
        stream = encounters()
        groups, links = train.episodes([stream, stream[:2]])
        self.assertEqual(links, [None, None, None, 0, 1, 3, None])
        self.assertEqual(list(map(len, groups)), [2, 1, 1, 3, 1, 1, 2])
        x, y = train.current([stream])
        self.assertEqual(x.shape, (len(stream), 13))
        self.assertEqual(x[2].tolist(), [0.]*13)
        features, target = train.examples([stream], fresh)
        self.assertEqual(features.shape, (5, 19))
        self.assertEqual(target.tolist(), [[.75, 0., .25]]*5)
        torch.testing.assert_close(target, y[4:])
        torch.testing.assert_close(features[:, :13], x[4:])
        torch.testing.assert_close(features[:, 13:16], fresh(x[4:]).softmax(-1))
        # First A's final receipt was 2. Later A contains only 2s. The second
        # return must see that new archive even though B intervened.
        torch.testing.assert_close(features[:, 16:], torch.tensor(
            [[.25, .375, .375]]*3+[[1/3]*3, [.25, .25, .50]]))

    def test_gate_jointly_scores_mixture_and_soft_validity_of_old_mode(self):
        x = torch.tensor([[0.]*13+[.8, .1, .1, .2, .7, .1]])
        y = torch.tensor([[.25, .75, 0.]])
        logit = torch.tensor([[-math.log(3)]], requires_grad=True)
        loss = train.mix_loss(lambda _: logit, x, y)
        # Recall weight .25 yields [.65,.25,.10]. The archive's mode
        # is class 1, with .75 validity in this moving mixture.
        ce = -.25*math.log(.65)-.75*math.log(.25)
        bce = -.75*math.log(.25)-.25*math.log(.75)
        self.assertAlmostEqual(loss.item(), ce+.5*bce)
        loss.backward()
        self.assertAlmostEqual(logit.grad.item(), (.25*.6/.65-.75*.6/.25)*.25*.75-.25)

    def test_discard_is_irreversible_until_the_next_visit(self):
        p = torch.tensor([[.7, .2, .1]]*3)
        old = torch.tensor([.1, .6, .3])
        w = torch.tensor([[.5], [.49], [.9]])
        prior, live = train.filter_visit(p, old, w, .5)
        self.assertEqual(live.flatten().tolist(), [True, False, False])
        torch.testing.assert_close(prior[0], torch.tensor([.4, .4, .2]))
        torch.testing.assert_close(prior[1:], p[1:])
        self.assertTrue(train.filter_visit(p[2:], old, w[2:], .5)[1].item())

    @patch.object(train, "encoded")
    def test_discard_grid_charges_both_kinds_of_mistakes_per_encounter(self, encoded):
        def batch(q, w, n):
            rows = [dict(from_id=0, to_id=1, mix=1-q)]*n
            x = torch.full((n, 13), math.log(w/(1-w)))
            return rows, x, torch.tensor([[q, 1-q, 0.]]*n), torch.tensor([.8, .2, 0.])

        encoded.return_value = [batch(.6, .4, 2), batch(.1, .2, 1)]
        selected, grid = train.select_drop([], fresh, lambda x: x[:, :1])
        # Dropping both would minimize Brier alone. The .10 error cost
        # keeps the first pair and drops the stale third decision.
        self.assertEqual(selected, .25)
        self.assertEqual(list(grid), list(range(0, 51, 5)))
        for k, expected in [(0, [(.0128*2+.0392)/3, 1., 1.7/3]),
                            (25, [.0128*2/3, 2/3, .3]), (50, [0., 0., 1.3/3])]:
            torch.testing.assert_close(torch.tensor(grid[k]), torch.tensor(expected))

    def test_augmentation_is_confined_to_training_and_matching_return_ticks(self):
        stream = encounters()[:7]
        memory = fresh, lambda x: torch.zeros_like(x[:, :1]), .5
        val = train.augment([stream], memory, False)
        fit = train.augment([stream], memory, True)
        self.assertEqual([r["causes"] for r in val], [1, 2, 4, 4, 4])
        self.assertEqual([fit[j] for j in [0, 1, 2, 4, 5]], val)
        self.assertEqual(len(fit), 7)
        old = torch.tensor([.25, .375, .375])
        base = torch.tensor([1/3]*3)
        for j, b in [(2, (old+base)/2), (3, base), (6, .8*old+.2*torch.tensor([.25, .25, .5]))]:
            local = [.36, .36, .10] if j == 6 else [0.]*3
            expected = torch.tensor([x+b.tolist()+local for x in stream[4]["x"]])
            torch.testing.assert_close(torch.tensor(fit[j]["x"]), expected)

    @patch.object(train, "augment", side_effect=lambda s, m, t: (s, t))
    @patch.object(train, "select_drop", return_value=(.25, {}))
    @patch.object(train, "select", side_effect=[("fresh", {}), ("gate", {})])
    def test_fitting_validation_and_discard_use_disjoint_whole_streams(self, select, drop, _):
        ids = list(range(224))
        with patch("builtins.print"):
            memory, _ = train.learn_memory(ids)
        self.assertEqual(select.call_args_list[0].args[0], dict(train=ids[:96], validation=ids[96:128]))
        self.assertEqual(select.call_args_list[1].args[0], dict(train=ids[128:192], validation=ids[192:208]))
        drop.assert_called_once_with(ids[208:], "fresh", "gate")
        self.assertEqual(train.split(ids[:160], memory),
                         dict(train=(ids[:128], True), validation=(ids[128:160], False)))
        with self.assertRaises(ValueError):
            train.split(ids[:159], memory)


if __name__ == "__main__":
    unittest.main()
