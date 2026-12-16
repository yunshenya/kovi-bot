"""Standard-library reconstruction of launches, including the precommitment control."""
from math import exp, isfinite
from pathlib import Path
import sys

from audit import PRICES, best, check
from drift_replay import joined, weights
from launch_data import BOOST, FIT, FOLLOW_SCALE, GRID, NAMES, PARAMS, ROOT, population
from orient_data import ORDERS
import orient_replay as prior
import outlook_replay as earlier
from pathway_replay import premium
from regret_data import extra
from replay import forward
from scarcity_replay import rate, valid_head
import sequence_replay as sequence
from tempo_replay import history, schedule, verify_head

CURRENT = NAMES[:11]
OLD = ("orient", "selective")


def validate(model, info, source):
    check(set(model) == {"format", "domain", "source", "dataset", "heads", "boost", "follow_scale",
                         "standard", "costly"}
          and model["format"] == "yunxi-launch/1" and model["domain"] == "synthetic"
          and model["source"] == source and model["boost"] == BOOST and model["follow_scale"] == FOLLOW_SCALE
          and len(model["heads"]) == 3 and all(valid_head(h, 21, history=23) for h in model["heads"])
          and [r["seed"] for r in info["runs"]] == [17, 43, 97]
          and all(1 <= r["epoch"] <= r["epochs"] <= 48 and isfinite(r["validation"]) for r in info["runs"]),
          "wrong launch weights or continuation")
    for key in ("costly", "standard"):
        trials = info["trials"][key]
        check([r["params"] for r in trials] == [dict(zip(PARAMS, p, strict=True)) for p in GRID],
              "wrong launch grid")
        for trial in trials:
            check(set(trial["cases"]) == ({"standard"} if key == "standard" else {"costly", "larger"}),
                  "wrong launch conditions")
            total = 0
            for q, halves in trial["cases"].items():
                check(len(halves) == 2 and halves[1]["early_exhausted"] == 0 and all(
                    set(h) == {"net", "future", "spent", "unrealized", "unhelpful", "pair_realized", "rare",
                               "early_exhausted"}
                    and all(type(n) is int and (n >= 0 or k in ("net", "future")) for k, n in h.items())
                    for h in halves), "invalid launch scores")
                a, b = (h["net"]+50*h["future"]-25*h["unrealized"]-25*h["unhelpful"]
                        +300*h["pair_realized"]+100*h["rare"]-100*h["early_exhausted"] for h in halves)
                total += (2 if q == "costly" else 1)*(a+b+min(a, b))
            check(total == trial["score"], "wrong launch objective")
        check(max(trials, key=lambda t: t["score"])["params"] == model[key], "wrong launch tariff")


def load():
    previous = prior.load()
    model, info = weights(ROOT, FIT)
    validate(model, info, previous[1]["model"])
    return model, info, previous


def verify_stream(rows, model, previous):
    models, joint, scarcity, outlook, _, _, base_model = previous[4][2][:7]
    override = dict.fromkeys(CURRENT, lambda *args: premium(model, scarcity, *args))
    override.update(dict.fromkeys(OLD, lambda *args: premium(previous[0], scarcity, *args)))
    override["sequence"] = lambda *args: sequence.premium(base_model, scarcity, *args)
    return earlier.verify_stream(rows, models, joint, scarcity, outlook, names=NAMES, override=override)


