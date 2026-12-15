"""Estimate conservative purchase and attribution thresholds on disjoint practice batches."""
import argparse
from bisect import bisect_right
from collections import defaultdict
from hashlib import sha256
import json
from math import sqrt
from pathlib import Path
from statistics import fmean, stdev

from audit import PRICES, REGULAR, check, population
from plan_replay import verify_paths, weights
from replay import mask

FIT = (13057, 13063)
TEST = (114901, 117017)
Z = 1.645
MIN = 30


def selected(row):
    return row["runs"][row["world"] % len(PRICES)]


def group(row, run, reserve):
    path = run["decision"]["path"]
    if not path:
        return None
    j = path[0]
    root = row["scores"][0]
    margin = root["gain"][j]+max(0., run["option"][j])-reserve*(1-root["trust"])-run["prices"][j]/100
    check(margin > 0., "nonpositive purchase")
    return j, bisect_right((.10, .25, .50), margin)


def lower(samples):
    if len(samples) < MIN:
        return None
    return fmean(samples)-Z*stdev(samples)/sqrt(len(samples))


def fit_purchase(rows, reserve):
    samples = defaultdict(list)
    for r in rows:
        run = selected(r)
        key = group(r, run, reserve)
        if key is not None:
            path = run["decision"]["path"]
            reward = r["branches"][mask(path)]["hits"] - r["branches"][0]["hits"]
            cost = sum(run["prices"][i] for i in path)/100
            samples[(*key, r["family"] not in REGULAR)].append(reward-cost)
    grid, report = [], []
    for i in range(3):
        arm = []
        for j in range(4):
            groups = [samples[i, j, k] for k in (False, True)]
            bounds = list(map(lower, groups))
            arm.append(all(b is not None and b > 0. for b in bounds))
            report.append(dict(first=i, bin=j, n=list(map(len, groups)), lower=bounds))
        grid.append(arm)
    return grid, report


def allowed(row, run, model):
    key = group(row, run, model["reserve"])
    return bool(key is not None and model["allow"][key[0]][key[1]])


def wilson(n, correct):
    if n < MIN:
        return None
    p = correct/n
    return (p+Z**2/(2*n)-Z*sqrt((p*(1-p)+Z**2/(4*n))/n))/(1+Z**2/n)


def fit_acceptance(rows, model):
    samples = defaultdict(list)
    for r in rows:
        run = selected(r)
        path = run["decision"]["path"] if allowed(r, run, model) else []
        node = r["scores"][mask(path)]
        p = node["posterior"]
        right = p.index(max(p))+1 == r["causes"]
        samples[bool(r["x"][0][3]), r["family"] not in REGULAR].append((node["trust"], right))
    thresholds, report = [], []
    for conflict in (False, True):
        for j in range(50, 100):
            groups = [[ok for trust, ok in samples[conflict, k] if trust >= j/100] for k in (False, True)]
            bounds = [wilson(len(g), sum(g)) for g in groups]
            if all(b is not None and b >= .8 for b in bounds):
                thresholds.append(j/100)
                report.append(dict(n=list(map(len, groups)), lower=bounds))
                break
        else:
            thresholds.append(1.)
            report.append(None)
    return thresholds, report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    planner, meta = weights()

    def practice(seed):
        parts, audit = population(args.executable, seed, False, planning=True, practice=True)
        for r in parts["train"]:
            verify_paths(r, planner)
        return parts["train"], audit

    rows, a = practice(FIT[0])
    allow, buys = fit_purchase(rows, planner["reserve"])
    del rows
    rows, b = practice(FIT[1])
    threshold, accepted = fit_acceptance(rows, dict(allow=allow, reserve=planner["reserve"]))
    digest = sha256((a["sha256"]+b["sha256"]).encode()).hexdigest()
    data = dict(format="yunxi-guard/1", domain="synthetic", dataset=digest,
                planner=meta["model"], allow=allow, threshold=threshold)
    raw = (json.dumps(data, separators=(",", ":"), allow_nan=False)+"\n").encode()
    report = dict(audit=[a, b], buys=buys, accepted=accepted, model=sha256(raw).hexdigest())
    args.out.mkdir(exist_ok=False)
    (args.out/"guard.json").write_bytes(raw)
    (args.out/"guard.sha256").write_text(report["model"]+"\n")
    (args.out/"guard_fit.json").write_text(json.dumps(report, sort_keys=True, indent=2)+"\n")
    print(data, flush=True)


if __name__ == "__main__":
    main()
