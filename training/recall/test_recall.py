"""Small CPU checks of evidence isolation and the differentiable recall chain."""
import unittest
from unittest.mock import patch

import torch

from data import SEED, Worlds, encode, generate
from metrics import summarize
from model import Recall, inputs, objective


def record(i=0):
    def reading(n, age, value, context=0, key=0):
        return dict(root=100*i+n, context=context, key=key, value=value, quality=.65, age=age)

    snapshot = dict(
        task=2, signals=[reading(n+1, 7-n, n % 4) for n in range(8)],
        episodes=[reading(n+9, 208-4*n, (n//4+n) % 4, n//4 % 4, n % 4) for n in range(48)],
        links=[reading(n+57, 1300-80*n, (n+1) % 4, key=n % 4) for n in range(12)])
    return dict(world=(SEED << 32)+i, family=("stable", "reversal", "noisy")[i],
                labels=[i, i, i], snapshot=snapshot, split="train")


class RecallTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def setUp(self):
        self.addCleanup(torch.set_rng_state, torch.get_rng_state())
        torch.manual_seed(17)
        self.model = Recall()
        self.worlds = Worlds(1)
        self.worlds.add(record())
        self.x = inputs(self.worlds)

    def test_state_uses_history_and_age(self):
        state = self.model(*self.x)[0][0]
        # Same last sensor and same histogram, with just two older readings exchanged.
        self.worlds.raw[:, :2, 2] = [1, 0]
        changed = inputs(self.worlds)
        torch.testing.assert_close(changed[1][:, -1], self.x[1][:, -1])
        self.assertFalse(torch.allclose(state, self.model(*changed)[0][0], atol=1e-12, rtol=1e-10))

    def test_soft_queries_and_action_gradient_reach_both_earlier_reads(self):
        queries = []
        for stage in (self.model.episode, self.model.link):
            stage.register_forward_pre_hook(lambda _, args: queries.append(args[0]))
        (state, relay, action), _ = self.model(*self.x)
        torch.testing.assert_close(queries[0], torch.cat((state, self.x[0]), -1))
        torch.testing.assert_close(queries[1], relay)
        # No auxiliary state or retrieval loss can hide a detached prediction.
        (-action[0, 0].log()).backward()
        for stage in (self.model.state, self.model.episode, self.model.link):
            grad = stage.query.weight.grad
            self.assertIsNotNone(grad)
            self.assertTrue(torch.isfinite(grad).all() and grad.abs().sum() > 0)

    def test_permute_whole_records_and_read_empty_memory(self):
        predictions, weights = self.model(*self.x)
        ep, link = torch.randperm(48), torch.randperm(12)
        task, signals, ek, ev, lk, lv = self.x
        moved, (_, ew, lw) = self.model(task, signals, ek[:, ep], ev[:, ep], lk[:, link], lv[:, link])
        torch.testing.assert_close(moved, predictions)
        torch.testing.assert_close(ew, weights[1][:, ep])
        torch.testing.assert_close(lw, weights[2][:, link])
        for first in (2, 4):
            x = list(self.x)
            x[first:first+2] = [v[:, :0] for v in x[first:first+2]]
            result = self.model(*x)
            self.assertEqual(result[1][first//2].numel(), 0)
            self.assertEqual(result[0][first//2].count_nonzero().item(), 0)
            self.assertTrue(torch.isfinite(objective(result, x, torch.from_numpy(self.worlds.labels))))

    def test_hidden_metadata_and_evidence_audit(self):
        worlds = Worlds(3)
        for i in range(3):
            worlds.add(record(i))
        worlds.audit("train")
        # Different labels, world IDs, families and evidence roots, identical public payload.
        for actual, expected in zip(inputs(worlds), self.x, strict=True):
            torch.testing.assert_close(actual, expected.expand_as(actual))
        worlds.raw[0, 0, 3] = float("nan")
        with self.assertRaisesRegex(ValueError, "bad observations"):
            worlds.audit("train")
        for kind, change in (("signals", dict(age=0)), ("episodes", dict(root=1)),
                             ("links", dict(age=8)), ("episodes", dict(key=1))):
            snapshot = record()["snapshot"]
            snapshot[kind][0].update(change)
            with self.assertRaises(ValueError):
                encode(snapshot)
        repeated = [record(), dict(record(), split="validation")]
        with patch("data.records", return_value=repeated):
            with self.assertRaisesRegex(ValueError, "duplicate or foreign world"):
                generate("unused", "fit", SEED, blocks=1)
        with self.assertRaisesRegex(ValueError, "invalid task"):
            Worlds(1).add(dict(record(), labels=[0, 1, 2.5]))

    def test_paired_world_denominator_and_stage_order(self):
        def row(i, action, rule):
            proposals = dict(full=action, rule=rule, unrelated=action,
                             learn_state=0, learn_through_episode=action)
            p = [1., 0., 0., 0.]
            return dict(world=i, split="test", family="noisy", state=p, relay=p, action=p,
                        episode_rank=1, link_rank=2, labels=[0, 0, 0],
                        removal=dict(episode=True, link=True, all=True),
                        decisions={k: dict(action=a, passed=a == 0) for k, a in proposals.items()})

        rows = [row(2, 0, 2), row(1, None, 0), row(3, 3, None)]
        summary = summarize(rows)
        self.assertEqual(summary["policies"]["full"], dict(
            completion=1/3, error=1/3, coverage=2/3, acted_accuracy=.5))
        compare = summary["paired"]["rule"]
        self.assertEqual((compare["rescued"], compare["lost"], compare["new_errors"]), (1, 1, 0))
        self.assertEqual(summary["paired"]["unrelated"]["ci95"], [0., 0.])
        self.assertEqual(summary["stages"]["learn_through_episode"]["delta"], -2/3)
        with self.assertRaisesRegex(ValueError, "independent worlds"):
            summarize(rows + rows)


if __name__ == "__main__":
    unittest.main()
