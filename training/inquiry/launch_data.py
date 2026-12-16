"""Independent synthetic streams and predeclared launch comparisons."""
from itertools import product
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "launch"
TRAIN = {210101: 512, 210103: 512}
DEV = {210107: 192}
CAL = {210109: 448}
FIT = {**TRAIN, **DEV, **CAL}
TEST = (2111041, 2119061)
STREAMS = 256
NAMES = ("launch", "optimistic", "myopic", "single", "runner_up", "ungated",
         "blind", "no_extra", "alert", "screened", "flipped",
         "orient", "selective", "sequence", "adaptive", "outlook")
PARAMS = ("scale", "early", "loss", "future", "floor")
GRID = tuple(product((65, 95, 125), (0, 40), (90, 100, 110), (0, 50, 100), (0, 10)))


def population(exe, seed, count, *, held=False):
    check(held == (seed not in FIT), "overlapping launch split")
    streams, audit = read_population(exe, "launch-test" if held else "tempo-fit", seed, count, held, False)
    for rows in streams:
        for r in rows:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit

# Fixed before training. The same post-debit prices and bids are used in Rust.
FOLLOW_SCALE = 50
BOOST = 24
