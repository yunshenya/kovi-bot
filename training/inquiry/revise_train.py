"""Fit a receipt-conditioned correction, then calibrate confidence and evidence costs."""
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
from return_data import regime
from revise_data import DEV, PRICING, RECEIPTS, TRAIN, population
import revise_filter as rf
import switch_filter
import switch_replay
import switch_train
from tempo_filter import symbol
from tempo_train import examples, utility
from train import Head, export, setup


def emissions(y, receipts):
    # Estimate from fitting streams only. Smooth missing categories.
    counts = y.reshape(-1, 3).T @ np.eye(12)[receipts.ravel()]+1
    return counts/counts.sum(-1, keepdims=True)


def feedback(emission, instant, receipts):
    likelihood = emission.T[receipts]
    marginal = (instant*likelihood).sum(-1, keepdims=True)
    innovation = np.log(likelihood/marginal)
    scores = np.concatenate([innovation, -np.log(marginal)], -1)
    lag = np.zeros_like(innovation)
    lag[:, 1:] = innovation[:, :-1]
    history = []
    for rate in rf.RATES:
        avg = np.zeros_like(scores[:, 0])
        past = np.empty_like(scores)
        for j in range(scores.shape[1]):
            past[:, j] = avg
            avg += rate*(scores[:, j]-avg)
        history.append(past)
    return np.concatenate([lag, *(a[..., :3] for a in history), *(a[..., 3:] for a in history)], -1)


def frozen(params, outputs, inputs=32):
    net = Head(outputs, inputs=inputs)
    net.load_state_dict({f"{layer}.{k}": torch.tensor(v)
                         for layer, fields in params.items() for k, v in fields.items()})
    return net.eval()


@torch.no_grad()
def features(parents, emission, receipts):
    old, horizon, gate = parents
    x = switch_train.features(old["speed"], horizon["lead"], receipts)
    net = frozen(gate["net"], 6)
    instant, future = switch_train.scores(net, x).softmax(-1).numpy().transpose(2, 0, 1, 3)
    params = tuple(gate[k] for k in switch_filter.PARAMETERS)
    active, _ = switch_train.decisions(instant, future, x[..., 7].numpy(), params)
    history = feedback(emission, instant, receipts)
    values = np.concatenate([x[..., :6].numpy(), instant, future, active, x[..., 6:12].numpy(), history], -1)
    return torch.from_numpy(values), x[..., 12]


def logits(net, x):
    return net(x)+x[..., 6:9].log()


def loss(net, x, target):
    # Remaining wrong is especially costly when the previous commitment is stale.
    scores = logits(net, x)
    nll = -scores.log_softmax(-1).gather(-1, target[..., None]).squeeze(-1)
    last = x[:, :-1, 12:15].argmax(-1)
    stale = last != target[:, 1:]
    repeated = scores[:, 1:].softmax(-1).gather(-1, last[..., None]).squeeze(-1)
    return nll.mean()+.2*(repeated*stale).mean()


def train(views):
    torch.manual_seed(41)
    net = Head(3)
    optimizer = torch.optim.AdamW(net.parameters(), lr=.004)
    best, chosen = np.inf, 0
    for epoch in range(1, 61):
        for x, target in views:
            for i in torch.randperm(TRAIN).split(64):
                sample = x[i]
                # Train the no-feedback path as well, with entire streams masked.
                sample[torch.rand(len(i)) < .15, :, 21:] = 0.
                optimizer.zero_grad(set_to_none=True)
                loss(net, sample, target[i]).backward()
                optimizer.step()
        with torch.no_grad():
            score = sum(loss(net, x[TRAIN:DEV], y[TRAIN:DEV]).item() for x, y in views)/len(views)
        if score < best:
            best, chosen, state = score, epoch, deepcopy(net.state_dict())
        if epoch-chosen >= 6:
            break
    check(chosen > 0, "non-finite revision loss")
    net.load_state_dict(state)
    return net.eval(), dict(epoch=chosen, epochs=epoch, validation=best, seed=41)


