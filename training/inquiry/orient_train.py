"""Predict a profitable second purchase, then learn which opening makes it reachable."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch
from torch.nn import functional as F

from audit import PRICES, check
from drift_replay import joined
from drift_train import packed
from orient_data import (CALIBRATE, CHILD, CHILD_DEV, FIT, OPEN, OPEN_DEV, ORDERS, REFERENCE,
                         REVERSE, WEIGHT, population)
from pathway_replay import load
from regret_train import augment
from revise_train import frozen
from scarcity_train import batch
from tempo_train import BITS
from train import RUNS, fit, setup


def read(exe, seed, count, models, joint):
    streams, audit = population(exe, seed, count)
    contexts = [r["context"] for stream in streams for r in stream if not r["passed"]]
    return audit, (contexts, batch(streams, models, joint))


def tagged(x, costly):
    return torch.cat((x, x.new_full((*x.shape[:-1], 1), float(costly))), -1)


def labels(hits, prices):
    """A profitable pair beats stopping AND every single after paying both prices."""
    bit = torch.tensor(BITS)
    pair = bit[:, None] | bit
    price = torch.tensor(prices)
    net = 100*hits.sum(-1)
    best = torch.maximum(net[:, 0], (net[:, bit]-price).amax(1))
    gap = net[:, pair]-price[:, None]-price-best[:, None, None]
    return hits[:, bit]-hits[:, :1], hits[:, pair]-hits[:, bit, None], gap.clamp_min(0)/100


def child_targets(hits, prices):
    _, delta, gain = labels(hits, prices)
    return torch.cat((delta.sum(-1), delta[..., 1], gain > 0, gain), -1).double()


def hurdle(logit, amount, truth, gain, available):
    # Estimate amount only on wins. Repeated channels have no intervention.
    bce = F.binary_cross_entropy_with_logits(logit, truth, pos_weight=truth.new_tensor(WEIGHT), reduction="none")
    positive = available*truth
    magnitude = ((amount-gain).square()*positive).sum()/positive.sum().clamp_min(1)
    return (bce*available).sum()/available.sum().clamp_min(1)+.25*magnitude


def child_loss(net, x, y):
    pred = net(x)
    allowed = x[:, :3] == 0
    regression = (pred[:, :6]-y[:, :6]).square().reshape(-1, 2, 3).mean(1)
    return (regression*allowed).sum()/allowed.sum()+hurdle(
        pred[:, 6:9], pred[:, 9:], y[:, 6:9], y[:, 9:], allowed)


def children(data):
    contexts, (x, hits, _, _) = data
    paid = augment(x, contexts)[:, 1:]
    for key in ("costly", "standard"):
        yield tagged(paid, key == "costly").flatten(0, 1), child_targets(hits, PRICES[key]).flatten(0, 1)


def pooled(parts):
    return tuple(torch.cat(arrays) for arrays in zip(*(pair for pairs in parts for pair in pairs), strict=True))


def train(training, dev, width, loss):
    heads, runs = [], []
    for seed in RUNS:
        net, run = fit(training, dev, seed, width=width, objective=loss)
        heads.append(packed(net))
        runs.append(run)
        print(run, flush=True)
    return heads, runs


@torch.no_grad()
def predict(heads, x):
    return torch.stack([frozen(joined(h), len(h["output"]["bias"]), 49)(x) for h in heads]).mean(0).numpy()


def root_targets(hits, prices, child):
    """Evaluate all three starts with the same frozen rule and unreserved list prices.

    Select j from the paid prefix first. A valuable unordered pair is a positive
    label for i -> j only if this rule can actually finish it in that order.
    """
    from orient_budget import continuation, positive

    bids = continuation(child, REFERENCE)-np.asarray(prices)/100
    choice = positive(np.where(np.eye(3, dtype=bool), -np.inf, bids))
    single, _, gain = labels(hits, prices)
    i, j = zip(*ORDERS, strict=True)
    realized = gain[:, i, j]*torch.from_numpy(choice[:, i] == j)
    useful = 100*single.sum(-1) > torch.tensor(prices)
    return torch.cat((single.sum(-1), single[..., 1], useful, realized > 0, realized), -1).double()


def openings(data, heads):
    contexts, (x, hits, _, _) = data
    features = augment(x, contexts)
    for key in ("costly", "standard"):
        z = tagged(features, key == "costly")
        yield z[:, 0], root_targets(hits, PRICES[key], predict(heads, z[:, 1:]))


def root_loss(net, x, y):
    pred = net(x)
    logit, truth = pred[:, 9:15], y[:, 9:15]
    base = (pred[:, :9]-y[:, :9]).square().mean()
    classification = hurdle(logit, pred[:, 15:], truth, y[:, 15:], torch.ones_like(truth))
    # Contrast the two directions of one pair only when exactly one succeeds.
    winner = truth*(1-truth[:, REVERSE])
    ranking = (F.softplus(logit[:, REVERSE]-logit)*winner).sum()/winner.sum().clamp_min(1)
    return base+classification+.025*ranking


def support(y):
    # The same device is seen under both tariffs. Each entry counts a
    # directed candidate, not a distinct learning opportunity.
    result = dict(positives=y.sum(0).long().tolist())
    if y.shape[1] == 6:
        result["one_way"] = (y*(1-y[:, REVERSE])).sum(0).long().tolist()
    return result


def save(dest, audits, parent, after, root, counts, scarcity, valid):
    from orient_budget import calibrate

    policy, trials = calibrate(scarcity, after[0], root[0], valid)
    check([a["seed"] for a in audits] == list(FIT), "missing ordered practice")
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-orient/1", domain="synthetic", dataset=digest, source=parent,
                 after=after[0], root=root[0], **policy)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(audit=audits, prices=PRICES, torch=str(torch.__version__), trials=trials,
                model=sha256(raw).hexdigest(), runs=dict(after=after[1], root=root[1]), support=counts,
                reference=REFERENCE, weight=WEIGHT)
    dest.mkdir(exist_ok=False)
    (dest/"model.json").write_bytes(raw)
    (dest/"model.sha256").write_text(info["model"]+"\n")
    (dest/"fit.json").write_text(json.dumps(info, sort_keys=True, separators=(",", ":"), allow_nan=False)+"\n")
    print(info["model"], policy, flush=True)


def main(exe, dest):
    setup()
    _, previous, parents, *_ = load()
    models, joint, scarcity = parents[:3]
    audits, counts = [], {}

    def split(seeds):
        for seed, count in seeds.items():
            audit, data = read(exe, seed, count, models, joint)
            print(audit, flush=True)
            audits.append(audit)
            yield data

    def examples(seeds, label, transform, columns):
        features, targets = pooled(transform(data) for data in split(seeds))
        counts[label] = support(targets[:, columns])
        return features, targets

    after = train(examples(CHILD, "child", children, slice(6, 9)),
                  examples(CHILD_DEV, "child_dev", children, slice(6, 9)), 12, child_loss)

    def proposals(data):
        return openings(data, after[0])

    root = train(examples(OPEN, "open", proposals, slice(9, 15)),
                 examples(OPEN_DEV, "open_dev", proposals, slice(9, 15)), 21, root_loss)
    valid, = split(CALIBRATE)
    save(dest, audits, previous["model"], after, root, counts, scarcity, valid)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    main(args.exe, args.dest)
