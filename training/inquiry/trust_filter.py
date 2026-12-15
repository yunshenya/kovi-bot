"""Scalar causal calibration and constrained reserve selection."""
from itertools import product
import math

from audit import PRICES, check
from lead_filter import valid_net
from replay import forward

RATES = (.4, .06)
BASE = (0., 0., 0., 1/3, 1/3, 1/3, 0., 0., 0., 0.)
SCALES = (.85, .9, .95, 1., 1.05, 1.1, 1.15, 1.2, 1.3, 1.4)
PERCENT = (70, 85, 95, 98, 100, 102, 105, 110, 125)
PLANS = tuple(product(PERCENT, PERCENT, (0, 100, 105, 110, 125, 150)))
BASELINE = (100, 100, 0)


def valid(model, parent):
    return (isinstance(model, dict)
            and set(model) == {"format", "domain", "dataset", "source", "emission",
                               "net", "scale", "flat", "costly", "standard"}
            and model["format"] == "yunxi-trust/1" and model["domain"] == "synthetic"
            and model["emission"] == parent["emission"] and valid_net(model["net"], 4)
            and all(type(model[k]) is float and model[k] in SCALES for k in ("scale", "flat"))
            and all(isinstance(model[k], list) and all(type(v) is int for v in model[k])
                    and tuple(model[k]) in PLANS for k in ("costly", "standard")))


def initial():
    return [list(BASE) for _ in RATES]


def inputs(state, revised, gate, horizon):
    return [*revised["raw"], *gate["p"], *gate["future"], *horizon["mode"], *sum(state, [])]


def predict(model, state, revised, gate, horizon):
    def score(history):
        delta = forward(model["net"], inputs(history, revised, gate, horizon))
        logits = [math.log(p)+v for p, v in zip(revised["raw"], delta[:3], strict=True)]
        return logits, model["scale"]*math.exp(.5*math.tanh(delta[3]))

    def distribution(logits, t):
        weights = [math.exp((v-max(logits))/t) for v in logits]
        return [w/sum(weights) for w in weights]

    logits, t = score(state)
    return dict(p=distribution(logits, t), temperature=t, flat=distribution(logits, model["flat"]),
                cold=distribution(*score(initial())))


def advance(model, state, revised, symbol):
    check(type(symbol) is int and 0 <= symbol < 12, "invalid trust receipt")
    q = revised["raw"]
    e = [row[symbol] for row in model["emission"]]
    u = sum(e)/3
    m = sum(p*v for p, v in zip(q, e, strict=True))
    signal = [*(math.log(v/u) for v in e), *q, -math.log(m), math.log(m/u), max(q), sum(p*p for p in q)]
    return [[v+rate*(target-v) for v, target in zip(row, signal, strict=True)]
            for row, rate in zip(state, RATES, strict=True)]


def percent(model, prices, limit, cash, left):
    first, late, floor = model["standard" if prices == PRICES["standard"] else "costly"]
    rate = first if left >= 90 else late
    return max(rate, floor) if cash*180 < limit*(left+1) else rate


def utility(row):
    return row["net"]+50*row["future"]


def ranked(cases, base):
    # Compare to unchanged reserves separately for each budget. Late utility
    # and inability to pay are constraints, not terms to average away.
    gains = [0, 0]
    eligible = True
    for name, trial in cases.items():
        reference = base[name]
        for i, phase in enumerate(("first", "late")):
            delta = utility(trial[phase])-utility(reference[phase])
            gains[i] += delta
            change = trial[phase]["empty"]-reference[phase]["empty"]
            if change > 0 or (phase == "late" and (delta < 0 or change == 0)):
                eligible = False
    return dict(eligible=eligible, gains=gains, score=sum(gains)+min(gains))


def select(grid):
    def key(r):
        first, late, floor = r["plan"]
        return r["score"], -abs(first-100)-abs(late-100), -floor
    # A pacing experiment must actually react to running ahead of budget.
    # If no policy meets both constraints, retain the unmodified control.
    adaptive = [r for r in grid if r["eligible"] and r["plan"][2] > min(r["plan"][:2])]
    return max(adaptive, key=key)["plan"] if adaptive else list(BASELINE)


def calibration_score(views):
    # Penalize overconfidence on both full and thinned receipt histories.
    return sum(v["nll"]+.1*abs(v["gap"])+.25*max(0., v["high_gap"]) for v in views)/len(views)
