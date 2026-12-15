"""Hand-scored two-step paths, evidence sets and pre-purchase controls."""
from copy import deepcopy
import unittest
from unittest.mock import patch

import plan_evaluate as evaluate
import plan_replay as replay
from test_audit import failure


PRICES = [4, 12, 10]
MODEL = dict(reserve=.10, threshold=.75)


def fixture(world, path, first=.04, hits=5):
    row = failure()
    scores = []
    for mask, n in enumerate([1, 3, 2, 4, 4, hits, 1]):
        # In this world the correct commands for all five ticks are 2,1,0,0,3.
        actions = [2, 1, 0, 0, 3][:n] + [1, 0, 1, 1, 0][n:]
        row["branches"][mask] = dict(actions=actions, hits=n)
        posterior = [.2/14]*15
        posterior[mask] = .8
        scores.append(dict(posterior=posterior, trust=.50+.05*mask, gain=[0.]*3, legacy=[0.]*3))
    scores[0].update(gain=[first, .19, .17], legacy=[.01, .05, .12])
    scores[1]["gain"] = [.9, .10, .13]
    run = dict(prices=PRICES, decision=dict(path=path, cause=None), option=[.09, 0., 0.],
               unguarded=[0, 2], legacy=[2], myopic=[1] if path else [],
               frozen=[0, 1] if path[:1] == [0] else path)
    return dict(row, world=world, split="test", family="swap", scores=scores,
                runs=[run], free=[1], free_option=[0.]*3)


class PlanningEvaluationTests(unittest.TestCase):
    def test_initial_label_is_scored_before_reading_under_the_same_rule(self):
        row = fixture(30, [0, 2])
        row["runs"][0]["decision"]["cause"] = 6
        row["runs"][0]["cautious"] = dict(decision=dict(path=[], cause=None))
        self.assertEqual(evaluate.change(row, 0, [1., .5]),
                         dict(world=30, truth=4, before=1, after=6, paid=True))
        self.assertIsNone(evaluate.change(row, 0, [.5, .6])["before"])
        row["x"][0][3] = 0.
        row["scores"][0]["trust"] = 1.
        self.assertEqual(evaluate.change(row, 0, [1., .5], cautious=True),
                         dict(world=30, truth=4, before=None, after=None, paid=False))

    def test_two_stage_price_and_reserve_apply_at_the_right_time(self):
        row = fixture(1, [0, 2])
        option = row["runs"][0]["option"]

        def path(mode, prices=PRICES, bonus=option):
            return replay.path_for(row, MODEL, prices, bonus, mode)

        # Observation breaks even alone. The option makes it worth buying.
        # After that, a repeat is unavailable. Experiment nets .03, less
        # than the initial reserve .05 but sufficient at the second step.
        self.assertEqual(path("planned"), [0, 2])
        self.assertEqual(path("frozen"), [0, 1])
        self.assertEqual(path("myopic"), [1])
        self.assertEqual(path("legacy"), [2])
        self.assertEqual(path("planned", [4, 20, 20], [.05, 0., 0.]), [])
        self.assertEqual(path("unguarded", [4, 20, 20], [.05, 0., 0.]), [0])
        self.assertEqual(path("planned", bonus=[0., -1., 0.]), [1])
        self.assertEqual(path("planned", [4, 12, 13]), [0])

    @patch.object(replay, "QUOTES", dict(one=PRICES))
    def test_only_purchased_evidence_can_determine_the_final_label(self):
        row = fixture(1, [0, 2])
        run = row["runs"][0]
        run["decision"].update(evidence=[2, None, 0], cause=6)
        run["actions"] = row["branches"][5]["actions"]
        replay.verify_paths(row, MODEL)
        self.assertEqual(evaluate.reliability(row, 0),
                         dict(world=1, truth=4, prediction=6, confidence=.8, trust=.75, accepted=True))
        for change in (dict(evidence=[2, 0, 0]), dict(evidence=[None, None, 0]), dict(cause=2), dict(cause=None)):
            bad = deepcopy(row)
            bad["runs"][0]["decision"].update(change)
            with self.subTest(change=change), self.assertRaises(ValueError):
                replay.verify_paths(bad, MODEL)
        run["decision"]["cause"] = None
        row["scores"][5]["trust"] = .74
        replay.verify_paths(row, MODEL)
        self.assertFalse(evaluate.reliability(row, 0)["accepted"])
        run["actions"] = row["branches"][1]["actions"]
        with self.assertRaisesRegex(ValueError, "unmatched"):
            replay.verify_paths(row, MODEL)

    def test_control_rotation_preserves_order_of_entire_purchase(self):
        rows = [fixture(i, path) for i, path in enumerate(([2, 0], [], [1]))]
        for r in rows:
            r["runs"].insert(0, fixture(9, [0])["runs"][0])
        output = list(evaluate.controls(rows, 1))
        self.assertEqual([r["world"] for r in output], [0, 1, 2])
        for name, expected in (("learned", [[2, 0], [], [1]]), ("shuffled", [[1], [2, 0], []]),
                               ("once", [[2], [], [1]]), ("ignore_cost", [[1]]*3),
                               ("myopic", [[1], [], [1]]), ("cross_experiment", [[1, 2]]*3)):
            self.assertEqual([r["policies"][name] for r in output], expected)

    def test_unprofitable_first_attempts_include_stops_and_losses(self):
        rows = [fixture(1, [0, 2]), fixture(2, [0, 2], first=.01, hits=3),
                fixture(3, [0], first=.02), fixture(4, [0, 2], first=.041),
                fixture(5, []), fixture(6, [2]), fixture(7, []), fixture(8, [0], first=.01)]
        rows[5]["scores"][0]["gain"] = [.99, .99, .09]
        rows[6]["runs"][0].update(unguarded=[], decision=dict(path=[], cause=1))
        result = evaluate.opportunities(list(evaluate.controls(rows, 0)), 0)
        self.assertEqual(result["counts"], dict(different_first=6, changed_second=5, guard_stops=1,
                         stopped_unknown=1, observe_then_experiment=3, otherwise_unprofitable=5,
                         continued=2, started_observing=4, then_experimented=2))
        paired = result["paired_if_unprofitable"]
        # Worlds 1,2,3,6,8 entered on first-step information. Buying only once
        # matches three of them. World 2 spent .10 for zero further hits.
        net = (4.86+2.86+2.96+3.90+2.96)/5
        self.assertAlmostEqual(paired["once"]["net"]["delta"], (1.9-.1)/5)
        self.assertAlmostEqual(paired["stop"]["net"]["delta"], net-1.)
        self.assertAlmostEqual(paired["myopic"]["net"]["delta"], net-1.88)
        self.assertEqual(paired["once"]["harm_examples"], [2])
        examples = result["examples"]
        self.assertEqual({k: v["world"] for k, v in examples.items()},
                         dict(experiment_helped=1, experiment_hurt=2, opportunity=1, unknown=5))
        self.assertIsNone(examples["unknown"]["next_gain"])
        self.assertEqual(examples["opportunity"]["next_gain"], [.9, .10, .13])
        self.assertEqual(examples["opportunity"]["hits"], dict(stop=1, myopic=2, once=3, learned=5))
        no_group = list(evaluate.controls(rows[3:5], 0))
        self.assertIsNone(evaluate.opportunities(no_group, 0)["paired_if_unprofitable"])

    def test_expensive_experiment_can_gain_a_hit_and_still_hurt(self):
        row = fixture(1, [0, 2], hits=4)
        row["runs"][0]["prices"] = [4, 12, 120]
        row["scores"][1]["gain"][2] = 1.21
        result = evaluate.opportunities(list(evaluate.controls([row], 0)), 0)
        self.assertIn("experiment_hurt", result["examples"])
        self.assertAlmostEqual(result["paired_if_unprofitable"]["once"]["net"]["delta"], -.20)


