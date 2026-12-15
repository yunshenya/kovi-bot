"""Identify minimal repairs, then fit the response policy using only cause indicators."""
import argparse
from collections import Counter
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import subprocess

import torch
from torch import nn
from torch.nn import functional as F
from audit import verify_source

SEED, FRESH, FINAL, BLOCKS = 508, 8849, 43219, 1000
RUNS = (17, 43, 97)
REGULAR = {"normal", "jam", "swap", "both"}
TRANSFER = {"intermittent", "cycle", "combined"}


def check(ok, message):
    if not ok:
        raise ValueError(message)


class Head(nn.Module):
    def __init__(self, width):
        super().__init__()
        self.hidden = nn.Linear(20, 32)
        self.output = nn.Linear(32, width)

    def forward(self, x):
        return self.output(self.hidden(x).tanh())


def labels(rows):
    return torch.tensor([[float(bool(r["causes"] & (1 << j))) for j in range(4)] for r in rows])


def inputs(rows):
    x = torch.tensor([r["x"] for r in rows])
    check(x.shape == (len(rows), 20) and ((0 <= x) & (x <= 1 + 1e-10)).all(), "bad evidence")
    return x


def training_data(executable, retry=False):
    raw = subprocess.check_output([executable, "diagnose-fit", str(SEED), str(BLOCKS)])
    parts = {"train": [], "validation": [], "calibration": []}
    seen = set()
    for line in raw.splitlines():
        row = json.loads(line)
        verify_source(row)
        w = row["world"]
        k = w & 0xffffffff
        split = "train" if k % 23 < 12 else "validation" if k % 23 < 15 else "calibration"
        check(w not in seen and w >> 32 == SEED and k < BLOCKS*23 and k % 23 < 17
              and split == row["split"] and row["family"] in REGULAR, "contaminated fit")
        seen.add(w)
        check(row["passed"] == (row["causes"] == 0) and row["causes"] in range(16), "invalid cause")
        if not row["passed"]:
            parts[split].append(row)
    check(len(seen) == BLOCKS*17, "incomplete training population")
    batches = {}
    audit = dict(sha256=sha256(raw).hexdigest(), seed=SEED, blocks=BLOCKS, worlds=len(seen), failed={})
    for key, rows in parts.items():
        audit["failed"][key] = dict(worlds=len(rows), masks=dict(Counter(r["causes"] for r in rows)))
        field, steps = ("retry", 1) if retry else ("branches", 4)
        returns = torch.tensor([[(b["hits"] - b["cost"]/100)/steps for b in r[field]] for r in rows])
        batches[key] = inputs(rows), labels(rows), returns
    return batches, audit


def fit(train, validation, seed, diagnostic):
    torch.manual_seed(seed)
    net = Head(4 if diagnostic else 5)
    objective = F.binary_cross_entropy_with_logits if diagnostic else F.mse_loss
    x, causes, scores = train
    vx, vcauses, vscores = validation
    y, vy = (causes, vcauses) if diagnostic else (scores, vscores)
    opt = torch.optim.AdamW(net.parameters(), lr=.005, weight_decay=.001)
    best = float("inf")
    for epoch in range(1, 61):
        for i in torch.randperm(len(y)).split(128):
            opt.zero_grad(set_to_none=True)
            loss = objective(net(x[i]), y[i])
            loss.backward()
            torch.nn.utils.clip_grad_norm_(net.parameters(), 1., error_if_nonfinite=True)
            opt.step()
        with torch.no_grad():
            score = objective(net(vx), vy).item()
        if score < best:
            best, chosen, state = score, epoch, deepcopy(net.state_dict())
        if epoch-chosen >= 8:
            break
    net.load_state_dict(state)
    return net.eval(), dict(seed=seed, validation=best, best_epoch=chosen, epochs=epoch)


@torch.no_grad()
def calibrate(net, calibration):
    x, labels, _ = calibration
    grid = torch.arange(10, 61)/20
    prob = (net(x)[None, :, :]/grid[:, None, None]).sigmoid()
    brier = (prob-labels).square().mean(1)
    temperature = grid[brier.argmin(0)]
    thresholds = torch.arange(1, 20)/20
    predicted = (net(x)/temperature).sigmoid() >= thresholds[:, None, None]
    f1 = 2*(predicted*labels).sum(1)/(predicted.sum(1)+labels.sum(0)).clamp_min(1)
    return temperature.tolist(), thresholds[f1.argmax(0)].tolist()


def policy(train):
    # Fit using only the four binary counterfactual labels. At runtime
    # marginal probabilities give the expectation of this additive model.
    _, y, score = train
    design = torch.cat((y, torch.ones(len(y), 1)), 1)
    ridge = torch.diag(torch.tensor([1., 1., 1., 1., 0.]))
    coef = torch.linalg.solve(design.T @ design + ridge, design.T @ score)
    return dict(weight=coef[:4].T.tolist(), bias=coef[4].tolist()), int(score.mean(0).argmax())


def export(net):
    return {k: dict(weight=v.weight.detach().tolist(), bias=v.bias.detach().tolist())
            for k, v in net.named_children()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("out", type=Path)
    a = parser.parse_args()
    torch.set_num_threads(1)
    torch.set_default_dtype(torch.float64)
    torch.use_deterministic_algorithms(True)
    a.out.mkdir(exist_ok=False)
    for name in ("model", "retry"):
        parts, audit = training_data(a.executable, retry=name == "retry")
        save(parts, audit, a.out, name)


def save(parts, audit, directory, prefix):
    selected, networks, runs = {}, {}, {}
    for name in ("diagnosis", "direct"):
        fits = [fit(parts["train"], parts["validation"], seed, name == "diagnosis") for seed in RUNS]
        networks[name], selected[name] = min(fits, key=lambda item: item[1]["validation"])
        runs[name] = [s for _, s in fits]
        print(name, runs[name], flush=True)
    temperature, thresholds = calibrate(networks["diagnosis"], parts["calibration"])
    values, constant = policy(parts["train"])
    data = dict(format="yunxi-diagnosis/1", domain="synthetic", dataset=audit["sha256"],
                seed=selected["diagnosis"]["seed"], temperature=temperature, thresholds=thresholds,
                constant=constant, policy=values, **{k: export(v) for k, v in networks.items()})
    raw = (json.dumps(data, separators=(",", ":"), allow_nan=False)+"\n").encode()
    fingerprint = sha256(raw).hexdigest()
    meta = dict(audit=audit, model=fingerprint, temperature=temperature, thresholds=thresholds,
                runs=runs, selected=selected, torch=str(torch.__version__), batch_size=128, clip=1.,
                lr=.005, weight_decay=.001, optimizer="AdamW", max_epochs=60, patience=8,
                parameters={k: sum(p.numel() for p in m.parameters()) for k, m in networks.items()})
    (directory/(prefix+".json")).write_bytes(raw)
    (directory/(prefix+".sha256")).write_text(fingerprint+"\n")
    log = "fit.json" if prefix == "model" else "retry_fit.json"
    (directory/log).write_text(json.dumps(meta, indent=2, sort_keys=True)+"\n")


if __name__ == "__main__":
    main()
