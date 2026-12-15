"""Hand-calculated supervision and policy calibration without a simulator or model file."""
import math
import unittest

import torch

import train


def row(causes=1):
    x = [[float(mask >> j & 1) for j in range(3)] + [0.]*29 for mask in range(7)]
    return dict(x=x, causes=causes, branches=[dict(hits=n) for n in [2, 1, 4, 5, 0, 3, 1]])


def calibration(steps, correct, confidence):
    record = row(1 if correct else 2)
    for mask, x in enumerate(record["x"]):
        x[3:6] = [.04, .12, .10]  # Equal to the quote. Stop on a tie.
        if mask == 0 and steps:
            x[3:6] = [.13, .19, 0.]  # Observation wins only after charging for each probe.
        if mask == 1 and steps == 2:
            x[3:6] = [.80, .20, .21]  # Observation is unavailable. Buy an experiment.
        # Unchosen sets favor class 3. Only the final set favors class 1.
        index = 17 if mask == (0, 1, 5)[steps] else 19
        x[index] = 2*math.log(14*confidence/(1-confidence))/10
    return record


class InquiryTrainingTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def test_seven_evidence_sets_share_one_class_per_world(self):
        x, labels = train.diagnosis([row(1), row(6), row(15)])
        self.assertEqual(x.shape, (21, 32))
        masks = x[:, :3] @ torch.tensor([1., 2., 4.])
        self.assertEqual(masks.tolist(), list(range(7))*3)
        self.assertEqual(labels.tolist(), [0]*7 + [5]*7 + [14]*7)
        logits = torch.zeros(21, 15)
        logits[:, 0] = math.log(14)
        self.assertAlmostEqual(train.loss(lambda _: logits, x, labels).item(), (math.log(2)+2*math.log(28))/3)

    def test_incremental_returns_compare_adjacent_sets(self):
        x, rewards = train.gains([row()], lambda a: a[..., 17:], 1.)
        self.assertEqual(x[:, :3].tolist(), [[0, 0, 0], [1, 0, 0], [0, 1, 0], [0, 0, 1]])
        self.assertEqual(rewards.tolist(), [[-1, 2, -2], [0, 4, 2], [1, 0, -3], [3, 1, 0]])

    def test_gain_features_use_frozen_posterior_without_labels_or_outcomes(self):
        a, b = row(1), row(15)
        b["branches"][2]["hits"] = 0
        for sample in (a, b):
            for x in sample["x"]:
                x[16], x[30] = .25, 1.
        weight = torch.tensor(2*math.log(14), requires_grad=True)
        features, rewards = train.gains([a, b], lambda x: weight*x[..., 17:], 2.)
        self.assertFalse(features.requires_grad)
        self.assertFalse(torch.equal(rewards[:4], rewards[4:]))
        torch.testing.assert_close(features[:4], features[4:])
        torch.testing.assert_close(features[:, 16], torch.full((8,), .25))
        expected = torch.full((8, 15), 1/28)
        expected[:, 13] = .5
        torch.testing.assert_close(features[:, 17:], expected)

    def test_unavailable_probes_have_no_gradient_or_loss_weight(self):
        x = torch.tensor([[0., 0., 0.], [0., 1., 0.]])
        errors = torch.tensor([[1., 2., 3.], [-4., 99., 5.]], requires_grad=True)
        loss = train.loss(lambda _: errors, x, torch.zeros_like(errors))
        self.assertEqual(loss.item(), 11.)
        loss.backward()
        torch.testing.assert_close(errors.grad, torch.tensor([[.4, .8, 1.2], [-1.6, 0., 2.]]))

    def test_temperature_matches_known_class_frequency(self):
        # One true class 1 out of two requires mass .5 among 15 hypotheses.
        def logits(x):
            scores = torch.zeros(len(x), 15)
            scores[:, 0] = 2*math.log(14)
            return scores

        self.assertEqual(train.temperature_for(logits, [row(1), row(2)]), 2.)

    def test_abstention_uses_one_final_chosen_set_per_world(self):
        def cause(x):
            return 10*x[..., 17:]

        def gain(x):
            return x[..., 3:6]

        rows = ([calibration(0, True, .81)]*20 + [calibration(1, True, .81)]*20
                + [calibration(2, True, .81)]*40 + [calibration(2, False, .81)]*20
                + [calibration(2, False, .623)]*20)
        # Raising the cutoff to .63 excludes 20 errors. The remaining 100 reach exactly 80%.
        self.assertEqual(train.abstention(cause, gain, 2., rows),
                         (.63, dict(accepted=100, correct=80, worlds=120)))
        self.assertEqual(train.abstention(cause, gain, 2., rows[:80]),
                         (1., dict(accepted=0, correct=0, worlds=80)))


if __name__ == "__main__":
    unittest.main()
