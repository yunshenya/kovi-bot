"""Verify the complete lineage, then replay every prospective and frozen account."""
import argparse
import json
from pathlib import Path

from audit import check
from blind_data import CONDITIONS
from joint_evaluate import verify_new
from metrics import BOOTSTRAP_SEED, DRAWS
from outlook_budget import predictions
import outlook_evaluate as prior
from outlook_review import REVIEW
from regret_budget import calibrate
from regret_data import CALIBRATE, DEMAND, FIT, NAMES, STREAMS, TEST, population
from regret_metrics import summarize
from regret_replay import load, route, verify_stream
from regret_train import augment, read
from scarcity_replay import UNIT
from tempo_evaluate import verify_heads
from train import setup


def evaluate(exe, seed, models, joint, scarcity, outlook, model, count=STREAMS):
    streams, audit = population(exe, seed, count, held=True)
    error = max(verify_stream(rows, models, joint, scarcity, outlook, model) for rows in streams)
    parity = dict(decisions=0, max_absolute_error=error)

    def predict(observer, _, contexts, inputs):
        return predictions(observer, model, contexts, augment(inputs, contexts))

    def choose(observer, base, *args):
        return route(model, observer, base, *args)

    prior.verify_plans(streams, models[0], scarcity, outlook, parity,
                       names=NAMES[:5], predict=predict, choose=choose)
    prior.verify_plans(streams, models[0], scarcity, outlook, parity, names=("outlook", "no_risk"))
    verify_heads(streams, models[0], scarcity, parity, [(n, scarcity, "horizon") for n in ("adaptive", "pooled")])
    verify_new(streams, models, joint, parity, UNIT)
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing regret decisions")
    return dict(audit=audit, parity=parity, **summarize(streams, model, outlook))


def validate(exe, models, joint, scarcity, outlook, model, info):
    demand = []
    for audit in info["audit"]:
        seed = audit["seed"]
        if seed in CALIBRATE or seed in DEMAND:
            actual, data = read(exe, seed, audit["streams"], models, joint)
            if seed in DEMAND:
                _, hits, order, labels = data[1]
                demand.append((hits.numpy(), order, labels))
            else:
                valid = data
            del data
        else:
            streams, actual = population(exe, seed, audit["streams"])
            del streams
        check(audit == actual, "changed regret practice streams")
    policy, record = calibrate(model, scarcity, outlook, demand, valid)
    check(all(model[k] == v for k, v in policy.items()) and all(info[k] == v for k, v in record.items()),
          "changed calibration, budget risk or learning values")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    models, joint, scarcity, outlook, model, info, source, logs = load()
    prior.scarcity_evaluate.validate(args.exe, models, joint, scarcity, *logs,
                                     additional=(*prior.FIT, *prior.TEST, *REVIEW, *FIT, *TEST))
    prior.validate(args.exe, models, joint, scarcity, outlook, source)
    validate(args.exe, models, joint, scarcity, outlook, model, info)
    result = dict(model=info["model"], source=model["source"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, models, joint, scarcity, outlook, model)
                               for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
