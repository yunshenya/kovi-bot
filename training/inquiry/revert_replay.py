"""Independent scalar replay of tentative decisions and both forms of spending."""
from hashlib import sha256
import json
import math
from pathlib import Path
import sys

from audit import check
from drift_replay import joined, weights
from lead_filter import valid_net
import pivot_filter as pf
import pivot_replay
from return_replay import compare
from revert_data import BLOCK, DEV, DYNAMIC, FIT, LIMIT, QUOTA, RECEIPTS, ROOT, TRAIN, population
import revert_filter as rf
import switch_replay
from tempo_filter import symbol
from tempo_replay import verify_head
import trust_replay


def validate_grid(model, grid, modes, rank):
    trials = iter(grid)

    def score(keep, limits):
        row = next(trials, None)
        check(row and row["keep"] == keep and row["open"] == limits, "wrong calibration sweep")
        summary = {k: row[k] for k in ("opens", "undone", "net", "weighted")}
        n = row["opens"]
        check(all(type(v) is int for v in summary.values()) and 0 <= row["undone"] <= n <= sum(modes)
              and abs(row["net"]) <= 4*n and abs(row["weighted"]-row["net"]) <= 4*n,
              "impossible calibration counts")
        return summary

    expected = rf.sweep(score, rank)
    check(expected == grid, "extra or missing trials")
    chosen = max(expected, key=rank)
    check(all(model[k] == chosen[k] for k in ("open", "keep")), "wrong retention thresholds")


def load(balanced=False):
    *parents, logs = pivot_replay.load()
    reviewer, review_log = pivot_replay.load_review(logs[-1]["model"])
    model, info = weights(ROOT, FIT)
    check(set(model) == {"format", "domain", "dataset", "source", "net", "open", "keep", "cutoffs"}
          and model["format"] == "yunxi-revert/1" and model["domain"] == "synthetic"
          and model["source"] == logs[-1]["model"] and valid_net(model["net"], 1)
          and info["splits"] == [TRAIN, DEV-TRAIN, sum(RECEIPTS.values())-DEV]
          and info["run"]["seed"] == 61, "invalid revert source")
    check(len(info["modes"]) == 3 and len(info["samples"]) == 2
          and all(type(n) is int and n >= 0 for n in info["modes"]+info["samples"])
          and all(0 < n <= size*315*4 for n, size in zip(info["samples"], info["splits"][:2], strict=True))
          and 0 < sum(info["modes"]) <= 315*info["splits"][2], "wrong window counts")
    cuts = model["cutoffs"]
    check(len(cuts) == BLOCK-1 and all(type(v) is float and math.isfinite(v) for v in cuts)
          and sorted(cuts) == cuts == info["cutoffs"], "wrong continuation values")
    validate_grid(model, info["grid"], info["modes"], rf.quality)
    if balanced:
        raw = (ROOT/"balance.json").read_bytes()
        alt = json.loads(raw)
        check(sha256(raw).hexdigest() == (ROOT/"balance.sha256").read_text().strip()
              and set(alt) == {"source", "open", "keep"} and alt["source"] == info["model"], "wrong plan")
        validate_grid(alt, json.loads((ROOT/"balance_fit.json").read_bytes()), info["modes"], rf.equal_quality)
        model = dict(model, open=alt["open"], keep=alt["keep"])
    return (*parents, reviewer, model), logs, review_log, info


def quota_rule(cutoffs):
    def select(row, name, score):
        if name not in row["available"]:
            return []
        position = row["ordinal"] % BLOCK
        if name == "early" or position == BLOCK-1 or score[2]+.5*score[5] >= cutoffs[-1-position]:
            return [2]
        return []
    return select


def forecasts(rows, base, previous, old, horizon, gate, revision, trust, pivot, reviewer, model):
    source = trust_replay.forecasts(rows, base, previous, old, horizon, gate, revision, trust)
    past_receipts, state = pf.initial(), None
    for i, (past, lead, belief, revised, trusted, seen, gap) in enumerate(source):
        r = rows[i]
        x = pf.inputs(past_receipts, trusted, revised, belief, lead)
        candidate = pf.predict(pivot, past_receipts, trusted, revised, belief, lead)
        review = pf.review(reviewer, x, trusted["p"], candidate["p"])
        result, state = rf.step(model, state, x, candidate["p"])
        actual = dict(seen.pop("revert"))
        check(actual.pop("event") == result.pop("event")
              and all(type(actual[k]) is int for k in ("target", "age", "mode")), "wrong trial transition")
        error = max(gap, compare(actual, result), compare(seen.pop("review"), review),
                    compare(seen.pop("pivot"), candidate))
        yield x, result, review, seen, past, error
        past_receipts = pf.advance(revision, past_receipts, symbol(r))


def verify_accounts(rows, old, horizon, policy, dynamic, quota, *, premium=None):
    names = dynamic+quota
    accounts = switch_replay.accounts_for(names)
    plans = dict.fromkeys(names, policy)
    failures, free = 0, set()
    for i, r in enumerate(rows):
        if r["passed"]:
            continue
        switch_replay.verify_wallets(r, i, accounts, r.pop("priors"), old, horizon,
                                     lambda name, *_: 100 if name in dynamic else 0, policies=plans,
                                     premium=premium)
        # The independent verifier counts purchases, without inferring the
        # current block from balances or reading any future failure count.
        if failures % BLOCK == 0:
            free = set(quota) if failures < LIMIT else set()
        r["ordinal"], r["available"] = failures, free.copy()
        for name in quota:
            path = r["runs"][0][name]["path"]
            check(all(run[name]["path"] == path for run in r["runs"]), "unequal quota paths")
            if path:
                check(name in free and path == [2], "invalid quota purchase")
                free.remove(name)
        failures += 1
        check(failures % BLOCK or not free, "unused complete quota block")


def verify_stream(rows, base, previous, old, horizon, gate, revision, trust, pivot, reviewer, model):
    source = forecasts(rows, base, previous, old, horizon, gate, revision, trust, pivot, reviewer, model)
    error = 0.
    for r, (x, result, review, seen, past, gap) in zip(rows, source, strict=True):
        error = max(error, gap, compare(seen, past))
        if not r["passed"]:
            p, hold, prior = result["p"], result["hold"], x[:3]
            r["priors"] = dict(revert=p, hold=hold, allocate=prior, review=review["p"],
                               quota=p, quota_hold=hold, quota_old=prior, early=prior)
    verify_accounts(rows, old, horizon, pivot["policy"], DYNAMIC, QUOTA)
    return error


def replay(exe, balanced):
    models, *_ = load(balanced)
    base, pivot, model = models[0], models[-3], models[-1]
    policy = pivot["policy"]
    heads = [joined(h) for h in policy["heads"]]
    layers = [(heads, [(name, policy, "horizon") for name in DYNAMIC])]
    quota = quota_rule(model["cutoffs"])
    streams, _ = population(exe, 53, 4, held=True, balanced=balanced)
    for rows in streams:
        verify_stream(rows, *models)
        switch_replay.replay_heads(rows, base, layers)
        for r in rows:
            if not r["passed"]:
                for name in QUOTA:
                    verify_head(r, name, base, joined(base["cause"]), heads, policy, "horizon", rule=quota)


if __name__ == "__main__":
    for other in (False, True):
        replay(Path(sys.argv[1]), other)
