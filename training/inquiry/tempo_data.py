"""Immutable split identities for the anonymous drift-rate experiment."""
from pathlib import Path

from audit import check
from blind_data import read_population

ROOT = Path(__file__).resolve().parent / "tempo"
FIT = {60101: 768, 60107: 384, 60133: 288}
TEST = (611041, 619061)
STREAMS = 256
NAMES = ("tempo", "fixed", "net_only", "track", "balanced", "greedy")


def population(exe, seed, count, *, held=False):
    compact = not held and seed == 60101
    mode = "tempo-test" if held else "tempo-receipts" if compact else "tempo-fit"
    streams, audit = read_population(exe, mode, seed, count, held, compact)
    for stream in streams:
        for r in stream:
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5),
                  "wrong count of matching follow-up signals")
    return streams, audit
