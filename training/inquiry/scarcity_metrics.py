"""Price histories, paid probes and forgone opportunities in the same worlds."""
import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
from horizon_metrics import ratio
from metrics import verify_outcomes
from revert_data import BLOCK, LIMIT
from revert_metrics import fixed
from scarcity_data import DYNAMIC, QUOTA, state
from tempo_metrics import MISSES, minimum_price
from trust_metrics import budgets, paired

SLOT_MISSES = (*MISSES, "missed_slot")


def fixed_outcomes(streams):
    """Use the same seven-branch yardstick as the unconstrained policies.

    Also count the narrower opportunity to buy a valuable repeat while a
    slot is open. Neither spending the slot nor exhausting cash erases a
    missed_any event. Every rate uses all failures in the selected window.
    """
    report = fixed(streams, names=QUOTA)
    ids = np.array([s[0]["stream"] for s in streams])
    counts = np.zeros((2, len(streams), len(CONDITIONS), len(QUOTA), len(SLOT_MISSES)), int)
    failures = np.zeros((2, len(streams)), int)
    for i, rows in enumerate(streams):
        for ordinal, row in enumerate(r for r in rows if not r["passed"]):
            half = int(row["tick"] >= 90)
            failures[half, i] += 1
            hits = verify_outcomes(row)
            for q, (run, (prices, limit)) in enumerate(zip(row["runs"], CONDITIONS.values(), strict=True)):
                cost = minimum_price(hits, prices)
                if cost is None:
                    continue
                repeat = (hits[4][1]-hits[0][1] >= 2 and 100*(sum(hits[4])-sum(hits[0])) > prices[2])
                # fixed() already verified the ledger and the one-per-block rule.
                # The slot is open iff all previous purchases were in earlier blocks.
                opening = limit-ordinal//BLOCK*prices[2]
                for j, name in enumerate(QUOTA):
                    c = run[name]
                    if not c["path"]:
                        slot = repeat and ordinal < LIMIT and c["before"] == opening
                        counts[half, i, q, j] += (c["before"] >= cost, 1, slot)

    for key, selected in (("groups", np.ones(len(ids), bool)),
                          ("complete_groups", failures.sum(0) >= LIMIT),
                          ("matched_groups", ~np.isin(ids, report["unequal_streams"]))):
        if report[key] is None:
            continue
        batch = np.vstack((np.ones(selected.sum(), int), draws(ids[selected])))
        for phase, data, den in (("all", counts.sum(0), failures.sum(0)),
                                 ("first", counts[0], failures[0]), ("late", counts[1], failures[1])):
            group = report[key][phase]
            if group is None:
                continue
            n = batch @ den[selected]
            for q, quote in enumerate(CONDITIONS):
                summary = group[quote]
                check(n[0] == summary["failures"], "different fixed denominators")
                for k, metric in enumerate(SLOT_MISSES):
                    total = batch @ data[selected, q, :, k]
                    for j, name in enumerate(QUOTA):
                        policy = summary["policies"][name]
                        policy[metric] = float(total[0, j]/n[0])
                        policy[metric+"_count"] = int(total[0, j])
                        if j:
                            summary["paired"][name][metric] = paired(ratio(total[:, 0]-total[:, j], n))
    return report


def pricing(streams):
    """Descriptive splits conditional on the shared forecast before each device.

    Premium is a percentage of the posted price. Spend reflects actual cash
    debits only. Compare pooled and adaptive paths at identical opening cash
    separately since earlier decisions can change later balances.
    """
    counts = np.zeros((2, 2, len(CONDITIONS), len(DYNAMIC), 6), int)
    same = np.zeros((2, 2, len(CONDITIONS), 3), int)
    for rows in streams:
        for r in rows:
            if r["passed"]:
                continue
            snap = r["snapshot"]
            uncertain = int(state(snap["joint"]["p"], snap["horizon"]["mode"]) >= 3)
            half = int(r["tick"] >= 90)
            for q, run in enumerate(r["runs"]):
                a, b = run["adaptive"], run["pooled"]
                if a["before"] == b["before"]:
                    same[half, uncertain, q] += (1, a["premium"] != b["premium"], a["path"] != b["path"])
                for j, name in enumerate(DYNAMIC):
                    c = run[name]
                    premium = c["premium"]
                    can_buy = c["before"] >= min(run["prices"])
                    charge = c["before"]-c["after"]
                    counts[half, uncertain, q, j] += (1, premium, can_buy, premium*can_buy,
                                                       charge, len(c["path"]))

    def describe(totals, equal):
        n = int(totals[0, 0])
        if not n:
            return None
        policies = {}
        for name, (_, rate, able, offered, cents, probes) in zip(DYNAMIC, totals.tolist(), strict=True):
            policies[name] = dict(mean_premium=rate/n, affordable=able,
                                  affordable_premium=offered/able if able else None,
                                  probes=probes, spend=cents/100)
        aligned, repriced, changed = equal.tolist()
        return dict(failures=n, policies=policies,
                    pooled_same_cash=dict(failures=aligned, different_premium=repriced, different_path=changed))

    return {phase: {group: {quote: describe(data[i, q], equal[i, q]) for q, quote in enumerate(CONDITIONS)}
                    for i, group in enumerate(("confident", "uncertain"))}
            for phase, data, equal in (("all", counts.sum(0), same.sum(0)),
                                       ("first", counts[0], same[0]), ("late", counts[1], same[1]))}


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    return dict(fixed=fixed_outcomes(streams), pricing=pricing(streams),
                **budgets(streams, weights, DYNAMIC, ("pooled", "flat")))
