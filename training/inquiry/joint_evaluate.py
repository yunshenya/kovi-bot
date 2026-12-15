"""Check ancestry, reproduce every decision and score two frozen held populations."""
import argparse
import json
from pathlib import Path

import torch

from audit import check
from blind_data import CONDITIONS
from drift_evaluate import head
from drift_metrics import draws
from drift_replay import verify_choice
from joint_data import COST, FIT, NAMES, RECHECK, RETEST, STREAMS, TEST, population
from joint_metrics import summarize
from joint_replay import arms, choose, load, verify_stream
from joint_train import Joint, histories
from metrics import BOOTSTRAP_SEED, DRAWS
import pivot_evaluate
from replay import mask
from return_replay import compare
import revert_data
from revert_replay import quota_rule
from revise_train import frozen, receipts_for
from tempo_evaluate import verify_heads
from train import PREFIX, encode, setup
from trust_metrics import budgets


@torch.no_grad()
def verify_new(streams, models, model, parity, controls):
    base = models[0]
    diagnostic = head(base, "cause", 15)
    z = histories(models, receipts_for(streams))
    networks = {}
    for key in ("joint", "detached"):
        net = Joint()
        net.observer = frozen(model[key]["observer"], 6)
        net.action = frozen(model[key]["action"], 21)
        networks[key] = net.eval()
    prior, now, later = networks["joint"].beliefs(z)
    expected = dict(p=prior, now=now, later=later, detached=networks["detached"].beliefs(z)[0])
    values = {k: v.flatten(0, 1).tolist() for k, v in expected.items()}
    for i, row in enumerate(r for stream in streams for r in stream):
        gap = compare(row["snapshot"]["joint"], {k: v[i] for k, v in values.items()})
        parity["max_absolute_error"] = max(parity["max_absolute_error"], gap)

    for offset in range(0, len(streams), 8):
        rows = [r for s in streams[offset:offset+8] for r in s if not r["passed"]]
        x = encode(rows)
        for names, key, weight in controls:
            net = networks[key]
            state = torch.tensor([r["states"][names[0]] for r in rows])
            deltas, _, _ = net.values(x[:, PREFIX], state[:, :3])
            bids = (deltas[..., :3]+weight*deltas[..., 3:]).tolist()
            features = torch.cat((x, state[:, None].expand(-1, 7, -1)), -1)
            peaks, winners = (diagnostic(features)/base["temperature"]).softmax(-1).max(-1)
            peaks, winners = peaks.tolist(), winners.tolist()
            for i, r in enumerate(rows):
                for arm in names:
                    for run in r["runs"]:
                        path = choose(r, run, arm, bids[i], model[key]["cutoffs"])
                        m = mask(path)
                        verify_choice(run[arm], path, winners[i][m]+1, peaks[i][m], base["threshold"])
                        gap = abs(peaks[i][m]-run[arm]["confidence"])
                        parity["max_absolute_error"] = max(parity["max_absolute_error"], gap)
                        parity["decisions"] += 1


def evaluate(exe, seed, models, model, cost):
    streams, audit = population(exe, seed, RECHECK if cost else STREAMS, held=True, cost=cost)
    error = max(verify_stream(s, models, model, cost=cost) for s in streams)
    parity = dict(decisions=0, max_absolute_error=error)
    policy = models[-3]["policy"]
    verify_heads(streams, models[0], policy, parity, [("legacy", policy, "horizon")])
    if not cost:
        verify_heads(streams, models[0], policy, parity, [("previous", policy, "horizon")],
                     rule=quota_rule(models[-1]["cutoffs"]))
    verify_new(streams, models, model, parity, tuple(arms(cost)))
    count = len(COST if cost else NAMES)
    check(parity["decisions"] == audit["failures"]*count*len(CONDITIONS), "missing decisions")
    if cost:
        weights = draws([s[0]["stream"] for s in streams])
        results = budgets(streams, weights, COST, ("unit_prior", "unit_blind"))
    else:
        results = summarize(streams)
    return dict(audit=audit, parity=parity, **results)


def validate(exe, logs, reviewer, previous, info, additional=()):
    splits = (*revert_data.FIT, *revert_data.TEST, *revert_data.RETEST, *FIT, *TEST, *RETEST, *additional)
    pivot_evaluate.validate(exe, logs, reviewer["audit"], splits)
    for source, reader in ((previous, revert_data.population), (info, population)):
        for audit in source["audit"]:
            rows, actual = reader(exe, audit["seed"], audit["streams"])
            check(actual == audit, "changed training population")
            del rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--cost", action="store_true", help="separate equal-weight intervention")
    args = parser.parse_args()
    setup()
    models, model, logs, reviewer, previous, info = load()
    validate(args.exe, logs, reviewer, previous, info)
    result = dict(model=info["model"], source=model["source"], balance=model["balance"],
                  conditions=CONDITIONS, bootstrap=dict(unit="stream", stratified=True,
                                                       draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, models, model, args.cost)
                               for seed in (RETEST if args.cost else TEST)})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