class GuardComparisonTests(unittest.TestCase):
    @staticmethod
    def worlds():
        # First three offers are rejected. The fourth and sixth go ahead.
        # On the fifth world even the original planner declined to buy.
        rows = [fixture(1, [0, 2], hits=0), fixture(2, [0, 2], hits=1),
                fixture(3, [1]), fixture(4, [0, 2]), fixture(5, [], hits=3), fixture(6, [1])]
        rows[1]["scores"][0]["trust"] = .8
        for row, truth, planned, accepted in zip(rows, [6, 1, 3, 6, 1, 4], [6, 6, 3, 6, None, 3],
                                                  [None, 1, None, 6, None, None], strict=True):
            row["causes"] = truth
            run = row["runs"][0]
            run["decision"]["cause"] = planned
            path = [] if row["world"] <= 3 else run["decision"]["path"]
            run["cautious"] = dict(decision=dict(path=path, cause=accepted))
        return rows

    def test_screen_counts_cost_only_savings_missed_wins_and_ties(self):
        from guard_evaluate import compare

        rows = self.worlds()
        result = compare(rows, 0)
        self.assertEqual(result["screen"], dict(stopped=3, losses_avoided=2, wins_missed=1, ties=0))
        delta = result["paired"]["planned"]
        self.assertEqual(delta["improvement_examples"], [1, 2])
        self.assertEqual(delta["harm_examples"], [3])
        self.assertAlmostEqual(delta["net"]["delta"], (1.14+.14-.88)/6)
        # At a fee of one point the third world's extra hit just breaks even.
        rows[2]["runs"][0]["prices"] = [4, 100, 10]
        self.assertEqual(compare([rows[2]], 0)["screen"],
                         dict(stopped=1, losses_avoided=0, wins_missed=0, ties=1))

    def test_rotated_control_spends_the_screened_budget_on_different_worlds(self):
        import guard_evaluate

        report = guard_evaluate.compare(self.worlds(), 0)
        policies = report["policies"]
        self.assertAlmostEqual(policies["planned"]["cost"], .66/6)
        self.assertAlmostEqual(policies["once"]["cost"], .16/6)
        for name, hits in (("learned", 11), ("shuffled", 9)):
            self.assertAlmostEqual(policies[name]["cost"], .26/6)
            self.assertAlmostEqual(policies[name]["net"], (hits-.26)/6)
        with patch.object(guard_evaluate, "summarize", return_value=report):
            policies["shuffled"]["cost"] += .01
            with self.assertRaisesRegex(ValueError, "unequal spend"):
                guard_evaluate.compare(self.worlds(), 0)

    def test_rejection_and_accuracy_use_each_policy_evidence(self):
        from guard_evaluate import compare

        result = compare(self.worlds(), 0)
        for key, n, accuracy, forced, rejected_error in (("trust", 2, 1., 3/6, .75),
                                                         ("planned_trust", 5, 3/5, 4/6, 0.)):
            trust = result[key]
            self.assertEqual((trust["accepted"], trust["unknown"]), (n, 6-n))
            self.assertEqual(trust["accepted_accuracy"], accuracy)
            self.assertEqual(trust["forced_accuracy"], forced)
            self.assertEqual(trust["unknown_error_rate"], rejected_error)


if __name__ == "__main__":
    unittest.main()
