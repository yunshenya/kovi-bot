"""Generate an isolated study and audit group support before exposing any training rows."""
import argparse
from collections import Counter
from dataclasses import dataclass
from hashlib import sha256
import json
import math
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "evaluation"))
import t02

TASKS = {"T02": (64, 24, 1), "T21": (48, 3, 4), "T27": (16, 1, 6)}
SPLITS = {"train": 12, "validation": 3, "calibration": 2, "test": 3, "shift": 3}
HELD_OUT = ("test", "shift")


def check(ok, reason):
    if not ok:
        raise ValueError(reason)


@dataclass
class Study:
    schema: dict
    rows: dict
    audit: dict


def validate(task, sample, split, counts):
    x, y = sample["x"], sample["target"]
    width = TASKS[task][0]
    check(set(sample) == {"x", "target", "rule", "family"} and len(x) == width
          and all(map(math.isfinite, x)) and math.isfinite(sample["rule"]), "bad prefix")
    if task != "T27":
        check(0 <= sample["rule"] <= 1, "bad rule probability")
        for value, mask in zip(x[:width//2], x[width//2:], strict=True):
            check(mask in (0, 1) and (mask or value == 0), "bad missingness mask")
    if task == "T02":
        ms = y.pop("first_ms")
        actor = t02.SAME if y.pop("same") else t02.OTHER
        bins = t02.labels(0, [(ms, 0, actor)], y.pop("stop_ms"))
        check(y == {"kind": "Arrival", "bins": bins}, "invalid censoring or arrival order")
        if ms <= 0:
            counts["queued"] += 1
        elif None in bins[:4] and not {0, 1}.intersection(bins[:4]):
            counts["censored"] += 1
        else:
            counts["same" if 0 in bins[:4] else "negative"] += 1
        for i, label in enumerate(bins):
            if label is not None:
                counts[f"observed_{i}"] += 1
    elif task == "T21":
        status = y["status"]
        check(y["kind"] == "Route" and status in
              {"Pass", "Fail", "Unknown", "Fault", "Aborted", "Switched"}
              and 0.45 <= y["propensity"] <= 0.95, "unknown route outcome")
        observed = status in ("Pass", "Fail")
        check(not observed or (status == "Pass") == y["oracle"], "inconsistent verdict")
        counts[status] += 1
        if split not in HELD_OUT:
            del y["oracle"]  # No latent outcomes in fitting, early stopping or calibration.
        if status != "Pass":
            del y["elapsed"], y["cost"]  # never a completion-time or success-cost target
    else:
        n = y["tests"]
        check(y["kind"] == "Practice" and n in (16, 32, 64) and x[2]*64 == n
              and x[3] == y["cost"] > 0 and all(0 <= y[k] <= 1 and (y[k]*n).is_integer()
                                                  for k in ("control", "practiced")), "bad pair")
        gain = y["practiced"] - y["control"]
        counts["benefit" if gain > y["cost"] else "harm" if gain < 0 else "no_net_gain"] += 1


def read(path, schema, seed, blocks, for_training):
    check(schema["schema"] == "yunxi-study/1" and tuple(schema["edges_ms"]) == t02.ENDS,
          "unsupported schema")
    features = {t["task"]: t["features"] for t in schema["tasks"]}
    check(list(features) == list(TASKS), "missing task")
    rows = {t: {s: [] for s in SPLITS} for t in TASKS}
    audit = {"seed": seed, "blocks": blocks, "support": {}}
    seen = set()
    digest = sha256()
    with path.open("rb") as stream:
        for line in stream:
            digest.update(line)
            g = json.loads(line)
            task, split, group = g["task"], g["split"], g["group"]
            check(group not in seen and len(g["samples"]) == TASKS[task][1],
                  "cross-split or incomplete world")
            seen.add(group)
            rows[task][split].append((group, g["samples"]))
    audit["sha256"] = digest.hexdigest()
    for task, (width, _, replicas) in TASKS.items():
        names = features[task]
        check(len(names) == len(set(names)) == width, "duplicate or missing features")
        if task != "T27":
            check(names[width//2:] == [k+"_valid" for k in names[:width//2]], "mask order")
        parts = audit["support"][task] = {}
        for split, k in SPLITS.items():
            groups = rows[task][split]
            check(len(groups) == blocks * replicas * k, "incorrect split size")
            counts, families = Counter(), Counter()
            for _, samples in groups:
                for sample in samples:
                    validate(task, sample, split, counts)
                    families[sample["family"]] += 1
            parts[split] = dict(groups=len(groups), rows=sum(families.values()),
                                families=dict(families), counts=dict(counts))
            if for_training:
                check(len(groups) >= 200 and min(families.values()) >= 40, "sparse worlds")
                keys = {"T02": ("same", "negative", "observed_7"),
                        "T21": ("Pass", "Fail", "Switched", "Aborted", "Unknown", "Fault"),
                        "T27": ("benefit", "harm", "no_net_gain")}[task]
                check(min(counts[key] for key in keys) >= 40, "insufficient outcomes")
                if split == "train":
                    check(sum(families.values()) >= 5000 and counts[keys[0]] >= 500,
                          "training support below pilot threshold")
        if task != "T02":
            known = set().union(*(v["families"] for k, v in parts.items() if k != "shift"))
            check(known.isdisjoint(parts["shift"]["families"]), "leaked shift family")
    return Study(schema, rows, audit)


def generate(agent, seed=42, blocks=120, for_training=True):
    with TemporaryDirectory() as tmp:
        raw = subprocess.check_output([str(agent.resolve()), "study", "data", "--seed", str(seed),
                                       "--blocks", str(blocks), "--export", "study"], cwd=tmp)
        schema = json.loads(raw)
        info = schema.pop("data")
        check(info["blocks"] == blocks and info["seed"] == seed, "mismatched study")
        return read(Path(tmp) / "target/yunxi-lab/study.jsonl", schema, seed, blocks, for_training)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("agent", type=Path)
    parser.add_argument("--smoke", action="store_true")
    args = parser.parse_args()
    study = generate(args.agent, blocks=6 if args.smoke else 120, for_training=not args.smoke)
    print(json.dumps(study.audit, sort_keys=True, indent=2))
