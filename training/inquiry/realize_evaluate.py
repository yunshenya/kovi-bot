"""Reproduce the training lineage or score every wallet on fresh natural streams."""
import argparse
import json
from pathlib import Path

from audit import check
from blind_data import CONDITIONS
from metrics import BOOTSTRAP_SEED, DRAWS
from outlook_budget import predictions
import outlook_evaluate as outlook_eval
from outlook_review import REVIEW
from realize_budget import calibrate
from realize_data import CALIBRATE, DEMAND, FIT, NAMES, STREAMS, TEST, population
from realize_metrics import summarize
from realize_replay import load, route, verify_stream
from realize_train import read
import regret_evaluate as regret_eval
from regret_replay import route as original_route
import scarcity_evaluate
from regret_train import augment
from tempo_evaluate import verify_heads
from train import setup


def evaluate(exe, seed, models, joint, scarcity, outlook, regret, model, count=STREAMS):
    streams, audit = population(exe, seed, count, held=True)
    error = max(verify_stream(rows, models, joint, scarcity, outlook, regret, model) for rows in streams)
    parity = dict(decisions=0, max_absolute_error=error)

    def current(observer, _, contexts, inputs):
        return predictions(observer, model, contexts, augment(inputs, contexts), width=12)

    def previous(observer, _, contexts, inputs):
        return predictions(observer, regret, contexts, augment(inputs, contexts))

    args = streams, models[0], scarcity, outlook, parity
    outlook_eval.verify_plans(*args, names=NAMES[:7], predict=current,
                             choose=lambda _, base, *rest: route(model, base, *rest))
    outlook_eval.verify_plans(*args, names=("regret", "no_loss"), predict=previous,
                             choose=lambda observer, base, *rest: original_route(regret, observer, base, *rest))
    outlook_eval.verify_plans(*args, names=("outlook",))
    verify_heads(streams, models[0], scarcity, parity, [("adaptive", scarcity, "horizon")])
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing realization decisions")
    return dict(audit=audit, parity=parity, **summarize(streams))


def validate(exe, models, joint, scarcity, outlook, regret, model, info, source, logs, *, additional=()):
    previous, upstream = logs
    additional = (*outlook_eval.FIT, *outlook_eval.TEST, *REVIEW, *regret_eval.FIT, *regret_eval.TEST, *FIT, *TEST, *additional)
    scarcity_evaluate.validate(exe, models, joint, scarcity, *upstream, additional=additional)
    outlook_eval.validate(exe, models, joint, scarcity, outlook, previous)
    regret_eval.validate(exe, models, joint, scarcity, outlook, regret, source)
    validate_practice(exe, models, joint, scarcity, outlook, regret, model, info)


def validate_practice(exe, models, joint, scarcity, outlook, regret, model, info):
    demand = []
    for audit in info["audit"]:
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
        check(audit == actual, "changed realization practice streams")
    policy, record = calibrate(scarcity, outlook, regret, model["heads"], demand, valid)
    check(all(model[k] == v for k, v in policy.items()) and all(info[k] == v for k, v in record.items()),
          "changed realized values, signs or pricing grid")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--verify-training", action="store_true", help="reconstruct all upstream fits and exit")
    args = parser.parse_args()
    setup()
    loaded = load()
    if args.verify_training:
        validate(args.exe, *loaded)
        return
    model, info = loaded[5:7]
    result = dict(model=info["model"], source=model["source"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, *loaded[:6]) for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
