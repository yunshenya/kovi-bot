"""Fit a correction and a separate estimate of when to apply it."""
from copy import deepcopy

import numpy as np
import torch
from torch.nn import functional as F

from audit import check
from pivot_data import DEV, RECEIPTS, TRAIN, population
import pivot_filter as pf
import revise_train
from train import Head, export
import trust_train


def recent(emission, obs):
    evidence = emission.T[obs]
    evidence = np.log(evidence/evidence.mean(-1, keepdims=True))
    history = np.zeros((*obs.shape, 5, 3))
    for i in range(5):
        history[:, i+1:, i] = evidence[:, :-1-i]
    return history.reshape(*obs.shape, 15)


@torch.no_grad()
def features(parents, obs):
    trust = parents[-1]
    x, rate = trust_train.features(parents[:-1], obs)
    logits, t = trust_train.predict(revise_train.frozen(trust["net"], 4), x)
    temp = t*trust["scale"]
    prior = (logits/temp).softmax(-1)
    history = recent(np.asarray(parents[-2]["emission"]), obs)
    return torch.cat((prior, x[..., :12], temp, rate[..., None], torch.from_numpy(history)), -1)


def forecast(x, out, threshold):
    risk = out[..., 3:].sigmoid()
    blend = (12*(risk-threshold)).sigmoid()
    return x[..., :3].log()+blend*out[..., :3]


def opening(y):
    # Targets only. Flag up to four ticks after a change in dominant rule.
    changed = y[:, 1:] != y[:, :-1]
    active = torch.zeros_like(y, dtype=torch.bool)
    for i in range(min(4, changed.size(1))):
        active[:, 1+i:] |= changed[:, :changed.size(1)-i]
    return active


def loss(net, x, truth, changed):
    out = net(x)
    stale = (x[..., :3].argmax(-1) != truth).double()
    risk = F.binary_cross_entropy_with_logits(out[..., 3], stale)
    fast = x[..., :3].log()+out[..., :3]
    correct = -fast.log_softmax(-1).gather(-1, truth[..., None]).squeeze(-1)
    return (correct*(1+1.5*changed)).mean()+.7*risk+.01*out[..., :3].square().mean()


def fit(views):
    torch.manual_seed(53)
    net = Head(4)
    optimizer = torch.optim.AdamW(net.parameters(), lr=.004)
    best, chosen = np.inf, 0
    for epoch in range(1, 51):
        for x, y, changed in views:
            for ids in torch.randperm(TRAIN).split(64):
                optimizer.zero_grad(set_to_none=True)
                loss(net, x[ids], y[ids], changed[ids]).backward()
                optimizer.step()
        with torch.no_grad():
            score = sum(loss(net, *(v[TRAIN:DEV] for v in view)).item() for view in views)/len(views)
        if score < best:
            chosen, best, state = epoch, score, deepcopy(net.state_dict())
        if epoch-chosen >= 6:
            break
    check(chosen > 0, "non-finite correction loss")
    net.load_state_dict(state)
    return net.eval(), dict(seed=53, epoch=chosen, epochs=epoch, validation=best)


def measures(logits, y, changed):
    guess = logits.argmax(-1)
    error = guess != y
    steady = ~changed.any(1)
    flips = guess[steady, 1:] != guess[steady, :-1]
    return dict(error=error.double().mean().item(), opening=error[changed].double().mean().item(),
                switch=flips.double().mean().item(),
                nll=-logits.log_softmax(-1).gather(-1, y[..., None]).mean().item())


@torch.no_grad()
def calibrate(net, views):
    held = [(x[DEV:], net(x[DEV:]), y[DEV:], changed[DEV:]) for x, y, changed in views]
    grid = []
    for threshold in pf.THRESHOLDS:
        for t in pf.TEMPERATURES:
            scores = [measures(forecast(x, out, threshold)/t, y, active) for x, out, y, active in held]
            grid.append(dict(threshold=threshold, temperature=t, views=scores, score=pf.combine(scores)))
    selected = min(grid, key=lambda r: r["score"])
    return dict(net=export(net), threshold=selected["threshold"], temperature=selected["temperature"]), grid


def observe(exe, parents):
    streams, audits = [], []
    for seed, count in RECEIPTS.items():
        batch, audit = population(exe, seed, count)
        streams.extend(batch)
        audits.append(audit)
    obs = revise_train.receipts_for(streams)
    truth = np.array([[r["from_id"] if r["mix"] < .5 else r["to_id"] for r in s] for s in streams])
    views = []
    for idx in (slice(None), np.arange(180) % 4 != 3):
        x = features(parents, obs[:, idx])
        y = torch.from_numpy(truth[:, idx])
        views.append((x, y, opening(y)))
    net, run = fit(views)
    model, grid = calibrate(net, views)
    print(run, min(grid, key=lambda v: v["score"]), flush=True)
    return model, dict(audit=audits, training=TRAIN, validation=DEV-TRAIN, calibration=len(obs)-DEV,
                       run=run, gate=grid)
