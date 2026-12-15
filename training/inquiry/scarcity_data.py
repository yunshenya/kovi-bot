"""Whole streams for conditional evidence values, continuation prices and final scoring."""
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "scarcity"
TRAIN = {140101: 384, 140103: 384}
DEV = {140107: 160}
DEMAND = {140109: 384}
CALIBRATE = {140113: 384}
FIT = {**TRAIN, **DEV, **DEMAND, **CALIBRATE}
TEST = (1411041, 1419061)
STREAMS = 256
DYNAMIC = ("adaptive", "pooled", "flat", "greedy", "unit", "legacy")
QUOTA = ("fixed", "fixed_pool", "previous", "early")
NAMES = DYNAMIC+QUOTA
WEIGHTS = (0, 25, 50, 75, 100)
SCALES = (50, 65, 80, 90, 100, 110, 125, 150)
FLAT = (0, 10, 20, 30, 40, 50, 65, 80, 100, 125, 150, 175, 200, 250, 300, 400, 500, 600, 800)


def state(p, mode):
    # Resolve ties in channel order, just as in the independent Rust observer.
    return p.index(max(p))+3*int(max(p) < .75 or mode.index(max(mode)) != 0)


def population(exe, seed, count, *, held=False):
    check(held == (seed not in FIT), "overlapping scarcity populations")
    mode = "scarcity-test" if held else "tempo-fit"
    streams, audit = read_population(exe, mode, seed, count, held, False)
    for stream in streams:
        for r in stream:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
