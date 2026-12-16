"""Disjoint practice stages for learning to open and complete two-step experiments."""
from itertools import product
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "pathway"
CHILD = {190101: 448, 190103: 448}
CHILD_DEV = {190107: 160}
OPEN = {190109: 448, 190111: 448}
OPEN_DEV = {190113: 160}
CALIBRATE = {190117: 384}
FIT = {**CHILD, **CHILD_DEV, **OPEN, **OPEN_DEV, **CALIBRATE}
TEST = (1911041, 1919061)
STREAMS = 256
NAMES = ("pathway", "single", "commit", "fixed", "myopic", "no_reserve", "eager",
         "sequence", "rare", "realize", "outlook", "adaptive", "focused", "locked")
PARAMS = ("scale", "early", "option", "buffer")
GRID = tuple(product((65, 95, 125), (0, 50), (50, 100), (0, 5, 10)))


def population(exe, seed, count, *, held=False):
    check(held == (seed not in FIT), "overlapping pathway split")
    mode = "pathway-test" if held else "tempo-fit"
    streams, audit = read_population(exe, mode, seed, count, held, False)
    for rows in streams:
        for r in rows:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
