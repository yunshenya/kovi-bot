"""Separate whole streams for fitting, stopping, estimating wait values and testing."""
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "joint"
TRAIN = {130101: 512, 130103: 512}
DEV = {130107: 192}
TIMING = {130109: 192}
FIT = {**TRAIN, **DEV, **TIMING}
TEST = (1311041, 1319061)
STREAMS = 256
RETEST = (1331093, 1339103)
RECHECK = 192
COST = ("unit", "unit_detached", "unit_prior", "unit_blind", "joint", "legacy")
DYNAMIC = ("joint", "detached", "prior", "blind", "legacy")
QUOTA = ("slot", "slot_detached", "slot_prior", "slot_blind", "previous")
NAMES = DYNAMIC+QUOTA


def population(exe, seed, count, *, held=False, cost=False):
    check(held == (seed not in FIT), "overlapping joint populations")
    check(not cost or held, "cost intervention is evaluation only")
    mode = "joint-cost" if cost else "joint-test" if held else "tempo-fit"
    streams, audit = read_population(exe, mode, seed, count, held, False)
    for rows in streams:
        for r in rows:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
