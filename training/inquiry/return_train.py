"""Learn when to recall a prior visit, when to discard it and what to buy next."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch
from torch.nn import functional as F

from audit import PRICES, check
from drift_train import calibrate, packed
from plan_train import marginal, opportunities
from return_data import FIT, context, inputs, population, regime, visits
from train import diagnosis, export, select, setup


def episodes(streams):
    """Previous-visit links are causal. They do not depend on the target regime."""
    groups, links = [], []
    for stream in streams:
        archive = {}
        for rows in visits(stream):
            site = rows[0]["site"]
            links.append(archive.get(site))
            archive[site] = len(groups)
            groups.append(rows)
    return groups, links


def current(streams):
    groups, _ = episodes(streams)
    x = [v for rows in groups for v in list(inputs(rows))[:-1]]
    return torch.tensor(x), torch.tensor([regime(r) for rows in groups for r in rows])


@torch.no_grad()
def encoded(streams, fresh):
    groups, links = episodes(streams)
    x = torch.tensor([v for rows in groups for v in inputs(rows)])
    pred = fresh(x).softmax(-1).split([len(g)+1 for g in groups])
    history = x.split([len(g)+1 for g in groups])
    for i, rows in enumerate(groups):
        old = None if links[i] is None else pred[links[i]][-1]
        yield rows, history[i][:-1], pred[i][:-1], old


def gate_input(x, p, old):
    return torch.cat((x, p, old.expand_as(p)), -1)


def examples(streams, fresh):
    features, targets = [], []
    for rows, x, p, old in encoded(streams, fresh):
        if old is None:
            continue
        features.append(gate_input(x, p, old))
        targets.extend(regime(r) for r in rows)
    return torch.cat(features), torch.tensor(targets)


def mix_loss(net, x, y):
    logits = net(x)
    weight = logits.sigmoid()
    p = x[:, 13:16]*(1-weight)+x[:, 16:]*weight
    # Agreement with the fresh estimate can make an accurate archive redundant
    # for this decision. Do not mistake a small marginal benefit for invalidity.
    valid = y.gather(1, x[:, 16:].argmax(dim=1, keepdim=True))
    return (-(y*p.clamp_min(1e-12).log()).sum(-1).mean()
            + .5*F.binary_cross_entropy_with_logits(logits, valid))


def filter_visit(p, old, w, threshold):
    # A discarded entry cannot become live again during this visit.
    live = w.cummin(0).values >= threshold
    effective = torch.where(live, w, 0.)
    return (1-effective)*p+effective*old, live


@torch.no_grad()
def select_drop(streams, fresh, gate):
    losses = {j: [] for j in range(0, 51, 5)}
    for rows, x, p, old in encoded(streams, fresh):
        if old is None:
            continue
        w = gate(gate_input(x, p, old)).sigmoid()
        y = torch.tensor([regime(r) for r in rows])
        for j, values in losses.items():
            prior, live = filter_visit(p, old, w, j/100)
            valid = y[:, old.argmax()]
            bad = torch.where(live.flatten(), 1-valid, valid)
            values.append(torch.stack(((y-prior).square().sum(-1), live.flatten().double(), bad)))
    grid = {j: torch.cat(parts, 1).mean(1).tolist() for j, parts in losses.items()}
    # Charge both deleting a correct memory and retaining a stale one.
    selected = min(grid, key=lambda j: grid[j][0]+.10*grid[j][2])
    return selected/100, grid


def learn_memory(streams):
    check(len(streams) == 224, "expected independent memory splits")
    fresh, a = select(dict(train=streams[:96], validation=streams[96:128]), current,
                      width=3, hidden=24, objective=lambda n, x, y: F.cross_entropy(n(x), y))
    gate, b = select(dict(train=streams[128:192], validation=streams[192:208]),
                     lambda part: examples(part, fresh), width=1, hidden=24, objective=mix_loss)
    drop, grid = select_drop(streams[208:], fresh, gate)
    print("discard", drop, grid, flush=True)
    return (fresh, gate, drop), dict(fresh=a, gate=b, discard=grid)


@torch.no_grad()
def augment(streams, memory, training):
    fresh, gate, drop = memory
    result = []
    for rows, x, p, old in encoded(streams, fresh):
        selected = p
        if old is not None:
            w = gate(gate_input(x, p, old)).sigmoid()
            selected, _ = filter_visit(p, old, w, drop)
        for j, r in enumerate(rows):
            if r["passed"]:
                continue
            beliefs = [selected[j]]
            if training and old is not None:
                if j % 4 == 0:
                    beliefs.append(p[j])
                elif j % 4 == 2:
                    beliefs.append(.8*old+.2*p[j])
            for b in beliefs:
                state = context(x[j].tolist(), b.tolist())
                result.append(dict(x=[v+state for v in r["x"]], causes=r["causes"], branches=r["branches"]))
    return result


def split(streams, memory):
    check(len(streams) == 160, "expected separate decision splits")
    return dict(train=augment(streams[:128], memory, True),
                validation=augment(streams[128:], memory, False))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    args.dest.mkdir(exist_ok=False)
    audit = []

    def batch(seed):
        streams, log = population(args.exe, seed, FIT[seed])
        print(log, flush=True)
        audit.append(log)
        return streams

    memory, selection = learn_memory(batch(30103))
    parts = split(batch(30109), memory)
    gain, ga = select(parts, marginal)
    cause, ca = select(parts, diagnosis)
    del parts
    parts = split(batch(30113), memory)
    option, op = select(parts, lambda rows: opportunities(rows, gain),
                        objective=lambda n, x, y: F.mse_loss(n(x), y))
    del parts
    rows = augment(batch(30119), memory, False)
    temp, reserve, threshold, cal = calibrate(rows, gain, option, cause)
    dataset = sha256("".join(a["sha256"] for a in audit).encode()).hexdigest()
    observer = dict(fresh=export(memory[0]), gate=export(memory[1]), drop=memory[2])
    model = dict(format="yunxi-revisit/1", domain="synthetic", dataset=dataset, observer=observer,
                 gain=packed(gain), option=packed(option), cause=packed(cause),
                 temperature=temp, reserve=reserve, threshold=threshold)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    digest = sha256(raw).hexdigest()
    meta = dict(audit=audit, model=digest, prices=PRICES, memory=selection, gain=ga, option=op,
                cause=ca, torch=str(torch.__version__), calibration=cal)
    (args.dest/"model.json").write_bytes(raw)
    (args.dest/"model.sha256").write_text(digest+"\n")
    (args.dest/"fit.json").write_text(json.dumps(meta, indent=2, sort_keys=True)+"\n")
    print(digest, temp, reserve, threshold, cal, flush=True)


if __name__ == "__main__":
    main()
