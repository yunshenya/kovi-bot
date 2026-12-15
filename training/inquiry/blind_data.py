"""Chronological data contract. Hidden labels are only for supervision and scoring."""
from hashlib import sha256
from itertools import groupby
import json
from pathlib import Path
import subprocess

from audit import PRICES, check, verify
from return_data import FAMILIES

ROOT = Path(__file__).resolve().parent / "blind"
FIT = {40103: 320, 40109: 192, 40113: 160, 40119: 64, 40123: 96}
TEST = (411071, 419083)
RETEST = (431033, 439063)
N = 128
CONDITIONS = dict(costly=(PRICES["costly"], 600), larger=(PRICES["costly"], 1200),
                  standard=(PRICES["standard"], 600))
STATES = ("adaptive", "local", "slow", "reset")
POLICIES = (*STATES, "greedy", "drift")
EXTENDED = ("selective", "scaled", *POLICIES)


def segments(rows):
    return [list(s) for _, s in groupby(rows, key=lambda r: (r["from_id"], r["to_id"]))]


def validate(rows, seed, stream, held, compact):
    kind = stream % 4
    short, long = ([(180, 180), (15, 32), (8, 18), (18, 34)] if held else
                   [(180, 180), (22, 38), (11, 21), (22, 38)])[kind]
    phases = segments(rows)
    check(len(rows) == 180 and (len(phases) == 1) == (kind == 0), "wrong hidden calendar")
    families = (*FAMILIES[:2], {"cycle", "combined"} if held else FAMILIES[2])
    previous, tick = None, 0
    for j, group in enumerate(phases):
        a, b = group[0]["from_id"], group[0]["to_id"]
        check(a in range(3) and b in range(3) and (a == b if not j else a == previous and a != b)
              and len(group) <= long and (len(group) >= short or j == len(phases)-1), "broken transition")
        for i, r in enumerate(group):
            mix = min(1., i/(15 if held else 11)) if kind == 3 and j % 2 else 1.
            allowed = (families[a] if mix < 1. else set()) | (families[b] if mix else set())
            check(all(type(r[k]) is int for k in ("stream", "tick", "world", "from_id", "to_id",
                                                  "emitted", "expected"))
                  and r["stream"] == stream and r["tick"] == tick and type(r["passed"]) is bool
                  and r["expected"] in range(4) and r["emitted"] in range(4)
                  and r["world"] >> 13 == ((seed << 19) | ((stream*180+tick) << 1) | int(held))
                  and type(r["mix"]) in (float, int) and r["mix"] == mix and r["family"] in allowed
                  and "site" not in r and "phase" not in r, "wrong device, scope or label")
            if compact or r["passed"]:
                check(not {"runs", "branches", "context", "readings", "x", "causes"} & r.keys(),
                      "unexpected inquiry")
            else:
                verify(r)
                c = r["context"]
                check(c["emitted"] == r["emitted"] and c["original"][c["initial"]] == r["expected"],
                      "receipt mismatch")
            tick += 1
        previous = b


def population(exe, seed, count, *, held=False, repeat=False):
    compact = not held and seed in (40103, 50101)
    mode = "blind-test" if held else "blind-receipts" if compact else "blind-fit"
    if repeat:
        check(held, "repeat control only for evaluation")
        mode = "blind-repeat"
    return read_population(exe, mode, seed, count, held, compact)


def read_population(exe, mode, seed, count, held, compact):
    raw = subprocess.check_output([exe, mode, str(seed), str(count)])
    lines = raw.splitlines()
    check(len(lines) == count*180, "truncated sequence")
    streams = []
    for i in range(count):
        rows = [json.loads(line) for line in lines[180*i:180*(i+1)]]
        validate(rows, seed, i, held, compact)
        streams.append(rows)
    return streams, dict(seed=seed, streams=count, events=len(lines), sha256=sha256(raw).hexdigest(),
                         failures=sum(not r["passed"] for s in streams for r in s))
