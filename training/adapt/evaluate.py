"""Score two held-out populations and verify both neural decision streams."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import subprocess

import torch

from metrics import summarize
from model import State, features
from replay import verify
from train import SEED, FRESH, BLOCKS, REGULAR, SHIFT, check, read

FROZEN = Path(__file__).parent/"v1"


def load(directory):
    meta = json.loads((directory/"fit.json").read_bytes())
    raw = (directory/"model.json").read_bytes()
    check(raw == (FROZEN/"model.json").read_bytes()
          and sha256(raw).hexdigest() == meta["model"] == (directory/"model.sha256").read_text().strip(),
          "weights differ from embedded model")
    data = json.loads(raw)
    winner = min(meta["runs"].values(), key=lambda r: r["validation_nll"])["seed"]
    check(winner == data["seed"] == meta["selected"] and data["dataset"] == meta["audit"]["sha256"]
          and data["temperature"] == meta["temperature"], "model provenance mismatch")
    model = State()
    model.load_state_dict({f"{name}.{part}": torch.tensor(value)
                           for name, _ in model.named_children()
                           for part, value in data[name].items()})
    return model.eval(), meta


@torch.no_grad()
def parity(model, temperature, rows, tracking):
    count, error = 0, 0.
    for batch, field in ((rows, "adaptive"), (tracking, "tracker")):
        x = features(batch)
        probs = torch.where(x[-1].any(1, keepdim=True), (model(*x)/temperature).softmax(-1), x[0])
        if field == "adaptive":
            expected = [step["state"] for r in rows for step in r["policies"][field]]
        else:
            expected = [p for r in rows for p in r["tracking_state"]]
        delta = float((probs - torch.tensor(expected)).abs().max())
        check(delta < 1e-8, f"Rust and PyTorch differ in {field}")
        error = max(error, delta)
        count += probs.numel()
    return dict(values=count, max_absolute_error=error)


def example(rows, corrected):
    # Take the first qualifying step. Keep the full denominator in the report.
    for r in rows:
        for i, step in enumerate(r["policies"]["adaptive"]):
            before = r["maps"][i][step["initial"]] == r["targets"][i]
            if step["passed"] == corrected and before != corrected:
                return dict(world=r["world"], family=r["family"], step=i, target=r["targets"][i],
                            wiring=r["maps"][i], decision=step, observation=r["history"][i])
    return None


def evaluate(executable, model, meta, seed):
    groups = {"test": [], "shift": []}
    replay = {"test": [], "shift": []}
    seen = set()
    digest = sha256()
    with subprocess.Popen([executable, "test", str(seed), str(BLOCKS)], stdout=subprocess.PIPE) as child:
        try:
            for line in child.stdout:
                digest.update(line)
                r = json.loads(line)
                world, split = r["world"], r["split"]
                k = world & 0xffffffff
                check(world not in seen and world >> 32 == seed and k < BLOCKS*23 and k % 23 >= 17
                      and split == ("test" if k % 23 < 20 else "shift")
                      and r["seed"] == meta["selected"], "contaminated test trajectory")
                seen.add(world)
                tracking_prior = verify(r)
                replay[split].append(dict(prior=tracking_prior, history=r["tracking_history"]))
                groups[split].append(r)
        finally:
            child.stdout.close()
    check(child.returncode == 0, "experiment aborted")
    scores = {}
    for split, rows in groups.items():
        families = {r["family"] for r in rows}
        check(families == (SHIFT if split == "shift" else REGULAR) and len(rows) == BLOCKS*3,
              "changed or incomplete population")
        score = summarize(rows)
        score["parity"] = parity(model, meta["temperature"], rows, replay[split])
        score["correction"] = example(rows, True)
        score["spoiled"] = example(rows, False)
        for family in families:
            weights = torch.tensor([r["trust"] for r in rows if r["family"] == family])
            score["families"][family]["mean_final_trust"] = weights[:, -1].mean().item()
        scores[split] = score
    return dict(sha256=digest.hexdigest(), splits=scores)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("executable", type=Path)
    p.add_argument("directory", type=Path, nargs="?", default=FROZEN)
    a = p.parse_args()
    torch.set_default_dtype(torch.float64)
    torch.set_num_threads(1)
    model, meta = load(a.directory)
    _, audit = read(a.executable)
    check(audit == meta["audit"], "changed training data")
    results = {seed: evaluate(a.executable, model, meta, seed) for seed in (SEED, FRESH)}
    report = dict(model=meta["model"], data=audit["sha256"], selected=meta["selected"],
                  follow_up_seed=FRESH, populations=results)
    print(json.dumps(report, indent=2, sort_keys=True, allow_nan=False))


if __name__ == "__main__":
    main()
