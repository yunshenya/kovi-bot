"""Train an independent chooser only where two frozen predictions disagree."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch
from torch.nn import functional as F

from audit import check
from pivot_data import DEV, REVIEW, TRAIN, population
from pivot_filter import MARGINS, choose_margin
from pivot_observer import features, forecast
from pivot_replay import load
from revise_train import frozen, receipts_for
from train import export, fit, setup


def aligned(x, candidate):
    # Role order makes the meaning of a positive gain invariant to labels.
    a = x[..., :3].argmax(-1)
    b = candidate.argmax(-1)
    b = torch.where(a == b, (a+1) % 3, b)
    order = torch.stack((a, b, 3-a-b), -1)
    z = x.clone()
    z[..., 3:6] = candidate
    for j in (0, 3, 6, 9, 17, 20, 23, 26, 29):
        z[..., j:j+3] = z[..., j:j+3].gather(-1, order)
    return z


def disagreements(x, candidate, truth):
    old = x[..., :3].argmax(-1)
    new = candidate.argmax(-1)
    different = old != new
    gain = (new == truth).double()-(old == truth).double()
    return aligned(x, candidate)[different], gain[different][:, None]


def pools(views):
    for cut in (slice(TRAIN), slice(TRAIN, DEV), slice(DEV, None)):
        chunks = [disagreements(x[cut], p[cut], y[cut]) for x, p, y in views]
        yield tuple(torch.cat(block) for block in zip(*chunks, strict=True))


def loss(net, x, target):
    return F.mse_loss(net(x), target)


def calibrate(values, gain):
    check(values.shape == gain.shape and len(values) > 0, "invalid disagreement calibration")
    grid = []
    for margin in MARGINS:
        chosen = values >= margin
        grid.append(dict(threshold=margin, accepted=int(chosen.sum()), gain=int(gain[chosen].sum())))
    return grid


@torch.no_grad()
def views_for(parents, pivot, streams):
    net = frozen(pivot["net"], 4)
    obs = receipts_for(streams)
    truth = np.array([[r["from_id"] if r["mix"] < .5 else r["to_id"] for r in s] for s in streams])
    views = []
    for idx in (slice(None), np.arange(180) % 4 != 3):
        x = features(parents, obs[:, idx])
        logits = forecast(x, net(x), pivot["threshold"])
        views.append((x, (logits/pivot["temperature"]).softmax(-1), torch.from_numpy(truth[:, idx])))
    return views


def train(exe, dest):
    setup()
    _, _, *parents, pivot, logs = load()
    streams, audits = [], []
    for seed, count in REVIEW.items():
        batch, audit = population(exe, seed, count)
        streams.extend(batch)
        audits.append(audit)
    training, valid, held = pools(views_for(parents, pivot, streams))
    net, run = fit(training, valid, 59, width=1, objective=loss)
    with torch.no_grad():
        grid = calibrate(net(held[0]), held[1])
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-pivot-review/1", domain="synthetic", dataset=digest, source=logs[-1]["model"],
                 net=export(net), threshold=choose_margin(grid))
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(model=sha256(raw).hexdigest(), audit=audits, run=run, torch=str(torch.__version__),
                splits=[TRAIN, DEV-TRAIN, len(streams)-DEV], grid=grid,
                disagreements=[len(data) for data, _ in (training, valid, held)])
    dest.mkdir(exist_ok=False)
    (dest/"review.json").write_bytes(raw)
    (dest/"review.sha256").write_text(info["model"]+"\n")
    (dest/"review_fit.json").write_text(json.dumps(info, indent=2, sort_keys=True, allow_nan=False)+"\n")
    print(run, info["disagreements"], grid, model["threshold"], info["model"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    train(args.exe, args.dest)
