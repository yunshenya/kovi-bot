"""Standard-library replica of context retrieval and the hard spending limit."""
import math
from pathlib import Path
import sys

from audit import PRICES, best, check
from blind_data import CONDITIONS, FIT, POLICIES, ROOT, STATES, population
from drift_data import start, symbol, update
from drift_replay import joined, verify_choice, verify_runs, weights
from replay import forward, mask
from return_replay import compare


def frequencies(seq):
    return [seq.count(i)/max(len(seq), 1) for i in range(4)]


def inputs(past):
    n = len(past)
    x = [v for width in (2, 5, 12, 32) for v in frequencies(past[-width:])]+[min(n, 32)/32]
    if n < 17:
        return x+[0.]*5
    keys = range(5, n-11)
    score = [sum(past[t-k] == past[-k] for k in range(1, 6))/5 for t in keys]
    mass = [math.exp(6*v) for v in score]
    values = [frequencies(past[t:t+5]) for t in keys]
    result = [sum(w*v[i] for w, v in zip(mass, values, strict=True))/sum(mass) for i in range(4)]
    return x+result+[max(score)]


def snapshot(net, x):
    def estimate(features):
        raw = forward(net, features)
        prob = [math.exp(v-max(raw)) for v in raw]
        return [v/sum(prob) for v in prob]

    return dict(x=x, adaptive=estimate(x), local=estimate(x[:17]+[0.]*5),
                slow=estimate(x[12:16]*4+[x[16]]+[0.]*5), reset=estimate([0.]*22))


def premium(budget, prices, left, cash):
    key = "standard" if prices == PRICES["standard"] else "costly"
    for rate, spend in zip(budget["premium"], budget[key], strict=True):
        if spend*left <= cash*budget["events"]:
            return rate
    return budget["premium"][-1]


def route(gain, bonus, reserve, prices, rate, cash):
    path = []
    for step in range(2):
        value = list(gain[mask(path)])
        for i, price in enumerate(prices):
            if not step:
                value[i] += max(0., bonus[i])-reserve
            value[i] -= price*(1+rate/100)/100
            if price > cash or i in path:
                value[i] = -math.inf
        i = best([0., *value])-1
        if i < 0:
            break
        path.append(i)
        cash -= prices[i]
    return path


def verify_stream(rows, model, old):
    wallet = [dict.fromkeys(POLICIES, cap) for _, cap in CONDITIONS.values()]
    past, error = [], 0.
    observer = model["observer"]
    state = start(old["observer"])
    for r in rows:
        s = snapshot(observer["context"], inputs(past))
        error = max(error, compare(r["snapshot"], s))
        if not r["passed"]:
            verify_runs(r, POLICIES, [p for p, _ in CONDITIONS.values()])
            states = {name: s[name]+[a*a for a in s[name]] for name in STATES}
            r["states"] = dict(states, greedy=states["adaptive"], drift=state["belief"]+state["local"])
            for run, account in zip(r["runs"], wallet, strict=True):
                prices = run["prices"]
                for name in POLICIES:
                    c = run[name]
                    cash = account[name]
                    rate = 0 if name == "greedy" else premium(observer["budget"], prices, 179-len(past), cash)
                    check(all(type(c[k]) is int for k in ("before", "after", "premium"))
                          and c["before"] == cash and c["premium"] == rate, "wrong account or pacing")
                    account[name] -= sum(prices[i] for i in c["path"])
                    check(c["after"] == account[name] >= 0, "wrong charge or overdraft")
        past.append(symbol(r))
        state = update(old["observer"], state, past[-1])
    return error


def replay(r, name, net, layers):
    h = r["states"][name]
    gain = [forward(layers["gain"], x+h) for x in r["x"]]
    for run in r["runs"]:
        c = run[name]
        prices = run["prices"]
        bonus = forward(layers["option"], [v/100 for v in prices]+r["x"][0][3:]+h)
        path = route(gain, bonus, net["reserve"], prices, c["premium"], c["before"])
        logits = forward(layers["cause"], r["x"][mask(path)]+h)
        peak = max(logits)
        confidence = 1/sum(math.exp((v-peak)/net["temperature"]) for v in logits)
        verify_choice(c, path, logits.index(peak)+1, confidence, net["threshold"])


def main(exe):
    model, _ = weights(ROOT, FIT)
    old, _ = weights()
    controls = [(net, names, {k: joined(net[k]) for k in ("gain", "option", "cause")})
                for net, names in ((model, POLICIES[:-1]), (old, ("drift",)))]
    population(exe, 40103, 4)
    population(exe, 53, 4)
    streams, _ = population(exe, 53, 4, held=True)
    for rows in streams:
        verify_stream(rows, model, old)
        for r in rows:
            if not r["passed"]:
                for net, names, layers in controls:
                    for name in names:
                        replay(r, name, net, layers)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
