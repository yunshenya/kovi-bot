"""Verify frozen fits or compare live wallets on two fresh natural populations."""
import argparse
import json
from pathlib import Path

import torch

from audit import check
from blind_data import CONDITIONS
from metrics import BOOTSTRAP_SEED, DRAWS
from outlook_budget import predictions
import outlook_evaluate as outlook_eval
import realize_evaluate
from realize_replay import route as previous_route
from regret_replay import route as original_route
from regret_train import augment
from sequence_budget import calibrate
from sequence_data import CALIBRATE, DEMAND, FIT, NAMES, RARE_FIT, STREAMS, TEST, population
from sequence_metrics import summarize
from sequence_replay import CURRENT, load, route, verify_stream
from sequence_train import WIDTH, read
from tempo_evaluate import verify_heads
from train import setup


def outputs(model, detector, observer, contexts, inputs):
    x = augment(inputs, contexts)
    probs, now, later = predictions(observer, model, contexts, x, width=WIDTH)
    _, rare_now, rare_later = predictions(observer, dict(heads=[detector]), contexts, x, width=3)
    return probs, torch.cat((now, rare_now), -1), torch.cat((later, rare_later), -1)


def evaluate(exe, seed, models, joint, scarcity, outlook, regret, realize, model, detector, count=STREAMS):
    streams, audit = population(exe, seed, count, held=True)
    error = max(verify_stream(rows, models, joint, scarcity, outlook, regret, realize, model) for rows in streams)
    parity = dict(decisions=0, max_absolute_error=error)

    def current(observer, _, contexts, inputs):
        return outputs(model, detector, observer, contexts, inputs)

    def previous(observer, _, contexts, inputs):
        return predictions(observer, realize, contexts, augment(inputs, contexts), width=12)

    def original(observer, _, contexts, inputs):
        return predictions(observer, regret, contexts, augment(inputs, contexts))

    args = streams, models[0], scarcity, outlook, parity
    outlook_eval.verify_plans(*args, names=CURRENT, predict=current,
                              choose=lambda _, base, *rest: route(model, base, *rest))
    outlook_eval.verify_plans(*args, names=("realize",), predict=previous,
                              choose=lambda _, base, *rest: previous_route(realize, base, *rest))
    outlook_eval.verify_plans(*args, names=("regret",), predict=original,
                              choose=lambda observer, base, *rest: original_route(regret, observer, base, *rest))
    outlook_eval.verify_plans(*args, names=("outlook",))
    verify_heads(streams, models[0], scarcity, parity, [("adaptive", scarcity, "horizon")])
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing sequence decisions")
    return dict(audit=audit, parity=parity, **summarize(streams))


def validate_practice(exe, models, joint, scarcity, outlook, realize, model, info, rare_info):
    demand = []
    for audit in info["audit"]+rare_info["audit"]:
        seed = audit["seed"]
        if seed in DEMAND or seed in CALIBRATE:
            actual, data = read(exe, seed, audit["streams"], models, joint)
            if seed in DEMAND:
                demand.append(data)
            else:
                valid = data
        else:
            streams, actual = population(exe, seed, audit["streams"])
            del streams
        check(audit == actual, "changed sequence practice streams")
    policy, record = calibrate(scarcity, outlook, realize, model["heads"], demand, valid)
    check(all(model[k] == v for k, v in policy.items()) and all(info[k] == v for k, v in record.items()),
          "changed sequence estimates or calibration")


def validate(exe, models, joint, scarcity, outlook, regret, realize, model, detector, info, rare_info, source, logs,
             *, additional=()):
    realize_evaluate.validate(exe, models, joint, scarcity, outlook, regret, realize, source, *logs,
                              additional=(*FIT, *RARE_FIT, *TEST, *additional))
    validate_practice(exe, models, joint, scarcity, outlook, realize, model, info, rare_info)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--verify-training", action="store_true", help="reconstruct upstream fits and calibration")
    args = parser.parse_args()
    setup()
    loaded = load()
    if args.verify_training:
        validate(args.exe, *loaded)
        return
    model, info, rare_info = loaded[6], loaded[8], loaded[9]
    result = dict(model=info["model"], detector=rare_info["model"], source=model["source"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, *loaded[:8]) for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
