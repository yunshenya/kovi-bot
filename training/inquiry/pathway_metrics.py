"""Separate the stages where a necessary two-purchase route was lost."""
from drift_metrics import draws
from pathway_data import NAMES
from realize_metrics import outcomes
import sequence_metrics as sequence
from trust_metrics import budgets

FIELDS = sequence.FIELDS + ("pair_skipped", "pair_wrong_first", "pair_abandoned", "pair_wrong_second",
                            "pair_completed", "pair_paid", "second_cost", "unhelpful_second",
                            "unhelpful_second_cost")
ADDITIONAL = (("focused", "locked"),)


def stages(path, prices, *, required, short, started, success, second_net):
    # For a necessary pair, unaffordability takes precedence over the action.
    # The next five outcomes partition the remaining affordable cases.
    available = required and not short
    second = len(path) == 2
    cost = prices[path[1]] if second else 0
    # Use the actual first receipt as the alternative to paying for the second.
    unhelpful = second and second_net <= 0
    return (available and not path, available and bool(path) and not started,
            started and not second, started and second and not success, started and success,
            required and bool(path), cost, unhelpful, cost if unhelpful else 0)


def classify(run, hits, branches):
    return sequence.classify(run, hits, branches, NAMES, stages)


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    return dict(midpoint=sequence.midpoint(streams, weights, NAMES),
                **budgets(streams, weights, NAMES, ("sequence", "rare", "realize", "outlook", "adaptive"),
                          additional=ADDITIONAL),
                **outcomes(streams, weights, names=NAMES, fields=FIELDS, score=classify,
                           with_pricing=False, additional=ADDITIONAL))
