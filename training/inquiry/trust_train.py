"""Learn a dynamic temperature from past evidence and budget for both halves."""
import argparse
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch

from audit import PRICES, check
from drift_replay import joined
from horizon_budget import simulate
import revise_replay
import revise_train
from tempo_train import examples, utility
from train import Head, export, setup
from trust_data import DEV, PRICING, RECEIPTS, TRAIN, population
import trust_filter as tf


def history(emission, raw, obs):
    e = emission.T[obs]
    u = e.mean(-1, keepdims=True)
    m = (e*raw).sum(-1, keepdims=True)
    signal = np.concatenate([np.log(e/u), raw, -np.log(m), np.log(m/u),
                             raw.max(-1, keepdims=True), (raw*raw).sum(-1, keepdims=True)], -1)
    parts = []
    for rate in tf.RATES:
        avg = np.tile(tf.BASE, (len(raw), 1))
        past = np.empty_like(signal)
        for j in range(signal.shape[1]):
            past[:, j] = avg
            avg += rate*(signal[:, j]-avg)
        parts.append(past)
    return np.concatenate(parts, -1)


@torch.no_grad()
def features(parents, obs):
    revision = parents[-1]
    emission = np.asarray(revision["emission"])
    x, rate = revise_train.features(parents[:-1], emission, obs)
    net = revise_train.frozen(revision["net"], 3)
    q = revise_train.logits(net, x).softmax(-1)
    past = history(emission, q.numpy(), obs)
    return torch.cat((q, x[..., 12:15], x[..., 9:12], x[..., 15:18], torch.from_numpy(past)), -1), rate


def predict(net, x):
    out = net(x)
    return x[..., :3].log()+out[..., :3], (.5*out[..., 3:].tanh()).exp()


def loss(net, x, target):
    logits, temperature = predict(net, x)
    logp = (logits/temperature).log_softmax(-1)
    ce = -logp.gather(-1, target[..., None]).mean()
    p = logp.exp()
    stable = target[:, 1:] == target[:, :-1]
    movement = torch.diff(p, dim=1).square().sum(-1)
    # Supervise stability only on pairs with unchanged dominant rules.
    return ce+.25*(stable*movement).mean()+.02*(logits-x[..., :3].log()).square().mean()


def train(views):
    torch.manual_seed(47)
    net = Head(4)
    opt = torch.optim.AdamW(net.parameters(), lr=.004)
    best, chosen = np.inf, 0
    for epoch in range(1, 61):
        for x, y in views:
            for ids in torch.randperm(TRAIN).split(64):
                sample = x[ids]
                sample[torch.rand(len(ids)) < .15, :, 12:] = x.new_tensor(tf.BASE*2)
                opt.zero_grad(set_to_none=True)
                loss(net, sample, y[ids]).backward()
                opt.step()
        with torch.no_grad():
            score = sum(loss(net, x[TRAIN:DEV], y[TRAIN:DEV]).item() for x, y in views)/len(views)
        if score < best:
            chosen, best, state = epoch, score, deepcopy(net.state_dict())
        if epoch-chosen >= 6:
            break
    check(chosen > 0, "non-finite trust loss")
    net.load_state_dict(state)
    return net.eval(), dict(seed=47, epoch=chosen, epochs=epoch, validation=best)


def calibration(scores, truth):
    logp = scores.log_softmax(-1)
    peaks, picks = logp.exp().max(-1)
    gap = peaks-(picks == truth).double()
    high = peaks >= .8
    check(high.any(), "no high confidence examples")
    nll = -logp.gather(-1, truth[..., None]).mean().item()
    return dict(nll=nll, gap=gap.mean().item(), high_gap=gap[high].mean().item())


@torch.no_grad()
def temperatures(net, views):
    held = [(*predict(net, x[DEV:]), y[DEV:]) for x, y in views]
    selected, trials = {}, {}
    for key in ("scale", "flat"):
        grid = []
        for scale in tf.SCALES:
            scores = [calibration(logits/(scale*t if key == "scale" else scale), y) for logits, t, y in held]
            grid.append(dict(value=scale, views=scores, score=tf.calibration_score(scores)))
        trials[key] = grid
        selected[key] = min(grid, key=lambda v: v["score"])["value"]
    return selected, trials


