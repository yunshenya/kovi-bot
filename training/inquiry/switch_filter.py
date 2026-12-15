"""Evidence and commitment are separate. Only completed receipts enter the state."""
from itertools import product
import math

from audit import check
from lead_filter import valid_net
from replay import forward

BANDS = (.4, .1)
GRID = tuple(product((.03, .06, .1, .14, .2, .28, .36, .45), (0., .25, .5, .75), (0., .5, 1.)))
PARAMETERS = ("threshold", "weight", "bias")
BOOST = .02


def valid(model):
    return (isinstance(model, dict)
            and set(model) == {"format", "domain", "source", "dataset", "net", *PARAMETERS}
            and model["format"] == "yunxi-switch/1" and model["domain"] == "synthetic"
            and all(type(model[k]) is float for k in PARAMETERS)
            and tuple(model[k] for k in PARAMETERS) in GRID and valid_net(model["net"], 6))


def initial():
    return None, [[1/3]*3 for _ in BANDS], None


def inputs(state, tempo, horizon):
    last, averages, _ = state
    p = horizon["p"]
    return [*tempo["p"], *p, *horizon["mode"], *tempo["mode"], horizon["rate"],
            1-sum(v*v for v in p), *(float(last == i) for i in range(12)), *sum(averages, [])]


def top(p):
    return p.index(max(p))


def prefer(instant, index):
    if index == top(instant):
        return instant
    p = instant.copy()
    p[index] = max(p)+BOOST
    return [v/sum(p) for v in p]


def decide(model, previous, instant, future, abrupt):
    winner = top(instant)
    active = top(previous["p"]) if previous else winner
    confirm = top(previous["confirm"]) if previous and winner != top(previous["instant"]) else winner
    w = model["weight"]
    q = [(1-w)*a+w*b for a, b in zip(instant, future, strict=True)]
    challenger = top(q)
    if q[challenger]-q[active] > model["threshold"]*(1-model["bias"]*abrupt):
        active = challenger

    return dict(p=prefer(instant, active), instant=instant, confirm=prefer(instant, confirm), future=future)


def predict(model, state, tempo, horizon):
    logits = forward(model["net"], inputs(state, tempo, horizon))

    def residual(scores):
        v = [math.log(p)+a for p, a in zip(tempo["p"], scores, strict=True)]
        peak = max(v)
        e = [math.exp(x-peak) for x in v]
        return [x/sum(e) for x in e]

    return decide(model, state[2], residual(logits[:3]), residual(logits[3:]), horizon["mode"][1])


def advance(state, horizon, forecast, symbol):
    check(type(symbol) is int and 0 <= symbol < 12, "invalid switch receipt")
    averages = [[a+rate*(p-a) for a, p in zip(avg, horizon["p"], strict=True)]
                for avg, rate in zip(state[1], BANDS, strict=True)]
    return symbol, averages, forecast
