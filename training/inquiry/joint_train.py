"""Train a chronological observer and a mixture of conditional probe values together."""
import argparse
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path

import torch
from torch import nn

from audit import PRICES, check
from joint_data import DEV, TIMING, TRAIN, population
from metrics import verify_outcomes
from pivot_observer import features, forecast
from return_data import regime
from revert_data import ROOT as REVERT
import revert_filter
from revert_replay import load
from revert_train import continuation
from revise_train import frozen, receipts_for
from train import Head, PREFIX, export, setup

SEED, EPOCHS, PATIENCE, BATCH = 67, 32, 6, 2048


def horizons(truth):
    # The final tick has no observable future label. Give it zero future loss.
    later = torch.zeros_like(truth)
    n = torch.zeros_like(truth[..., :1])
    for lag in (1, 2, 3):
        later[:, :-lag] += truth[:, lag:]
        n[:, :-lag] += 1
    return later/n.clamp_min(1)


@torch.no_grad()
def histories(models, obs):
    _, _, *parents, pivot, _, revert = models
    x = features(parents, obs)
    out = frozen(pivot["net"], 4)(x)
    candidate = (forecast(x, out, pivot["threshold"])/pivot["temperature"]).softmax(-1)
    # Preserve the evolving background forecast. Only the proposal channel
    # gets the previous experiment's reversible prediction.
    for i in range(len(x)):
        trial = None
        proposals = []
        for z, p in zip(x[i].tolist(), candidate[i].tolist(), strict=True):
            r, trial = revert_filter.step(revert, trial, z, p)
            proposals.append(r["p"])
        x[i, :, 3:6] = torch.tensor(proposals)
    return x


def increments(hits):
    # Prefixes {}, {read}, {cross}, {test}. A second copy of a reading
    # isn't an action. Mask it from both the mixed and expert losses.
    child = torch.tensor([[m | bit for bit in (1, 2, 4)] for m in PREFIX])
    delta = hits[:, child]-hits[:, PREFIX, None]
    return delta.transpose(-1, -2).flatten(-2).double()


def examples(models, streams):
    z = histories(models, receipts_for(streams))
    truth = torch.tensor([[regime(r) for r in s] for s in streams])
    failed = torch.tensor([[not r["passed"] for r in s] for s in streams])
    rows = [r for s in streams for r in s if not r["passed"]]
    contexts = torch.tensor([[r["x"][m] for m in PREFIX] for r in rows])
    hits = torch.tensor([verify_outcomes(r) for r in rows])
    total = failed.numel()
    x = torch.zeros(total, len(PREFIX), 32)
    y = torch.zeros(total, len(PREFIX), 6)
    x[failed.flatten()] = contexts
    y[failed.flatten()] = increments(hits)
    return z.flatten(0, 1), truth.flatten(0, 1), horizons(truth).flatten(0, 1), failed.flatten(), x, y


class Joint(nn.Module):
    def __init__(self):
        super().__init__()
        self.observer = Head(6)
        self.action = Head(21)

    def beliefs(self, z):
        current, future = self.observer(z).chunk(2, -1)
        base = z[..., :3].log()
        now = (base+current).softmax(-1)
        later = (base+future).softmax(-1)
        return .8*now+.2*later, now, later

    def values(self, x, prior, detached=False):
        out = self.action(x)
        posterior = (prior.log()[:, None]+out[..., :3]).softmax(-1)
        experts = out[..., 3:].unflatten(-1, (3, 6))
        # The auxiliary posterior classification gradient is identical
        # between arms. Only the action return path can be disconnected.
        mixture = ((prior.detach().log()[:, None]+out[..., :3]).softmax(-1)
                   if detached else posterior)
        return (mixture[..., None]*experts).sum(-2), posterior, experts


def cross_entropy(p, target):
    return -(p.log()*target).sum(-1).mean()


def objective(model, batch, detached):
    z, truth, later, failed, x, y = batch
    prior, now, future = model.beliefs(z)
    tracking = cross_entropy(now, truth)+.5*cross_entropy(future, later)
    p = prior[failed]
    x, y, target = x[failed], y[failed], truth[failed, None]
    value, posterior, experts = model.values(x, p, detached)
    valid = (x[..., :3] == 0).repeat(1, 1, 2)
    # Supervise both the mixture and the individual regimes so the
    # experts cannot exchange roles arbitrarily between streams.
    errors = (value-y).square()
    conditional = ((experts-y[:, :, None]).square()*target[..., None]).sum(-2)
    action = (errors+.25*conditional)[valid].mean()
    return tracking+3*action+.15*cross_entropy(posterior, target)


def fit(training, valid, detached):
    torch.manual_seed(SEED)
    model = Joint()
    optimizer = torch.optim.AdamW(model.parameters(), lr=.004, weight_decay=.001)
    best, epoch_best, trace = float("inf"), 0, []
    for epoch in range(1, EPOCHS+1):
        for ids in torch.randperm(len(training[0])).split(BATCH):
            optimizer.zero_grad(set_to_none=True)
            objective(model, [x[ids] for x in training], detached).backward()
            nn.utils.clip_grad_norm_(model.parameters(), 1., error_if_nonfinite=True)
            optimizer.step()
        with torch.no_grad():
            loss = objective(model, valid, detached).item()
        trace.append(loss)
        if loss < best:
            state, best, epoch_best = deepcopy(model.state_dict()), loss, epoch
        if epoch-epoch_best >= PATIENCE:
            break
        if epoch % 5 == 0:
            print("detached" if detached else "joint", epoch, loss, flush=True)
    check(epoch_best > 0, "no finite validation score")
    model.load_state_dict(state)
    return model.eval(), dict(epoch=epoch_best, validation=best, scores=trace)


@torch.no_grad()
def export_pair(model, timing):
    z, _, _, failed, x, _ = timing
    prior, _, _ = model.beliefs(z[failed])
    value, _, _ = model.values(x[failed, :1], prior)
    score = value[:, 0, 2]+3*value[:, 0, 5]
    return dict(observer=export(model.observer), action=export(model.action), cutoffs=continuation(score.numpy()))


def train(exe, dest):
    setup()
    models, _, _, previous = load(True)
    audits = []

    def data(split):
        batches = []
        for seed, count in split.items():
            streams, audit = population(exe, seed, count)
            audits.append(audit)
            batches.append(examples(models, streams))
            print(audit, flush=True)
            del streams
        return tuple(torch.cat(group) for group in zip(*batches, strict=True))

    training, valid, timing = data(TRAIN), data(DEV), data(TIMING)
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-joint/1", domain="synthetic", dataset=digest,
                 source=previous["model"], balance=(REVERT/"balance.sha256").read_text().strip())
    fit_log = {}
    for key in ("joint", "detached"):
        net, run = fit(training, valid, key == "detached")
        model[key] = export_pair(net, timing)
        fit_log[key] = dict(**run, cutoffs=model[key]["cutoffs"])
        print(key, fit_log[key], flush=True)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(model=sha256(raw).hexdigest(), audit=audits, prices=PRICES, runs=fit_log, torch=str(torch.__version__),
                seed=SEED, batch=BATCH, epochs=EPOCHS, patience=PATIENCE,
                counts=[int(data[3].sum()) for data in (training, valid, timing)])
    dest.mkdir(exist_ok=False)
    (dest/"model.json").write_bytes(raw)
    (dest/"model.sha256").write_text(info["model"]+"\n")
    (dest/"fit.json").write_text(json.dumps(info, indent=2, sort_keys=True, allow_nan=False)+"\n")
    print(info["counts"], info["model"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    train(args.exe, args.dest)
