"""Online reliability evidence from receipts, independent of hidden rule labels."""
from itertools import product
import math

from audit import PRICES, check
from lead_filter import valid_net
from replay import forward
from switch_filter import prefer, top

RATES = (.4, .08)
TEMPERATURES = (.8, .85, .9, .95, 1., 1.05, 1.1, 1.15, 1.2, 1.3)
MULTIPLIERS = tuple(product((55, 70, 85, 95, 100, 105, 115, 130, 150), repeat=2))


def valid(model):
    def distribution(row):
        return (isinstance(row, list) and len(row) == 12
                and all(type(v) is float and 0 < v < 1 for v in row) and abs(sum(row)-1) < 1e-10)

    return (isinstance(model, dict)
            and set(model) == {"format", "domain", "source", "dataset", "net", "temperature",
                               "costly", "standard", "emission"}
            and model["format"] == "yunxi-revise/1" and model["domain"] == "synthetic"
            and valid_net(model["net"], 3) and type(model["temperature"]) is float
            and model["temperature"] in TEMPERATURES and isinstance(model["emission"], list)
            and len(model["emission"]) == 3 and all(map(distribution, model["emission"]))
            and all(isinstance(model[k], list) and all(type(v) is int for v in model[k])
                    and tuple(model[k]) in MULTIPLIERS for k in ("costly", "standard")))


def initial():
    return [0.]*11


def inputs(state, tempo, horizon, prior):
    return [*tempo["p"], *horizon["p"], *prior["instant"], *prior["future"], *prior["p"],
            *horizon["mode"], *tempo["mode"], *state]


def predict(model, state, tempo, horizon, prior):
    features = inputs(state, tempo, horizon, prior)

    def residual(x):
        delta = forward(model["net"], x)
        return [math.log(p)+v for p, v in zip(prior["instant"], delta, strict=True)]

    def softmax(x, temperature):
        a = [math.exp((v-max(x))/temperature) for v in x]
        return [v/sum(a) for v in a]

    logits = residual(features)
    p = softmax(logits, model["temperature"])
    blind = softmax(residual(features[:21]+initial()), model["temperature"])
    return dict(p=p, raw=softmax(logits, 1.), blind=blind, hard=prefer(p, top(prior["p"])))


def advance(model, state, prior, symbol):
    check(type(symbol) is int and 0 <= symbol < 12, "invalid revision receipt")
    e = [row[symbol] for row in model["emission"]]
    probability = sum(v*p for v, p in zip(e, prior["instant"], strict=True))
    delta = [math.log(v/probability) for v in e]
    next_state = delta.copy()
    for i, rate in enumerate(RATES):
        start = 3*(i+1)
        next_state.extend(v+rate*(d-v) for v, d in zip(state[start:start+3], delta, strict=True))
    for rate, v in zip(RATES, state[9:], strict=True):
        next_state.append(v+rate*(-math.log(probability)-v))
    return next_state


def percent(model, p, prices):
    quote = "standard" if prices == PRICES["standard"] else "costly"
    return model[quote][int(max(p) >= .8)]
