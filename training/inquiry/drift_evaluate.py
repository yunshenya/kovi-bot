"""Audit the chronological policy on new streams and compare it with fixed controls."""
import argparse
from hashlib import sha256
import json
import subprocess
from pathlib import Path

import torch

from audit import check
from drift_data import FIT, QUOTES, STREAMS, TEST, population
from drift_metrics import CHANGED, GROUPS, calibration, detection, summarize
from drift_replay import ADAPTIVE, choose, joined, verify_choice, verify_stream, weights
from guard_replay import calibration as previous
from metrics import BOOTSTRAP_SEED, DRAWS
from plan_train import quoted
from replay import mask
from train import Head, encode, setup


def head(model, name, width):
    net = Head(width, inputs=38)
    net.load_state_dict({f"{layer}.{key}": torch.tensor(v)
                         for layer, fields in joined(model[name]).items() for key, v in fields.items()})
    return net.eval()


@torch.no_grad()
def parity(streams, model):
    error = max(verify_stream(s, model) for s in streams)
    return compare_network(streams, model, ADAPTIVE, error)


@torch.no_grad()
def compare_network(streams, model, names, error=0.):
    gain, option, cause = (head(model, name, n) for name, n in (("gain", 3), ("option", 3), ("cause", 15)))
    count = 0
    for start in range(0, len(streams), 8):
        rows = [r for s in streams[start:start+8] for r in s if not r["passed"]]
        x = encode(rows)
        for name in names:
            history = torch.tensor([r["states"][name] for r in rows])
            inputs = torch.cat((x, history[:, None].expand(-1, 7, -1)), -1)
            gains = gain(inputs).tolist()
            peaks, winners = (cause(inputs)/model["temperature"]).softmax(-1).max(-1)
            peaks, winners = peaks.tolist(), winners.tolist()
            for i, prices in enumerate(QUOTES.values()):
                bonuses = option(quoted(inputs, torch.tensor(prices)/100)).tolist()
                for j, r in enumerate(rows):
                    actual = r["runs"][i][name]
                    path = choose(gains[j], bonuses[j], prices, model["reserve"])
                    k = mask(path)
                    verify_choice(actual, path, winners[j][k]+1, peaks[j][k], model["threshold"])
                    count += 1
                    error = max(error, abs(actual["confidence"]-peaks[j][k]))
    return dict(encounters=sum(map(len, streams)), decisions=count, max_absolute_error=error)


def evaluate(exe, seed, model):
    streams, audit = population(exe, seed, STREAMS, held=True)
    checks = parity(streams, model)
    groups = {}
    for phase in GROUPS:
        report = dict(prior=calibration(streams, phase),
                      schedules={name: summarize(streams, phase, index) for index, name in enumerate(QUOTES)})
        if phase in CHANGED or phase == "changed":
            report["detection"] = detection(streams, phase)
        groups[phase] = report
    return dict(audit=audit, parity=checks, groups=groups)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    model, meta = weights()
    _, guard, old = previous()
    for (seed, n), info in zip(FIT.items(), meta["audit"], strict=True):
        raw = subprocess.check_output([args.exe, "drift-fit", str(seed), str(n)])
        check(sha256(raw).hexdigest() == info["sha256"], "training population changed")
    result = dict(model=meta["model"], planned=guard["planner"], guarded=old["model"],
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, model) for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
