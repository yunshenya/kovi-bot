"""Fit the signed value of retaining a tentative regime after each fresh receipt."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch

from audit import PRICES, check
from drift_replay import joined
from pivot_observer import features, opening
from pivot_replay import load
from pivot_review import loss, views_for
from revert_data import BLOCK, DEV, RECEIPTS, TIMING, TRAIN, population
import revert_filter as rf
from revise_train import frozen, receipts_for
from train import export, fit, setup


def windows(x, candidate, y):
    """All hypothetical starts. Do not truncate the last three starts or wrap into another stream."""
    base, proposal = x[..., :3].argmax(-1), candidate.argmax(-1)
    stream, tick = torch.where(base != proposal)
    a, b = base[stream, tick], proposal[stream, tick]
    order = torch.stack((a, b, 3-a-b), -1)
    time = tick[:, None]+torch.arange(4)
    valid = time < x.size(1)
    ids = (stream[:, None], time.clamp_max(x.size(1)-1))
    z = x[ids]
    z[..., 3:6] = candidate[ids]
    z[..., 15] = torch.arange(4)/3
    for j in rf.GROUPS:
        z[..., j:j+3] = z[..., j:j+3].gather(-1, order[:, None].expand(-1, 4, -1))
    current = base[ids]
    labels = y[ids]
    delta = (labels == b[:, None]).long()-(labels == current).long()
    return dict(x=z, delta=delta, valid=valid, stream=stream, tick=tick,
                mode=z[:, 0, 12:15].argmax(-1), same=current == b[:, None], early=opening(y)[ids])


def partition(views, start, stop):
    return [windows(x[start:stop], p[start:stop], y[start:stop]) for x, p, y in views]


def examples(parts):
    rows = torch.cat([w["x"][w["valid"]] for w in parts])
    target = torch.cat([w["delta"][w["valid"]] for w in parts])
    return rows, target.double()[:, None]


@torch.no_grad()
def proposals(net, parts):
    for w in parts:
        scores = net(w["x"]).squeeze(-1).tolist()
        for i, gains in enumerate(scores):
            n = int(w["valid"][i].sum())
            outcomes = list(zip(gains[:n], w["same"][i].tolist()[:n],
                                w["delta"][i].tolist()[:n], w["early"][i].tolist()[:n], strict=True))
            yield int(w["stream"][i]), int(w["tick"][i]), int(w["mode"][i]), outcomes
        yield None  # a new view starts with no pending trial


def simulate(events, keep, limits):
    previous = None
    opens = undone = net = weighted = 0
    for event in events:
        if event is None:
            previous = None
            continue
        stream, tick, mode, results = event
        if previous is not None and previous[0] == stream and tick < previous[1]+4:
            continue
        if results[0][0] < limits[mode]:
            continue
        previous = stream, tick
        opens += 1
        for age, (gain, same, delta, early) in enumerate(results):
            if age and not same and gain < keep:
                undone += 1
                break
            net += delta
            weighted += (1+early)*delta
    return dict(opens=opens, undone=undone, net=net, weighted=weighted)


def continuation(bids):
    # With one opportunity remaining, take it. At each earlier decision
    # compare today's score with the empirical value of one more draw.
    check(bids.ndim == 1 and len(bids) and np.isfinite(bids).all(), "invalid timing sample")
    values = [float(bids.mean())]
    for _ in range(BLOCK-2):
        values.append(float(np.maximum(bids, values[-1]).mean()))
    return values


@torch.no_grad()
def timing(streams, parents, policy):
    x = features(parents, receipts_for(streams))
    p = x[..., :3]
    h = torch.cat((p, x[..., 12:15], x[..., 16:17], 1-p.square().sum(-1, keepdim=True)), -1)
    rows = [(i, j, r["x"][0]) for i, s in enumerate(streams) for j, r in enumerate(s) if not r["passed"]]
    ids, ticks, obs = zip(*rows, strict=True)
    samples = torch.cat((torch.tensor(obs), h[list(ids), list(ticks)]), -1)
    heads = [frozen(joined(head), 9, inputs=40)(samples) for head in policy["heads"]]
    mean = torch.stack(heads).mean(0)
    return continuation((mean[:, 2]+.5*mean[:, 5]).numpy())


def train(exe, dest):
    setup()
    _, _, *parents, pivot, logs = load()
    streams, audits = [], []
    for seed, count in RECEIPTS.items():
        batch, audit = population(exe, seed, count)
        streams.extend(batch)
        audits.append(audit)
        print(audit, flush=True)
    views = views_for(parents, pivot, streams)
    training, validation = (examples(partition(views, *cut)) for cut in ((0, TRAIN), (TRAIN, DEV)))
    net, run = fit(training, validation, 61, width=1, objective=loss)
    events = list(proposals(net, partition(views, DEV, None)))
    grid = rf.sweep(lambda keep, limits: simulate(events, keep, limits))
    best = max(grid, key=rf.quality)
    plain = rf.sweep(lambda keep, limits: simulate(events, keep, limits), rf.equal_quality)
    alternative = max(plain, key=rf.equal_quality)
    print(alternative, flush=True)
    print(run, best, flush=True)
    (seed, count), = TIMING.items()
    priced, audit = population(exe, seed, count)
    audits.append(audit)
    cutoffs = timing(priced, parents, pivot["policy"])
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-revert/1", domain="synthetic", dataset=digest, source=logs[-1]["model"],
                 net=export(net), open=best["open"], keep=best["keep"], cutoffs=cutoffs)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(model=sha256(raw).hexdigest(), audit=audits, prices=PRICES, run=run, torch=str(torch.__version__),
                splits=[TRAIN, DEV-TRAIN, len(streams)-DEV], cutoffs=cutoffs, grid=grid,
                samples=[len(training[0]), len(validation[0])],
                modes=[sum(e is not None and e[2] == m for e in events) for m in range(3)])
    dest.mkdir(exist_ok=False)
    (dest/"model.json").write_bytes(raw)
    (dest/"model.sha256").write_text(info["model"]+"\n")
    (dest/"fit.json").write_text(json.dumps(info, indent=2, sort_keys=True, allow_nan=False)+"\n")
    plan = dict(source=info["model"], open=alternative["open"], keep=alternative["keep"])
    raw = (json.dumps(plan, separators=(",", ":"), allow_nan=False)+"\n").encode()
    (dest/"balance.json").write_bytes(raw)
    (dest/"balance.sha256").write_text(sha256(raw).hexdigest()+"\n")
    (dest/"balance_fit.json").write_text(json.dumps(plain, indent=2, sort_keys=True)+"\n")
    print(info["samples"], info["modes"], cutoffs, info["model"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    train(args.exe, args.dest)
