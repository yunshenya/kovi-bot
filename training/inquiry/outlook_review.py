"""Exploratory re-calibration for a six-point wallet on two fresh lab cohorts."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
from metrics import BOOTSTRAP_SEED, DRAWS
from outlook_budget import opportunities, predictions
from outlook_data import FIT, STREAMS, TEST, population
from outlook_replay import load, premium, route
from replay import mask
from scarcity_replay import rate
from scarcity_train import batch
import tempo_replay
from train import setup
from trust_metrics import paired

REVIEW = (1531093, 1539103)
ARMS = ("tight", "outlook", "adaptive")
METRICS = ("net", "retry", "future", "spent", "missed_any", "unrealized")


def select(trials):
    def objective(row):
        case = row["cases"]["costly"]
        return case["net"]+50*(case["future"]-case["late_missed"]-case["late_unrealized"])
    return max(trials, key=objective)["params"]


def compare(data, failures):
    check(data.shape == (2, failures.shape[1], len(ARMS), len(METRICS))
          and failures.shape == data.shape[:2], "incomplete review")
    weights = np.vstack((np.ones(failures.shape[1], int), draws(np.arange(failures.shape[1]))))
    output = {}
    for phase, rows, counts in (("all", data.sum(0), failures.sum(0)),
                                ("first", data[0], failures[0]), ("late", data[1], failures[1])):
        n = weights @ counts
        check((n > 0).all(), "empty review window")
        den = n[:, None]*np.array([100, 1, 4, 100, 1, 1])
        totals = (weights @ rows.reshape(len(rows), -1)).reshape(len(n), len(ARMS), -1)
        policies, delta = {}, {}
        for i, name in enumerate(ARMS):
            policies[name] = dict(zip(METRICS, (totals[0, i]/den[0]).tolist(), strict=True))
            if i:
                diff = (totals[:, 0]-totals[:, i])/den
                delta[name] = {key: paired(v) for key, v in zip(METRICS, diff.T, strict=True)}
        output[phase] = dict(failures=int(n[0]), policies=policies, paired=delta)
    return output


def evaluate(exe, seed, models, joint, scarcity, model, params):
    streams, audit = population(exe, seed, STREAMS, held=True)
    prices, limit = CONDITIONS["costly"]
    tight = dict(costly=dict(model["costly"], **params))
    data = np.zeros((2, STREAMS, len(ARMS), len(METRICS)), int)
    failures = np.zeros((2, STREAMS), int)
    signatures = {name: sha256() for name in ARMS}
    for start in range(0, STREAMS, 16):
        block = streams[start:start+16]
        rows = [r for s in block for r in s if not r["passed"]]
        x, hits, order, labels = batch(block, models, joint)
        values = predictions(model, scarcity, [r["context"] for r in rows], x)
        eligible, _ = opportunities(hits.numpy(), prices)
        cash = np.full((len(block), len(ARMS)), limit)
        for k, (row, pair, outcomes, prob, now, possible) in enumerate(zip(
                rows, order, hits.tolist(), *(v.tolist() for v in values), strict=True)):
            stream, tick = pair
            index = stream-start
            half = int(tick >= 90)
            failures[half, stream] += 1
            record = row["runs"][0]
            context = dict(tick=tick, bucket=int(labels[index, tick]))
            for j, name in enumerate(ARMS):
                before = int(cash[index, j])
                if name == "adaptive":
                    price = rate(scarcity, None, context, name, prices, 179-tick, before)
                    path = tempo_replay.route(now, prices, before, price, scarcity["costly"]["weight"])
                else:
                    policy = tight if name == "tight" else model
                    price = premium(policy, scarcity, "outlook", context, prices, before)
                    wallet = dict(prices=prices, outlook=dict(before=before))
                    path = route(policy, scarcity, context, wallet, "outlook", prob, now, possible)
                spent = sum(prices[i] for i in path)
                cash[index, j] -= spent
                after = int(cash[index, j])
                check(0 <= after <= before, "review overspent")
                if name != "tight":
                    control = record[name]
                    check((before, after, price, path) == tuple(control[key] for key in
                          ("before", "after", "premium", "path")), "changed review control")
                signatures[name].update(bytes(path+[255])+np.array([before, after, price], dtype="<u2").tobytes())
                m = mask(path)
                retry, later = outcomes[m]
                important = eligible[k].any()
                data[half, stream, j] += (100*(retry+later)-spent, retry, later, spent,
                                          important and not path, important and not eligible[k, m])
    check(failures.sum() == audit["failures"], "review omissions")
    return dict(audit=audit, signatures={k: v.hexdigest() for k, v in signatures.items()},
                groups=compare(data, failures))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    models, joint, scarcity, model, info, *_ = load()
    check(len(set(REVIEW)) == 2 and set(REVIEW).isdisjoint((*FIT, *TEST)), "review seed reuse")
    params = select(info["trials"]["costly"])
    result = dict(model=info["model"], params=params, condition=CONDITIONS["costly"],
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, models, joint, scarcity, model, params)
                               for seed in REVIEW})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
