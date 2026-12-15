"""Independent scalar replay of single, pair and competing reserve estimates."""
from math import gcd, isfinite
from pathlib import Path
import sys

from audit import PRICES, check
from drift_replay import joined, weights
import outlook_replay as earlier
from realize_data import FIT, GRID, NAMES, PARAMS, ROOT, population
import regret_replay as prior
from regret_data import extra
from scarcity_replay import rate, valid_head
from tempo_replay import schedule, verify_head

CHARGES = dict(stacked=(100, 100), wait_only=(100, 0), value_only=(0, 100), neither=(0, 0))


def validate(model, info, source):
    check(set(model) == {"format", "domain", "dataset", "source", "heads", "standard", "costly"}
          and model["format"] == "yunxi-realize/1" and model["domain"] == "synthetic"
          and model["source"] == source and len(model["heads"]) == 3
          and all(valid_head(h, 12, history=16) for h in model["heads"])
          and [r["seed"] for r in info["runs"]] == [17, 43, 97]
          and all(1 <= r["epoch"] <= r["epochs"] <= 48 and isfinite(r["validation"])
                  for r in info["runs"]), "invalid realize weights")
    for key, width in (("standard", 301), ("costly", 241)):
        curve = model[key]
        trials = info["trials"][key]
        check(set(curve) == {*PARAMS, "losses"}
              and [r["params"] for r in trials] == [dict(zip(PARAMS, p, strict=True)) for p in GRID],
              "invalid realize grid")
        unit = gcd(*PRICES[key])
        table = curve["losses"]
        check(len(table) == 6 and all(len(t) == 19 and all(len(row) == width and all(
            len(v) == 3 and all(type(x) is int and abs(x) <= 125300 and
                                (x == 0 or (b > 0 and j*unit >= PRICES[key][i])) for i, x in enumerate(v))
            for j, v in enumerate(row)) for b, row in enumerate(t)) for t in table),
            "invalid signed learning losses")
        for row in trials:
            check(set(row["cases"]) == ({"standard"} if key == "standard" else {"costly", "larger"}),
                  "invalid pricing conditions")
            total = 0
            for halves in row["cases"].values():
                check(len(halves) == 2 and all(set(h) == {"net", "future", "spent", "unrealized", "unhelpful"}
                      and min(h["spent"], h["unrealized"], h["unhelpful"]) >= 0
                      and all(type(n) is int for n in h.values()) for h in halves), "invalid half totals")
                pair = [h["net"]+50*h["future"]-25*h["unrealized"]-10*h["unhelpful"] for h in halves]
                total += sum(pair)+min(pair)
            check(row["score"] == total, "wrong realization objective")
        check(max(trials, key=lambda r: r["score"])["params"] == {k: curve[k] for k in PARAMS},
              "wrong selected realization policy")


def load():
    models, joint, scarcity, outlook, regret, source, *logs = prior.load()
    model, info = weights(ROOT, FIT)
    validate(model, info, source["model"])
    return models, joint, scarcity, outlook, regret, model, info, source, logs


def premium(model, scarcity, r, name, prices, cash):
    curve = schedule(model, prices)
    wait = CHARGES[name][0] if name in CHARGES else curve["wait"]
    return rate(scarcity, None, r, "adaptive", prices, 179-r["tick"], cash)*wait//100


def verify_stream(rows, models, joint, scarcity, outlook, regret, model):
    def reserve(*args):
        return premium(model, scarcity, *args)

    def previous(*args):
        return prior.premium(regret, outlook, scarcity, *args)

    override = dict.fromkeys(NAMES[:7], reserve)
    override.update(regret=previous, no_loss=previous)
    return earlier.verify_stream(rows, models, joint, scarcity, outlook, names=NAMES, override=override)


def route(model, scarcity, r, run, name, prob, scores, simulated):
    prices, cash = run["prices"], run[name]["before"]
    unit = gcd(*prices)
    curve = schedule(model, prices)
    value = CHARGES[name][1] if name in CHARGES else curve["value"]
    losses = curve["losses"][r["bucket"]][(188-r["tick"])//10]

    def margin(y, j, balance, first=None):
        fee = premium(model, scarcity, r, name, prices, balance)
        reserve = value*losses[balance//unit][j]
        price = prices[j]*(100+fee)+reserve
        if first is not None and name != "no_pair":
            price += prices[first]*curve["pair"]*(1-min(1., max(0., y[9+j])))
        waste = 1-min(1., max(0., y[6+j]))
        return y[j]+curve["weight"]*y[3+j]/100-curve["penalty"]*waste/100-price/10000

    path = []
    for _ in range(1 if name == "single" else 2):
        high, take = 0., None
        for i, cost in enumerate(prices):
            if cost > cash or i in path:
                continue
            if path:
                net = margin(scores[1+path[0]], i, cash, path[0])
            else:
                net = margin(scores[0], i, cash)
                if name != "single":
                    allowed = [j for j, p in enumerate(prices) if i != j and p <= cash-cost]
                    gain = sum(p*max([0.]+[margin(y, j, cash-cost, i) for j in allowed])
                               for p, y in zip(prob[i], simulated[i], strict=True))
                    net += curve["option"]*gain/100
            if net > high+1e-12:
                high, take = net, i
        if take is None:
            break
        path.append(take)
        cash -= prices[take]
    return path


def replay(exe):
    models, joint, scarcity, outlook, regret, model, *_ = load()
    base = models[0]
    diagnostic = joined(base["cause"])
    old, predictors, previous, heads = ([joined(h) for h in m["heads"]]
                                        for m in (scarcity, outlook, regret, model))
    streams, _ = population(exe, 32, 4, held=True)
    for rows in streams:
        verify_stream(rows, models, joint, scarcity, outlook, regret, model)
        for r in rows:
            if r["passed"]:
                continue
            verify_head(r, "adaptive", base, diagnostic, old, scarcity, "horizon")
            original = earlier.scalar(r, old, predictors)
            history = extra(r["context"])
            past = earlier.scalar(r, previous, predictors, extra=history)
            current = earlier.scalar(r, heads, predictors, extra=history)
            earlier.verify_paths(r, base, diagnostic, ("outlook",), lambda run, name:
                                 earlier.route(outlook, scarcity, r, run, name, *original))
            earlier.verify_paths(r, base, diagnostic, ("regret", "no_loss"), lambda run, name:
                                 prior.route(regret, outlook, scarcity, r, run, name, *past))
            earlier.verify_paths(r, base, diagnostic, NAMES[:7], lambda run, name:
                                 route(model, scarcity, r, run, name, *current))


if __name__ == "__main__":
    replay(Path(sys.argv[1]))
