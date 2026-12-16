"""Reconcile frozen Rust paths on unseen streams and pair whole-wallet outcomes."""
import argparse
from functools import partial
import json
from pathlib import Path
import sys

import numpy as np
import torch

from audit import PRICES, check
from blind_data import CONDITIONS
from drift_evaluate import head
from drift_metrics import draws
from drift_replay import verify_choice
from launch_budget import calibrate
from launch_data import BOOST, CAL, DEV, FIT, NAMES, STREAMS, TEST, population
from launch_replay import CURRENT, OLD, load, route, verify_stream
from launch_train import examples, forecast, inputs, networks, objective, offer, pool, read
from metrics import BOOTSTRAP_SEED, DRAWS
from orient_budget import continuation
import orient_evaluate as prior
from orient_metrics import FIELDS, classify, conversion
from orient_replay import route as ordered
from orient_train import predict, tagged
from outlook_budget import predictions
import outlook_evaluate as earlier
from pathway_budget import tariff
from realize_metrics import outcomes
from regret_train import augment
from replay import mask
import sequence_evaluate as baseline
from sequence_metrics import midpoint
from tempo_evaluate import verify_heads
from tempo_replay import history
from train import PREFIX, encode, setup
from trust_metrics import budgets

EXTRA = (("screened", "alert"), ("alert", "flipped"))


def summarize(streams):
    weights = draws([s[0]["stream"] for s in streams])
    return dict(midpoint=midpoint(streams, weights, NAMES),
                **budgets(streams, weights, NAMES, ("orient", "sequence"), additional=EXTRA),
                **outcomes(streams, weights, names=NAMES, fields=FIELDS, score=partial(classify, names=NAMES),
                           with_pricing=False, select=conversion, additional=EXTRA))


@torch.no_grad()
def verify_launch(streams, model, previous, parity):
    parent, _, priority, _, path = previous
    models, _, scarcity, observer = path[2][:4]
    base = models[0]
    diagnostic = head(base, "cause", 15)
    nets = networks(model["heads"])
    for start in range(0, len(streams), 8):
        rows = [r for s in streams[start:start+8] for r in s if not r["passed"]]
        if not rows:
            continue
        x = encode(rows)
        z = torch.tensor([r["states"]["launch"] for r in rows])
        observed = torch.cat((x, z[:, None].expand(-1, 7, -1)), -1)
        peak, winner = (diagnostic(observed)/base["temperature"]).softmax(-1).max(-1)
        peak, winner = peak.tolist(), winner.tolist()
        h = torch.tensor([history(r, "launch", "horizon") for r in rows])
        contexts = [r["context"] for r in rows]
        features = augment(torch.cat((x[:, PREFIX], h[:, None].expand(-1, 4, -1)), -1), contexts)
        left = np.array([179-r["tick"] for r in rows])
        state = np.array([r["bucket"] for r in rows])
        for key in ("costly", "standard"):
            costly = key == "costly"
            prices = PRICES[key]
            batch = tagged(features, costly)
            prob, now, future = predictions(observer, dict(heads=parent["after"]), contexts, batch, width=12)
            paid = now[:, 1:].tolist()
            bids = continuation(future.numpy(), BOOST)
            blind = (prob[..., None]*bids).sum(2).tolist()
            logits = predict(priority["heads"], batch[:, 0]).tolist()
            for index in ((0, 1) if costly else (2,)):
                runs = [r["runs"][index] for r in rows]
                cash = np.array([[run[n]["before"] for n in CURRENT] for run in runs])
                k, inverse = np.unique((np.arange(len(rows))[:, None]*1201+cash).ravel(), return_inverse=True)
                ix, funds = np.divmod(k, 1201)
                follow = offer(prices, funds, tariff(scarcity[key]), state[ix], left[ix])
                values = inputs(features[ix, 0].numpy(), costly, follow)
                y = forecast(nets, values).tolist()
                q = values[:, -6:].tolist()
                for r, (run, offsets) in enumerate(zip(runs, inverse.reshape(cash.shape), strict=True)):
                    for name, slot in zip(CURRENT, offsets, strict=True):
                        c = run[name]
                        path = route(model[key], priority[key], prices, c["before"], c["premium"], name,
                                     y[slot], q[slot], paid[r], logits[r], blind[r])
                        m = mask(path)
                        verify_choice(c, path, winner[r][m]+1, peak[r][m], base["threshold"])
                        error = abs(peak[r][m]-c["confidence"])
                        parity["max_absolute_error"] = max(parity["max_absolute_error"], error)
                        parity["decisions"] += 1


def evaluate(exe, seed, model, previous, count=STREAMS):
    parent, _, priority, _, path = previous
    models, _, scarcity, observer, _, _, sequence, detector = path[2][:8]
    streams, audit = population(exe, seed, count, held=True)
    error = max(verify_stream(rows, model, previous) for rows in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    verify_launch(streams, model, previous, parity)

    def current(observer, _, contexts, x):
        features = augment(x, contexts)
        scores = [prior.outputs(parent, priority, observer, contexts, features, key) for key in ("standard", "costly")]
        return tuple(np.stack(pair, axis=1) for pair in zip(*scores, strict=True))

    def choose(_, base, r, run, name, first, after, blind):
        prices = run["prices"]
        k = int(prices == PRICES["costly"])
        return ordered(parent, priority, base, r, prices, run[name]["before"], name,
                       first[k][:21], after[k], first[k][21:], blind[k])

    args = streams, models[0], scarcity, observer, parity
    earlier.verify_plans(*args, names=OLD, predict=current, choose=choose)
    earlier.verify_plans(*args, names=("sequence",),
                         predict=lambda obs, _, c, x: baseline.outputs(sequence, detector, obs, c, x),
                         choose=lambda _, base, *rest: baseline.route(sequence, base, *rest))
    earlier.verify_plans(*args, names=("outlook",))
    verify_heads(streams, models[0], scarcity, parity, [("adaptive", scarcity, "horizon")])
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing launch decisions")
    print(seed, parity, file=sys.stderr, flush=True)
    return dict(audit=audit, parity=parity, **summarize(streams))


@torch.no_grad()
def validate_practice(exe, model, info, previous):
    parent = previous[0]
    parents = previous[4][2]
    nets = networks(model["heads"])
    for audit in info["audit"]:
        seed = audit["seed"]
        actual, data = read(exe, seed, audit["streams"], parents)
        check(actual == audit, "changed launch practice")
        if seed in DEV:
            x, y = pool(examples(data, parent, parents[2], seed))
            for net, run in zip(nets, info["runs"], strict=True):
                check(abs(objective(net, x, y).item()-run["validation"]) < 1e-12, "changed launch validation")
        if seed in CAL:
            policy, trials = calibrate(nets, parent, parents[2], data)
            check(all(model[k] == v for k, v in policy.items()) and trials == info["trials"],
                  "changed launch calibration")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--verify-training", action="store_true")
    args = parser.parse_args()
    setup()
    model, info, previous = load()
    if args.verify_training:
        path = previous[4]
        baseline.validate(args.exe, *path[2], additional=(*prior.prior.FIT, *prior.prior.TEST,
                                                         *prior.FIT, *prior.TEST, *FIT, *TEST))
        prior.prior.validate_practice(args.exe, *path)
        prior.validate_practice(args.exe, *previous)
        validate_practice(args.exe, model, info, previous)
        return
    result = dict(model=info["model"], source=model["source"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, model, previous) for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
