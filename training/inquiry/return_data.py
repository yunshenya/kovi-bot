"""Audited sequences of devices. Only site boundaries and past receipts feed memory."""
from hashlib import sha256
from itertools import groupby
import json
from pathlib import Path
import subprocess

from audit import check, verify
from drift_data import symbol

ROOT = Path(__file__).resolve().parent / "revisit"
FIT = {30103: 224, 30109: 160, 30113: 160, 30119: 48}
TEST = (313031, 317077)
CONFIRM = (331019, 337031)
N = 128
VISITS = (("repeat",)*3, ("replace",)*3, ("gradual",)*3, ("gradual", "replace", "repeat"))
FAMILIES = ({"normal", "jam", "swap"}, {"normal", "jam", "both"}, {"swap", "ring", "ring_jam"})


def visits(stream):
    return [list(visit) for _, visit in groupby(stream, key=lambda r: r["site"])]


def validate(stream, seed, i, held, compact):
    groups = visits(stream)
    ids = [g[0]["site"] for g in groups]
    check(len(stream) == 180 and len(ids) == 6 and sorted(ids[:3]) == list(range(3))
          and ids[3:] == [ids[0], ids[1], ids[0]], "incomplete site route")
    check(sorted(g[0]["to_id"] for g in groups[:3]) == [0, 1, 2], "invalid initial regimes")
    phases = ("first",)*3+VISITS[i % 4]
    last = {}
    families = FAMILIES[:2]+({"cycle", "combined"} if held else FAMILIES[2],)
    tick = 0
    for visit, (rows, phase) in enumerate(zip(groups, phases, strict=True)):
        target = rows[0]["to_id"]
        site = ids[visit]
        source = last.get(site, target)
        check(abs(tick-30*visit) <= 4 and type(target) is int and target in range(3)
              and ((target == source) == (phase in ("first", "repeat"))), "invalid visit")
        for j, r in enumerate(rows):
            mix = min(1., j/(19 if held else 15)) if phase == "gradual" else 1.
            prefix = (seed << 19) | ((i*180+tick) << 1) | int(held)
            check(all(type(r[k]) is int for k in ("site", "stream", "tick", "world", "from_id", "to_id"))
                  and r["world"] >> 13 == prefix and r["stream"] == i and r["tick"] == tick
                  and r["phase"] == phase and type(r["mix"]) in (int, float) and r["mix"] == mix
                  and r["to_id"] == target
                  and r["from_id"] == source, "wrong visit clock or device split")
            possible = (families[source] if mix < 1 else set()) | (families[target] if mix > 0 else set())
            check(r["family"] in possible and type(r["passed"]) is bool
                  and all(type(r[k]) is int and r[k] in range(4) for k in ("expected", "emitted")),
                  "unexpected fault family or receipt")
            if compact or r["passed"]:
                check(not {"runs", "x", "readings", "causes", "branches"} & r.keys(), "unexpected inquiry")
            else:
                verify(r)
                c = r["context"]
                check(c["original"][c["initial"]] == r["expected"] and c["emitted"] == r["emitted"],
                      "receipt mismatch")
            tick += 1
        last[site] = target


def population(exe, seed, count, *, held=False, confirm=False):
    compact = seed in (30103, 30127) and not held
    mode = "return-test" if held else "return-receipts" if compact else "return-fit"
    if confirm:
        check(held, "expected a held confirmation population")
        mode = "return-confirm"
    raw = subprocess.check_output([exe, mode, str(seed), str(count)])
    lines = raw.splitlines()
    check(len(lines) == count*180, "truncated population")
    streams = []
    for i in range(count):
        stream = [json.loads(line) for line in lines[180*i:180*(i+1)]]
        validate(stream, seed, i, held, compact)
        streams.append(stream)
    return streams, dict(seed=seed, streams=count, events=len(lines), sha256=sha256(raw).hexdigest(),
                         failures=sum(not r["passed"] for s in streams for r in s))


def inputs(rows):
    """Include a final extra row for writing the archive *after* the last receipt."""
    past, ema = [], [0.]*4
    for r in [*rows, None]:
        window = past[-6:]
        full = [past.count(i)/max(1, len(past)) for i in range(4)]
        recent = [window.count(i)/max(1, len(window)) for i in range(4)]
        yield full+recent+ema+[min(20, len(past))/20]
        if r is not None:
            k = symbol(r)
            past.append(k)
            ema = [.8*v+.2*(i == k) for i, v in enumerate(ema)]


def regime(r):
    # Offline supervision and scoring only. This mix is never an inference feature.
    return [(1-r["mix"])*(i == r["from_id"])+r["mix"]*(i == r["to_id"]) for i in range(3)]


def context(x, p):
    return p+[x[8]+x[10], x[10]+x[11], x[12]]