@torch.no_grad()
def temperatures(net, views):
    held = [(logits(net, x[DEV:]), target[DEV:]) for x, target in views]
    grid = []
    for t in rf.TEMPERATURES:
        losses = [float(torch.nn.functional.cross_entropy(scores.flatten(0, 1)/t, y.flatten()))
                  for scores, y in held]
        grid.append(dict(temperature=t, losses=losses, score=sum(losses)/len(losses)))
    choice = min(grid, key=lambda r: r["score"])
    return choice["temperature"], grid


def receipts_for(streams):
    return np.array([[symbol(r) for r in s] for s in streams])


def observer(exe, parents):
    streams, audits = [], []
    for seed, count in RECEIPTS.items():
        batch, audit = population(exe, seed, count)
        streams.extend(batch)
        audits.append(audit)
    obs = receipts_for(streams)
    y = np.array([[regime(r) for r in s] for s in streams])
    emission = emissions(y[:TRAIN], obs[:TRAIN])
    views = []
    for k in (slice(None), np.arange(180) % 4 != 3):
        x, _ = features(parents, emission, obs[:, k])
        views.append((x, torch.from_numpy(y[:, k].argmax(-1))))
    net, run = train(views)
    t, grid = temperatures(net, views)
    print(run, t, flush=True)
    return net, emission, t, dict(audit=audits, run=run, temperatures=grid, training=TRAIN,
                                  validation=DEV-TRAIN, calibration=len(streams)-DEV)


@torch.no_grad()
def pricing(streams, parents, net, emission, temperature):
    history, rate = features(parents, emission, receipts_for(streams))
    p = (logits(net, history)/temperature).softmax(-1)
    forecasts = [[dict(p=v, mode=m, rate=a) for v, m, a in zip(*stream, strict=True)]
                 for stream in zip(p.tolist(), history[..., 15:18].tolist(), rate.tolist(), strict=True)]
    x, hits, order = examples(streams, forecasts)
    horizon = parents[1]
    values = torch.stack([frozen(joined(head), 9, 40)(x) for head in horizon["heads"]]).mean(0)
    buckets = (p.numpy()[order[:, 0], order[:, 1]].max(-1) >= .8).astype(int)
    curves, logs = {}, {}
    for quote, conditions in (("costly", ("costly", "larger")), ("standard", ("standard",))):
        curve = horizon[quote]
        scores = utility(values, curve["weight"]).numpy()
        reserve = np.array(curve["table"])*curve["scale"]//100
        results = {k: simulate(scores, hits.numpy(), order, reserve, k, pairs=rf.MULTIPLIERS, start=0,
                               count=len(streams), buckets=buckets) for k in conditions}
        trials = []
        for i, pair in enumerate(rf.MULTIPLIERS):
            cases = {key: records[i] for key, records in results.items()}
            score = sum(v["net"]+50*v["future"] for case in cases.values() for v in case.values())
            trials.append(dict(pair=list(pair), cases=cases, score=score))
        best = max(trials, key=lambda r: (r["score"], -sum(abs(v-100) for v in r["pair"])))
        logs[quote] = trials
        curves[quote] = best["pair"]
    return curves, logs


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    _, _, old, horizon, gate, parents = switch_replay.load()
    inputs = (old, horizon, gate)
    net, emission, t, record = observer(args.exe, inputs)
    (seed, count), = PRICING.items()
    streams, audit = population(args.exe, seed, count)
    curves, logs = pricing(streams, inputs, net, emission, t)
    record["audit"].append(audit)
    digest = sha256("".join(a["sha256"] for a in record["audit"]).encode()).hexdigest()
    model = dict(format="yunxi-revise/1", domain="synthetic", dataset=digest, source=parents[-1]["model"],
                 net=export(net), temperature=t, emission=emission.tolist(), **curves)
    check(rf.valid(model), "invalid revision model")
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    record.update(model=sha256(raw).hexdigest(), prices=PRICES, torch=str(torch.__version__), pricing=logs)
    args.dest.mkdir(exist_ok=False)
    (args.dest/"model.json").write_bytes(raw)
    (args.dest/"model.sha256").write_text(record["model"]+"\n")
    (args.dest/"fit.json").write_text(json.dumps(record, indent=2, sort_keys=True, allow_nan=False)+"\n")
    print(curves, record["model"])


if __name__ == "__main__":
    main()
