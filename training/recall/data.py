"""Audited synthetic worlds. Keep the simulator's labels out of model.forward."""
from collections import Counter
from hashlib import sha256
import json
from pathlib import Path
import subprocess

import numpy as np

BLOCKS = 600
SEED = 42
FRESH = 1751
SIZES = {"train": 12, "validation": 3, "calibration": 2, "test": 3, "shift": 3}
FAMILIES = {"stable", "reversal", "noisy"}
SHIFT = {"rapid_switch", "stuck_sensor"}


def check(ok, reason):
    if not ok:
        raise ValueError(reason)


def records(executable, mode, seed, blocks, digest):
    # Raw log stays inside Rust. Stream only adjudicated labels and pre-decision evidence.
    cmd = [str(Path(executable).resolve()), mode, str(seed), str(blocks)]
    with subprocess.Popen(cmd, stdout=subprocess.PIPE) as child:
        try:
            for line in child.stdout:
                digest.update(line)
                yield json.loads(line)
        finally:
            child.stdout.close()
    check(child.returncode == 0, "simulator failed")


def encode(snapshot):
    signals, episodes, links = (snapshot[k] for k in ("signals", "episodes", "links"))
    check([r["age"] for r in signals] == list(range(7, -1, -1)), "bad observation order")
    check(Counter((r["context"], r["key"]) for r in episodes) ==
          {(c, k): 3 for c in range(4) for k in range(4)}, "incomplete episodes")
    check(Counter(r["key"] for r in links) == {k: 3 for k in range(4)}, "incomplete links")
    check(min(r["age"] for r in links) > max(r["age"] for r in episodes)
          and min(r["age"] for r in episodes) > 7, "overlapping timescales")
    rows = signals + episodes + links
    check(len({r["root"] for r in rows}) == 68, "duplicate evidence")
    return [[r["context"], r["key"], r["value"], r["quality"], r["age"]] for r in rows]


class Worlds:
    def __init__(self, n):
        self.ids = []
        self.families = Counter()
        self.raw = np.empty((n, 68, 5))
        self.task = np.empty(n, dtype=np.int64)
        self.labels = np.empty((n, 3), dtype=np.int64)

    def add(self, record):
        i = len(self.ids)
        check(i < len(self.task), "overflowing split")
        check(len(record["labels"]) == 3 and
              all(type(v) is int and 0 <= v < 4 for v in [record["snapshot"]["task"], *record["labels"]]),
              "invalid task or supervision")
        self.ids.append(record["world"])
        self.families[record["family"]] += 1
        self.raw[i] = encode(record["snapshot"])
        self.task[i] = record["snapshot"]["task"]
        self.labels[i] = record["labels"]

    def audit(self, split):
        check(len(self.ids) == len(self.task) and set(self.families) ==
              (SHIFT if split == "shift" else FAMILIES), "invalid split or family")
        check(np.isfinite(self.raw).all() and np.isin(self.raw[:, :, :3], range(4)).all()
              and np.isin(self.labels, range(4)).all() and np.isin(self.task, range(4)).all()
              and ((self.raw[:, :, 3] >= 0) & (self.raw[:, :, 3] <= 1)).all(), "bad observations")
        return dict(worlds=len(self.ids), families=dict(self.families),
                    link_age=[int(self.raw[:, 56:, 4].min()), int(self.raw[:, 56:, 4].max())])


def generate(executable, mode, seed, blocks=BLOCKS, verifier=None):
    parts = {k: Worlds(blocks*n) for k, n in SIZES.items()
             if (k in ("test", "shift")) == (mode == "test")}
    digest, seen = sha256(), set()
    for row in records(executable, mode, seed, blocks, digest):
        identity = row["world"]
        check(identity not in seen and identity >> 32 == seed, "duplicate or foreign world")
        seen.add(identity)
        parts[row["split"]].add(row)
        if verifier is not None:
            verifier(row)
    return parts, dict(seed=seed, blocks=blocks, sha256=digest.hexdigest(),
                       splits={k: b.audit(k) for k, b in parts.items()})
