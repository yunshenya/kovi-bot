"""Causal forecasts from receipt history, with a recurrently fitted evidence weight."""
import argparse
from copy import deepcopy
from hashlib import sha256
from itertools import product
import json
import math
from pathlib import Path

from audit import check
from horizon_data import RECEIPTS, population
from drift_replay import weights
from replay import forward
from return_data import regime
from tempo_data import ROOT, FIT
import tempo_filter as tf

BANDS = (.3, .085, .025)
JUMP = (-.6, -.3, 0., .3)
RAMP = (-1., -.75, -.5, -.25, 0., .125, .25, .375, .5)
SHIFTS = (-3., -2., -1., -.5, 0., .5, 1., 2.)
FIXED = (.4, .6, .75, .85, .9, .95, 1.)
TRAIN = 1280


def valid_net(net, outputs):
    def vector(v, n):
        return (isinstance(v, list) and len(v) == n
                and all(type(x) is float and math.isfinite(x) for x in v))

    def layer(v, n):
        return (isinstance(v, dict) and set(v) == {"weight", "bias"} and vector(v["bias"], n)
                and isinstance(v["weight"], list) and len(v["weight"]) == n
                and all(vector(row, 32) for row in v["weight"]))

    return (isinstance(net, dict) and set(net) == {"hidden", "output"}
            and layer(net["hidden"], 32) and layer(net["output"], outputs))


def valid(model):
    grid = dict(jump=JUMP, ramp=RAMP, shift=SHIFTS, fixed=FIXED)
    return (isinstance(model, dict) and set(model) == {*grid, "net"}
            and all(type(model[k]) is float and model[k] in values for k, values in grid.items())
            and valid_net(model["net"], 7))


def initial(model):
    prior = [1/3]*3
    return [prior+[1., 0., 0., 1/3, 0.] for _ in BANDS], 0., prior, prior


def current(tempo, mismatch):
    q = tempo["fixed"]
    return [*q, *tempo["mode"], sum(v*v for v in q), mismatch]


def predict(model, state, tempo):
    averages, mismatch, prev, fixed = state
    x = current(tempo, mismatch)
    logits = forward(model["net"], x+sum(averages, []))

    def softmax(v):
        high = max(v)
        w = [math.exp(a-high) for a in v]
        return [a/sum(w) for a in w]

    mode = softmax([logits[0], logits[1]+model["jump"], logits[2]+model["ramp"]])
    q = softmax([math.log(x[i])+logits[i+3] for i in range(3)])
    rate = .05+.95*(1+math.tanh((logits[6]+model["shift"])/2))/2

    def update(old, a):
        return [u+a*(v-u) for u, v in zip(old, q, strict=True)]

    return dict(p=update(prev, rate), mode=mode, rate=rate, fixed=update(fixed, model["fixed"]))


def advance(model, state, tempo, symbol):
    check(type(symbol) is int and 0 <= symbol < 12, "bad lead receipt")
    result = predict(model, state, tempo)
    x = current(tempo, state[1])
    averages = [[u+a*(v-u) for u, v in zip(avg, x, strict=True)]
                for a, avg in zip(BANDS, state[0], strict=True)]
    return averages, float(symbol == 1 or symbol >= 7), result["p"], result["fixed"]


def predict_all(streams, model, tempo_speed):
    import numpy as np
    import torch
    from train import Head

    check(valid(model) and tempo_speed["fixed"] == 1., "invalid lead observer or reference")
    obs = np.array([[tf.symbol(r) for r in s] for s in streams])
    f = features(*tf._filter(tempo_speed, obs), obs)
    with torch.no_grad(), torch.random.fork_rng(devices=[]):
        net = Head(7, inputs=32).double()
        net.load_state_dict({f"{layer}.{k}": torch.tensor(v, dtype=torch.float64)
                             for layer, params in model["net"].items() for k, v in params.items()})
        q, rate, logits = forecast(net, torch.from_numpy(f), model["shift"], model["jump"], model["ramp"])
        p, fixed = blend(q, rate), blend(q, torch.full_like(rate, model["fixed"]))
        mode = logits.softmax(-1)
    return [[dict(p=a, mode=b, rate=c, fixed=d) for a, b, c, d in zip(*row, strict=True)]
            for row in zip(p.tolist(), mode.tolist(), rate.squeeze(-1).tolist(), fixed.tolist(), strict=True)]


def features(q, mode, receipts):
    import numpy as np

    # Current q and mode already depend solely on earlier completed receipts.
    # The last mismatch flag must be shifted separately.
    previous = np.zeros_like(receipts)
    previous[:, 1:] = (receipts[:, :-1] == 1) | (receipts[:, :-1] >= 7)
    f = np.concatenate([q, mode, (q*q).sum(-1, keepdims=True), previous[..., None]], -1)
    parts = [f]
    for rate in BANDS:
        avg = f[:, 0].copy()
        past = np.empty_like(f)
        for i in range(f.shape[1]):
            past[:, i] = avg
            avg += rate*(f[:, i]-avg)
        parts.append(past)
    return np.concatenate(parts, -1)


def blend(q, rate):
    import torch

    p = torch.full_like(q[:, 0], 1/3)
    steps = []
    for v, r in zip(q.unbind(1), rate.unbind(1), strict=True):
        p = p+r*(v-p)
        steps.append(p)
    return torch.stack(steps, 1)


def forecast(net, x, shift=0., jump=0., ramp=0.):
    out = net(x)
    # The tempo observer's fixed control admits the entire posterior.
    q = (x[:, :, :3].log()+out[:, :, 3:6]).softmax(-1)
    rate = .05+.95*(out[:, :, 6:]+shift).sigmoid()
    return q, rate, out[:, :, :3]+out.new_tensor([0., jump, ramp])


