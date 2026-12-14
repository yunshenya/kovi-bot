"""Train an isolated T02 challenger. The v1 bundle, guards and rule trace stay frozen."""
import argparse
from copy import copy
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch
from torch.nn import functional as F

from data import HELD_OUT, check, generate
from heads import SEEDS, Batch, calibrate, fit, loss, output, primary, standardize
from metrics import BOOTSTRAP_SEED, calibration, paired_gain
from temporal import Attention, Recurrent, fit_sequence, sequential
from train import frequency

FRESH = 20261215
VARIANTS = {"attention": Attention, "self_only": lambda: Attention(history=False),
            "no_position": lambda: Attention(positions=False), "gru": Recurrent}
V1 = Path(__file__).resolve().parent / "v1"


def export(model, seed, temperature, study, scaling, cal, directory):
    layers = {}
    for key, param in model.named_parameters():
        layer, kind = key.split(".")
        layers.setdefault(layer, {})[kind] = param.detach().tolist()
    with torch.no_grad():
        y = output("T02", model(cal.x[:4].unsqueeze(0))[0], temperature)
    manifest = dict(format="yunxi-attention/1", domain="synthetic", schema=study.schema["schema"],
                    task="T02", seed=seed, dataset_sha256=study.audit["sha256"],
                    temperature=temperature, edges_ms=study.schema["edges_ms"],
                    features=study.schema["tasks"][0]["features"], layers=layers,
                    golden=dict(x=cal.raw[:4].tolist(), y=y.tolist()),
                    **{k: scaling[k] for k in ("mean", "scale", "max", "log1p")})
    raw = (json.dumps(manifest, separators=(",", ":"), allow_nan=False)+"\n").encode()
    digest = sha256(raw).hexdigest()
    (directory / "model.json").write_bytes(raw)
    (directory / "model.sha256").write_text(digest+"\n")
    return digest


def candidates(study, batches, directory, scaling):
    runs, models = {}, {}
    train, val, cal = (batches[s] for s in ("train", "validation", "calibration"))
    for name, factory in VARIANTS.items():
        records, nets = {}, {}
        for seed in SEEDS:
            nets[seed], records[seed] = fit_sequence(factory, train, val, seed)
            print(name, seed, records[seed], flush=True)
        winner = min(SEEDS, key=lambda s: records[s]["validation_nll"])
        for seed, net in nets.items():
            params = calibrate(lambda x: sequential(net, x), cal)
            records[seed]["temperature"] = params["temperature"]
        runs[name] = dict(selected=winner, seeds=records)
        models[name] = nets
        if name == "attention":
            digest = export(nets[winner], winner, records[winner]["temperature"],
                            study, scaling, cal, directory)
    return models, runs, digest


def simple_baselines(batches, study, scaling):
    """Frozen v1 MLP plus the original linear and scheduler-ablation recipes."""
    bundle = (V1 / "models.json").read_bytes()
    check(sha256(bundle).hexdigest() == (V1 / "models.sha256").read_text().strip(), "v1 digest")
    release = json.loads(bundle)
    check(release["dataset_sha256"] == study.audit["sha256"], "v1 training worlds changed")
    head = release["models"][0]
    check(all(np.allclose(head[k], value, atol=1e-12, rtol=1e-12) for k, value in scaling.items()),
          "v1 preprocessing changed")
    check(head["task"] == "T02" and head["features"] == study.schema["tasks"][0]["features"],
          "v1 input order changed")

    def frozen(x):
        z = x
        for i, layer in enumerate(head["layers"]):
            z = F.linear(z, torch.tensor(layer["weight"]), torch.tensor(layer["bias"]))
            if i != 2:
                z = z.relu()
        return z

    def without_wake(x):
        x = x.clone()
        x[:, [28, 29, 30, 60, 61, 62]] = 0.
        return x

    train, val, cal = (batches[s] for s in ("train", "validation", "calibration"))
    linear, _ = fit(train, val, SEEDS[0], linear=True)
    masked = [copy(b) for b in (train, val, cal)]
    for b in masked:
        b.x = without_wake(b.x)
    ablated, _ = fit(*masked[:2], SEEDS[0])
    return {"v1": (frozen, head["temperature"]),
            "linear": (linear, calibrate(linear, cal)["temperature"]),
            "no_wake": (lambda x: ablated(without_wake(x)), calibrate(ablated, masked[2])["temperature"])}


