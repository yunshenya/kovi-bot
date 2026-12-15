"""Rebuild the pricing experiment and independently score all ten live accounts."""
import argparse
import json
from pathlib import Path

from audit import check
from blind_data import CONDITIONS
import joint_evaluate
from metrics import BOOTSTRAP_SEED, DRAWS
from scarcity_budget import calibrate
from scarcity_data import CALIBRATE, DEMAND, FIT, NAMES, STREAMS, TEST, population
from scarcity_metrics import summarize
from scarcity_replay import UNIT, controls, load, verify_stream
from scarcity_train import batch, offers
from tempo_evaluate import verify_heads
from train import setup


def evaluate(exe, seed, models, joint, model, count=STREAMS):
    streams, audit = population(exe, seed, count, held=True)
    error = max(verify_stream(rows, models, joint, model) for rows in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    joint_evaluate.verify_new(streams, models, joint, parity, UNIT)
    for policy, names, rule in controls(models, model):
        verify_heads(streams, models[0], policy, parity, [(n, policy, "horizon") for n in names], rule=rule)
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing decisions")
    return dict(audit=audit, parity=parity, **summarize(streams))


def validate(exe, models, joint, model, logs, info, additional=()):
    from drift_replay import joined
    from revise_train import frozen

    joint_evaluate.validate(exe, *logs, additional=(*FIT, *TEST, *additional))
    heads = [frozen(joined(h), 9, 40) for h in model["heads"]]
    data = {}
    for audit in info["audit"]:
        seed = audit["seed"]
        streams, actual = population(exe, seed, audit["streams"])
        check(actual == audit, "scarcity training data changed")
        if seed in DEMAND or seed in CALIBRATE:
            data[seed] = offers(batch(streams, models, joint), heads)
        del streams
    policy, record = calibrate(data[next(iter(DEMAND))], data[next(iter(CALIBRATE))])
    check(all(model[k] == v for k, v in policy.items()) and all(info[k] == v for k, v in record.items()),
          "cannot reconstruct training transitions, continuation prices or calibration")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    models, joint, model, logs, info = load()
    validate(args.exe, models, joint, model, logs, info)
    result = dict(model=info["model"], source=model["source"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, models, joint, model) for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
