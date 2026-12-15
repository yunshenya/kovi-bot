"""Independent replay of the evidence boundary and complete-world partition."""
from hashlib import sha256
import json
from pathlib import Path
import subprocess

from metrics import verify_outcomes

V1 = Path(__file__).resolve().parent / "v1"
V2 = V1.with_name("v2")
FIT = (1351, 2183)
TEST = (21673, 52081)
RETEST = (90217, 76301)
BLOCKS = 1000
PRICES = dict(standard=[4, 12, 10], cheap=[1, 3, 2], costly=[20, 65, 50], scarce=[2, 45, 20])
REGULAR = {"normal", "jam", "swap", "both"}
SHIFT = {"intermittent", "cycle", "combined"}


def check(ok, message):
    if not ok:
        raise ValueError(message)


def best(values):
    k = 0
    for i, v in enumerate(values):
        if v > values[k]+1e-12:
            k = i
    return k


def features(c, readings, mask):
    a, b, d = (r if mask & (1 << j) else None for j, r in enumerate(readings))
    raw, lit, last = c["raw"], c["emitted"], c["last"]
    state, old = c["state"], c["original"]
    top = best(state)
    bits = [a is not None, b is not None, d is not None, old[c["initial"]] != lit, raw == lit, raw == top,
            c["confidence"], c["quality"], state[raw], state[lit], c["expired"], a == raw, a == lit,
            b == raw, b == lit, d == old[c["test"]], a is not None and a == b, last == raw, last == lit,
            c["last_raw"] == raw, c["last_pass"], c["successes"]/6, top == lit, last == top, a == top,
            b == top, d == top, a == last, b == last, d == raw, d is not None and d == a, d is not None and d == b]
    return list(map(float, bits))


def _symbol(v):
    return type(v) is int and v in range(4)


def _probability(v):
    return type(v) in (int, float) and 0 <= v <= 1+1e-9


def _verify_context(c):
    # Check before indexing. Negative labels alias valid lamps in Python.
    fields = ("initial", "test", "emitted", "raw", "last", "last_raw")
    check(type(c) is dict and all(_symbol(c.get(k)) for k in fields), "invalid lamp or command")
    old, state = c.get("original"), c.get("state")
    check(type(old) is list and all(map(_symbol, old)) and sorted(old) == list(range(4)),
          "invalid original wiring")
    check(type(state) is list and len(state) == 4 and all(map(_probability, state))
          and abs(sum(state)-1.) <= 1e-9, "invalid target distribution")
    check(_probability(c.get("confidence")) and _probability(c.get("quality"))
          and type(c.get("expired")) is bool and type(c.get("last_pass")) is bool
          and type(c.get("successes")) is int and c["successes"] in range(7), "invalid history or quality")


def verify(row):
    verify_outcomes(row)
    fixes, c, readings = row.get("fixes"), row.get("context"), row.get("readings")
    _verify_context(c)
    check(type(fixes) is int and 0 < fixes < 65536 and not fixes & 1, "bad intervention results")
    wins = [m for m in range(1, 16) if fixes & (1 << m)]
    causes = 0
    for m in wins:
        if not any(t != m and t & m == t for t in wins):
            causes |= m
    check(type(row.get("causes")) is int and causes == row["causes"], "wrong minimal repair union")
    check(c["initial"] != c["test"]
          and row["wiring"][c["initial"]] == c["emitted"] != row["targets"][0]
          and type(readings) is list and len(readings) == 3 and all(map(_symbol, readings))
          and row["wiring"][c["test"]] == readings[2], "wrong evidence or failed command")
    check(type(row.get("x")) is list and len(row["x"]) == 7, "missing evidence set")
    for mask, x in enumerate(row["x"]):
        check(x == features(c, readings, mask) and all(map(_probability, x)),
              "unpaid evidence or feature drift")


def population(exe, seed, held, blocks=BLOCKS, *, diverse=False, planning=False, practice=False, guarded=False):
    check(not guarded or (planning and held), "guard only available for held-out plans")
    check(not practice or (planning and not held), "practice cannot use held-out worlds")
    mode = "inquire-test" if held else "inquire-fit"
    families = REGULAR
    if planning:
        check(not diverse, "ambiguous population")
        if held:
            mode = "plan-guard-test" if guarded else "plan-test"
        else:
            mode = "plan-practice" if practice else "plan-fit"
        if not held:
            families = REGULAR | {"ring", "ring_jam", "fading", "fading_swap", "fading_ring"}
    elif diverse:
        mode = "inquire-diverse-test" if held else "inquire-diverse-fit"
        if not held:
            families = REGULAR | {"ring", "ring_jam"}
    raw = subprocess.check_output([exe, mode, str(seed), str(blocks)])
    parts = {"test": [], "shift": []} if held else {"train": [], "validation": [], "calibration": []}
    sizes = dict.fromkeys(parts, 0)
    seen = set()
    for line in raw.splitlines():
        r = json.loads(line)
        w, split = r.get("world"), r.get("split")
        check(type(w) is int and type(split) is str and type(r.get("family")) is str, "invalid world")
        k = w & 0xffffffff
        slot = k % 23
        expected = next(s for n, s in [(12, "train"), (15, "validation"), (17, "calibration"),
                                        (20, "test"), (23, "shift")] if slot < n)
        check(w >> 32 == seed and w not in seen and k < blocks*23 and expected == split and split in parts
              and r["family"] in (SHIFT if split == "shift" else families), "contaminated population")
        seen.add(w)
        sizes[split] += 1
        if r["passed"] is True:
            check(set(r) == {"world", "split", "family", "passed"}, "unnecessary inquiry after success")
        else:
            check(r["passed"] is False, "invalid verdict")
            verify(r)
            parts[split].append(r)
    check(len(seen) == blocks*(6 if held else 17), "incomplete world population")
    return parts, dict(seed=seed, sha256=sha256(raw).hexdigest(), worlds=sizes,
                       failures={s: len(rs) for s, rs in parts.items()})
