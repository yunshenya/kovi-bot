"""Rebuild the experiment, compare frozen PyTorch and Rust, then score paired decisions."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import numpy as np
import torch

from data import BLOCKS, FRESH, SEED, check, generate
from metrics import summarize
from model import Recall, inputs
from replay import Replay

V1 = Path(__file__).resolve().parent / "v1"


def load(prefix, dataset, seed, expected=None):
    raw = prefix.with_suffix(".json").read_bytes()
    digest = sha256(raw).hexdigest()
    check(digest == prefix.with_suffix(".sha256").read_text().strip()
          and (expected is None or digest == expected), "different weights")
    data = json.loads(raw)
    check(data["dataset_sha256"] == dataset and data["seed"] == seed
          and data["domain"] == "synthetic" and data["format"] == "yunxi-recall/1",
          "incompatible weights")
    state = {f"{stage}.{layer}.{kind}": torch.tensor(value)
             for stage in ("state", "episode", "link")
             for layer, params in data[stage].items() for kind, value in params.items()}
    model = Recall()
    model.load_state_dict(state)
    return model.eval()


def proposals(worlds, probs):
    # Reconstruct the abstention gate independently of the Rust policy.
    state, relay, action = [v.argmax(1).numpy() for v in probs]
    e, l = worlds.raw[:, 8:56], worlds.raw[:, 56:]
    has_episode = ((e[:, :, 0] == state[:, None]) & (e[:, :, 1] == worlds.task[:, None])
                   & (e[:, :, 2] == relay[:, None])).any(1)
    has_link = ((l[:, :, 1] == relay[:, None]) & (l[:, :, 2] == action[:, None])).any(1)
    return np.where(has_episode & has_link, action, -1)


@torch.no_grad()
def compare(models, selected, worlds, rows):
    x = inputs(worlds)
    runs = {}
    count, error = 0, 0.
    for key, model in models.items():
        predictions, attention = model(*x)
        choices = proposals(worlds, predictions)
        answer = worlds.labels[:, 2]
        runs[key] = dict(completion=float((choices == answer).mean()), coverage=float((choices >= 0).mean()),
                         raw_accuracy=float((predictions[2].argmax(1).numpy() == answer).mean()))
        if key in (selected, "initial"):
            policy = "full" if key == selected else "untrained"
            rust = [r["decisions"][policy]["action"] for r in rows]
            check(np.array_equal(choices, [-1 if v is None else v for v in rust]), "different actions")
        if key == selected:
            fields = ("state", "relay", "action", "state_weights", "episode_weights", "link_weights")
            for name, values in zip(fields, (*predictions, *attention), strict=True):
                rust = np.asarray([r[name] for r in rows])
                check(rust.shape == tuple(values.shape), "incomplete trace")
                difference = float(np.abs(rust-values.numpy()).max())
                check(difference <= 1e-7, f"Rust/PyTorch drift in {name}")
                error = max(error, difference)
                count += rust.size
    return dict(values=count, max_absolute_error=error, runs=runs)


def example(rows, a, b):
    r = next((r for r in rows if r["decisions"][a]["passed"] and not r["decisions"][b]["passed"]), None)
    if r is None:
        return None
    return dict(world=r["world"], family=r["family"], labels=r["labels"], evidence=r["evidence"],
                predictions={k: int(np.argmax(r[k])) for k in ("state", "relay", "action")},
                actions={k: r["decisions"][k]["action"] for k in ("first", "two", "full", "rule")})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("examples", type=Path)
    parser.add_argument("fit", type=Path, help="fresh training directory with all three runs")
    args = parser.parse_args()
    torch.set_default_dtype(torch.float64)
    torch.set_num_threads(1)
    meta = json.loads((args.fit / "fit.json").read_bytes())
    generator = args.examples / "recall_data"
    fit, audit = generate(generator, "fit", SEED)
    check(audit == meta["audit"], "changed fitting worlds")
    seen = {i for batch in fit.values() for i in batch.ids}
    del fit
    selected = str(meta["selected"])
    check(selected == min(meta["runs"], key=lambda k: meta["runs"][k]["validation_loss"]),
          "selection was not by validation loss")
    for name in ("initial", "model"):
        check(sha256((V1 / (name+".json")).read_bytes()).hexdigest() == meta[name],
              "fitted weights differ from embedded experiment")
    models = {k: load(args.fit / ("run_"+k), audit["sha256"], int(k),
                      meta["model"] if k == selected else None) for k in meta["runs"]}
    models["initial"] = load(args.fit / "initial", audit["sha256"], int(selected), meta["initial"])
    results = {}
    populations = {}
    for seed in (SEED, FRESH):
        replay = Replay(args.examples, seed, BLOCKS)
        batches, populations[seed] = generate(generator, "test", seed, verifier=replay)
        paired = replay.finish()
        for split, batch in batches.items():
            check(seen.isdisjoint(batch.ids), "data leakage")
            seen.update(batch.ids)
            rows = paired[split]
            score = summarize(rows)
            score["parity"] = compare(models, selected, batch, rows)
            score["additional_evidence_success"] = example(rows, "full", "first")
            score["rule_wins"] = example(rows, "rule", "full")
            results[f"{seed}_{split}"] = score
    comparisons = {k: all(r["paired"][k]["ci95"][0] > 0 for r in results.values())
                   for k in ("first", "two", "short", "shuffled", "wrong_episode", "wrong_link",
                             "no_state", "latest", "rule", "untrained")}
    report = dict(selected=int(selected), model=meta["model"], dataset=audit["sha256"],
                  populations=populations, results=results, lower_bound_positive_in_all=comparisons)
    print(json.dumps(report, indent=2, sort_keys=True, allow_nan=False))


if __name__ == "__main__":
    main()
