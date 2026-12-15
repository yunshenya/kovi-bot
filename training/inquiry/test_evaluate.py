"""Hand checks for cost and comparison arms of the active inquiry experiment."""
from copy import deepcopy
import unittest
from unittest.mock import patch

import evaluate
from test_audit import failure


def fixture(path):
    run = dict(decision=dict(path=path, cause=None), blind=[0], frozen=[1])
    return dict(failure(), world=1, family="swap", runs=[run], free=[1, 0])


class EvaluationTests(unittest.TestCase):
    def test_fixed_selection_charges_the_train_population(self):
        # Ten worlds. The sixth mask adds one hit over the second mask.
        meta = dict(train_hits=[25, 25, 34, 34, 28, 28, 35], audit=[{}, dict(failures=dict(train=10))])
        self.assertEqual(evaluate.fixed(meta, [4, 12, 12]), [1])
        self.assertEqual(evaluate.fixed(meta, [4, 12, 5]), [1, 2])
        self.assertEqual(evaluate.fixed(meta, [4, 95, 55]), [])

    def test_rotated_sequences_keep_the_entire_purchase(self):
        paths = [[1, 2], [], [0]]
        rows = [fixture(p) for p in paths]
        output = evaluate.policies(rows, 0, [3, 5, 7], [1])
        for k, expected in (("learned", paths), ("shuffled", [[0], [1, 2], []]),
                            ("once", [[1], [], [0]]), ("ignore_cost", [[1, 0]]*3)):
            self.assertEqual([r["policies"][k] for r in output], expected)

    @patch.object(evaluate, "verify_paths")
    @patch.object(evaluate, "population")
    def test_original_controller_must_face_identical_outcomes(self, pop, verify):
        old = fixture([1, 2])
        pop.return_value = ({"test": [old]}, {})
        new = fixture([0])
        evaluate.baseline_paths("fixture", 31, {"test": [new]})
        verify.assert_called_once()
        self.assertEqual(new["runs"][0]["original"], [1, 2])
        bad = deepcopy(new)
        bad["branches"][6]["actions"][3] = 0
        with self.assertRaisesRegex(ValueError, "unpaired"):
            evaluate.baseline_paths("fixture", 31, {"test": [bad]})


if __name__ == "__main__":
    unittest.main()
