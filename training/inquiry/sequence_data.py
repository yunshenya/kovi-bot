"""Practice cohorts, held-out streams and candidate policies for sequential evidence."""
from itertools import product
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "sequence"
TRAIN = {180101: 448, 180103: 448}
DEV = {180107: 160}
DEMAND = {180109: 384, 180111: 384}
CALIBRATE = {180113: 384}
RARE_TRAIN = {180117: 448, 180119: 448}
RARE_DEV = {180121: 192}
RARE_FIT = {**RARE_TRAIN, **RARE_DEV}
FIT = {**TRAIN, **DEV, **DEMAND, **CALIBRATE}
TEST = (1811041, 1819061)
STREAMS = 256
NAMES = ("sequence", "no_bonus", "no_preview", "single", "wait_only", "residual", "stacked",
         "realize", "regret", "outlook", "adaptive", "rare")
PARAMS = ("weight", "bonus", "option", "blend", "early")
GRID = tuple(product((0, 25, 50), (25, 100, 250), (50, 100), (0, 25, 50, 100), (0, 25, 50)))


def population(exe, seed, count, *, held=False):
    check(held == (seed not in FIT and seed not in RARE_FIT), "overlapping sequence split")
    mode = "sequence-test" if held else "tempo-fit"
    streams, audit = read_population(exe, mode, seed, count, held, False)
    for rows in streams:
        for r in rows:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
