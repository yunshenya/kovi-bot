"""Reconstruct every purchase and the final diagnosis with the standard library."""
from functools import lru_cache
from hashlib import sha256
import json
from math import exp, isfinite
from pathlib import Path
import sys

from audit import PRICES, check
from drift_replay import joined, weights
import outlook_replay as earlier
from pathway_data import FIT, GRID, NAMES, PARAMS, ROOT, population
import realize_replay as realize
from regret_data import extra
from replay import forward
from scarcity_replay import rate, valid_head
import sequence_replay as prior
from tempo_replay import history, schedule, verify_head

FOCUS = NAMES[-2:]
CURRENT = NAMES[:7]+FOCUS


def validate(model, info, source):
    check(set(model) == {"format", "domain", "dataset", "source", "after", "root", "standard", "costly"}
          and model["format"] == "yunxi-pathway/1" and model["domain"] == "synthetic"
          and model["source"] == source, "invalid pathway source")
    for stage, width in (("after", 16), ("root", 20)):
        runs = info["runs"][stage]
        check(len(model[stage]) == 3 and all(valid_head(h, 9, history=width) for h in model[stage])
              and [r["seed"] for r in runs] == [17, 43, 97]
              and all(1 <= r["epoch"] <= r["epochs"] <= 48 and isfinite(r["validation"]) for r in runs),
              "invalid pathway network")
    for key in ("standard", "costly"):
        trials = info["trials"][key]
        check([r["params"] for r in trials] == [dict(zip(PARAMS, p, strict=True)) for p in GRID],
              "invalid pathway grid")
        for trial in trials:
            check(set(trial["cases"]) == ({"standard"} if key == "standard" else {"costly", "larger"}),
                  "wrong pathway condition")
            total = 0
            for halves in trial["cases"].values():
                check(len(halves) == 2 and halves[1]["early_exhausted"] == 0 and all(
                    set(h) == {"net", "future", "spent", "unrealized", "unhelpful", "pair_realized", "early_exhausted"}
                    and all(type(n) is int and (n >= 0 or k in ("net", "future")) for k, n in h.items())
                    for h in halves), "invalid pathway accounts")
                pair = [h["net"]+50*h["future"]-25*h["unrealized"]-10*h["unhelpful"]
                        +100*(h["pair_realized"]-h["early_exhausted"]) for h in halves]
                total += sum(pair)+min(pair)-25*halves[1]["unhelpful"]
            check(total == trial["score"], "invalid pathway objective")
        check(max(trials, key=lambda r: r["score"])["params"] == model[key], "invalid pathway winner")


def load():
    previous = prior.load()
    model, info = weights(ROOT, FIT)
    validate(model, info, previous[8]["model"])
    raw = (ROOT/"focus.json").read_bytes()
    focus = json.loads(raw)
    record = json.loads((ROOT/"focus_fit.json").read_text())
    digest = sha256("".join(a["sha256"] for a in record["audit"]).encode()).hexdigest()
    check(sha256(raw).hexdigest() == record["model"] == (ROOT/"focus.sha256").read_text().strip()
          and set(focus) == {"format", "domain", "source", "dataset", "root", "after"}
          and focus["format"] == "yunxi-pathway-focus/1" and focus["domain"] == "synthetic"
          and focus["source"] == info["model"] and focus["dataset"] == digest
          and record["positive_weight"] == 100 and record["audit"] == info["audit"][:-1],
          "invalid targeted model")
    for key in ("root", "after"):
        run = record["runs"][key]
        check(valid_head(focus[key], 3, history=16) and run["seed"] == 17
              and 1 <= run["epoch"] <= run["epochs"] <= 48 and isfinite(run["validation"])
              and run["positives"] > 0 and run["validation_positives"] > 0, "invalid targeted network")
    return model, info, previous, focus, record


def premium(model, scarcity, r, name, prices, cash):
    if name == "no_reserve":
        return 0
    curve = schedule(model, prices)
    base = rate(scarcity, None, r, "adaptive", prices, 179-r["tick"], cash)
    return base*curve["scale"]//100+(curve["early"] if r["tick"] < 90 else 0)


def verify_stream(rows, model, previous):
    models, joint, scarcity, outlook, _, frozen, sequence = previous[:7]
    override = dict.fromkeys(CURRENT, lambda *args: premium(model, scarcity, *args))
    override.update(dict.fromkeys(("sequence", "rare"), lambda *args: prior.premium(sequence, scarcity, *args)))
    override["realize"] = lambda *args: realize.premium(frozen, scarcity, *args)
    return earlier.verify_stream(rows, models, joint, scarcity, outlook, names=NAMES, override=override)


