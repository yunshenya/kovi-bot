"""Independently verify fitted choices and all Rust purchases from completed prefixes."""
from hashlib import sha256
from itertools import product
import json
import math
from pathlib import Path
import sys

from audit import check
from drift_replay import joined, weights
from horizon_data import DEMAND
from horizon_replay import validate_prices
from lead_filter import valid_net
from pivot_data import DEV, FIT, NAMES, NEW, RECEIPTS, RECHECK, REVIEW, ROOT, TRAIN, VALUE_TRAIN, population
import pivot_filter as pf
from return_replay import compare
import revise_filter
import switch_replay
from tempo_filter import symbol
import trust_filter
import trust_replay


def validate_gate(model, grid):
    for trial, pair in zip(grid, product(pf.THRESHOLDS, pf.TEMPERATURES), strict=True):
        views = trial["views"]
        check((trial["threshold"], trial["temperature"]) == pair and len(views) == 2
              and all(0 <= v["nll"] < math.inf and all(0 <= v[k] <= 1 for k in ("error", "opening", "switch"))
                      for v in views)
              and trial["score"] == pf.combine(views), "invalid correction trial")
    selected = min(grid, key=lambda r: r["score"])
    check(all(model[k] == selected[k] for k in ("threshold", "temperature")), "wrong correction parameters")


def load():
    *parents, logs = trust_replay.load()
    model, info = weights(ROOT, FIT)
    check(model["format"] == "yunxi-pivot/1" and model["domain"] == "synthetic"
          and model["source"] == logs[-1]["model"] and valid_net(model["net"], 4)
          and info["training"] == TRAIN and info["validation"] == DEV-TRAIN
          and info["calibration"] == sum(RECEIPTS.values())-DEV and info["demand"] == DEMAND
          and info["value_training"] == VALUE_TRAIN, "wrong pivot lineage")
    validate_gate(model, info["gate"])
    policy = model["policy"]
    check(set(policy) == {"heads", "costly", "standard"} and len(policy["heads"]) == 3
          and [r["seed"] for r in info["runs"]] == [17, 43, 97], "incorrect action ensemble")
    for head in policy["heads"]:
        check(valid_net({k: head[k] for k in ("hidden", "output")}, 9) and len(head["history"]) == 32
              and all(len(row) == 8 and all(type(v) is float and math.isfinite(v) for v in row)
                      for row in head["history"]), "invalid action weights")
    validate_prices(policy, info["pricing"], late_bonus=50)
    return *parents, model, (*logs, info)


def load_review(source):
    raw = (ROOT/"review.json").read_bytes()
    model = json.loads(raw)
    info = json.loads((ROOT/"review_fit.json").read_bytes())
    digest = sha256("".join(a["sha256"] for a in info["audit"]).encode()).hexdigest()
    check(sha256(raw).hexdigest() == info["model"] == (ROOT/"review.sha256").read_text().strip()
          and model["format"] == "yunxi-pivot-review/1" and model["domain"] == "synthetic"
          and model["dataset"] == digest and model["source"] == source and valid_net(model["net"], 1)
          and [(a["seed"], a["streams"]) for a in info["audit"]] == list(REVIEW.items())
          and info["splits"] == [TRAIN, DEV-TRAIN, sum(REVIEW.values())-DEV], "wrong review lineage")
    counts = info["disagreements"]
    check(len(counts) == 3 and all(type(n) is int and 0 < n <= size*315
                                  for n, size in zip(counts, info["splits"], strict=True)), "invalid split counts")
    last = counts[-1]
    for trial, margin in zip(info["grid"], pf.MARGINS, strict=True):
        n, gain = trial["accepted"], trial["gain"]
        check(trial["threshold"] == margin and type(n) is int and type(gain) is int
              and abs(gain) <= n <= last, "invalid gain trial")
        last = n
    check(model["threshold"] == pf.choose_margin(info["grid"]), "wrong gain threshold")
    return model, info


def controls(horizon, policy, names=NAMES):
    for net, selected in ((policy, True), (horizon, False)):
        yield net, [(n, net, "horizon") for n in names if (n in NEW) == selected]


def verify_stream(rows, base, previous, old, horizon, gate, revision, trust, model, review=None):
    names = NAMES if review is None else RECHECK
    accounts = switch_replay.accounts_for(names)
    policies = {n: net for net, arms in controls(horizon, model["policy"], names) for n, _, _ in arms}
    source = trust_replay.forecasts(rows, base, previous, old, horizon, gate, revision, trust)
    state, error = pf.initial(), 0.
    for i, (past, lead, belief, revised, trusted, seen, gap) in enumerate(source):
        r = rows[i]
        output = pf.predict(model, state, trusted, revised, belief, lead)
        if review is not None:
            x = pf.inputs(state, trusted, revised, belief, lead)
            choice = pf.review(review, x, trusted["p"], output["p"])
            error = max(error, compare(seen.pop("review"), choice))
        error = max(error, gap, compare(seen.pop("pivot"), output), compare(seen, past))
        state = pf.advance(revision, state, symbol(r))
        if r["passed"]:
            continue
        p, q = output["p"], trusted["p"]
        values = dict(pivot=p, correct=p, allocate=q, belief=q, fast=output["fast"],
                      trust=q, revise=revised["p"])
        if review is None:
            values["flat"] = p
        else:
            values["review"] = choice["p"]

        def multiplier(name, prices, limit, cash):
            if name == "trust":
                return trust_filter.percent(trust, prices, limit, cash, 179-i)
            if name == "revise":
                return revise_filter.percent(revision, revised["p"], prices)
            return 100

        switch_replay.verify_wallets(r, i, accounts, values, old, horizon, multiplier, policies=policies)
    return error


def replay(exe, models, review=None):
    names = NAMES if review is None else RECHECK
    layers = [([joined(h) for h in net["heads"]], arms)
              for net, arms in controls(models[3], models[-1]["policy"], names)]
    streams, _ = population(exe, 53, 4, held=True, recheck=review is not None)
    for rows in streams:
        verify_stream(rows, *models, review)
        switch_replay.replay_heads(rows, models[0], layers)


if __name__ == "__main__":
    *models, logs = load()
    replay(Path(sys.argv[1]), models)
    chooser, _ = load_review(logs[-1]["model"])
    replay(Path(sys.argv[1]), models, chooser)
