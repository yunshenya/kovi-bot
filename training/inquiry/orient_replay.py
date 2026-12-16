"""Replay the ordered bids from paid evidence and check all sixteen wallets without Torch."""
from hashlib import sha256
import json
from math import exp, isfinite
from pathlib import Path
import sys

from audit import best, check
from drift_replay import joined, weights
from orient_data import (EAGER, FIT, GRID, NAMES, OPEN, OPEN_DEV, ORDERS, PARAMS, PRIORITY_WEIGHT,
                         QUANTILE, REFERENCE, REVERSE, ROOT, WEIGHT, population)
import outlook_replay as earlier
import pathway_replay as prior
from regret_data import extra
from replay import forward
from scarcity_replay import valid_head
import sequence_replay as sequence
from tempo_replay import history, schedule, verify_head

SPECIAL = NAMES[-2:]
CURRENT = NAMES[:8]+SPECIAL
PREVIOUS = ("pathway", "focused")


def validate_heads(heads, width, runs):
    check(len(heads) == 3 and all(valid_head(h, width, history=17) for h in heads)
          and [r["seed"] for r in runs] == [17, 43, 97]
          and all(1 <= r["epoch"] <= r["epochs"] <= 48 and isfinite(r["validation"]) for r in runs),
          "invalid ordered networks")


def validate(model, info, parent):
    check(set(model) == {"format", "domain", "dataset", "source", "after", "root", "standard", "costly"}
          and model["format"] == "yunxi-orient/1" and model["domain"] == "synthetic"
          and model["source"] == parent and info["weight"] == WEIGHT and info["reference"] == REFERENCE,
          "invalid ordered policy")
    for name, width in (("root", 21), ("after", 12)):
        validate_heads(model[name], width, info["runs"][name])
    for key in ("costly", "standard"):
        trials = info["trials"][key]
        check([r["params"] for r in trials] == [dict(zip(PARAMS, p, strict=True)) for p in GRID],
              "wrong order grid")
        for trial in trials:
            check(set(trial["cases"]) == ({"standard"} if key == "standard" else {"costly", "larger"}),
                  "wrong order conditions")
            total = 0
            for q, halves in trial["cases"].items():
                check(len(halves) == 2 and halves[1]["early_exhausted"] == 0 and all(
                    set(h) == {"net", "future", "spent", "unrealized", "unhelpful", "pair_realized", "rare",
                               "early_exhausted"}
                    and all(type(n) is int and (n >= 0 or k in ("net", "future")) for k, n in h.items())
                    for h in halves), "invalid order scores")
                a, b = (h["net"]+50*h["future"]-25*h["unrealized"]-25*h["unhelpful"]
                        +300*h["pair_realized"]+100*h["rare"]-100*h["early_exhausted"] for h in halves)
                total += (2 if q == "costly" else 1)*(a+b+min(a, b))
            check(total == trial["score"], "wrong ordering objective")
        check(max(trials, key=lambda t: t["score"])["params"] == model[key], "wrong selected order parameters")


def priority_weights(parent):
    raw = (ROOT/"priority.json").read_bytes()
    model = json.loads(raw)
    meta = json.loads((ROOT/"priority_fit.json").read_text())
    digest = sha256("".join(a["sha256"] for a in meta["audit"]).encode()).hexdigest()
    check(set(model) == {"format", "domain", "source", "dataset", "heads", "standard", "costly"}
          and model["format"] == "yunxi-orient-priority/1" and model["domain"] == "synthetic"
          and model["source"] == parent["model"] and model["dataset"] == digest
          and sha256(raw).hexdigest() == meta["model"] == (ROOT/"priority.sha256").read_text().strip()
          and meta["audit"] == [r for r in parent["audit"] if r["seed"] in (*OPEN, *OPEN_DEV)]
          and meta["weight"] == PRIORITY_WEIGHT and meta["quantile"] == QUANTILE
          and all(isfinite(model[k]) for k in ("costly", "standard")), "wrong ordered priority evidence")
    validate_heads(model["heads"], 6, meta["runs"])
    return model, meta


def load():
    previous = prior.load()
    model, info = weights(ROOT, FIT)
    validate(model, info, previous[1]["model"])
    priority, record = priority_weights(info)
    return model, info, priority, record, previous


def verify_stream(rows, model, previous):
    pathway, _, parents, *_ = previous
    models, joint, scarcity, outlook = parents[:4]
    override = dict.fromkeys(CURRENT, lambda *args: prior.premium(model, scarcity, *args))
    override.update(dict.fromkeys(PREVIOUS, lambda *args: prior.premium(pathway, scarcity, *args)))
    override.update(dict.fromkeys(("sequence", "rare"), lambda *args: sequence.premium(parents[6], scarcity, *args)))
    return earlier.verify_stream(rows, models, joint, scarcity, outlook, names=NAMES, override=override)


def value(logit, gain):
    return max(0., min(5., gain))/(1+WEIGHT*exp(-logit))


def follow_bid(y, j, boost):
    return y[j]+.25*y[j+3]+boost*value(y[j+6], y[j+9])


