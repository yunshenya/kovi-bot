"""Hand-scored attention windows, regime targets and downstream training states."""
import math
import unittest

import torch

import blind_features as train
import blind_train


def stream(symbols):
    return [dict(expected=0, emitted=k//2, passed=bool(k % 2),
                 from_id=1, to_id=2, mix=(i % 5)/4) for i, k in enumerate(symbols)]


def practice(tag, symbol, failures):
    rows = stream([symbol]*25)
    for j in failures:
        rows[j].update(passed=False, causes=tag, x=[[j, mask]+[0.]*30 for mask in range(7)],
                       branches=[dict(hits=mask % 6) for mask in range(7)])
    return rows


def observer(x):
    return torch.stack((1+x[..., 1], 1+x[..., 18], 1+x[..., 3]+x[..., 20]), -1).log()


class BlindTrainingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def test_multiscale_context_stops_before_the_current_receipt(self):
        rows = stream([3]+[0]*20+[1]*7+[2]*3+[3, 0, 2])
        x = train.windows([rows])[0]
        self.assertEqual(x[0].tolist(), [0.]*22)
        self.assertEqual(x[1].tolist(), [0., 0., 0., 1.]*4+[1/32]+[0.]*5)
        expected = [.5, 0., 0., .5, .2, 0., .6, .2, 1/12, 7/12, 3/12, 1/12,
                    21/32, 7/32, 3/32, 1/32, 1.]
        self.assertEqual(x[33, :17].tolist(), expected)
        alt = rows[:19]+stream([2]*15)
        torch.testing.assert_close(train.windows([alt])[0, :20], x[:20])

    def test_attention_uses_disjoint_keys_and_following_outcomes_within_stream(self):
        a = stream([0, 1, 2, 3, 1, 2, 3, 2, 3, 2, 0, 2, 1, 0, 1, 2, 3, 1, 0, 3])
        attn = train.windows([a, stream([1]*20)])[:, :, 17:]
        self.assertEqual(attn[:, :17].count_nonzero().item(), 0)
        self.assertEqual(attn[1, 17:].tolist(), [[0., 1., 0., 0., 1.]]*3)
        # Ordered match counts for these three queries are [0], [5,0], [0,4,0].
        p = 1/(1+math.exp(-6))
        q = 1/(2+math.exp(4.8))
        wanted = [[0., 0., .6, .4, 0.], [(1-p)/5, 0., .4+p/5, .4, 1.],
                  [(1-q)/5, 0., .4+.4*q, .4-q/5, .8]]
        torch.testing.assert_close(attn[0, 17:], torch.tensor(wanted))

    def test_local_ablation_keeps_supervision_and_does_not_mutate_full_features(self):
        a, b = stream([1]*25), stream([3]*25)
        for r in b:
            r.update(from_id=0, to_id=1)
        x, y = train.examples([a, b])
        self.assertEqual((x.shape, y.shape), ((63, 22), (63, 3)))
        self.assertEqual(y[19].tolist(), [0., 0., 1.])
        self.assertEqual(y[26].tolist(), [.75, .25, 0.])
        self.assertEqual(y[52].tolist(), [0., .25, .75])
        self.assertEqual(x[20, 17:].tolist(), [0., 1., 0., 0., 1.])
        self.assertEqual(x[45, 17:].tolist(), [0., 0., 0., 1., 1.])
        self.assertEqual(x[50:, 17:].count_nonzero().item(), 0)
        torch.testing.assert_close(x[50:, :17], x[:50:4, :17])
        torch.testing.assert_close(y[50:], y[:50:4])

    def test_failure_rows_pair_each_evidence_set_with_the_matching_state(self):
        a, b = practice(2, 1, [20, 21, 24]), practice(8, 3, [20])
        train_rows = train.augment([a, b], observer, True)
        valid = train.augment([a, b], observer, False)
        expected = [(a[20], [2, 2, 1]), (a[20], [2, 1, 1]), (a[21], [3, 4, 2]),
                    (a[24], [2, 2, 1]), (a[24], [1, 1, 1]), (b[20], [1, 1, 3]), (b[20], [1, 1, 2])]
        self.assertEqual(len(train_rows), len(expected))
        self.assertEqual(valid, [train_rows[i] for i in (0, 2, 3, 5)])
        for actual, (original, counts) in zip(train_rows, expected, strict=True):
            p = [n/sum(counts) for n in counts]
            self.assertEqual(actual["causes"], original["causes"])
            self.assertEqual(actual["branches"], original["branches"])
            self.assertEqual([x[:32] for x in actual["x"]], original["x"])
            torch.testing.assert_close(torch.tensor(actual["x"])[:, 32:],
                                       torch.tensor([p+[v*v for v in p]]*7))

    def test_partitions_keep_whole_groups_of_four_streams(self):
        parts = blind_train.split([practice(i+1, 1, [20]) for i in range(12)], observer)
        self.assertEqual([r["causes"] for r in parts["train"]], [i+1 for i in range(8) for _ in range(2)])
        self.assertEqual([r["causes"] for r in parts["validation"]], [9, 10, 11, 12])


if __name__ == "__main__":
    unittest.main()
