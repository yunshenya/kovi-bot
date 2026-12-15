"""Causal correction from evidence and predicted risk of an obsolete estimate."""
import math

from audit import check
from replay import forward

THRESHOLDS = tuple(i/20 for i in range(1, 20))
TEMPERATURES = (.85, .9, .95, 1., 1.05, 1.1, 1.15, 1.2)


def initial():
    return [0.]*15


def advance(revision, state, symbol):
    check(type(symbol) is int and 0 <= symbol < 12, "invalid pivot receipt")
    e = [row[symbol] for row in revision["emission"]]
    return [*(math.log(p/(sum(e)/3)) for p in e), *state[:-3]]


def inputs(state, trust, revised, gate, lead):
    return [*trust["p"], *revised["raw"], *gate["p"], *gate["future"], *lead["mode"],
            trust["temperature"], lead["rate"], *state]


def predict(model, state, trust, revised, gate, lead):
    out = forward(model["net"], inputs(state, trust, revised, gate, lead))
    risk = 1/(1+math.exp(-out[3]))
    blend = 1/(1+math.exp(12*(model["threshold"]-risk)))

    def distribution(amount, temperature):
        v = [math.log(p)+amount*d for p, d in zip(trust["p"], out[:3], strict=True)]
        w = [math.exp((s-max(v))/temperature) for s in v]
        return [a/sum(w) for a in w]

    return dict(p=distribution(blend, model["temperature"]), fast=distribution(1., 1.),
                risk=risk, blend=blend)


def score(view):
    # An early stale guess affects several later decisions. Also charge
    # changes of mind in wholly stable streams and probabilistic error.
    return view["error"]+.15*view["opening"]+.35*view["switch"]+.15*view["nll"]


def combine(views):
    return sum(map(score, views))/len(views)


def objective(cases):
    # One common exchange rate across the episode, including the opening.
    return sum(row["net"]+50*row["future"] for case in cases.values() for row in case.values())


MARGINS = tuple(i/20 for i in range(-4, 5))


def choose_margin(grid):
    return max(grid, key=lambda r: (r["gain"], -abs(r["threshold"])))["threshold"]


def review(model, x, original, candidate):
    a, b = original.index(max(original)), candidate.index(max(candidate))
    changed = a != b
    if not changed:
        b = (a+1) % 3
    order = (a, b, 3-a-b)
    z = x.copy()
    z[3:6] = candidate
    for j in (0, 3, 6, 9, 17, 20, 23, 26, 29):
        z[j:j+3] = [z[j+k] for k in order]
    advantage, = forward(model["net"], z)
    accept = changed and advantage >= model["threshold"]
    return dict(p=candidate if accept else original, advantage=advantage)