def priority_order(logits, threshold, prices, cash):
    # Score first, check affordability second. There is no lower-ranked substitute.
    k = best(logits)
    i, j = ORDERS[k]
    return (i, j) if logits[k] >= threshold and prices[i]+prices[j] <= cash else None


def opening(y, prices, cash, name, curve, boost):
    direct = [y[i]+.25*y[i+3]-curve["penalty"]/100*(1-min(1., max(0., y[i+6]))) for i in range(3)]
    if name in ("single", "myopic", "no_rare"):
        return direct
    rare = [value(y[k+9], y[k+15]) for k in range(6)]
    bonus = [0.]*3
    for k, (i, j) in enumerate(ORDERS):
        if prices[i]+prices[j] > cash:
            continue
        forward_gain, backward = rare[k], rare[REVERSE[k]]
        if name == "reverse":
            forward_gain = backward
        elif name == "symmetric":
            forward_gain = .5*(forward_gain+backward)
        bonus[i] = max(bonus[i], forward_gain)
    return [direct[i]+boost*bonus[i] for i in range(3)]


def route(model, priority, scarcity, r, prices, cash, name, y, child, logits, blind):
    curve = schedule(model, prices)
    boost = EAGER if name == "eager" else 0 if name == "no_rare" else curve["boost"]
    winner = priority_order(logits, schedule(priority, prices), prices, cash) if name in SPECIAL else None

    def select(bids, balance, exclude):
        rate = 0 if winner else prior.premium(model, scarcity, r, name, prices, balance)
        high, choice = 0., None
        for j, cost in enumerate(prices):
            net = bids[j]-cost/100*(1+rate/100)
            if cost <= balance and j != exclude and net > high+1e-12:
                high, choice = net, j
        return choice

    if winner:
        first = winner[1 if name == "flipped" else 0]
    else:
        first = select(opening(y, prices, cash, name, curve, boost), cash, None)
    if first is None:
        return []
    if name == "single":
        return [first]
    bids = blind[first] if name == "blind" else [
        follow_bid(child[first], j, REFERENCE if winner else boost) for j in range(3)]
    second = select(bids, cash-prices[first], first)
    return [first] if second is None else [first, second]


def scalar(r, model, heads, observer, priority):
    h = extra(r["context"])
    empty = r["x"][0]+history(r, "outlook", "horizon")+h

    def ensemble(nets, x):
        return [sum(group)/len(nets) for group in zip(*(forward(n, x) for n in nets), strict=True)]

    result = {}
    for key in ("standard", "costly"):
        flag = [float(key == "costly")]
        prob, now, future = earlier.scalar(r, heads["after"], observer, extra=h+flag)
        boost = model[key]["boost"]
        blind = [[sum(p*follow_bid(y, j, boost) for p, y in zip(weights, values, strict=True))
                  for j in range(3)] for weights, values in zip(prob, future, strict=True)]
        result[key] = (ensemble(heads["root"], empty+flag), now[1:], ensemble(priority, empty+flag), blind)
    return result


def replay(exe):
    model, _, priority, _, previous = load()
    pathway, _, parents, focus, _ = previous
    models, _, scarcity, outlook, _, _, base_model, detector = parents[:8]
    base = models[0]
    diagnostic = joined(base["cause"])
    old, observer, prior_heads = ([joined(h) for h in m["heads"]] for m in (scarcity, outlook, base_model))
    roots, children = ([joined(h) for h in pathway[k]] for k in ("root", "after"))
    classifiers = {k: joined(focus[k]) for k in ("root", "after")}
    heads = {k: [joined(h) for h in model[k]] for k in ("root", "after")}
    specialized = [joined(h) for h in priority["heads"]]
    streams, _ = population(exe, 57, 4, held=True)
    for rows in streams:
        verify_stream(rows, model, previous)
        for r in rows:
            if r["passed"]:
                continue
            verify_head(r, "adaptive", base, diagnostic, old, scarcity, "horizon")
            original = earlier.scalar(r, old, observer)
            h = extra(r["context"])
            baseline = sequence.attach(earlier.scalar(r, prior_heads, observer, extra=h),
                                       earlier.scalar(r, [joined(detector)], observer, extra=h))
            earlier.verify_paths(r, base, diagnostic, ("outlook",), lambda run, name:
                                 earlier.route(outlook, scarcity, r, run, name, *original))
            earlier.verify_paths(r, base, diagnostic, ("sequence", "rare"), lambda run, name:
                                 sequence.route(base_model, scarcity, r, run, name, *baseline))
            earlier.verify_paths(r, base, diagnostic, PREVIOUS,
                                 prior.scalar(r, pathway, scarcity, roots, children, classifiers))
            values = scalar(r, model, heads, observer, specialized)
            earlier.verify_paths(r, base, diagnostic, CURRENT, lambda run, name:
                                 route(model, priority, scarcity, r, run["prices"], run[name]["before"], name,
                                       *schedule(values, run["prices"])))


if __name__ == "__main__":
    replay(Path(sys.argv[1]))
