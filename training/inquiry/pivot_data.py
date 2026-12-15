"""Fresh streams for correction, action values, reserve calibration and locked tests."""
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "pivot"
TRAIN, DEV = 1408, 1664
RECEIPTS = {110101: 960, 110103: 960}
VALUE_TRAIN = 704
VALUES = {110111: 864}
PRICING = {110113: 640}
FIT = {**RECEIPTS, **VALUES, **PRICING}
TEST = (1111041, 1119061)
STREAMS = 256
REVIEW = {112101: 960, 112103: 960}
RETEST = (1131093, 1139103)
RECHECK_STREAMS = 192
NAMES = ("pivot", "correct", "allocate", "belief", "fast", "trust", "revise", "flat")
RECHECK = ("review", *NAMES[:-1])
NEW = ("pivot", "allocate", "fast", "flat", "review")


def population(exe, seed, count, *, held=False, recheck=False):
    check(held == (seed not in FIT and seed not in REVIEW), "pivot population collision")
    check(not recheck or held, "review requires held streams")
    compact = seed in RECEIPTS or seed in REVIEW
    mode = "pivot-test" if held else "tempo-receipts" if compact else "tempo-fit"
    if recheck:
        mode = "pivot-review"
    streams, audit = read_population(exe, mode, seed, count, held, compact)
    for rows in streams:
        for r in rows:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
