"""Fit attention on synthetic experience, keeping entire worlds in a single split."""
import argparse
from copy import deepcopy
from hashlib import sha256
import json
import math
from pathlib import Path

import torch

from data import SEED, check, generate
from model import Recall, inputs, objective

SEEDS = (17, 43, 97)


def fit(seed, train, validation):
    torch.manual_seed(seed)
    model = Recall()
    opt = torch.optim.AdamW(model.parameters(), lr=.003, weight_decay=.0001)
    x, y = train
    vx, vy = validation
    best = math.inf
    for epoch in range(1, 31):
        for i in torch.randperm(len(y)).split(128):
            batch = tuple(v[i] for v in x)
            opt.zero_grad(set_to_none=True)
            loss = objective(model(*batch), batch, y[i])
            loss.backward()
            torch.nn.utils.clip_grad_norm_(model.parameters(), 1., error_if_nonfinite=True)
            opt.step()
        with torch.no_grad():
            score = objective(model(*vx), vx, vy).item()
        check(math.isfinite(score), "nonfinite validation loss")
        if score < best:
            best, selected, state = score, epoch, deepcopy(model.state_dict())
        if epoch - selected >= 4:
            break
    model.load_state_dict(state)
    return model.eval(), dict(seed=seed, validation_loss=best, best_epoch=selected, epochs=epoch)


@torch.no_grad()
def calibrate(model, cal):
    x, y = cal
    temperatures = {}
    # Coordinate search on the disjoint calibration split. Fold each chosen
    # logit scale into the query, including its bias, before exporting.
    for i, name in enumerate(("state", "episode", "link")):
        query = getattr(model, name).query
        base = deepcopy(query.state_dict())

        def brier(t):
            query.weight.copy_(base["weight"] / t)
            query.bias.copy_(base["bias"] / t)
            p = model(*x)[0][i]
            truth = torch.nn.functional.one_hot(y[:, i], 4)
            return (p-truth).square().sum(1).mean().item()

        best = min((j/10 for j in range(6, 21)), key=brier)
        brier(best)
        temperatures[name] = best
    return temperatures


def export(model, seed, digest, prefix):
    manifest = dict(format="yunxi-recall/1", domain="synthetic", seed=seed, dataset_sha256=digest)
    for key, param in model.named_parameters():
        stage, layer, kind = key.split(".")
        manifest.setdefault(stage, {}).setdefault(layer, {})[kind] = param.detach().tolist()
    raw = (json.dumps(manifest, separators=(",", ":"), allow_nan=False)+"\n").encode()
    fingerprint = sha256(raw).hexdigest()
    prefix.with_suffix(".json").write_bytes(raw)
    prefix.with_suffix(".sha256").write_text(fingerprint+"\n")
    return fingerprint


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("generator", type=Path)
    p.add_argument("directory", type=Path)
    a = p.parse_args()
    torch.set_default_dtype(torch.float64)
    torch.set_num_threads(1)
    torch.use_deterministic_algorithms(True)
    worlds, audit = generate(a.generator, "fit", SEED)
    data = {s: (inputs(b), torch.from_numpy(b.labels)) for s, b in worlds.items()}
    a.directory.mkdir(exist_ok=False)
    runs, models = {}, {}
    for seed in SEEDS:
        models[seed], runs[seed] = fit(seed, data["train"], data["validation"])
        print(runs[seed], flush=True)
    winner = min(SEEDS, key=lambda s: runs[s]["validation_loss"])
    for seed in SEEDS:
        runs[seed]["temperatures"] = calibrate(models[seed], data["calibration"])
        export(models[seed], seed, audit["sha256"], a.directory / f"run_{seed}")
    selected = models[winner]
    torch.manual_seed(winner)
    meta = dict(audit=audit, torch=str(torch.__version__), runs=runs, selected=winner,
                parameters=sum(p.numel() for p in selected.parameters()), batch_size=128,
                optimizer="AdamW", lr=.003, weight_decay=.0001, clip=1., patience=4, max_epochs=30,
                initial=export(Recall(), winner, audit["sha256"], a.directory / "initial"),
                model=export(selected, winner, audit["sha256"], a.directory / "model"))
    (a.directory / "fit.json").write_text(json.dumps(meta, sort_keys=True, indent=2)+"\n")


if __name__ == "__main__":
    main()
