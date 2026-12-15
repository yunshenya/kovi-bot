"""Paired evaluation of the frozen Rust policy at four counterfactual prices."""
import argparse
from collections import Counter
import json
from pathlib import Path

import torch
from torch.nn import functional as F

from audit import FIT, TEST, RETEST, REGULAR, SHIFT, PRICES, V1, V2, check, population
from metrics import summarize
from replay import load, mask, verify_paths
from train import Head, encode, setup


@torch.no_grad()
def parity(rows, model):
    def head(name, width):
        net = Head(width)
        net.load_state_dict({f"{k}.{p}": torch.tensor(v) for k, layer in model[name].items()
                             for p, v in layer.items()})
        return net.eval()

    x = encode(rows)
    posterior = (head("cause", 15)(x)/model["temperature"]).softmax(-1)
    gain = head("gain", 3)
    learned = gain(torch.cat([x[..., :17], posterior], -1))
    blind = gain(torch.cat([x[..., :17], torch.full_like(posterior, 1/15)], -1))
    count, error = 0, 0.
    for key, expected in (("posterior", posterior), ("gain", learned), ("blind", blind)):
        actual = torch.tensor([[s[key] for s in r["scores"]] for r in rows])
        diff = (actual-expected).abs().max().item()
        check(diff < 1e-9, "Rust/PyTorch drift")
        count += actual.numel()
        error = max(error, diff)
    return dict(values=count, max_absolute_error=error)


def fixed(meta, prices):
    n = meta["audit"][1]["failures"]["train"]
    def value(m):
        return 100*meta["train_hits"][m] - n*sum(prices[i] for i in range(3) if m & (1 << i))

    k = max(range(7), key=value)
    return [i for i in range(3) if k & (1 << i)]


def policies(rows, index, prices, constant):
    # Rotate entire histories of choices among failures, without changing spend.
    paths = [r["runs"][index]["decision"]["path"] for r in rows]
    out = []
    for i, (r, path) in enumerate(zip(rows, paths, strict=True)):
        run = r["runs"][index]
        x = r["x"][0]
        heuristic = [2] if x[3] else [1] if x[4] else [0]
        choices = dict(stop=[], observe=[0], cross=[1], experiment=[2], observe_cross=[0, 1],
                       observe_experiment=[0, 2], cross_experiment=[1, 2], constant=constant,
                       heuristic=heuristic, learned=path, shuffled=paths[i-1], once=path[:1],
                       frozen=run["frozen"], blind=run["blind"], ignore_cost=r["free"])
        out.append(dict(r, prices=prices, policies=choices))
    return out


def attribution(rows, key, threshold):
    p = torch.tensor([r["scores"][mask(r["policies"][key])]["posterior"] for r in rows])
    confidence, prediction = p.max(-1)
    truth = torch.tensor([r["causes"]-1 for r in rows])
    yes = confidence >= threshold
    correct = prediction == truth
    known, right = int(yes.sum()), int((yes & correct).sum())
    return dict(unknown=len(rows)-known, accepted=known, correct=right, accuracy=right/known if known else None,
                forced_accuracy=correct.double().mean().item(), brier=(p-F.one_hot(truth, 15)).square().sum(-1).mean().item(),
                mean_confidence=confidence.mean().item())


def usage(rows, index):
    def query(r):
        return r["policies"]["learned"]

    def changed(r, start):
        a = r["branches"][mask(query(r))]["actions"]
        b = r["branches"][0]["actions"]
        return a[start:] != b[start:]

    bins = {}
    for name, lo, hi in (("below_50", 0, .5), ("50_to_80", .5, .8), ("above_80", .8, 1.01)):
        group = [r for r in rows if lo <= max(r["scores"][0]["posterior"]) < hi]
        bins[name] = dict(worlds=len(group), bought=sum(bool(query(r)) for r in group),
                          twice=sum(len(query(r)) == 2 for r in group))
    return dict(by_initial_confidence=bins, future_actions_changed=sum(changed(r, 1) for r in rows),
                stopped_unknown=sum(not query(r) and r["runs"][index]["decision"]["cause"] is None for r in rows),
                replanned=sum(query(r) != r["policies"]["frozen"] for r in rows),
                price_sensitive=sum(query(r) != r["runs"][0]["decision"]["path"] for r in rows),
                by_cause={str(m):dict(Counter(str(query(r)) for r in rows if r["causes"] == m)) for m in (1, 2, 4, 8)})


