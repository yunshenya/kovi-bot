"""Score the whole sequence, including learning opportunities lost to an empty wallet."""
import numpy as np

from blind_data import CONDITIONS
from drift_metrics import draws
from realize_metrics import SELECTION, evidence, outcomes
from replay import mask
from sequence_data import NAMES
from tempo_metrics import paired_rates
from trust_metrics import budgets

FIELDS = SELECTION + ("missed_unaffordable", "paid_unrealized", "pair_required", "pair_unaffordable",
                      "pair_started", "pair_followed", "pair_success", "first_sufficient", "second_sufficient",
                      "both_needed", "second_also_success", "second_replaces_pair")


def classify(run, hits, branches, names=NAMES, extend=None):
    records, net, important = evidence(run, hits, branches, names)
    # Count required combinations before conditioning on the policy's wallet.
    # An episode can stay in this denominator even after the budget runs out.
    required = bool(important) and all(m.bit_count() == 2 for m in important)
    minimum = min((cost for cost, _ in important.values()), default=None)
    result = []
    for name, record in zip(names, records, strict=True):
        choice = run[name]
        cash, path = choice["before"], choice["path"]
        short = minimum is not None and cash < minimum
        end = mask(path)
        first = mask(path[:1])
        started = required and any(m & first and cost <= cash for m, (cost, _) in important.items())
        pair = len(path) == 2
        success = pair and end in important
        first_ok = pair and first in important
        second = mask(path[1:])
        second_ok = pair and second in important
        # A successful second channel on its own is only a hindsight substitute.
        # Whether the first receipt helped choose that channel needs a policy control.
        same = second_ok and branches[end]["actions"] == branches[second]["actions"]
        record += (short and not path, bool(important and path) and end not in important,
                   required, required and short, started, started and pair, success, first_ok, second_ok,
                   success and not (first_ok or second_ok), success and second_ok, same)
        if extend is not None:
            record += extend(path, run["prices"], required=required, short=short, started=started,
                             success=success, second_net=net[end]-net[first])
        result.append(record)
    return result, None


def midpoint(streams, weights, names=NAMES):
    """Balance after 90 devices, even when the next failure is much later."""
    last = [next((r for r in reversed(rows[:90]) if not r["passed"]), None) for rows in streams]
    result = {}
    for q, (key, (prices, limit)) in enumerate(CONDITIONS.items()):
        cash = np.array([[r["runs"][q][name]["after"] if r else limit for name in names] for r in last])
        counts = np.stack((cash, cash < min(prices)), axis=-1)
        rates = paired_rates(names, ("left_cents", "depleted"), counts, np.ones(len(last), int), weights)
        result[key] = dict(streams=len(last), **rates)
    return result


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    return dict(midpoint=midpoint(streams, weights),
                **budgets(streams, weights, NAMES, ("realize", "regret", "outlook", "adaptive")),
                **outcomes(streams, weights, names=NAMES, fields=FIELDS, score=classify, with_pricing=False))
