"""Separate streams for learning, calibrating and comparing commitments."""
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "switch"
FIT = {80101: 768, 80103: 768}
TRAIN = 1280
TEST = (811041, 819061)
STREAMS = 256
NAMES = ("switch", "instant", "confirm", "horizon", "tempo", "transfer")


def population(exe, seed, count, *, held=False):
    check(held == (seed not in FIT), "training/test collision")
    mode = "switch-test" if held else "tempo-receipts"
    streams, audit = read_population(exe, mode, seed, count, held, not held)
    for rows in streams:
        for r in rows:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
