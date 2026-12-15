"""Replay both held populations and score memory and real continuations separately."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import subprocess

from audit import check
from drift_data import QUOTES
from drift_evaluate import compare_network
from drift_metrics import summarize as outcomes
from drift_replay import weights
from metrics import BOOTSTRAP_SEED, DRAWS
from return_data import CONFIRM, FIT, N, ROOT, TEST, population, visits
from return_metrics import summarize
from return_replay import VARIANTS, confirmation, verify_stream
from train import setup


def groups(streams):
    for phase in ("first", "repeat", "replace", "gradual"):
        yield phase, streams
    yield "all_returns", [[dict(r, phase="all_returns") for r in s if r["phase"] != "first"]
                          for s in streams]
    yield "early_repeat", [[dict(r, phase="early_repeat") for v in visits(s)
                            if v[0]["phase"] == "repeat" for r in v[:6]] for s in streams]


def schedule(streams, phase, index, names):
    report = outcomes(streams, phase, index, names)
    runs = [r["runs"][index] for s in streams for r in s if r["phase"] == phase and not r["passed"]]
    check(len(runs) == report["failures"], "wrong probe denominator")
    report["probes"] = {name: sum(len(run[name]["path"]) for run in runs) for name in names}
    return report


def promote(streams):
    """After parity checks only, place confirmation first for paired estimates."""
    for stream in streams:
        for row in stream:
            m = row["memory"]
            m.update(single=m["selected"], single_erased=m["erased"], **row["confirmed"])
            for run in row.get("runs", []):
                run["single"] = run["selected"]
                run["selected"] = run["confirmed"]


def evaluate(exe, seed, model, old, patience):
    streams, audit = population(exe, seed, N, held=True, confirm=bool(patience))
    error = max(verify_stream(s, model, old, patience) for s in streams)
    raw = (*VARIANTS, "confirmed") if patience else VARIANTS
    parity = dict(memory_and_planning=compare_network(streams, model, raw, error),
                  previous=compare_network(streams, old, ("drift",)))
    if patience:
        promote(streams)
    names = (*VARIANTS, "single") if patience else VARIANTS
    tracking = summarize(streams, names)
    reports = {phase: {q: schedule(rows, phase, i, (*names, "drift")) for i, q in enumerate(QUOTES)}
               for phase, rows in groups(streams)}
    return dict(audit=audit, parity=parity, tracking=tracking, groups=reports)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--confirm", action="store_true", help="evaluate persistent disagreement on new streams")
    args = parser.parse_args()
    setup()
    model, meta = weights(ROOT, FIT)
    old, previous = weights()
    training = list(zip(FIT.items(), meta["audit"], strict=True))
    patience, seeds, extra = None, TEST, {}
    if args.confirm:
        config, log = confirmation(meta["model"])
        patience, seeds = config["patience"], CONFIRM
        extra = dict(patience=patience, confirmation=log["model"])
        training.append(((30127, 256), log["audit"]))
    for (seed, count), log in training:
        mode = "return-receipts" if seed in (30103, 30127) else "return-fit"
        raw = subprocess.check_output([args.exe, mode, str(seed), str(count)])
        check(sha256(raw).hexdigest() == log["sha256"], "training population changed")
        del raw
    result = dict(model=meta["model"], previous=previous["model"], prices=QUOTES,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, model, old, patience) for seed in seeds}, **extra)
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
