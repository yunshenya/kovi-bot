"""Score necessary pairs and pairs strictly beating every single test and stopping."""
from itertools import combinations

from drift_metrics import draws
from horizon_metrics import ratio
from orient_data import NAMES
import pathway_metrics as pathway
from realize_metrics import outcomes, selection
from replay import mask
import sequence_metrics as sequence
from trust_metrics import budgets, paired

FIELDS = pathway.FIELDS + ("rare_offered", "rare_affordable", "rare_realized",
                           "rare_missed", "rare_missed_affordable")
ADDITIONAL = (("selective", "flipped"),)


def classify(run, hits, branches, names=NAMES):
    records, _ = sequence.classify(run, hits, branches, names, pathway.stages)
    # The benchmark and opportunity set are independent of the account.
    # Several profitable pairs on one device still offer just one opportunity.
    prices = run["prices"]
    best = max(100*sum(hits[m])-cost for m, cost in zip((0, 1, 2, 4), (0, *prices), strict=True))
    pairs = {}
    for i, j in combinations(range(3), 2):
        end = (1 << i) | (1 << j)
        cost = prices[i]+prices[j]
        if 100*sum(hits[end])-cost > best:
            pairs[end] = cost
    minimum = min(pairs.values(), default=None)
    result = []
    for name, record in zip(names, records, strict=True):
        choice = run[name]
        affordable = minimum is not None and minimum <= choice["before"]
        realized = mask(choice["path"]) in pairs
        result.append(record + (bool(pairs), affordable, realized, bool(pairs) and not realized,
                                affordable and not realized))
    return result, None


def conversion(data, sizes, batch, names, fields):
    report = selection(data, sizes, batch, names, fields)
    # Include depleted wallets. Each resample has its own opportunity count.
    # Leave the interval undefined if even one sample lacks a denominator.
    for key, offered, realized in (("pair_conversion", "pair_required", "pair_completed"),
                                   ("rare_conversion", "rare_offered", "rare_realized")):
        count = batch @ data[:, 0, fields.index(offered)]
        rates = ratio(batch @ data[:, :, fields.index(realized)], count[:, None])
        for j, name in enumerate(names):
            report["policies"][name][key] = float(rates[0, j]) if count[0] else None
            if j:
                report["paired"][name][key] = paired(rates[:, 0]-rates[:, j])
    return report


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    return dict(midpoint=sequence.midpoint(streams, weights, NAMES),
                **budgets(streams, weights, NAMES, ("pathway", "sequence"), additional=ADDITIONAL),
                **outcomes(streams, weights, names=NAMES, fields=FIELDS, score=classify,
                           with_pricing=False, select=conversion, additional=ADDITIONAL))
