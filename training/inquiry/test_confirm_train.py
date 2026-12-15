"""Hand-scored weak runs, suspension, archive validity and configuration binding."""
from hashlib import sha256
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import torch

import confirm_train as train
from train import Head, export


def encounter(weights, target=0):
    # The old visit predicts class zero, while fresh predicts class one.
    rows = [dict(from_id=1-target, to_id=target, mix=1.) for _ in weights]
    p = torch.tensor([[0., 1., 0.]]*len(rows))
    x = torch.logit(torch.tensor(weights))[:, None].expand(-1, 13)
    return rows, x, p, torch.tensor([1., 0., 0.])


class ConfirmTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(torch.set_num_threads, torch.get_num_threads())
        cls.addClassCleanup(torch.set_default_dtype, torch.get_default_dtype())
        torch.set_num_threads(1)
        torch.set_default_dtype(torch.float64)

    def test_suspension_recovers_at_boundary_but_confirmed_deletion_persists(self):
        gate = torch.tensor([.2, .45, .1, .2, .6, .1, .2, .3, .8])[:, None]
        alpha, live = train.confirm(gate)
        self.assertEqual(alpha[:, 0].tolist(), [0., .45, 0., 0., 0., 0., 0., 0., 0.])
        self.assertEqual(alpha[:, 1].tolist(), [0., .45, 0., 0., .6, 0., 0., 0., 0.])
        self.assertEqual(alpha[:, 2].tolist(), [0., .45, 0., 0., .6, 0., 0., 0., .8])
        self.assertEqual(live.tolist(), [False]*2+[True]*9)
        self.assertEqual(train.confirm(torch.zeros(11, 1))[1].tolist(), [False]*10+[True])

    @patch.object(train, "encoded")
    def test_brier_per_device_and_final_errors_per_return(self, encoded):
        valid = encounter([.25, .25, .5])
        stale = encounter([.25, .25, .25, .5], 1)
        stale[0][0]["mix"] = .25
        encoded.return_value = [(*valid[:3], None), valid, stale]
        selected, grid = train.calibrate([], None, lambda x: x[:, :1])
        self.assertEqual((selected, list(grid)), (3, list(range(2, 13))))
        # The stale visit starts with a .75/.25 target, contributing 1.125
        # squared error. The last .5 gate can restore only an unexpired entry.
        for n, total, wrong in [(2, 7.125, .5), (3, 5.625, 0.), (4, 6.125, .5)]:
            self.assertAlmostEqual(grid[n]["brier"], total/7)
            self.assertEqual(grid[n]["wrong"], wrong)
            self.assertAlmostEqual(grid[n]["loss"], total/7+.10*wrong)

    @patch.object(train, "encoded")
    def test_endpoint_penalty_can_outweigh_brier_with_ties_favoring_shorter_waits(self, encoded):
        visit = encounter([.25, .5, .25, .25, .5, .25])
        for r in visit[0][:-1]:
            r["mix"] = 0.
        encoded.return_value = [visit]
        selected, grid = train.calibrate([], None, lambda x: x[:, :1])
        self.assertLess(grid[2]["brier"], grid[3]["brier"])
        self.assertEqual(grid[2]["wrong"], 1.)
        self.assertEqual(grid[3], grid[12])
        self.assertEqual(selected, 3)

    @patch.object(train, "population")
    @patch.object(train, "weights")
    def test_frozen_source_and_new_receipt_digest_bind_the_configuration(self, weights, population):
        fresh, gate = Head(3, 13, 24), Head(1, 19, 24)
        with torch.no_grad():
            for net in (fresh, gate):
                for p in net.parameters():
                    p.zero_()
        observer = dict(fresh=export(fresh), gate=export(gate), drop=.45)
        weights.return_value = dict(observer=observer), dict(model="a"*64)
        rows = [dict(site=s, expected=1, emitted=0, passed=True, from_id=0, to_id=0, mix=1.)
                for s in (1, 0, 1)]
        audit = dict(seed=30127, streams=256, sha256="b"*64)
        population.return_value = [rows], audit
        with TemporaryDirectory() as path:
            dest = Path(path)/"fit"
            train.fit("fixture", dest)
            weights.assert_called_once_with(train.ROOT, train.FIT)
            population.assert_called_once_with("fixture", 30127, 256)
            raw = (dest/"confirm.json").read_bytes()
            self.assertEqual(json.loads(raw), dict(format="yunxi-confirm/1", model="a"*64, dataset="b"*64,
                                                   patience=2))
            digest = sha256(raw).hexdigest()
            self.assertEqual((dest/"confirm.sha256").read_text().strip(), digest)
            report = json.loads((dest/"confirm_fit.json").read_bytes())
            self.assertEqual((report["model"], report["audit"], report["source"]), (digest, audit, "a"*64))
            observer["drop"] = .46
            with self.assertRaisesRegex(ValueError, "threshold"):
                train.fit("fixture", dest/"other")


if __name__ == "__main__":
    unittest.main()
