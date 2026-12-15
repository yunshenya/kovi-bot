"""Paired action, cost and identification tests on never-seen hidden calendars."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import subprocess

import numpy as np
import torch

from audit import check
from blind_data import CONDITIONS, EXTENDED, FIT, N, POLICIES, RETEST, ROOT, TEST, population, segments
from blind_metrics import summarize
from blind_replay import repeat_rule, route, verify_stream
from drift_evaluate import head
from drift_metrics import draws, interval, summarize as actions
from drift_replay import verify_choice, weights
from metrics import BOOTSTRAP_SEED, DRAWS, verify_outcomes
from plan_train import quoted
from replay import mask
from train import encode, setup

COUNTS = ("spend", "probes", "repeats", "unhelpful", "empty", "late_probes")
DETAILS = ("unhelpful_channels", "unhelpful_purchases")


def resources(rows, index, name, *, detailed=False):
    prices, limit = list(CONDITIONS.values())[index]
    last = {}
    spend = probes = repeats = unhelpful = empty = late = 0
    channels = purchases = 0
    for r in rows:
        if r["passed"]:
            continue
        c = r["runs"][index][name]
        empty += c["before"] < min(prices)
        signature = tuple(r["x"][0][3:6])
        paid = mask(c["path"])
        outcomes = verify_outcomes(r)
        hits = sum(outcomes[paid])
        # Evaluate the whole purchase against stopping, even if a channel
        # individually adds value given the other reading.
        if detailed and paid:
            cost = sum(prices[i] for i in c["path"])
            purchases += 100*(hits-sum(outcomes[0])) <= cost
        for i in c["path"]:
            probes += 1
            spend += prices[i]
            late += r["tick"] >= 90
            # Hold the remaining evidence fixed, never resample the world.
            redundant = 100*(hits-sum(outcomes[paid ^ (1 << i)])) <= prices[i]
            channels += redundant
            key = signature, i
            if key in last and r["tick"]-last[key] <= 5:
                repeats += 1
                unhelpful += redundant
            last[key] = r["tick"]
    check(spend <= limit, "stream exceeded budget")
    counts = [spend/100, probes, repeats, unhelpful, empty, late]
    return counts+[channels, purchases] if detailed else counts


def accounting(streams, index, names=POLICIES, *, detailed=False):
    columns = COUNTS+DETAILS if detailed else COUNTS
    counts = np.array([[resources(rows, index, n, detailed=detailed) for n in names] for rows in streams])
    means = counts.mean(axis=0)
    weights = draws([s[0]["stream"] for s in streams])
    diff = counts[:, :1]-counts[:, 1:]
    sampled = (weights @ diff.reshape(len(streams), -1)).reshape(DRAWS, *diff.shape[1:])/len(streams)
    policies, paired = {}, {}
    for j, name in enumerate(names):
        policies[name] = dict(zip(columns, means[j].tolist(), strict=True), max_spend=float(counts[:, j, 0].max()))
        if j:
            paired[name] = {k: interval(means[0, i]-means[j, i], sampled[:, j-1, i])
                            for i, k in enumerate(columns)}
    return dict(policies=policies, paired=paired)


@torch.no_grad()
def parity(streams, model, old, policies, rule):
    error = max(verify_stream(s, model, old, rule) for s in streams)
    return verify_networks(streams, ((model, policies[:-1]), (old, ("drift",))), error)


@torch.no_grad()
def verify_networks(streams, controls, error):
    total = 0
    for net, names in controls:
        gain, option, cause = (head(net, key, n) for key, n in (("gain", 3), ("option", 3), ("cause", 15)))
        for offset in range(0, len(streams), 8):
            rows = [r for s in streams[offset:offset+8] for r in s if not r["passed"]]
            x = encode(rows)
            for name in names:
                h = torch.tensor([r["states"][name] for r in rows])
                data = torch.cat((x, h[:, None].expand(-1, 7, -1)), -1)
                gains = gain(data).tolist()
                peaks, winners = (cause(data)/net["temperature"]).softmax(-1).max(-1)
                peaks, winners = peaks.tolist(), winners.tolist()
                for i, (prices, _) in enumerate(CONDITIONS.values()):
                    bonus = option(quoted(data, torch.tensor(prices)/100)).tolist()
                    for j, r in enumerate(rows):
                        c = r["runs"][i][name]
                        path = route(gains[j], bonus[j], net["reserve"], prices, c["premium"], c["before"], c["fees"])
                        k = mask(path)
                        verify_choice(c, path, winners[j][k]+1, peaks[j][k], net["threshold"])
                        error = max(error, abs(peaks[j][k]-c["confidence"]))
                        total += 1
    return dict(decisions=total, max_absolute_error=error)


def groups(streams):
    # All group slicing is post hoc. Accounts run uninterrupted for 180 steps.
    yield "all", streams
    yield "late", [s[90:] for s in streams]
    yield "rapid", [s for s in streams if s[0]["stream"] % 4 == 2]
    yield "steady", [s for s in streams if s[0]["stream"] % 4 == 0]
    yield "early", [[r for g in segments(s)[1:] if g[0]["mix"] == 1. for r in g[:6]] for s in streams]


def outcomes(streams, names, *, detailed=False):
    results = {}
    for phase, rows in groups(streams):
        labeled = [[dict(r, phase=phase) for r in s] for s in rows]
        results[phase] = {n: actions(labeled, phase, i, names) for i, n in enumerate(CONDITIONS)}
    accounts = {n: accounting(streams, i, names, detailed=detailed) for i, n in enumerate(CONDITIONS)}
    return dict(groups=results, resources=accounts)


def evaluate(exe, seed, model, old, rule):
    names = EXTENDED if rule else POLICIES
    streams, audit = population(exe, seed, N, held=True, repeat=bool(rule))
    checks = parity(streams, model, old, names, rule)
    return dict(audit=audit, parity=checks, tracking=summarize(streams), **outcomes(streams, names))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--repeat", action="store_true", help="compare repeat-aware acquisition on new streams")
    args = parser.parse_args()
    setup()
    model, meta = weights(ROOT, FIT)
    old, prior = weights()
    training = list(zip(FIT.items(), meta["audit"], strict=True))
    rule, seeds, extra = None, TEST, {}
    if args.repeat:
        rule, info = repeat_rule(meta["model"])
        training.append(((40139, 160), info["audit"]))
        extra, seeds = dict(rule=info["model"]), RETEST
    for (seed, count), log in training:
        mode = "blind-receipts" if seed == 40103 else "blind-fit"
        raw = subprocess.check_output([args.exe, mode, str(seed), str(count)])
        check(sha256(raw).hexdigest() == log["sha256"], "training population changed")
        del raw
    result = dict(model=meta["model"], previous=prior["model"], conditions=CONDITIONS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={seed: evaluate(args.exe, seed, model, old, rule) for seed in seeds}, **extra)
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
