"""Inputs before payment, independent planning splits and held-out streams."""
from itertools import product
from pathlib import Path

from audit import best, check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "outlook"
TRAIN = {150101: 320, 150103: 320}
DEV = {150107: 160}
DEMAND = {150109: 384}
CALIBRATE = {150113: 320}
FIT = {**TRAIN, **DEV, **DEMAND, **CALIBRATE}
TEST = (1511041, 1519061)
STREAMS = 256
NAMES = ("outlook", "no_risk", "no_option", "neither", "adaptive", "pooled", "unit", "legacy")
GRID = tuple(product((0, 25, 50), (80, 100, 120), (50, 100, 200, 400), (50, 100)))
PARAMS = ("weight", "scale", "risk", "option")


def symbols(c):
    """Class order depends only on the observed context. Preserve all four lamps."""
    old = c["original"][c["test"]]
    seen = (c["raw"], c["emitted"], best(c["state"]), c["last"])
    first = tuple(dict.fromkeys((*seen, old, *range(4))))
    test = tuple(dict.fromkeys((old, *seen, *range(4))))
    return first, first, test


def flags(c):
    old = c["original"][c["test"]]
    return [float(old == v) for v in (c["raw"], c["emitted"], best(c["state"]))]


def population(exe, seed, count, *, held=False):
    check(held == (seed not in FIT), "overlapping outlook populations")
    mode = "outlook-test" if held else "tempo-fit"
    streams, audit = read_population(exe, mode, seed, count, held, False)
    for stream in streams:
        for r in stream:
            value = r["echo"]
            check(value is None if r["passed"] else type(value) is int and value in range(5), "bad receipt")
    return streams, audit
