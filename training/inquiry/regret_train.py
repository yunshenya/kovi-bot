"""Expose rare valuable follow-ups during warm-up, then fit on natural frequencies."""
import argparse
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path

import torch

from audit import PRICES, check
from drift_train import packed
from outlook_replay import load
from regret_data import CALIBRATE, DEMAND, DEV, TRAIN, extra, population
from scarcity_train import batch
from tempo_train import loss, targets
from train import BATCH, EPOCHS, Head, LR, PATIENCE, RUNS, setup

WARM = 4


def augment(x, contexts):
    check(x.shape == (len(contexts), 4, 40), "misaligned evidence")
    state = torch.tensor([extra(c) for c in contexts])
    return torch.cat((x, state[:, None].expand(-1, 4, -1)), -1)


def examples(data):
    inputs, labels = [], []
    for contexts, (x, hits, _, _) in data:
        inputs.append(augment(x, contexts))
        labels.append(targets(hits))
    return torch.cat(inputs).flatten(0, 1), torch.cat(labels).flatten(0, 1)


def train(training, dev, seed):
    x, y = training
    torch.manual_seed(seed)
    net = Head(9, inputs=48)
    opt = torch.optim.AdamW(net.parameters(), lr=LR, weight_decay=.001)
    # Each rare prefix receives three extra visits only in the first four epochs.
    counts = x[:, :3].sum(1)
    rare = torch.where((counts == 1) & (y[:, 6:] > 0).any(1))[0]
    check(len(rare) > 0, "missing second-purchase training examples")
    natural = torch.arange(len(x))
    warm = torch.cat((natural, rare.repeat(3)))
    best, chosen = float("inf"), 0
    for epoch in range(1, EPOCHS+1):
        pool = warm if epoch <= WARM else natural
        for ids in pool[torch.randperm(len(pool))].split(BATCH):
            opt.zero_grad(set_to_none=True)
            loss(net, x[ids], y[ids]).backward()
            torch.nn.utils.clip_grad_norm_(net.parameters(), 1., error_if_nonfinite=True)
            opt.step()
        if epoch <= WARM:
            continue
        with torch.no_grad():
            error = loss(net, *dev).item()
        if error < best:
            best, chosen, state = error, epoch, deepcopy(net.state_dict())
        if epoch-chosen >= PATIENCE:
            break
    check(chosen > WARM, "no finite validation run")
    net.load_state_dict(state)
    log = dict(seed=seed, epoch=chosen, epochs=epoch, validation=best, rare=len(rare), warm=WARM)
    return packed(net.eval()), log


def read(exe, seed, count, models, joint):
    streams, audit = population(exe, seed, count)
    contexts = [r["context"] for stream in streams for r in stream if not r["passed"]]
    return audit, (contexts, batch(streams, models, joint))


def prepare(exe):
    setup()
    models, joint, scarcity, outlook, source, *_ = load()
    audits = []

    def split(seeds):
        for seed, count in seeds.items():
            audit, data = read(exe, seed, count, models, joint)
            audits.append(audit)
            print(audit, flush=True)
            yield data

    training, dev = examples(split(TRAIN)), examples(split(DEV))
    heads, runs = [], []
    for seed in RUNS:
        head, log = train(training, dev, seed)
        heads.append(head)
        runs.append(log)
        print(log, flush=True)
    del training, dev
    demand = [(hits.numpy(), order, states) for _, (_, hits, order, states) in split(DEMAND)]
    valid, = split(CALIBRATE)
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-regret/1", domain="synthetic", dataset=digest, source=source["model"], heads=heads)
    info = dict(audit=audits, prices=PRICES, torch=str(torch.__version__), runs=runs)
    return model, info, scarcity, outlook, demand, valid


def save(model, info, scarcity, outlook, demand, valid, dest):
    from regret_budget import calibrate

    policy, records = calibrate(model, scarcity, outlook, demand, valid)
    model.update(policy)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info.update(model=sha256(raw).hexdigest(), **records)
    dest.mkdir(exist_ok=False)
    (dest/"model.json").write_bytes(raw)
    (dest/"model.sha256").write_text(info["model"]+"\n")
    (dest/"fit.json").write_text(json.dumps(info, sort_keys=True, indent=2, allow_nan=False)+"\n")
    print(info["model"], {k: {p: v for p, v in c.items() if p not in ("tables", "values")}
                          for k, c in policy.items()}, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    save(*prepare(args.exe), args.dest)
