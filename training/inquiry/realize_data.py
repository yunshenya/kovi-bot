"""Fresh cohorts and prespecified pricing contrasts for attainable learning."""
from itertools import product
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "realize"
TRAIN = {170101: 384, 170103: 384}
DEV = {170107: 160}
DEMAND = {170109: 384, 170111: 384}
CALIBRATE = {170113: 320}
FIT = {**TRAIN, **DEV, **DEMAND, **CALIBRATE}
TEST = (1711041, 1719061)
STREAMS = 256
NAMES = ("realize", "stacked", "wait_only", "value_only", "neither", "no_pair",
         "single", "regret", "outlook", "adaptive", "no_loss")
PRICING = ((0, 0), (0, 50), (0, 100), (50, 0), (50, 25), (50, 50), (75, 0), (75, 25), (100, 0), (100, 50))
PARAMS = ("weight", "wait", "value", "penalty", "pair", "option")
GRID = tuple((w, a, b, p, g, o) for w, (a, b), p, g, o in
             product((0, 25, 50), PRICING, (0, 10, 25), (50, 100), (50, 100)))


def population(exe, seed, count, *, held=False):
    check(held == (seed not in FIT), "overlapping realize split")
    mode = "realize-test" if held else "tempo-fit"
    streams, audit = read_population(exe, mode, seed, count, held, False)
    for rows in streams:
        for r in rows:
            value = r["echo"]
            check(value is None if r["passed"] else type(value) is int and value in range(5), "invalid echo")
    return streams, audit
