"""Learn the second decision first, then price that frozen policy on unseen practice streams."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch

from audit import PRICES, check
from blind_data import CONDITIONS
from drift_replay import joined
from drift_train import packed
from pathway_data import CALIBRATE, CHILD, CHILD_DEV, FIT, GRID, OPEN, OPEN_DEV, population
from regret_train import augment
from revise_train import frozen
from scarcity_train import batch
from sequence_replay import load
from sequence_train import targets
from tempo_train import BITS, loss as child_loss
from train import RUNS, fit, setup


def read(exe, seed, count, models, joint):
    streams, audit = population(exe, seed, count)
    contexts = [r["context"] for stream in streams for r in stream if not r["passed"]]
    return audit, (contexts, batch(streams, models, joint))


def follow(data):
    contexts, (x, hits, _, _) = data
    # An opening has already been observed. Mask the bought channel in child_loss.
    y = targets(hits)[:, 1:]
    return augment(x, contexts)[:, 1:], torch.cat((y[..., :6], y[..., 12:15]), -1)


def combine(parts):
    return tuple(torch.cat(chunk).flatten(0, 1) for chunk in zip(*parts, strict=True))


def train(training, dev, objective):
    heads, runs = [], []
    for seed in RUNS:
        net, log = fit(training, dev, seed, width=9, objective=objective)
        heads.append(packed(net))
        runs.append(log)
        print(log, flush=True)
    return heads, runs


@torch.no_grad()
def predict(heads, x):
    return torch.stack([frozen(joined(h), 9, x.shape[-1])(x) for h in heads]).mean(0)


def outcomes(hits, cash, prices, follow_cost, child):
    """Freeze the second action before indexing any counterfactual outcome."""
    from pathway_budget import second_choice

    chosen = second_choice(child, follow_cost)
    first = np.array(BITS)
    pair = first[:, None] | first
    observed = hits-hits[:, :1]
    raw = observed.sum(-1)
    value = raw+.25*observed[..., 1]
    direct = value[:, first]
    together = value[:, pair]
    net = raw[:, first]-prices/100
    best = np.where(cash[:, None] >= prices, net, 0).max(1).clip(min=0)
    pair_net = raw[:, pair]-(prices[:, :, None]+prices[:, None, :])/100
    gap = pair_net-best[:, None, None]
    rows, i = np.indices(chosen.shape)
    added = together[rows, i, chosen]-direct-follow_cost[rows, i, chosen]
    added[chosen < 0] = 0
    qualifies = (pair_net > 0) & (observed[:, pair, 1] >= 2)
    single = (net > 0) & (observed[:, first, 1] >= 2)
    required = (qualifies & (follow_cost >= 0)).any(-1) & ~single.any(1)[:, None]
    return np.concatenate((direct[..., None], added[..., None], together, gap, required[..., None]), -1)


def proposals(seed, data, scarcity, after):
    from math import gcd
    from pathway_budget import inputs, quotes, tariff

    contexts, (x, hits, order, labels) = data
    # Randomize budgets independently of rewards and the next reading. Include
    # small balances so the learner sees unavailable and last-affordable pairs.
    rng = np.random.default_rng(seed)
    current = augment(x, contexts)
    child = predict(after, current[:, 1:]).numpy()
    states, left = labels[tuple(order.T)], 179-order[:, 1]
    group = rng.integers(len(CONDITIONS), size=len(x))
    scale, early = np.array(GRID)[rng.integers(len(GRID), size=len(x)), :2].T
    a, b = [], []
    for k, (prices, limit) in enumerate(CONDITIONS.values()):
        rows = group == k
        costly = prices == PRICES["costly"]
        base = tariff(scarcity["costly" if costly else "standard"])
        unit = gcd(*prices)
        cap = np.where(rng.random(rows.sum()) < .25, sum(prices), limit)
        cash = rng.integers(min(prices)//unit, cap//unit+1)*unit
        possible = cash[:, None] >= prices
        _, follow_cost = quotes(prices, cash, base, states[rows], left[rows], scale[rows], early[rows])
        features = inputs(current[rows, 0].numpy(), follow_cost, float(costly))
        y = outcomes(hits.numpy()[rows], cash, np.broadcast_to(prices, possible.shape), follow_cost, child[rows])
        a.append(torch.from_numpy(features[possible]))
        b.append(torch.from_numpy(y[possible]))
    return torch.cat(a), torch.cat(b)


def opening_loss(net, x, y):
    # Every feasible opening has a direct value. A missing pair is not a
    # training example for continuation, joint return or the gap to a single.
    error = (net(x)-y).square()
    pair = x[:, 48:51] >= 0
    any_pair = pair.any(1)
    joint = ((error[:, 2:5]+error[:, 5:8])*pair).sum()/pair.sum().clamp_min(1)
    option = ((2*error[:, 1]+error[:, 8])*any_pair).sum()/any_pair.sum().clamp_min(1)
    return (2*error[:, 0].mean()+joint+option)/7


def together(parts):
    return tuple(torch.cat(chunk) for chunk in zip(*parts, strict=True))


def save(dest, audits, source, child, opening, scarcity, valid):
    from pathway_budget import calibrate

    after, child_runs = child
    root, root_runs = opening
    policy, trials = calibrate(scarcity, after, root, valid)
    check([a["seed"] for a in audits] == list(FIT), "missing pathway practice streams")
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-pathway/1", domain="synthetic", dataset=digest,
                 source=source, after=after, root=root, **policy)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(audit=audits, prices=PRICES, torch=str(torch.__version__),
                runs=dict(after=child_runs, root=root_runs), model=sha256(raw).hexdigest(), trials=trials)
    dest.mkdir(exist_ok=False)
    (dest/"model.json").write_bytes(raw)
    (dest/"model.sha256").write_text(info["model"]+"\n")
    (dest/"fit.json").write_text(json.dumps(info, sort_keys=True, separators=(",", ":"), allow_nan=False)+"\n")
    print(info["model"], policy)


def main(exe, dest):
    setup()
    previous = load()
    models, joint, scarcity = previous[:3]
    audits = []

    def split(seeds):
        for seed, count in seeds.items():
            audit, data = read(exe, seed, count, models, joint)
            audits.append(audit)
            print(audit, flush=True)
            yield seed, data

    def paid(seeds):
        return combine(follow(data) for _, data in split(seeds))

    child = train(paid(CHILD), paid(CHILD_DEV), child_loss)

    def fresh(seeds):
        return together(proposals(seed, data, scarcity, child[0]) for seed, data in split(seeds))

    opening = train(fresh(OPEN), fresh(OPEN_DEV), opening_loss)
    (_, valid), = split(CALIBRATE)
    save(dest, audits, previous[8]["model"], child, opening, scarcity, valid)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    main(args.exe, args.dest)
