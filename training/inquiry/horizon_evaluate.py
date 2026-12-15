"""Check all data fingerprints and reproduce each Rust decision before scoring."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import subprocess

from audit import check
from blind_data import CONDITIONS
from horizon_data import FIT, NAMES, RECEIPTS, STREAMS, TEST, population
from horizon_metrics import summarize
from horizon_replay import controls, load, verify_stream
from metrics import BOOTSTRAP_SEED, DRAWS
from tempo_data import FIT as TEMPO_FIT
from tempo_evaluate import verify_heads
from train import setup


def evaluate(exe, seed, base, previous, old, model):
    streams, audit = population(exe, seed, STREAMS, held=True)
    error = max(verify_stream(s, base, previous, old, model) for s in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    for net, arms in controls(old, model):
        verify_heads(streams, base, net, parity, arms)
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing decisions")
    return dict(audit=audit, parity=parity, **summarize(streams))


def validate(exe, logs):
    base, repeat, balance, tempo, info = logs
    audits = base["audit"]+[repeat["audit"]]+balance["audit"]+tempo["audit"]+info["audit"]
    seeds = [a["seed"] for a in audits]+list(TEST)
    check(len(set(seeds)) == len(seeds), "overlapping populations")
    for a in audits:
        seed = a["seed"]
        prefix = "tempo" if seed in TEMPO_FIT or seed in FIT else "blind"
        suffix = "receipts" if seed in (40103, 50101, 60101) or seed in RECEIPTS else "fit"
        raw = subprocess.check_output([exe, f"{prefix}-{suffix}", str(seed), str(a["streams"])])
        check(sha256(raw).hexdigest() == a["sha256"], "training data changed")
        del raw


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    base, previous, old, model, logs = load()
    validate(args.exe, logs)
    result = dict(model=logs[-1]["model"], previous=logs[-2]["model"], base=logs[0]["model"],
                  conditions=CONDITIONS, bootstrap=dict(unit="stream", stratified=True, draws=DRAWS,
                                                        seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, base, previous, old, model) for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
