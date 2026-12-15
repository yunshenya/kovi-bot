"""Check the learning boundary using a complete synthetic fitting block."""
import json
import math
import unittest
from unittest.mock import patch

import torch
from torch.nn import functional as F

import train
from audit import verify_source


def record(i):
    split = "train" if i < 12 else "validation" if i < 15 else "calibration"
    cause = 0 if i == 0 else [1, 15, 8, 6][i % 4]
    return dict(world=(train.SEED << 32)+i, family="both" if cause & 6 else "normal",
                split=split, passed=cause == 0, causes=cause, minimal=[cause] if cause else [],
                fixes=sum(1 << edit for edit in range(16) if edit & cause == cause),
                initial=1 if cause else 0, target=0,
                retry=[dict(hits=1, cost=c if cause else 0, actions=[0]) for c in (0, 0, 8, 8, 0)],
                targets=[0]*4, wiring=[0, 1, 2, 3], x=[.8, .65, .8, .8]+[1.]*13+[5/6, 0., 1.],
                branches=[dict(hits=k, cost=cost, actions=[0]*k+[1]*(4-k))
                          for k, cost in enumerate((0, 32, 32, 24, 32))])


def read(rows, retry=False):
    raw = b"".join((json.dumps(row)+"\n").encode() for row in rows)
    with patch.object(train, "BLOCKS", 1), patch.object(train.subprocess, "check_output", return_value=raw):
        return train.training_data("fixture", retry=retry)


class TrainingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        cls.addClassCleanup(torch.set_rng_state, torch.get_rng_state())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def test_split_and_evidence_integrity(self):
        rows = [record(i) for i in range(17)]
        for change in (dict(world=(train.SEED << 32)+17), dict(world=16), dict(world=rows[15]["world"]),
                       dict(split="train"), dict(family="cycle"), dict(passed=True), dict(x=[.2]*19),
                       dict(x=[float("nan")]*20), dict(x=[1.5]*20)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                read(rows[:-1] + [dict(rows[-1], **change)])
        with self.assertRaisesRegex(ValueError, "incomplete"):
            read(rows[:-1])

    def test_multiple_causes_and_future_costs_are_targets_only(self):
        batches, audit = read([record(i) for i in range(17)])
        self.assertEqual(audit["worlds"], 17)
        self.assertEqual([len(batches[k][0]) for k in ("train", "validation", "calibration")], [11, 3, 2])
        x, masks, returns = batches["train"]
        torch.testing.assert_close(masks[:3], torch.tensor([[1., 1., 1., 1.], [0., 0., 0., 1.], [0., 1., 1., 0.]]))
        torch.testing.assert_close(returns[0], torch.tensor([0., .17, .42, .69, .92]))
        torch.testing.assert_close(x[:1], train.inputs([dict(record(6), x=record(1)["x"], branches=[])]))
        retry, retry_audit = read([record(i) for i in range(17)], retry=True)
        self.assertEqual(audit, retry_audit)
        rx, rm, rs = retry["train"]
        torch.testing.assert_close((rx, rm), (x, masks))
        torch.testing.assert_close(rs[0], torch.tensor([1., 1., .92, .92, 1.]))

    def test_recompute_interventions_and_device_verdicts(self):
        # Mask 7 is nonminimal even though its three immediate subsets all fail.
        row = dict(record(2), fixes=(1 << 1) | (1 << 7) | (1 << 8), minimal=[1, 8], causes=9)
        verify_source(row)
        verify_source(record(0))
        for change in (dict(fixes=row["fixes"] | 1), dict(minimal=[8]), dict(causes=8),
                       dict(initial=0), dict(target=False), dict(wiring=[0, 1, 1, 3])):
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify_source(dict(row, **change))
        for i, name, k, change in ((1, "branches", 4, dict(hits=3)), (1, "branches", 2, dict(cost=8)),
                                   (1, "retry", 3, dict(cost=0)), (1, "retry", 0, dict(actions=[1])),
                                   (0, "retry", 4, dict(actions=[1], hits=0))):
            bad = record(i)
            bad[name][k].update(change)
            with self.subTest(branch=name, index=k), self.assertRaises(ValueError):
                verify_source(bad)

    def test_separate_supervision_for_diagnosis_and_direct_response(self):
        batches, _ = read([record(i) for i in range(17)])
        x, y, scores = batches["train"]
        vx, vy, vscores = batches["validation"]
        for diagnostic in (True, False):
            model, meta = train.fit((x, y, scores), (vx, vy, vscores), 17, diagnostic)
            other = (x, y, 1-scores) if diagnostic else (x, 1-y, scores)
            again, _ = train.fit(other, (vx, vy, vscores), 17, diagnostic)
            torch.testing.assert_close(model.state_dict(), again.state_dict(), atol=0, rtol=0)
            loss = F.binary_cross_entropy_with_logits(model(vx), vy) if diagnostic else F.mse_loss(model(vx), vscores)
            self.assertAlmostEqual(meta["validation"], loss.item(), places=12)

    def test_response_uses_only_true_causes_and_unpenalized_intercept(self):
        y = train.labels([record(i) for i in (4, 4, 2, 2)])
        a, b = torch.tensor([[1., 0., .75, .5, .25], [0., 1., .75, .5, .25]])
        scores = torch.stack((a, a, b, b))
        coef, constant = train.policy((torch.zeros(4, 20), y, scores))
        self.assertEqual((coef, constant), train.policy((torch.ones(4, 20), y, scores)))
        self.assertEqual(constant, 2)
        # With two samples of each cause, unit ridge shrinks the centered slope by 2/3.
        slope = (a-b)/3
        zero = torch.zeros_like(a)
        torch.testing.assert_close(torch.tensor(coef["weight"]), torch.stack((slope, zero, zero, -slope), 1))
        torch.testing.assert_close(torch.tensor(coef["bias"]), (a+b)/2)

    def test_independent_brier_and_f1_calibration(self):
        # Four columns respectively require a sharper, softer, sharper and unchanged logit.
        logits = torch.tensor([[s, 1., .2*s, math.log(3)] for s in (1., 1., -1., -1.)])
        truth = torch.tensor([[1., 0., 1., 1.], [1., 0., 1., 1.], [0., 0., 0., 1.], [0., 1., 0., 0.]])
        temp, cutoff = train.calibrate(torch.nn.Identity(), (logits, truth, torch.zeros(4, 5)))
        self.assertEqual(temp, [.5, 3., .5, 1.])
        self.assertEqual(cutoff, [.15, .05, .45, .05])


if __name__ == "__main__":
    unittest.main()
