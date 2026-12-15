"""Rebuild training evidence and reconcile eight Rust accounts on new streams."""
import argparse
import json
from pathlib import Path

import torch

from audit import check
from blind_data import CONDITIONS
from drift_evaluate import head
from drift_replay import verify_choice
from joint_evaluate import verify_new
from metrics import BOOTSTRAP_SEED, DRAWS
from outlook_budget import calibrate, predictions
from outlook_data import CALIBRATE, DEMAND, FIT, NAMES, STREAMS, TEST, population
from outlook_metrics import summarize
from outlook_replay import load, route, verify_stream
from replay import mask
import scarcity_evaluate
from scarcity_replay import UNIT
from scarcity_train import batch
from tempo_evaluate import verify_heads
from tempo_replay import history
from train import PREFIX, encode, setup


@torch.no_grad()
def verify_plans(streams, base, scarcity, model, parity, *, names=NAMES[:4], predict=predictions, choose=route):
    diagnostic = head(base, "cause", 15)
    for start in range(0, len(streams), 16):
        rows = [r for s in streams[start:start+16] for r in s if not r["passed"]]
        if not rows:
            continue
        x = encode(rows)
        z = torch.tensor([r["states"]["outlook"] for r in rows])
        observed = torch.cat((x, z[:, None].expand(-1, 7, -1)), -1)
        peaks, winners = (diagnostic(observed)/base["temperature"]).softmax(-1).max(-1)
        h = torch.tensor([history(r, "outlook", "horizon") for r in rows])
        inputs = torch.cat((x[:, PREFIX], h[:, None].expand(-1, 4, -1)), -1)
        bids = predict(model, scarcity, [r["context"] for r in rows], inputs)
        arrays = [v.tolist() for v in (*bids, peaks, winners)]
        for r, prob, now, simulated, peak, winner in zip(rows, *arrays, strict=True):
            for run in r["runs"]:
                for name in names:
                    path = choose(model, scarcity, r, run, name, prob, now, simulated)
                    m = mask(path)
                    verify_choice(run[name], path, winner[m]+1, peak[m], base["threshold"])
                    error = abs(run[name]["confidence"]-peak[m])
                    parity["max_absolute_error"] = max(parity["max_absolute_error"], error)
                    parity["decisions"] += 1


def evaluate(exe, seed, models, joint, scarcity, model, info, count=STREAMS):
    streams, audit = population(exe, seed, count, held=True)
    error = max(verify_stream(rows, models, joint, scarcity, model) for rows in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    verify_plans(streams, models[0], scarcity, model, parity)
    verify_new(streams, models, joint, parity, UNIT)
    for policy, names in ((scarcity, ("adaptive", "pooled")), (models[-3]["policy"], ("legacy",))):
        verify_heads(streams, models[0], policy, parity, [(n, policy, "horizon") for n in names])
    check(parity["decisions"] == audit["failures"]*len(CONDITIONS)*len(NAMES), "missing decisions")
    return dict(audit=audit, parity=parity, **summarize(streams, model, info["pooled"]))


def validate(exe, models, joint, scarcity, model, info):
    for audit in info["audit"]:
        seed = audit["seed"]
        streams, actual = population(exe, seed, audit["streams"])
        check(audit == actual, "outlook training streams changed")
        if seed in DEMAND:
            _, hits, order, labels = batch(streams, models, joint)
            demand = hits.numpy(), order, labels
        if seed in CALIBRATE:
            contexts = [r["context"] for s in streams for r in s if not r["passed"]]
            data = batch(streams, models, joint)
        del streams
    policy, log = calibrate(model, scarcity, demand, contexts, data)
    check(all(model[k] == v for k, v in policy.items()) and all(info[k] == v for k, v in log.items()),
          "cannot reproduce budget forecast and selection")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    models, joint, scarcity, model, info, logs, source = load()
    scarcity_evaluate.validate(args.exe, models, joint, scarcity, logs, source, additional=(*FIT, *TEST))
    validate(args.exe, models, joint, scarcity, model, info)
    result = dict(model=info["model"], source=model["source"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, models, joint, scarcity, model, info)
                               for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
