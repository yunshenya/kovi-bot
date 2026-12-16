"""Reconstruct the practice evidence or evaluate frozen ordered decisions on fresh Rust streams."""
import argparse
import json
from pathlib import Path

import numpy as np
import torch

from audit import PRICES, check
from blind_data import CONDITIONS
from drift_replay import joined
from metrics import BOOTSTRAP_SEED, DRAWS
from orient_budget import calibrate, continuation
from orient_data import CALIBRATE, CHILD, CHILD_DEV, FIT, NAMES, OPEN_DEV, STREAMS, TEST, population
from orient_metrics import summarize
from orient_priority import cutoffs, loss as priority_loss, required
from orient_replay import CURRENT, PREVIOUS, load, route, verify_stream
from orient_train import (child_loss, children, openings, pooled, predict, read, root_loss,
                          support, tagged)
from outlook_budget import predictions
import outlook_evaluate as earlier
import pathway_evaluate as prior
import sequence_evaluate as baseline_eval
from regret_train import augment
from revise_train import frozen
from tempo_evaluate import verify_heads
from train import setup


def outputs(model, priority, observer, contexts, features, key):
    """All four hypothetical lamps are synthesized from the empty prefix."""
    x = tagged(features, key == "costly")
    prob, now, future = predictions(observer, dict(heads=model["after"]), contexts, x, width=12)
    bids = continuation(future.numpy(), model[key]["boost"])
    blind = (prob[..., None]*bids).sum(2)
    initial = predict(model["root"], x[:, 0])
    scores = predict(priority["heads"], x[:, 0])
    return np.concatenate((initial, scores), axis=1), now[:, 1:].numpy(), blind


def evaluate(exe, seed, model, priority, previous, count=STREAMS):
    pathway, _, parents, focus, _ = previous
    models, _, scarcity, observer, _, _, sequence, detector = parents[:8]
    streams, audit = population(exe, seed, count, held=True)
    error = max(verify_stream(rows, model, previous) for rows in streams)
    parity = dict(decisions=0, max_absolute_error=error)

    def current(observer, _, contexts, x):
        features = augment(x, contexts)
        scores = [outputs(model, priority, observer, contexts, features, key) for key in ("standard", "costly")]
        return tuple(np.stack(pair, axis=1) for pair in zip(*scores, strict=True))

    def choose(_, base, r, run, name, first, after, blind):
        prices = run["prices"]
        k = int(prices == PRICES["costly"])
        return route(model, priority, base, r, prices, run[name]["before"], name,
                     first[k][:21], after[k], first[k][21:], blind[k])

    def baseline(observer, _, contexts, x):
        return baseline_eval.outputs(sequence, detector, observer, contexts, x)

    args = streams, models[0], scarcity, observer, parity
    earlier.verify_plans(*args, names=CURRENT, predict=current, choose=choose)
    prior.verify_current(streams, models[0], scarcity, pathway, focus, parity, names=PREVIOUS)
    earlier.verify_plans(*args, names=("sequence", "rare"), predict=baseline,
                         choose=lambda _, base, *rest: baseline_eval.route(sequence, base, *rest))
    earlier.verify_plans(*args, names=("outlook",))
    verify_heads(streams, models[0], scarcity, parity, [("adaptive", scarcity, "horizon")])
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing ordered decisions")
    return dict(audit=audit, parity=parity, **summarize(streams))


@torch.no_grad()
def check_loss(networks, runs, width, objective, x, y):
    for params, run in zip(networks, runs, strict=True):
        value = objective(frozen(joined(params), width, 49), x, y)
        check(abs(value.item()-run["validation"]) < 1e-12, "ordered validation changed")


@torch.no_grad()
def validate_practice(exe, model, info, priority, record, previous):
    models, joint, scarcity = previous[2][:3]
    labels = {k: [] for k in ("child", "child_dev", "open", "open_dev")}
    count = torch.zeros(6)
    for audit in info["audit"]:
        seed = audit["seed"]
        actual, data = read(exe, seed, audit["streams"], models, joint)
        check(actual == audit, "changed ordered practice streams")
        if seed in CALIBRATE:
            policy, trials = calibrate(scarcity, model["after"], model["root"], data)
            check(all(model[k] == v for k, v in policy.items()) and trials == info["trials"],
                  "changed order calibration")
        elif seed in CHILD or seed in CHILD_DEV:
            x, y = pooled([children(data)])
            labels["child" if seed in CHILD else "child_dev"].append(y[:, 6:9])
            if seed in CHILD_DEV:
                check_loss(model["after"], info["runs"]["after"], 12, child_loss, x, y)
        else:
            x, y = pooled([openings(data, model["after"])])
            labels["open_dev" if seed in OPEN_DEV else "open"].append(y[:, 9:15])
            hits = data[1][1]
            target = torch.cat([required(hits, PRICES[key], block) for key, block in
                                zip(("costly", "standard"), y[:, 9:15].chunk(2), strict=True)])
            if seed in OPEN_DEV:
                check_loss(model["root"], info["runs"]["root"], 21, root_loss, x, y)
                check_loss(priority["heads"], record["runs"], 6, priority_loss, x, target)
                check(record["dev_positives"] == target.sum(0).tolist()
                      and all(abs(priority[k]-v) < 1e-12 for k, v in cutoffs(priority["heads"], x).items()),
                      "changed priority threshold or labels")
            else:
                count += target.sum(0)
    check({k: support(torch.cat(values)) for k, values in labels.items()} == info["support"]
          and count.tolist() == record["positives"], "wrong support for ordered positives")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--verify-training", action="store_true")
    args = parser.parse_args()
    setup()
    model, info, priority, record, previous = load()
    if args.verify_training:
        baseline_eval.validate(args.exe, *previous[2], additional=(*prior.FIT, *prior.TEST, *FIT, *TEST))
        prior.validate_practice(args.exe, *previous)
        validate_practice(args.exe, model, info, priority, record, previous)
        return
    result = dict(model=info["model"], source=model["source"], priority=record["model"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, model, priority, previous) for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
