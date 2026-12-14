"""P4 CPU reference implementation. Predict from x alone, score after freezing predictions."""
from copy import deepcopy

import torch
from torch import nn
from torch.nn import functional as F

from data import check

SEEDS = (17, 43, 97)
OUTPUT = {"T02": 24, "T21": 4, "T27": 1}


class Batch:
    def __init__(self, task, groups):
        self.task = task
        self.groups = [g for g, _ in groups]
        rows = [r for _, samples in groups for r in samples]
        self.raw = torch.tensor([r["x"] for r in rows])
        self.rule = torch.tensor([r["rule"] for r in rows])
        self.family = [r["family"] for r in rows]
        labels = [r["target"] for r in rows]
        if task == "T02":
            self.labels = torch.tensor([[v if v is not None else -1 for v in r["bins"]]
                                        for r in labels])
            early = self.labels[:, :4]
            self.observed = ((early == 0) | (early == 1)).any(1) | (early[:, -1] == 2)
            self.truth = (early == 0).any(1).double()
        elif task == "T21":
            self.truth = torch.tensor([float(r["status"] == "Pass") for r in labels])
            self.observed = torch.tensor([r["status"] in ("Pass", "Fail") for r in labels])
            self.ipw = torch.tensor([1 / r["propensity"] for r in labels])
            self.elapsed = torch.tensor([r.get("elapsed", 0) for r in labels]).double()
            self.cost = torch.tensor([r.get("cost", 0) for r in labels]).double()
            if "oracle" in labels[0]:
                self.oracle = torch.tensor([float(r["oracle"]) for r in labels])
        else:
            self.truth = torch.tensor([r["practiced"] - r["control"] - r["cost"] for r in labels])
            self.observed = torch.ones(len(rows), dtype=torch.bool)


def standardize(batches):
    train = batches["train"]
    d = train.raw.shape[1]
    n = d if train.task == "T27" else d//2
    logs = [5, 8, 9, 12, 13, 14, 15, 16, 17, 27, 30] if train.task == "T02" else []
    flags = {"T02": [0, 1, 2, 3, 4, 6, 7, 11, 20, 26, 28, 29], "T21": [3, 4, 5]}.get(train.task, [])
    maximum = train.raw.amax(0)
    for part in sorted(batches, key=lambda k: k != "train"):
        b = batches[part]
        v = b.raw.clone()
        v[:, logs] = torch.log1p(torch.minimum(v[:, logs], maximum[logs]))
        valid = torch.ones_like(v)
        if n < d:
            valid[:, :n] = v[:, n:]
        if part == "train":
            count = valid.sum(0).clamp_min(1)
            mean = (v * valid).sum(0) / count
            scale = (((v - mean).square() * valid).sum(0) / count).sqrt()
            mean[flags] = 0
            scale[flags] = 1
            mean[n:] = 0
            scale[n:] = 1
            scale[scale < 1e-6] = 1
        b.x = ((v - mean) / scale) * valid
    return dict(mean=mean.tolist(), scale=scale.tolist(), log1p=logs,
                min=train.raw.amin(0).tolist(), max=maximum.tolist())


def route_output(z, temperature):
    p50, extra, cost = F.softplus(z[:, 1:]).unbind(1)
    return torch.stack((torch.sigmoid(z[:, 0]/temperature),
                        10*p50, 10*(p50 + extra), 5*cost), 1)


def output(task, z, temperature=1., offset=0.):
    if task == "T02":
        return (z.reshape(-1, 8, 3)/temperature).softmax(2).flatten(1)
    if task == "T21":
        return route_output(z, temperature)
    return z + offset


def primary(task, y):
    if task != "T02":
        return y[:, 0]
    p = y.reshape(-1, 8, 3)[:, :4]
    survive = torch.cat((torch.ones(len(p), 1), p[:, :-1, 2].cumprod(1)), 1)
    return (survive * p[:, :, 0]).sum(1)


def pinball(error, q):
    return torch.maximum(q * error, (q - 1) * error)


def loss(b, z, i, temperature=1.):
    if b.task == "T02":
        # No gradients after the first arrival, during backlog or past observation.
        labels = b.labels[i].flatten()
        return F.cross_entropy(z.reshape(-1, 3)/temperature, labels, ignore_index=-1,
                               reduction="sum") / (labels >= 0).sum().clamp_min(1)
    target = b.truth[i]
    if b.task == "T27":
        return F.mse_loss(z[:, 0], target)
    weight = b.ipw[i] * b.observed[i]
    bce = F.binary_cross_entropy_with_logits(z[:, 0]/temperature, target, reduction="none")
    _, p50, p95, cost = route_output(z, temperature).unbind(1)
    # A stopped timer is not an exact duration. Auxiliary heads are conditional
    # on verified delivery; no aborted or failed branch enters their loss.
    timing = pinball(b.elapsed[i]-p50, .5) + pinball(b.elapsed[i]-p95, .95)
    aux = timing/10 + ((b.cost[i]-cost)/5).square()
    return ((bce + .2 * target * aux) * weight).sum() / weight.sum().clamp_min(1)


def fit(train, val, seed, linear=False):
    torch.manual_seed(seed)
    n, d = train.x.shape
    k = OUTPUT[train.task]
    layers = [nn.Linear(d, k)] if linear else [
        nn.Linear(d, 32), nn.ReLU(), nn.Linear(32, 16), nn.ReLU(), nn.Linear(16, k)]
    network = nn.Sequential(*layers)
    optimizer = torch.optim.AdamW(network.parameters(), lr=.001, weight_decay=.0001)
    best = float("inf")
    for epoch in range(1, 31):
        for i in torch.randperm(n).split(128):
            optimizer.zero_grad(set_to_none=True)
            obj = loss(train, network(train.x[i]), i)
            obj.backward()
            nn.utils.clip_grad_norm_(network.parameters(), 1., error_if_nonfinite=True)
            optimizer.step()
        with torch.no_grad():
            value = loss(val, network(val.x), slice(None)).item()
        check(torch.isfinite(torch.tensor(value)), "nonfinite validation loss")
        if value < best:
            best, selected, checkpoint = value, epoch, deepcopy(network.state_dict())
        if epoch - selected >= 4:
            break
    network.load_state_dict(checkpoint)
    return network.eval(), dict(seed=seed, trained_epochs=epoch, best_epoch=selected,
                                validation_loss=best)


@torch.no_grad()
def calibrate(model, cal):
    z = model(cal.x)
    if cal.task == "T27":
        return dict(temperature=1., offset=(cal.truth-z[:, 0]).mean().item())
    temp = min((i / 40 for i in range(20, 81)),
               key=lambda t: loss(cal, z, slice(None), t).item())
    return dict(temperature=temp, offset=0.)


@torch.no_grad()
def export(task, features, scaling, model, selection, cal):
    layers = [dict(weight=m.weight.tolist(), bias=m.bias.tolist())
              for m in model if isinstance(m, nn.Linear)]
    temperature = {k: selection[k] for k in ("temperature", "offset")}
    y = output(task, model(cal.x[:4]), **temperature)
    return dict(task=task, version=f"{task}-v1-{selection['seed']}", features=features,
                layers=layers, **scaling, **temperature,
                golden=[dict(x=x, y=v) for x, v in zip(cal.raw[:4].tolist(), y.tolist(), strict=True)])