def route(curve, prices, cash, name, opening, quotes, root, after, focus=None):
    def bonus(score):
        return 5*max(0., min(1., score)) if name == "eager" else 0.

    high, first, plan = 0., None, None
    for i, cost in enumerate(prices):
        if cash < cost:
            continue
        y = root(i)
        fixed, commitment = 0., None
        for j, fee in enumerate(quotes[i]):
            gain = y[2+j]-y[0]-fee
            if fee >= 0 and gain > fixed+1e-12:
                fixed, commitment = gain, j
        extra_value = 0.
        if name == "fixed":
            extra_value = fixed
        elif name not in ("single", "myopic") and max(quotes[i]) >= 0:
            extra_value = curve["option"]/100*y[1]+bonus(y[8])
        if name in FOCUS:
            advantage = 0.
            for j, fee in enumerate(quotes[i]):
                if fee < 0:
                    continue
                value = y[5+j]+3/(1+exp(-focus(None)[3-i-j]))
                if value > advantage+1e-12:
                    advantage, commitment = value, j
            extra_value += advantage
        net = y[0]+extra_value-opening[i]-curve["buffer"]/100
        if net > high+1e-12:
            high, first, plan = net, i, commitment
    if first is None:
        return []
    if name == "single":
        return [first]
    if name not in ("commit", "fixed", "locked"):
        y = after(first)
        high, plan = 0., None
        for j, fee in enumerate(quotes[first]):
            gain = y[j]+.25*y[j+3]+bonus(y[j+6])-fee
            if name == "focused":
                gain += 3/(1+exp(-focus(first)[j]))
            if fee >= 0 and gain > high+1e-12:
                high, plan = gain, j
    return [first] if plan is None else [first, plan]


def scalar(r, model, scarcity, roots, children, classifiers):
    h = history(r, "outlook", "horizon")+extra(r["context"])

    def mean(nets, x):
        return [sum(v)/len(nets) for v in zip(*(forward(net, x) for net in nets), strict=True)]

    @lru_cache(maxsize=None)
    def after(i):
        return mean(children, r["x"][1 << i]+h)

    @lru_cache(maxsize=None)
    def before(i, fees, costly):
        x = [float(j == i) for j in range(3)]+r["x"][0][3:]+h
        return mean(roots, x+list(fees)+[float(costly)])

    @lru_cache(maxsize=None)
    def focus(i):
        if i is None:
            return forward(classifiers["root"], r["x"][0]+h)
        return forward(classifiers["after"], r["x"][1 << i]+h)

    def choose(run, name):
        prices, cash = run["prices"], run[name]["before"]

        def quote(balance, exclude=None):
            if balance < 0:
                return (-1.,)*3
            fee = premium(model, scarcity, r, name, prices, balance)
            return tuple(cost/100*(1+fee/100) if j != exclude and cost <= balance else -1.
                         for j, cost in enumerate(prices))

        quotes = [quote(cash-cost, i) for i, cost in enumerate(prices)]
        return route(schedule(model, prices), prices, cash, name, quote(cash), quotes,
                     lambda i: before(i, quotes[i], prices == PRICES["costly"]), after, focus)

    return choose


def replay(exe):
    model, _, previous, focus, _ = load()
    classifiers = {k: joined(focus[k]) for k in ("root", "after")}
    models, _, scarcity, outlook, _, frozen, sequence, detector = previous[:8]
    base = models[0]
    diagnostic = joined(base["cause"])
    old, observer, last, heads = ([joined(h) for h in m["heads"]] for m in (scarcity, outlook, frozen, sequence))
    rare = [joined(detector)]
    roots, children = ([joined(h) for h in model[key]] for key in ("root", "after"))
    streams, _ = population(exe, 53, 4, held=True)
    for rows in streams:
        verify_stream(rows, model, previous)
        for r in rows:
            if r["passed"]:
                continue
            verify_head(r, "adaptive", base, diagnostic, old, scarcity, "horizon")
            original = earlier.scalar(r, old, observer)
            h = extra(r["context"])
            past = earlier.scalar(r, last, observer, extra=h)
            baseline = prior.attach(earlier.scalar(r, heads, observer, extra=h),
                                    earlier.scalar(r, rare, observer, extra=h))
            earlier.verify_paths(r, base, diagnostic, ("outlook",), lambda run, name:
                                 earlier.route(outlook, scarcity, r, run, name, *original))
            earlier.verify_paths(r, base, diagnostic, ("realize",), lambda run, name:
                                 realize.route(frozen, scarcity, r, run, name, *past))
            earlier.verify_paths(r, base, diagnostic, ("sequence", "rare"), lambda run, name:
                                 prior.route(sequence, scarcity, r, run, name, *baseline))
            earlier.verify_paths(r, base, diagnostic, CURRENT, scalar(r, model, scarcity, roots, children, classifiers))


if __name__ == "__main__":
    replay(Path(sys.argv[1]))
