"""Fresh practice stages and natural streams for ordering two paid tests."""
from itertools import product
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "orient"
CHILD = {200101: 512, 200103: 512}
CHILD_DEV = {200107: 192}
OPEN = {200109: 512, 200111: 512}
OPEN_DEV = {200113: 192}
CALIBRATE = {200117: 448}
FIT = {**CHILD, **CHILD_DEV, **OPEN, **OPEN_DEV, **CALIBRATE}
TEST = (2011041, 2019061)
STREAMS = 256
NAMES = ("orient", "symmetric", "reverse", "no_rare", "blind", "single", "myopic", "eager",
         "pathway", "focused", "sequence", "rare", "outlook", "adaptive", "selective", "flipped")
ORDERS = tuple((i, j) for i in range(3) for j in range(3) if i != j)
REVERSE = tuple(ORDERS.index((j, i)) for i, j in ORDERS)
WEIGHT, REFERENCE, EAGER = 32, 12, 192
PRIORITY_WEIGHT, QUANTILE = 100, .995
PARAMS = ("scale", "early", "penalty", "boost")
GRID = tuple(product((80, 95, 110, 125), (0, 25, 50), (0, 10, 25), (4, 12, 24, 48, 96)))


def population(exe, seed, count, *, held=False):
    check(held == (seed not in FIT), "overlapping orient split")
    mode = "orient-test" if held else "tempo-fit"
    streams, audit = read_population(exe, mode, seed, count, held, False)
    for rows in streams:
        for r in rows:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
