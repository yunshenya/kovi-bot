"""Reproducible offline training on whole synthetic trajectories."""
import argparse
from collections import Counter
from copy import deepcopy
from hashlib import sha256
import json
import math
from pathlib import Path
import subprocess

import torch
import torch.nn.functional as F

from model import State, features, STEPS

SEED, FRESH, BLOCKS = 314, 2718, 384
SEEDS = (17, 43, 97)
REGULAR = {"stable", "switch", "rewire", "burst"}
SHIFT = {"rapid", "compound", "return"}


def check(cond, message):
    if not cond:
        raise ValueError(message)


def read(executable):
    raw = subprocess.check_output([executable, "fit", str(SEED), str(BLOCKS)])
    parts = {"train": [], "validation": [], "calibration": []}
    seen = set()
    for line in raw.splitlines():
        row = json.loads(line)
        i = row["world"]
        split = row["split"]
        check(i >> 32 == SEED and i not in seen and (i & 0xffffffff) < BLOCKS*23, "bad fitting world")
        seen.add(i)
        k = (i & 0xffffffff) % 23
        expected = ("train" if k < 12 else "validation" if k < 15 else "calibration" if k < 17 else None)
        check(split == expected and row["family"] in REGULAR and len(row["targets"]) == STEPS
              and all(type(t) is int and 0 <= t < 4 for t in row["targets"]), "split or label leak")
        parts[split].append(row)
    check(len(seen) == BLOCKS*17, "missing fitting world")
    audit = dict(seed=SEED, blocks=BLOCKS, sha256=sha256(raw).hexdigest(),
                 families={k: dict(Counter(w["family"] for w in group)) for k, group in parts.items()})
    return parts, audit


def batch(rows):
    return features(rows), torch.tensor([r["targets"] for r in rows]).flatten()


def train(seed, train_set, validation):
    torch.manual_seed(seed)
    net = State()
    opt = torch.optim.AdamW(net.parameters(), lr=.004, weight_decay=.0001)
    x, y = train_set
    vx, vy = validation
    best = math.inf
    for epoch in range(1, 21):
        for i in torch.randperm(len(y)).split(512):
            opt.zero_grad(set_to_none=True)
            loss = F.cross_entropy(net(*(v[i] for v in x)), y[i])
            loss.backward()
            torch.nn.utils.clip_grad_norm_(net.parameters(), 1., error_if_nonfinite=True)
            opt.step()
        with torch.no_grad():
            score = F.cross_entropy(net(*vx), vy).item()
        check(math.isfinite(score), "nonfinite validation score")
        if score < best:
            best, selected, state = score, epoch, deepcopy(net.state_dict())
        if epoch-selected >= 4:
            break
    net.load_state_dict(state)
    return net.eval(), dict(seed=seed, validation_nll=best, best_epoch=selected, epochs=epoch)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("executable", type=Path)
    p.add_argument("output", type=Path)
    a = p.parse_args()
    torch.set_default_dtype(torch.float64)
    torch.set_num_threads(1)
    torch.use_deterministic_algorithms(True)
    parts, audit = read(a.executable)
    train_set, validation, calibration = [batch(parts[k]) for k in ("train", "validation", "calibration")]
    a.output.mkdir(exist_ok=False)
    runs, models = {}, {}
    for seed in SEEDS:
        models[seed], runs[seed] = train(seed, train_set, validation)
        print(runs[seed], flush=True)
    winner = min(SEEDS, key=lambda k: runs[k]["validation_nll"])
    net = models[winner]
    cx, cy = calibration
    with torch.no_grad():
        logits = net(*cx)
        # The first step has no learned correction. Preserve the exact prior.
        active = cx[-1].any(1)
        def brier(t):
            pred = torch.where(active[:, None], (logits/t).softmax(-1), cx[0])
            return (pred-F.one_hot(cy, 4)).square().sum(-1).mean().item()
        temp = min([i/100 for i in range(65, 151)], key=brier)
    data = dict(format="yunxi-adapt/1", domain="synthetic", dataset=audit["sha256"],
                seed=winner, temperature=temp)
    for key, v in net.named_parameters():
        name, kind = key.split(".")
        data.setdefault(name, {})[kind] = v.detach().tolist()
    raw = (json.dumps(data, separators=(",", ":"), allow_nan=False)+"\n").encode()
    digest = sha256(raw).hexdigest()
    (a.output/"model.json").write_bytes(raw)
    (a.output/"model.sha256").write_text(digest+"\n")
    meta = dict(audit=audit, runs=runs, selected=winner, temperature=temp, model=digest,
                parameters=sum(p.numel() for p in net.parameters()), torch=str(torch.__version__),
                calibration_brier=brier(temp), uncalibrated_brier=brier(1.),
                optimizer="AdamW", lr=.004, weight_decay=.0001, clip=1., batch_size=512, patience=4,
                max_epochs=20)
    (a.output/"fit.json").write_text(json.dumps(meta, sort_keys=True, indent=2)+"\n")


if __name__ == "__main__":
    main()