def observe(exe, parents):
    streams, audit = [], []
    for seed, count in RECEIPTS.items():
        batch, evidence = population(exe, seed, count)
        streams.extend(batch)
        audit.append(evidence)
    obs = revise_train.receipts_for(streams)
    truth = np.asarray([[r["from_id"] if r["mix"] < .5 else r["to_id"] for r in s] for s in streams])
    views = []
    for k in (slice(None), np.arange(180) % 4 != 3):
        x, _ = features(parents, obs[:, k])
        views.append((x, torch.from_numpy(truth[:, k])))
    net, run = train(views)
    choice, trials = temperatures(net, views)
    print(run, choice, flush=True)
    return net, choice, dict(training=TRAIN, validation=DEV-TRAIN, calibration=len(obs)-DEV,
                             audit=audit, run=run, temperatures=trials)


def candidates(values, hits, order, horizon, count):
    plans, trials = {}, {}
    pairs = [p[:2] for p in tf.PLANS]
    floors = [p[2] for p in tf.PLANS]
    for quote, conditions in (("costly", ("costly", "larger")), ("standard", ("standard",))):
        curve = horizon[quote]
        scores = utility(values, curve["weight"]).numpy()
        reserve = np.asarray(curve["table"])*curve["scale"]//100
        outcomes = {k: simulate(scores, hits, order, reserve, k, pairs=pairs, floors=floors,
                                start=0, count=count) for k in conditions}
        cases = [dict(zip(conditions, v, strict=True)) for v in zip(*outcomes.values(), strict=True)]
        reference = cases[tf.PLANS.index(tf.BASELINE)]
        grid = [dict(plan=list(plan), cases=c, **tf.ranked(c, reference))
                for plan, c in zip(tf.PLANS, cases, strict=True)]
        trials[quote] = grid
        plans[quote] = tf.select(grid)
    return plans, trials


@torch.no_grad()
def price(streams, parents, net, scale):
    history, rate = features(parents, revise_train.receipts_for(streams))
    logits, t = predict(net, history)
    p = (logits/(scale*t)).softmax(-1)
    forecasts = [[dict(p=v, mode=m, rate=a) for v, m, a in zip(*stream, strict=True)]
                 for stream in zip(p.tolist(), history[..., 9:12].tolist(), rate.tolist(), strict=True)]
    x, hits, order = examples(streams, forecasts)
    horizon = parents[1]
    values = torch.stack([revise_train.frozen(joined(head), 9, 40)(x) for head in horizon["heads"]]).mean(0)
    return candidates(values, hits.numpy(), order, horizon, len(streams))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    _, _, *parents, logs = revise_replay.load()
    net, choice, record = observe(args.exe, parents)
    (seed, count), = PRICING.items()
    streams, audit = population(args.exe, seed, count)
    record["audit"].append(audit)
    plans, trials = price(streams, parents, net, choice["scale"])
    digest = sha256("".join(a["sha256"] for a in record["audit"]).encode()).hexdigest()
    model = dict(format="yunxi-trust/1", domain="synthetic", dataset=digest, source=logs[-1]["model"],
                 net=export(net), emission=parents[-1]["emission"], **choice, **plans)
    check(tf.valid(model, parents[-1]), "invalid online calibration")
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    record.update(model=sha256(raw).hexdigest(), prices=PRICES, torch=str(torch.__version__), pricing=trials)
    args.dest.mkdir(exist_ok=False)
    (args.dest/"model.json").write_bytes(raw)
    (args.dest/"model.sha256").write_text(record["model"]+"\n")
    (args.dest/"fit.json").write_text(json.dumps(record, indent=2, sort_keys=True, allow_nan=False)+"\n")
    print(plans, record["model"])


if __name__ == "__main__":
    main()