def examples(rows, index):
    # First instances in world order, with both gains and losses.
    cases = {}
    for r in rows:
        path = r["policies"]["learned"]
        m = mask(path)
        passive, active = r["branches"][0], r["branches"][m]
        diff = active["hits"]-passive["hits"]
        cause = r["runs"][index]["decision"]["cause"]
        name = ("unresolved" if not path and cause is None else "improved" if diff > 0
                else "harmed" if diff < 0 else "updated" if path != r["policies"]["frozen"] else None)
        if name and name not in cases:
            trace = []
            for j in range(len(path)+1):
                s = r["scores"][mask(path[:j])]
                trace.append(dict(confidence=max(s["posterior"]), gains=s["gain"]))
            cases[name] = dict(world=r["world"], prices=r["prices"], path=path, cause=cause, trace=trace,
                               targets=r["targets"], wiring=r["wiring"], active=active, passive=passive,
                               causes=r["causes"], evidence=r["runs"][index]["decision"]["evidence"])
    return cases


def baseline_paths(exe, seed, parts):
    """Validate the original scorer against exactly the same decision problems."""
    base, audit = population(exe, seed, True)
    original, _ = load(V1)
    for split, rows in parts.items():
        for r, b in zip(rows, base[split], strict=True):
            verify_paths(b, original)
            check(all(r[key] == b[key] for key in ("world", "context", "readings", "x", "branches",
                                                     "family", "fixes", "targets", "wiring")),
                  "unpaired original controller")
            for run, other in zip(r["runs"], b["runs"], strict=True):
                run["original"] = other["decision"]["path"]
    return audit


def evaluate(exe, seed, model, meta, diverse):
    parts, data = population(exe, seed, True, diverse=diverse)
    if diverse:
        data["original"] = baseline_paths(exe, seed, parts)
    splits = {}
    for split, rows in parts.items():
        check({r["family"] for r in rows} == (SHIFT if split == "shift" else REGULAR), "missing family")
        for r in rows:
            verify_paths(r, model)
        schedules = {}
        for i, (name, prices) in enumerate(PRICES.items()):
            constant = fixed(meta, prices)
            paired = policies(rows, i, prices, constant)
            if diverse:
                for r in paired:
                    r["policies"]["original"] = r["runs"][i]["original"]
            result = summarize(paired)
            check(result["policies"]["shuffled"]["cost"] == result["policies"]["learned"]["cost"],
                  "mismatched spend")
            result.update(constant=constant, usage=usage(paired, i), attribution={
                k: attribution(paired, k, model["threshold"]) for k in ("stop", "learned", "shuffled")})
            if name == "standard":
                result["examples"] = examples(paired, i)
            schedules[name] = result
        splits[split] = dict(parity=parity(rows, model), schedules=schedules)
    return dict(audit=data, splits=splits)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("weights", type=Path, nargs="?")
    parser.add_argument("--diverse", action="store_true", help="paired comparison with original training")
    args = parser.parse_args()
    setup()
    version = V2 if args.diverse else V1
    model, meta = load(args.weights or version)
    check((model, meta) == load(version), "weights do not match Rust build")
    for i, seed in enumerate(FIT):
        parts, audit = population(args.executable, seed, False, diverse=args.diverse)
        check(audit == meta["audit"][i], "changed training distribution")
        if i == 1:
            check([sum(r["branches"][m]["hits"] for r in parts["train"]) for m in range(7)]
                  == meta["train_hits"], "incorrect fixed control")
        del parts
    seeds = RETEST if args.diverse else TEST
    report = dict(model=meta["model"], populations={
        s: evaluate(args.executable, s, model, meta, args.diverse) for s in seeds})
    if args.diverse:
        report["original_model"] = load(V1)[1]["model"]
    print(json.dumps(report, indent=2, sort_keys=True, allow_nan=False))


if __name__ == "__main__":
    main()