def quotes(base, r, prices, cash):
    def quote(i, j):
        if prices[i]+prices[j] > cash:
            return -1.
        fee = rate(base, None, r, "adaptive", prices, 179-r["tick"], cash-prices[i])
        return prices[j]*(100+fee*FOLLOW_SCALE//100)/10000
    return [quote(i, j) for i, j in ORDERS]


def route(curve, cutoff, prices, cash, opening, name, y, q, paid, logits, blind):
    bids, downside = [], []
    for i, price in enumerate(prices):
        logit, win, loss, solo, extra, future, reserve = y[i]
        p = 1/(1+exp(-logit))
        downside.append((1-p)*min(7., max(0., loss)))
        if max(q[2*i:2*i+2]) < 0:
            extra = reserve = 0.
        risk = p*min(5., max(0., win))
        if name != "optimistic":
            risk -= downside[i]*curve["loss"]/100
        total = (risk+solo+(0 if name == "no_extra" else extra))/2
        value = total+future*curve["future"]/100-max(0., reserve)
        if name in ("myopic", "single"):
            value = solo
        bids.append(value-price*opening/10000-curve["floor"]/100 if price <= cash else -float("inf"))
    first = None
    if name in ("alert", "screened", "flipped"):
        selected = prior.priority_order(logits, cutoff, prices, cash)
        if selected and (name != "screened" or downside[selected[0]] <= .25):
            first = selected[int(name == "flipped")]
    if first is None:
        first = best(bids)
        if not isfinite(bids[first]) or (name != "ungated" and bids[first] <= 1e-12):
            return []
        if name == "runner_up":
            bids[first] = -float("inf")
            other = best(bids)
            if isfinite(bids[other]):
                first = other
    if name == "single":
        return [first]
    high, second = 0., None
    for cost, (i, j) in zip(q, ORDERS, strict=True):
        if i == first and cost >= 0:
            value = blind[i][j] if name == "blind" else prior.follow_bid(paid[i], j, BOOST)
            if value-cost > high+1e-12:
                high, second = value-cost, j
    return [first] if second is None else [first, second]


def replay(exe):
    model, _, previous = load()
    parent, _, priority, _, path = previous
    models, _, scarcity, outlook, _, _, baseline, detector = path[2][:8]
    base = models[0]
    diagnostic = joined(base["cause"])
    old, observer, prior_heads, nets = ([joined(h) for h in m["heads"]]
                                        for m in (scarcity, outlook, baseline, model))
    heads = {k: [joined(h) for h in parent[k]] for k in ("root", "after")}
    specialized = [joined(h) for h in priority["heads"]]
    streams, _ = population(exe, 59, 4, held=True)
    for rows in streams:
        verify_stream(rows, model, previous)
        for r in rows:
            if r["passed"]:
                continue
            verify_head(r, "adaptive", base, diagnostic, old, scarcity, "horizon")
            original = earlier.scalar(r, old, observer)
            h = extra(r["context"])
            seq = sequence.attach(earlier.scalar(r, prior_heads, observer, extra=h),
                                  earlier.scalar(r, [joined(detector)], observer, extra=h))
            earlier.verify_paths(r, base, diagnostic, ("outlook",), lambda run, name:
                                 earlier.route(outlook, scarcity, r, run, name, *original))
            earlier.verify_paths(r, base, diagnostic, ("sequence",), lambda run, name:
                                 sequence.route(baseline, scarcity, r, run, name, *seq))
            values = prior.scalar(r, parent, heads, observer, specialized)
            earlier.verify_paths(r, base, diagnostic, OLD, lambda run, name:
                                 prior.route(parent, priority, scarcity, r, run["prices"], run[name]["before"], name,
                                             *schedule(values, run["prices"])))
            empty = r["x"][0]+history(r, "outlook", "horizon")+h
            cache = {}

            def decide(run, name):
                prices = run["prices"]
                cash = run[name]["before"]
                flag = float(prices == PRICES["costly"])
                key = flag, cash
                if key not in cache:
                    q = quotes(scarcity, r, prices, cash)
                    pred = [forward(net, empty+[flag]+q) for net in nets]
                    y = [sum(v)/3 for v in zip(*pred, strict=True)]
                    cache[key] = [y[i:i+7] for i in range(0, 21, 7)], q
                _, paid, logits, _ = schedule(values, prices)
                blind = None
                if name == "blind":
                    prob, _, future = earlier.scalar(r, heads["after"], observer, extra=h+[flag])
                    blind = [[sum(p*prior.follow_bid(v, j, BOOST) for p, v in zip(w, vals, strict=True))
                              for j in range(3)] for w, vals in zip(prob, future, strict=True)]
                return route(schedule(model, prices), schedule(priority, prices), prices, cash, run[name]["premium"],
                             name, *cache[key], paid, logits, blind)

            earlier.verify_paths(r, base, diagnostic, CURRENT, decide)


if __name__ == "__main__":
    replay(Path(sys.argv[1]))
