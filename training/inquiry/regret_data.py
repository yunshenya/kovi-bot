"""Disjoint practice and natural test cohorts for future opportunity loss."""
from itertools import product
from pathlib import Path

from audit import best, check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "regret"
TRAIN = {160101: 320, 160103: 320}
DEV = {160107: 160}
DEMAND = {160109: 384, 160111: 384}
CALIBRATE = {160113: 320}
FIT = {**TRAIN, **DEV, **DEMAND, **CALIBRATE}
TEST = (1611041, 1619061)
STREAMS = 256
NAMES = ("regret", "uncalibrated", "no_loss", "no_option", "direct",
         "outlook", "no_risk", "adaptive", "pooled", "unit")
GRID = tuple(product((0, 25, 50), (50, 65, 80, 95, 110), (25, 50), (50, 100), (5, 15, 30)))
PARAMS = ("weight", "scale", "risk", "option", "loss")


def extra(c):
    state, last, raw = c["state"], c["last"], c["raw"]
    old, initial = (c["original"][c[k]] for k in ("test", "initial"))
    return [state[old], state[last], state[initial], float(old == raw), float(old == c["emitted"]),
            float(old == best(state)), float(old == last), float(initial == raw)]


def population(exe, seed, count, *, held=False):
    check(held == (seed not in FIT), "overlapping regret split")
    mode = "regret-test" if held else "tempo-fit"
    streams, audit = read_population(exe, mode, seed, count, held, False)
    for rows in streams:
        for r in rows:
            value = r["echo"]
            check(value is None if r["passed"] else type(value) is int and value in range(5), "invalid echo")
    return streams, audit
