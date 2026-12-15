"""Fresh receipt, pricing and held streams for belief correction."""
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "revise"
TRAIN = 1280
DEV = 1536
RECEIPTS = {90101: 896, 90103: 896}
PRICING = {90113: 384}
FIT = {**RECEIPTS, **PRICING}
TEST = (911041, 919061)
STREAMS = 256
RETEST = (931093, 939103)
RECHECK_STREAMS = 192
RECHECK = ("raw", "fixed", "raw_scaled", "revise", "switch", "horizon")
NAMES = ("revise", "fixed", "blind", "hard", "switch", "instant", "horizon", "tempo")


def population(exe, seed, count, *, held=False, recheck=False):
    check(held == (seed not in FIT), "revision population collision")
    check(not recheck or held, "recheck requires held streams")
    compact = seed in RECEIPTS
    mode = "revise-test" if held else "tempo-receipts" if compact else "tempo-fit"
    if recheck:
        mode = "revise-recheck"
    streams, audit = read_population(exe, mode, seed, count, held, compact)
    for rows in streams:
        for r in rows:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
    return streams, audit
