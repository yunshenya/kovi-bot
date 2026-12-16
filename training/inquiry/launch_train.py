"""Learn upside, downside and signed continuation under a frozen, affordable follow-up."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch
from torch.nn import functional as F

from audit import PRICES
from drift_replay import joined
from launch_data import BOOST, CAL, DEV, FOLLOW_SCALE, TRAIN, population
from orient_budget import continuation
from orient_data import ORDERS
from orient_replay import load
from orient_train import predict, tagged, train
from pathway_budget import positive, quotes, tariff
from regret_train import augment
from revise_train import frozen
from scarcity_train import batch
from tempo_train import BITS
from train import setup


def offer(prices, cash, base, states, left):
    return quotes(prices, cash, base, states, left, np.asarray(FOLLOW_SCALE), np.asarray(0))[1]


def inputs(empty, costly, follow):
    i, j = zip(*ORDERS, strict=True)
    return np.concatenate((empty, np.full((*empty.shape[:-1], 1), costly), follow[..., i, j]), -1)


def outcomes(hits, prices, follow, bids):
    # The policy cannot inspect a branch until the choice is fixed.
    choice = positive(np.where(follow >= 0, bids-follow, -np.inf))
    row = np.arange(len(hits))[:, None]
    bits = np.array([*BITS, 0])
    costs = np.array([*prices, 0])
    path = bits[:3] | bits[choice]
    after = hits[row, path]-hits[:, :1]
    solo = hits[:, BITS]-hits[:, :1]
    direct = solo.sum(-1)-np.array(prices)/100
    total = after.sum(-1)-(np.array(prices)+costs[choice])/100
    reserve = np.where(choice < 0, 0., follow[row, np.arange(3), choice]-costs[choice]/100)
    return np.stack((total > 0, total.clip(min=0), (-total).clip(min=0), direct,
                     total-direct, after[..., 1], reserve), -1)


def loss(net, x, y):
    v = net(x).reshape_as(y)
    win = y[..., 0]
    bce = F.binary_cross_entropy_with_logits(v[..., 0], win)
    error = (v[..., 1:]-y[..., 1:]).square()
    # A conditional magnitude is supervised only on the corresponding outcome.
    upside = (win*error[..., 0]).sum()/win.sum().clamp_min(1)
    downside = ((1-win)*error[..., 1]).sum()/(1-win).sum().clamp_min(1)
    return bce+.25*(upside+downside)+error[..., 2:].mean()


def prepare(data, parent, key):
    contexts, (x, hits, order, labels) = data
    z = augment(x, contexts)
    costly = key == "costly"
    child = predict(parent["after"], tagged(z[:, 1:], costly))
    return z[:, 0].numpy(), hits.numpy(), continuation(child, BOOST), order, labels


def examples(data, parent, scarcity, seed):
    rng = np.random.default_rng(seed)
    for key in ("costly", "standard"):
        p = PRICES[key]
        empty, hits, bids, order, labels = prepare(data, parent, key)
        # Cover depleted as well as fresh accounts without using their eventual outcomes.
        cash = rng.integers(0, 1201 if key == "costly" else 601, len(hits))
        cash[::4] = rng.integers(min(p), sum(p)+1, len(cash[::4]))
        follow = offer(p, cash, tariff(scarcity[key]), labels[tuple(order.T)], 179-order[:, 1])
        x = inputs(empty, key == "costly", follow)
        y = outcomes(hits, p, follow, bids)
        available = cash[:, None] >= p
        yield torch.from_numpy(x), torch.from_numpy(y), torch.from_numpy(available)


def objective(net, x, target):
    mask = target[..., 7].bool()
    return loss(lambda _: net(x).reshape(-1, 3, 7)[mask], x, target[..., :7][mask])


def pool(parts):
    x, y, available = [torch.cat(items) for items in zip(*parts, strict=True)]
    return x, torch.cat((y, available[..., None]), -1)


def read(exe, seed, count, parents):
    streams, audit = population(exe, seed, count)
    contexts = [r["context"] for stream in streams for r in stream if not r["passed"]]
    return audit, (contexts, batch(streams, *parents[:2]))


def networks(heads):
    return [frozen(joined(h), 21, 55) for h in heads]


@torch.no_grad()
def forecast(nets, x):
    return torch.stack([net(torch.from_numpy(x)) for net in nets]).mean(0).numpy().reshape(*x.shape[:-1], 3, 7)


def practice(fetch, parent, scarcity):
    audits = []

    def pairs(seeds):
        for seed, count in seeds.items():
            audit, data = fetch(seed, count)
            audits.append(audit)
            yield from examples(data, parent, scarcity, seed)

    training, valid = pool(pairs(TRAIN)), pool(pairs(DEV))
    heads, runs = train(training, valid, 21, objective)
    return audits, heads, runs


def save(dest, parent, info, scarcity, fitted, calibration):
    from launch_budget import calibrate
    audits, heads, runs = fitted
    audit, data = calibration
    audits = [*audits, audit]
    policy, trials = calibrate(networks(heads), parent, scarcity, data)
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-launch/1", domain="synthetic", source=info["model"], dataset=digest,
                 heads=heads, follow_scale=FOLLOW_SCALE, boost=BOOST, **policy)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    meta = dict(audit=audits, model=sha256(raw).hexdigest(), runs=runs, prices=PRICES,
                torch=str(torch.__version__), trials=trials)
    dest.mkdir()
    (dest/"model.json").write_bytes(raw)
    (dest/"model.sha256").write_text(meta["model"]+"\n")
    (dest/"fit.json").write_text(json.dumps(meta, sort_keys=True, separators=(",", ":"), allow_nan=False)+"\n")
    print(meta["model"], policy, flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    parent, info, _, _, previous = load()
    parents = previous[2]
    def fetch(seed, count):
        return read(args.exe, seed, count, parents)
    fitted = practice(fetch, parent, parents[2])
    save(args.dest, parent, info, parents[2], fitted, fetch(*next(iter(CAL.items()))))