@torch.no_grad()
def evaluate(b, train, models, runs, baselines):
    visible, truth = b.observed.numpy(), b.truth.numpy()
    scores = {"rule": b.rule.numpy(), "frequency": frequency(train, b)}
    nll, seeds = {}, {}

    def predict(z, temp):
        p = output("T02", z, temp)
        return p, primary("T02", p).numpy(), float(loss(b, z, slice(None), temp))

    for name, (model, temp) in baselines.items():
        _, scores[name], nll[name] = predict(model(b.x), temp)
    for name, nets in models.items():
        seeds[name] = {}
        for seed, model in nets.items():
            temp = runs[name]["seeds"][seed]["temperature"]
            y, p, value = predict(sequential(model, b.x), temp)
            seeds[name][seed] = float(np.mean((p[visible] - truth[visible])**2))
            if seed == runs[name]["selected"]:
                scores[name], nll[name] = p, value
                if name == "attention":
                    reference = y.numpy()
    loss_rows = {k: (p - truth)**2 for k, p in scores.items()}
    brier = {k: float(v[visible].mean()) for k, v in loss_rows.items()}
    n = len(b.groups)
    draws = np.random.default_rng(BOOTSTRAP_SEED).integers(n, size=(1000, n))
    gains = paired_gain({k: -v for k, v in loss_rows.items()}, "attention",
                        [k for k in scores if k != "attention"], visible, draws)
    strongest = min(("rule", "frequency", "linear"), key=brier.get)
    checks = dict(improves_best_simple=gains[strongest]["ci95"][0] > 0,
                  relative_5pct=brier["attention"] <= .95*brier[strongest],
                  improves_v1=gains["v1"]["ci95"][0] > 0,
                  improves_self_only=gains["self_only"]["ci95"][0] > 0,
                  improves_gru=gains["gru"]["ci95"][0] > 0)
    stats = dict(groups=n, observed=int(visible.sum()), brier=brier, nll=nll,
                 seed_brier=seeds, brier_reduction=gains, checks=checks,
                 calibration={k: calibration(truth[visible], p[visible], True) for k, p in scores.items()})
    return stats, reference


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("agent", type=Path)
    parser.add_argument("directory", type=Path, help="new isolated output directory")
    args = parser.parse_args()
    torch.set_default_dtype(torch.float64)
    torch.set_num_threads(1)
    torch.use_deterministic_algorithms(True)
    directory = args.directory
    directory.mkdir(exist_ok=False)
    study = generate(args.agent)
    batches = {k: Batch("T02", groups) for k, groups in study.rows["T02"].items()}
    scaling = standardize(batches)
    baselines = simple_baselines(batches, study, scaling)
    models, runs, digest = candidates(study, batches, directory, scaling)
    # New worlds are generated after checkpoint selection and calibration.
    fresh = generate(args.agent, seed=FRESH)
    prior = {g for b in batches.values() for g in b.groups}
    for split in HELD_OUT:
        b = Batch("T02", fresh.rows["T02"][split])
        check(prior.isdisjoint(b.groups), "fresh worlds overlap an earlier split")
        batches["fresh_" + split] = b
    train = batches["train"]
    standardize({"train": train, **{"fresh_" + k: batches["fresh_" + k] for k in HELD_OUT}})
    report = dict(mode="synthetic shadow", blocks=study.audit["blocks"], training_seed=study.audit["seed"], fresh_seed=FRESH,
                  dataset_sha256=study.audit["sha256"], fresh_sha256=fresh.audit["sha256"],
                  model_sha256=digest, torch=str(torch.__version__), runs=runs, results={})
    arrays = {}
    for name in (*HELD_OUT, "fresh_test", "fresh_shift"):
        b = batches[name]
        stats, arrays[name] = evaluate(b, train, models, runs, baselines)
        arrays[name + "_groups"] = np.asarray(b.groups, dtype=np.uint64)
        report["results"][name] = stats
        print(name, stats["brier"], flush=True)
    report["passes_all"] = all(all(r["checks"].values()) for r in report["results"].values())
    np.savez_compressed(directory / "reference.npz", **arrays)
    (directory / "report.json").write_text(json.dumps(report, indent=2, sort_keys=True, allow_nan=False)+"\n")


if __name__ == "__main__":
    main()
