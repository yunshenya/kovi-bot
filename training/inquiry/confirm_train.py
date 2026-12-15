"""Calibrate how many consecutive weak recall gates justify discarding an archive."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch

from audit import check
from drift_replay import weights
from return_data import FIT, ROOT, population, regime
from return_train import encoded, gate_input
from train import Head, setup

SEED, STREAMS = 30127, 256
PATIENCE = range(2, 13)
THRESHOLD = .45


def restore(layer, inputs, width):
    net = Head(width, inputs=inputs, hidden=24)
    net.load_state_dict({f"{name}.{key}": torch.tensor(value)
                         for name, params in layer.items() for key, value in params.items()})
    return net.eval()


def confirm(w):
    """One column per patience. A strong gate always resets an unconfirmed streak."""
    low = w < THRESHOLD
    tick = torch.arange(1, len(w)+1)[:, None]
    last_strong = torch.where(low, 0, tick).cummax(0).values
    longest = (tick-last_strong).cummax(0).values
    active = longest < torch.tensor(list(PATIENCE))
    return torch.where(active & ~low, w, 0.), active[-1]


@torch.no_grad()
def calibrate(streams, fresh, gate):
    errors, endings = [], []
    for rows, x, p, old in encoded(streams, fresh):
        if old is None:
            continue
        w = gate(gate_input(x, p, old)).sigmoid()
        alpha, live = confirm(w)
        a = alpha.unsqueeze(-1)
        prior = (1-a)*p[:, None]+a*old
        target = torch.tensor([regime(r) for r in rows])
        errors.append((prior-target[:, None]).square().sum(-1))
        valid = old.argmax() == rows[-1]["to_id"]
        endings.append(live != valid)
    check(errors, "missing return visits")
    # Brier uses every device. Archive validity gets one vote per completed visit.
    brier = torch.cat(errors).mean(0)
    wrong = torch.stack(endings).double().mean(0)
    loss = brier+.10*wrong
    grid = {n: dict(brier=b, wrong=e, loss=v) for n, b, e, v in
            zip(PATIENCE, brier.tolist(), wrong.tolist(), loss.tolist(), strict=True)}
    return min(grid, key=lambda n: (grid[n]["loss"], n)), grid


def fit(exe, dest):
    source, meta = weights(ROOT, FIT)
    observer = source["observer"]
    check(observer["drop"] == THRESHOLD, "source discard threshold changed")
    streams, audit = population(exe, SEED, STREAMS)
    patience, grid = calibrate(streams, restore(observer["fresh"], 13, 3), restore(observer["gate"], 19, 1))
    config = dict(format="yunxi-confirm/1", model=meta["model"], dataset=audit["sha256"], patience=patience)
    raw = (json.dumps(config, separators=(",", ":"), allow_nan=False)+"\n").encode()
    digest = sha256(raw).hexdigest()
    report = dict(audit=audit, grid=grid, source=meta["model"], model=digest)
    dest.mkdir(exist_ok=False)
    (dest/"confirm.json").write_bytes(raw)
    (dest/"confirm.sha256").write_text(digest+"\n")
    (dest/"confirm_fit.json").write_text(json.dumps(report, sort_keys=True, indent=2, allow_nan=False)+"\n")
    return config


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    print(fit(args.exe, args.dest), flush=True)
