"""Replay the frozen Rust experiment on disjoint streams and score paired controls."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import subprocess

import torch

from audit import check
from balance_data import FIT as PREVIOUS_FIT
from blind_data import CONDITIONS, FIT as BASE_FIT
from blind_evaluate import verify_networks
from drift_evaluate import head
from drift_replay import joined, verify_choice
from metrics import BOOTSTRAP_SEED, DRAWS
from replay import mask
from tempo_data import FIT, NAMES, STREAMS, TEST, population
from tempo_metrics import summarize
from tempo_replay import history, load, route, schedule, verify_stream
from train import Head, PREFIX, encode, setup


@torch.no_grad()
def verify_heads(streams, base, model, parity, controls, *, rule=None):
    diagnostic = head(base, "cause", 15)
    estimators = []
    for weights in model["heads"]:
        net = Head(9, inputs=40)
        net.load_state_dict({f"{layer}.{key}": torch.tensor(v)
                             for layer, fields in joined(weights).items() for key, v in fields.items()})
        estimators.append(net.eval())
    for offset in range(0, len(streams), 8):
        rows = [r for s in streams[offset:offset+8] for r in s if not r["passed"]]
        x = encode(rows)
        for name, policy, observer in controls:
            state = torch.tensor([r["states"][name] for r in rows])
            features = torch.cat((x, state[:, None].expand(-1, 7, -1)), -1)
            peaks, winners = (diagnostic(features)/base["temperature"]).softmax(-1).max(-1)
            peaks, winners = peaks.tolist(), winners.tolist()
            h = torch.tensor([history(r, name, observer) for r in rows])
            inputs = torch.cat((x[:, PREFIX], h[:, None].expand(-1, len(PREFIX), -1)), -1)
            scores = torch.stack([net(inputs) for net in estimators]).mean(0).tolist()
            for i, r in enumerate(rows):
                for run in r["runs"]:
                    prices, c = run["prices"], run[name]
                    weight = schedule(policy, prices)["weight"]
                    path = rule(r, name, scores[i][0]) if rule else route(scores[i], prices, c["before"], c["premium"], weight)
                    m = mask(path)
                    verify_choice(c, path, winners[i][m]+1, peaks[i][m], base["threshold"])
                    gap = abs(peaks[i][m]-c["confidence"])
                    parity["max_absolute_error"] = max(parity["max_absolute_error"], gap)
                    parity["decisions"] += 1


def evaluate(exe, seed, base, previous, model):
    streams, audit = population(exe, seed, STREAMS, held=True)
    error = max(verify_stream(s, base, previous, model) for s in streams)
    parity = verify_networks(streams, [(base, NAMES[3:])], error)
    controls = [(n, model["net_only" if n == "net_only" else "tempo"], "tempo") for n in NAMES[:3]]
    verify_heads(streams, base, model, parity, controls)
    check(parity["decisions"] == audit["failures"]*len(NAMES)*len(CONDITIONS), "missing decisions")
    return dict(audit=audit, parity=parity, **summarize(streams))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    base, previous, model, (prior, repeat, balance, info) = load()
    training = [*BASE_FIT.items(), (40139, 160), *PREVIOUS_FIT.items(), *FIT.items()]
    seeds = [seed for seed, _ in training]+list(TEST)
    check(len(set(seeds)) == len(seeds), "overlapping splits")
    records = prior["audit"]+[repeat["audit"]]+balance["audit"]+info["audit"]
    for (seed, count), entry in zip(training, records, strict=True):
        prefix = "tempo" if seed in FIT else "blind"
        suffix = "receipts" if seed in (40103, 50101, 60101) else "fit"
        raw = subprocess.check_output([args.exe, f"{prefix}-{suffix}", str(seed), str(count)])
        check(sha256(raw).hexdigest() == entry["sha256"], "training population changed")
        del raw
    result = dict(model=info["model"], base=prior["model"], previous=balance["model"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, base, previous, model) for seed in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
