"""Fixed populations and paired policies for the forward budget experiment."""
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "horizon"
RECEIPTS = {70101: 768, 70103: 768}
FIT = {**RECEIPTS, 70111: 640, 70133: 384}
TEST = (711041, 719061)
WEIGHTS = (0, 25, 60, 100)
SCALES = (25, 50, 75, 90, 100, 110, 125, 150, 175, 200, 250)
FLAT = (0, 10, 20, 30, 40, 50, 65, 80, 100, 125, 150, 175, 200, 250, 300, 400, 500, 600, 800)
DEMAND = 128
STREAMS = 256
NAMES = ("horizon", "fixed", "unpaced", "track", "budget", "tempo", "flat")


def population(exe, seed, count, *, held=False, recheck=False):
    check(not recheck or held, "recheck requires held streams")
    compact = seed in RECEIPTS
    mode = "horizon-test" if held else "tempo-receipts" if compact else "tempo-fit"
    if recheck:
        mode = "horizon-recheck"
    streams, audit = read_population(exe, mode, seed, count, held, compact)
    for rows in streams:
        for r in rows:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
