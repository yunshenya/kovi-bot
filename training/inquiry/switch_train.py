"""Train two forecasts and calibrate the cost of abandoning a working rule."""
import argparse
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch

from audit import PRICES, check
import horizon_replay
import lead_filter
from return_data import regime
from switch_data import FIT, TRAIN, population
import switch_filter as gate
import tempo_filter as tf
from train import Head, export, setup

LOOKAHEAD = 4


def targets(y):
    # Entirely offline. At the tail use only available successors. The
    # last prediction in each stream has no target for the second head.
    nxt = np.zeros_like(y)
    count = np.zeros_like(y[..., :1])
    for k in range(1, LOOKAHEAD+1):
        nxt[:, :-k] += y[:, k:]
        count[:, :-k] += 1
    return np.stack((y, nxt/np.maximum(count, 1)), axis=2)


@torch.no_grad()
def features(speed, lead, receipts):
    check(speed["fixed"] == 1., "wrong reference posterior")
    q, mode = tf._filter(speed, receipts)
    tempo, _ = tf._blend(q, mode, speed["floor"])
    net = Head(7)
    net.load_state_dict({f"{layer}.{key}": torch.tensor(v)
                         for layer, fields in lead["net"].items() for key, v in fields.items()})
    x = torch.from_numpy(lead_filter.features(q, mode, receipts))
    post, rate, logits = lead_filter.forecast(net, x, lead["shift"], lead["jump"], lead["ramp"])
    p = lead_filter.blend(post, rate).numpy()
    last = np.zeros((*receipts.shape, 12))
    last[:, 1:] = np.eye(12)[receipts[:, :-1]]
    parts = [tempo, p, logits.softmax(-1).numpy(), mode, rate.numpy(), 1-(p*p).sum(-1, keepdims=True), last]
    for rate in gate.BANDS:
        avg = np.full_like(p[:, 0], 1/3)
        past = np.empty_like(p)
        for j in range(p.shape[1]):
            past[:, j] = avg
            avg += rate*(p[:, j]-avg)
        parts.append(past)
    return torch.from_numpy(np.concatenate(parts, -1))


def scores(net, x):
    return net(x).unflatten(-1, (2, 3))+x[..., None, :3].log()


def loss(net, x, y):
    return -(scores(net, x).log_softmax(-1)*y).sum()/y.sum()


def train(views):
    torch.manual_seed(37)
    net = Head(6)
    optimizer = torch.optim.AdamW(net.parameters(), lr=.004)
    best, chosen = np.inf, 0
    for epoch in range(1, 61):
        for x, y, *_ in views:
            for i in torch.randperm(TRAIN).split(64):
                optimizer.zero_grad(set_to_none=True)
                loss(net, x[i], y[i]).backward()
                optimizer.step()
        with torch.no_grad():
            score = sum(loss(net, x[TRAIN:], y[TRAIN:]).item() for x, y, *_ in views)/len(views)
        if score < best:
            best, chosen, state = score, epoch, deepcopy(net.state_dict())
        if epoch-chosen >= 6:
            break
    check(chosen > 0, "non-finite training loss")
    net.load_state_dict(state)
    return net.eval(), dict(epoch=chosen, epochs=epoch, validation=best, seed=37)


def commit(p, winners):
    result = p.copy()
    rows, ticks = np.nonzero(p.argmax(-1) != winners)
    result[rows, ticks, winners[rows, ticks]] = p[rows, ticks].max(-1)+gate.BOOST
    result[rows, ticks] /= result[rows, ticks].sum(-1, keepdims=True)
    return result


def decisions(instant, future, abrupt, setting):
    threshold, weight, bias = setting
    q = (1-weight)*instant+weight*future
    peak = q.max(-1)
    margin = threshold*(1-bias*abrupt)
    winner = q.argmax(-1)
    now = instant.argmax(-1)
    active = confirmed = now[:, 0]
    rows = np.arange(len(now))
    switch, confirm = np.empty_like(now), np.empty_like(now)
    for j in range(now.shape[1]):
        active = np.where(peak[:, j]-q[rows, j, active] > margin[:, j], winner[:, j], active)
        if j:
            confirmed = np.where(now[:, j] == now[:, j-1], now[:, j], confirmed)
        switch[:, j], confirm[:, j] = active, confirmed
    return commit(instant, switch), commit(instant, confirm)


def quality(p, mode, y, z, gradual):
    row = tf._quality(p, mode, y, z, gradual)
    truth, guess = y.argmax(-1)[:, 1:], p.argmax(-1)
    valid = guess[:, :-1] == truth
    row["abandon"] = float((guess[:, 1:][valid] != truth[valid]).mean())
    row["objective"] += .5*row["abandon"]
    return row


@torch.no_grad()
def calibrate(net, views):
    trials = [dict(zip(gate.PARAMETERS, values, strict=True), views=[]) for values in gate.GRID]
    controls = []
    for x, y, z, gradual in views:
        x = x[TRAIN:]
        instant, future = scores(net, x).softmax(-1).numpy().transpose(2, 0, 1, 3)
        args = (x[..., 6:9].numpy(), y[TRAIN:, :, 0].numpy(), z[TRAIN:], gradual[TRAIN:])
        for trial, setting in zip(trials, gate.GRID, strict=True):
            p, confirm = decisions(instant, future, args[0][..., 1], setting)
            trial["views"].append(quality(p, *args))
        controls.append(dict(instant=quality(instant, *args), confirm=quality(confirm, *args),
                             horizon=quality(x[..., 3:6].numpy(), *args)))
    for row in trials:
        row["objective"] = sum(v["objective"] for v in row["views"])/len(views)
    best = min(trials, key=lambda row: row["objective"])
    return dict(selected={k: best[k] for k in gate.PARAMETERS}, trials=trials, controls=controls)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    _, _, old, horizon, logs = horizon_replay.load()
    streams, audits = [], []
    for seed, count in FIT.items():
        batch, audit = population(args.exe, seed, count)
        streams.extend(batch)
        audits.append(audit)
    receipts = np.array([[tf.symbol(r) for r in s] for s in streams])
    y = np.array([[regime(r) for r in s] for s in streams])
    z, gradual = tf._labels(streams)
    views = []
    for k in (slice(None), np.arange(180) % 4 != 3):
        x = features(old["speed"], horizon["lead"], receipts[:, k])
        views.append((x, torch.from_numpy(targets(y[:, k])), z[:, k], gradual[:, k]))
    net, run = train(views)
    grid = calibrate(net, views)
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-switch/1", domain="synthetic", dataset=digest, source=logs[-1]["model"],
                 net=export(net), **grid["selected"])
    check(gate.valid(model), "invalid switch model")
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(model=sha256(raw).hexdigest(), audit=audits, prices=PRICES, torch=str(torch.__version__),
                training=TRAIN, validation=len(streams)-TRAIN, lookahead=LOOKAHEAD, run=run, calibration=grid)
    args.dest.mkdir(exist_ok=False)
    (args.dest/"model.json").write_bytes(raw)
    (args.dest/"model.sha256").write_text(info["model"]+"\n")
    (args.dest/"fit.json").write_text(json.dumps(info, indent=2, sort_keys=True, allow_nan=False)+"\n")
    print(run, grid["selected"], info["model"])


if __name__ == "__main__":
    main()
