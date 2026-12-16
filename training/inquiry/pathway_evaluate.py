"""Rebuild offline training evidence or compare fourteen independent Rust accounts."""
import argparse
import json
from pathlib import Path

import numpy as np
import torch

from audit import PRICES, check
from blind_data import CONDITIONS
from drift_evaluate import head
from drift_replay import joined, verify_choice
from metrics import BOOTSTRAP_SEED, DRAWS
from outlook_budget import predictions
import outlook_evaluate as earlier
from pathway_budget import calibrate, inputs, quotes, tariff
from pathway_data import CALIBRATE, CHILD, CHILD_DEV, FIT, NAMES, OPEN_DEV, STREAMS, TEST, population
import pathway_focus as targeted
from pathway_metrics import summarize
from pathway_replay import CURRENT, load, route, verify_stream
from pathway_train import child_loss, combine, follow, opening_loss, predict, proposals, read
from realize_replay import route as realize_route
from regret_train import augment
from replay import mask
from revise_train import frozen
import sequence_evaluate as prior
from tempo_evaluate import verify_heads
from tempo_replay import history
from train import PREFIX, encode, setup


@torch.no_grad()
def scores(model, focus, x):
    child = predict(model["after"], x[:, 1:])
    a = frozen(joined(focus["root"]), 3, 48)(x[:, :1])
    b = frozen(joined(focus["after"]), 3, 48)(x[:, 1:])
    return child.numpy(), torch.cat((a, b), 1).numpy()


def offers(model, scarcity, prices, cash, states, left, empty, names):
    key = "costly" if prices == PRICES["costly"] else "standard"
    curve = model[key]
    active = np.array([n != "no_reserve" for n in names])
    opening, follow = quotes(prices, cash, tariff(scarcity[key]), states[:, None], left[:, None],
                             active*curve["scale"], active*curve["early"])
    x = inputs(empty[:, None], follow, float(key == "costly"))
    root = predict(model["root"], torch.from_numpy(x)).numpy()
    return curve, opening, follow, root


def plan(curve, prices, cash, name, start, follow, root, child, focus):
    return route(curve, prices, cash, name, start, follow, root.__getitem__, child.__getitem__,
                 lambda i: focus[0 if i is None else i+1])


@torch.no_grad()
def verify_current(streams, base, scarcity, model, focus, parity, *, names=CURRENT):
    diagnostic = head(base, "cause", 15)
    for start in range(0, len(streams), 8):
        rows = [r for s in streams[start:start+8] for r in s if not r["passed"]]
        if not rows:
            continue
        x = encode(rows)
        z = torch.tensor([r["states"]["outlook"] for r in rows])
        seen = torch.cat((x, z[:, None].expand(-1, 7, -1)), -1)
        peaks, winners = (diagnostic(seen)/base["temperature"]).softmax(-1).max(-1)
        h = torch.tensor([history(r, "outlook", "horizon") for r in rows])
        features = augment(torch.cat((x[:, PREFIX], h[:, None].expand(-1, 4, -1)), -1),
                           [r["context"] for r in rows])
        child, classifiers = scores(model, focus, features)
        states = np.array([r["bucket"] for r in rows])
        left = np.array([179-r["tick"] for r in rows])
        for q, (prices, _) in enumerate(CONDITIONS.values()):
            runs = [r["runs"][q] for r in rows]
            cash = np.array([[run[n]["before"] for n in names] for run in runs])
            curve, opening, follow, root = offers(model, scarcity, prices, cash, states, left,
                                                  features[:, 0].numpy(), names)
            for i, run in enumerate(runs):
                for j, name in enumerate(names):
                    path = plan(curve, prices, cash[i, j], name, opening[i, j], follow[i, j], root[i, j],
                                child[i], classifiers[i])
                    m = mask(path)
                    peak = peaks[i, m].item()
                    verify_choice(run[name], path, winners[i, m].item()+1, peak, base["threshold"])
                    gap = abs(run[name]["confidence"]-peak)
                    parity["max_absolute_error"] = max(parity["max_absolute_error"], gap)
                    parity["decisions"] += 1


def evaluate(exe, seed, model, previous, focus, count=STREAMS):
    models, _, scarcity, outlook, _, realize, sequence, detector = previous[:8]
    streams, audit = population(exe, seed, count, held=True)
    error = max(verify_stream(rows, model, previous) for rows in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    verify_current(streams, models[0], scarcity, model, focus, parity)

    def baseline(observer, _, contexts, x):
        return prior.outputs(sequence, detector, observer, contexts, x)

    def frozen_policy(observer, _, contexts, x):
        return predictions(observer, realize, contexts, augment(x, contexts), width=12)

    args = streams, models[0], scarcity, outlook, parity
    earlier.verify_plans(*args, names=("sequence", "rare"), predict=baseline,
                         choose=lambda _, base, *rest: prior.route(sequence, base, *rest))
    earlier.verify_plans(*args, names=("realize",), predict=frozen_policy,
                         choose=lambda _, base, *rest: realize_route(realize, base, *rest))
    earlier.verify_plans(*args, names=("outlook",))
    verify_heads(streams, models[0], scarcity, parity, [("adaptive", scarcity, "horizon")])
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing pathway decisions")
    return dict(audit=audit, parity=parity, **summarize(streams))


@torch.no_grad()
def validate_practice(exe, model, info, previous, focus, record):
    models, joint, scarcity = previous[:3]
    counts = dict(root=0, after=0)
    for audit in info["audit"]:
        seed = audit["seed"]
        actual, data = read(exe, seed, audit["streams"], models, joint)
        check(audit == actual, "changed practice streams")
        if seed in CALIBRATE:
            policy, trials = calibrate(scarcity, model["after"], model["root"], data)
            check(all(model[k] == v for k, v in policy.items()) and info["trials"] == trials,
                  "changed pathway calibration")
            continue
        paid = seed in CHILD or seed in CHILD_DEV
        stage = "after" if paid else "root"
        x, y = combine([targeted.paid(data)]) if paid else targeted.initial(data)
        run = record["runs"][stage]
        if seed not in CHILD_DEV and seed not in OPEN_DEV:
            counts[stage] += int(y.sum())
            continue
        error = targeted.loss(frozen(joined(focus[stage]), 3, 48), x, y)
        check(abs(error.item()-run["validation"]) < 1e-12 and int(y.sum()) == run["validation_positives"]
              and counts[stage] == run["positives"], "changed rare supervision")
        x, y = combine([follow(data)]) if paid else proposals(seed, data, scarcity, model["after"])
        objective = child_loss if paid else opening_loss
        for net, run in zip(model[stage], info["runs"][stage], strict=True):
            score = objective(frozen(joined(net), 9, x.shape[-1]), x, y)
            check(abs(score.item()-run["validation"]) < 1e-12, "changed validation loss")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--verify-training", action="store_true")
    args = parser.parse_args()
    setup()
    model, info, previous, focus, record = load()
    if args.verify_training:
        prior.validate(args.exe, *previous, additional=(*FIT, *TEST))
        validate_practice(args.exe, model, info, previous, focus, record)
        return
    result = dict(model=info["model"], source=model["source"], focus=record["model"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, model, previous, focus) for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