def loss(net, x, y, z):
    import torch

    q, rate, logits = forecast(net, x)
    p = blend(q, rate)
    ce = torch.nn.functional.cross_entropy(logits.reshape(-1, 3), z.flatten(), weight=x.new_tensor([1., 2., 4.]))
    motion = torch.diff(p, dim=1)-torch.diff(y, dim=1)
    return (ce+3*(p-y).square().sum(-1).mean()+.45*motion.square().sum(-1).mean()
            +.2*(q-x[:, :, :3]).square().sum(-1).mean())


def train(traces):
    import torch
    from train import Head

    torch.manual_seed(23)
    net = Head(7, inputs=32)
    opt = torch.optim.AdamW(net.parameters(), lr=.007)
    best, chosen = float("inf"), 0
    for epoch in range(1, 101):
        for x, y, z, *_ in traces:
            for i in torch.randperm(TRAIN).split(128):
                opt.zero_grad(set_to_none=True)
                score = loss(net, x[i], y[i], z[i])
                score.backward()
                opt.step()
        with torch.no_grad():
            score = sum(loss(net, *[p[TRAIN:] for p in a[:3]]).item() for a in traces)/len(traces)
            if score < best:
                chosen, best, state = epoch, score, deepcopy(net.state_dict())
            if epoch-chosen >= 6:
                break
    check(chosen > 0, "non-finite training run")
    net.load_state_dict(state)
    return net.eval(), dict(epoch=chosen, epochs=epoch, validation=best, seed=23)


def mode_score(m, z, early):
    import numpy as np

    guess = m.argmax(-1)
    recall = [float(np.mean(guess[z == i] == i)) for i in range(3)]
    lead = float(np.mean(guess[early] == 2))
    false = float(np.mean(guess[z != 2] == 2))
    brier = float(((m-np.eye(3)[z])**2).sum(-1).mean())
    return dict(early=lead, false=false, recall=recall, brier=brier,
                utility=sum(recall)/3+.15*lead-.5*false-.2*brier)


def calibrate(net, traces):
    import torch

    views = []
    baseline = []
    for x, y, z, g, early in traces:
        x = x[TRAIN:]
        labels = (y[TRAIN:].numpy(), z[TRAIN:].numpy(), g[TRAIN:])
        baseline.append(mode_score(x[:, :, 3:6].numpy(), labels[1], early[TRAIN:]))
        views.append((x, labels, early[TRAIN:]))
    modes = []
    for jump, ramp in product(JUMP, RAMP):
        scores = [mode_score(forecast(net, x, jump=jump, ramp=ramp)[2].softmax(-1).numpy(), labels[1], early)
                  for x, labels, early in views]
        modes.append(dict(jump=jump, ramp=ramp, views=scores, utility=sum(s["utility"] for s in scores)/2,
                          eligible=all(s["false"] <= b["false"] for s, b in zip(scores, baseline, strict=True))))
    chosen = max((row for row in modes if row["eligible"]), key=lambda row: row["utility"])

    def evaluate(shift=0., fixed=None):
        scores = []
        for x, labels, _ in views:
            q, rate, logits = forecast(net, x, shift, chosen["jump"], chosen["ramp"])
            if fixed is not None:
                rate = torch.full_like(rate, fixed)
            scores.append(tf._quality(blend(q, rate).numpy(), logits.softmax(-1).numpy(), *labels))
        return dict(objective=sum(s["objective"] for s in scores)/2, views=scores)

    dynamic = [dict(shift=v, **evaluate(shift=v)) for v in SHIFTS]
    constant = [dict(fixed=v, **evaluate(fixed=v)) for v in FIXED]
    shift = min(dynamic, key=lambda r: r["objective"])["shift"]
    fixed = min(constant, key=lambda r: r["objective"])["fixed"]
    selected = dict(jump=chosen["jump"], ramp=chosen["ramp"], shift=shift, fixed=fixed)
    return selected, dict(baseline=baseline, modes=modes, dynamic=dynamic, constant=constant, selected=selected)


def main():
    import numpy as np
    import torch
    from train import export, setup

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    tempo, prior = weights(ROOT, FIT)
    check(tempo["speed"]["fixed"] == 1., "expected unblended reference posterior")
    streams, audit = [], []
    for seed, count in RECEIPTS.items():
        batch, log = population(args.exe, seed, count)
        streams.extend(batch)
        audit.append(log)
    receipts = np.asarray([[tf.symbol(r) for r in s] for s in streams])
    y = np.asarray([[regime(r) for r in s] for s in streams])
    z, gradual = tf._labels(streams)
    early = np.asarray([[r["mix"] < .5 for r in s] for s in streams])
    traces = []
    for k in (slice(None), np.arange(180) % 4 != 3):
        obs = receipts[:, k]
        f = features(*tf._filter(tempo["speed"], obs), obs)
        traces.append((torch.tensor(f), torch.tensor(y[:, k]), torch.tensor(z[:, k]), gradual[:, k], early[:, k]))
    net, run = train(traces)
    with torch.no_grad():
        selected, grid = calibrate(net, traces)
    model = dict(net=export(net), **selected)
    check(valid(model), "invalid lead model")
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    report = dict(model=sha256(raw).hexdigest(), audit=audit, source=prior["model"], training=TRAIN,
                  validation=len(streams)-TRAIN, torch=str(torch.__version__), run=run, calibration=grid)
    args.dest.mkdir(exist_ok=False)
    (args.dest/"model.json").write_bytes(raw)
    (args.dest/"fit.json").write_text(json.dumps(report, indent=2, sort_keys=True, allow_nan=False)+"\n")
    print(run, selected, report["model"])


if __name__ == "__main__":
    main()
