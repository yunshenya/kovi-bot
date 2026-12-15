"""Entire anonymous streams are assigned to one split before any windows are drawn."""
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "revert"
RECEIPTS = {120101: 960, 120103: 960, 120107: 960}
TRAIN, DEV = 1920, 2304
TIMING = {120113: 384}
FIT = {**RECEIPTS, **TIMING}
TEST = (1211041, 1219061)
STREAMS = 256
RETEST = (1231093, 1239103)
RECHECK = 192
DYNAMIC = ("revert", "hold", "allocate", "review")
QUOTA = ("quota", "quota_hold", "quota_old", "early")
NAMES = DYNAMIC+QUOTA
BLOCK, LIMIT = 7, 84


def population(exe, seed, count, *, held=False, balanced=False):
    check(held == (seed not in FIT), "overlapping revert split")
    compact = seed in RECEIPTS
    mode = "revert-test" if held else "tempo-receipts" if compact else "tempo-fit"
    if balanced:
        check(held, "balanced comparison requires fresh streams")
        mode = "revert-balanced"
    streams, audit = read_population(exe, mode, seed, count, held, compact)
    for stream in streams:
        for r in stream:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
