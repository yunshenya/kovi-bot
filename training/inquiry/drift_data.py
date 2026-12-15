"""Chronological laboratory episodes and the feedback available between devices."""
from hashlib import sha256
import json
from pathlib import Path
import subprocess

from audit import PRICES, SHIFT, check, verify
from drift_filter import step, trust

FIT = {20101: 128, 20107: 320, 20113: 320, 20117: 96}
TEST = (221057, 227011)
STREAMS = 192
QUOTES = dict(standard=PRICES["standard"], costly=PRICES["costly"], novel=[3, 55, 24])
ROOT = Path(__file__).resolve().parent / "drift"


def symbol(row):
    return 2*int(row["expected"] != row["emitted"]) + int(row["passed"])


def start(model):
    e = model["emission"][0]
    return dict(belief=model["initial"], trust=trust(model, model["initial"]),
                learning=False, local=[e[1]+e[3], e[2]+e[3]])


def update(model, state, feedback):
    belief = step(model, state["belief"], feedback)
    learning = belief[0] < (.85 if state["learning"] else .45)
    if learning:
        local = [.8*v+.2*y for v, y in zip(state["local"], (feedback % 2, feedback // 2), strict=True)]
    else:
        local = start(model)["local"]
    return dict(belief=belief, trust=trust(model, belief), learning=learning, local=local)


def validate(rows, seed, held, stream, *, review=False):
    check(len(rows) == 96, "truncated stream")
    kind = ("steady", "sensor", "mapping", "mixed")[stream % 4]
    phases = [r["phase"] for r in rows]
    if kind == "steady":
        check(phases == ["steady"]*96, "missing stable control")
    else:
        begin, end = phases.count("stable"), 96-phases.count("return")
        check(21 <= begin <= 30 and 62 <= end <= 73
              and phases == ["stable"]*begin+[kind]*(end-begin)+["return"]*(96-end), "invalid change times")
    families = dict(sensor={"jam", "both", "normal"},
                    mapping={"cycle", "combined"} if held else {"swap", "ring", "ring_jam"},
                    mixed=SHIFT if held else {"ring", "fading", "fading_ring", "fading_swap"})
    for i, r in enumerate(rows):
        prefix = (seed << 19) | ((stream*96+i) << 1) | int(held)
        check(type(r["world"]) is int and r["world"] >> 13 == prefix and type(r["stream"]) is int
              and r["stream"] == stream and type(r["tick"]) is int and r["tick"] == i and r["family"] in families.get(r["phase"], {"normal", "jam", "swap"}),
              "out of sequence or contaminated population")
        check(type(r["passed"]) is bool and all(type(r[k]) is int and r[k] in range(4)
              for k in ("expected", "emitted")), "invalid receipt")
        if r["passed"]:
            keys = {"stream", "tick", "world", "phase", "family", "passed", "expected", "emitted"}
            if held or review:
                keys.add("prior")
            check(set(r) == keys, "unexpected inquiry after success")
        else:
            verify(r)
            c = r["context"]
            check(c["emitted"] == r["emitted"] and c["original"][c["initial"]] == r["expected"],
                  "receipt does not match first action")


def population(exe, seed, n, held=False, *, review=False):
    mode = ("drift-review" if review else "drift") + ("-test" if held else "-fit")
    raw = subprocess.check_output([exe, mode, str(seed), str(n)])
    lines = raw.splitlines()
    check(len(lines) == 96*n, "missing encounters")
    streams, failures = [], 0
    for i in range(n):
        rows = [json.loads(line) for line in lines[96*i:96*(i+1)]]
        validate(rows, seed, held, i, review=review)
        streams.append(rows)
        failures += sum(not r["passed"] for r in rows)
    return streams, dict(seed=seed, streams=n, events=len(lines), failures=failures, sha256=sha256(raw).hexdigest())
