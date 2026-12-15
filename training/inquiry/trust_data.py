"""Independent streams for fitting reliability, calibration, spending and final scoring."""
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "trust"
TRAIN, DEV = 1280, 1536
RECEIPTS = {100101: 896, 100103: 896}
PRICING = {100113: 512}
FIT = {**RECEIPTS, **PRICING}
TEST = (1011041, 1019061)
STREAMS = 256
COVERAGE = (1031093, 1039103)
COVERAGE_STREAMS = 192
NAMES = ("trust", "belief", "eager", "cold", "raw", "revise", "fixed", "switch")


def population(exe, seed, count, *, held=False):
    check(held == (seed not in FIT), "trust population collision")
    compact = seed in RECEIPTS
    mode = "trust-test" if held else "tempo-receipts" if compact else "tempo-fit"
    streams, audit = read_population(exe, mode, seed, count, held, compact)
    for rows in streams:
        for r in rows:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
