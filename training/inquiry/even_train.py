"""Calibrate the weaker half of a fixed wallet on a fresh practice sample."""
import argparse
from hashlib import sha256
from itertools import product
import json
from pathlib import Path

from audit import check
from horizon_data import ROOT, population

SEED, COUNT = 70229, 384
TEST, STREAMS = (731093, 739103), 192
SCALES = (40, 55, 70, 85, 100, 110, 125, 140, 160)


def select(pairs, trials, failures):
    scores = []
    for (first, late), trial in zip(pairs, trials, strict=True):
        gains = [(half["net"]+50*half["future"])/den for half, den in
                 zip((trial["first"], trial["late"]), failures, strict=True)]
        scores.append(dict(first=first, late=late, minimum=min(gains), total=sum(gains), ledger=trial))
    return max(scores, key=lambda r: (r["minimum"], r["total"])), scores


NAMES = ("even", "horizon", "tempo")


def load_plan(source):
    raw = (ROOT/"schedule.json").read_bytes()
    plan = json.loads(raw)
    info = json.loads((ROOT/"schedule_fit.json").read_bytes())
    check(sha256(raw).hexdigest() == info["model"] == (ROOT/"schedule.sha256").read_text().strip()
          and plan["source"] == source and info["audit"]["seed"] == SEED and info["audit"]["streams"] == COUNT,
          "invalid schedule source")
    winner, trials = select(list(product(SCALES, repeat=2)), [t["ledger"] for t in info["trials"]], info["failures"])
    check(trials == info["trials"] and winner == info["selected"]
          and all(winner[k] == plan[k] for k in ("first", "late")), "wrong half calibration")
    return plan, info


def main():
    import numpy as np
    import torch
    import lead_filter
    from horizon_budget import simulate
    from horizon_replay import load
    from tempo_train import examples, utility
    from train import Head, setup
    from drift_replay import joined

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    _, _, old, model, logs = load()
    rows, audit = population(args.exe, SEED, COUNT)
    x, hits, order = examples(rows, lead_filter.predict_all(rows, model["lead"], old["speed"]))
    del rows
    plan = model["costly"]
    with torch.no_grad():
        out = []
        for h in model["heads"]:
            net = Head(9, inputs=40)
            net.load_state_dict({f"{layer}.{k}": torch.tensor(v)
                                 for layer, fields in joined(h).items() for k, v in fields.items()})
            out.append(net(x))
        scores = utility(torch.stack(out).mean(0), plan["weight"]).numpy()
    pairs = list(product(SCALES, repeat=2))
    trials = simulate(scores, hits.numpy(), order, np.array(plan["table"]), "costly", pairs=pairs,
                      start=0, count=COUNT)
    failures = np.bincount(order[:, 1]//90).tolist()
    check(len(failures) == 2 and min(failures) > 0, "missing half")
    winner, grid = select(pairs, trials, failures)
    chosen = dict(source=logs[-1]["model"], first=winner["first"], late=winner["late"])
    raw = (json.dumps(chosen, separators=(",", ":"))+"\n").encode()
    info = dict(model=sha256(raw).hexdigest(), audit=audit, failures=failures, trials=grid, selected=winner)
    args.dest.mkdir(exist_ok=False)
    (args.dest/"schedule.json").write_bytes(raw)
    (args.dest/"schedule.sha256").write_text(info["model"]+"\n")
    (args.dest/"schedule_fit.json").write_text(json.dumps(info, sort_keys=True, indent=2, allow_nan=False)+"\n")
    print(winner, info["model"])


if __name__ == "__main__":
    main()
