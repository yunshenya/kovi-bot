"""Evaluate two independent populations after freezing the observer and thresholds."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import subprocess

from audit import check
from balance_data import FIT, NAMES, STREAMS, TEST
from balance_metrics import summarize
from balance_replay import load, verify_stream
from blind_data import CONDITIONS, FIT as BASE_FIT, read_population
from blind_evaluate import verify_networks
from metrics import BOOTSTRAP_SEED, DRAWS
from train import setup


def evaluate(exe, seed, base, rule, model):
    streams, audit = read_population(exe, "balance-test", seed, STREAMS, True, False)
    error = max(verify_stream(s, base, rule, model) for s in streams)
    parity = verify_networks(streams, [(base, NAMES)], error)
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing decisions")
    return dict(audit=audit, parity=parity, **summarize(streams))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    base, rule, model, (prior, previous, info) = load()
    schedule = {**BASE_FIT, 40139: 160, **FIT}
    check(len(set(TEST) | set(schedule)) == len(TEST)+len(schedule), "overlapping splits")
    for (seed, count), entry in zip(schedule.items(), prior["audit"]+[previous["audit"]]+info["audit"], strict=True):
        mode = "blind-receipts" if seed in (40103, 50101) else "blind-fit"
        raw = subprocess.check_output([args.exe, mode, str(seed), str(count)])
        check(sha256(raw).hexdigest() == entry["sha256"], "training population changed")
        del raw
    result = dict(model=info["model"], base=prior["model"], previous=previous["model"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, base, rule, model) for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
