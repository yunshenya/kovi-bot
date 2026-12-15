"""Score the original four-step outcome and an independent, immediate retry."""
import argparse
from collections import Counter, defaultdict
from hashlib import sha256
import json
from pathlib import Path
import subprocess

import torch

from metrics import summarize
from replay import V1, check, load, verify_plans
from train import SEED, FRESH, FINAL, BLOCKS, REGULAR, TRANSFER, Head, inputs, training_data


@torch.no_grad()
def parity(rows, models):
    x = inputs(rows)
    count, error = 0, 0.
    for name, model in models.items():
        def run(field, width):
            net = Head(width)
            net.load_state_dict({f"{k}.{p}": torch.tensor(v) for k, layer in model[field].items()
                                 for p, v in layer.items()})
            return net(x)

        prob = (run("diagnosis", 4)/torch.tensor(model["temperature"])).sigmoid()
        direct = run("direct", 5)
        layer = model["policy"]
        values = torch.nn.functional.linear(prob, torch.tensor(layer["weight"]), torch.tensor(layer["bias"]))
        plans = rows if name == "model" else [r["retry_plan"] for r in rows]
        for k, expected in (("prob", prob), ("direct", direct), ("values", values)):
            rust = torch.tensor([p[k] for p in plans])
            delta = (rust-expected).abs().max().item()
            check(delta <= 1e-9, f"cross-runtime drift: {k}")
            error = max(error, delta)
            count += rust.numel()
    return dict(values=count, max_absolute_error=error)


def ambiguity(rows):
    groups = defaultdict(list)
    masked = 0
    for r in rows:
        groups[tuple(r["x"])].append(r)
        # A noise repair requiring removal of the overriding fault is distinct
        # from an accidental misreading that suffices on its own.
        noise = [m for m in r["minimal"] if m & 1]
        masked += bool(noise) and all(m & 2 for m in noise)
    collisions = [g for g in groups.values() if len({r["causes"] for r in g}) > 1]
    errors = sum(len(g)-max(Counter(r["causes"] for r in g).values()) for g in collisions)
    return dict(identical_input_groups=len(collisions), affected=sum(map(len, collisions)),
                minimum_mask_errors=errors, noise_requires_sensor_repair=masked,
                example=[dict(world=r["world"], minimal=r["minimal"]) for r in collisions[0][:5]]
                if collisions else [])


def describe(rows, retry):
    report = summarize(rows, retry=retry)
    # All arms share two diagnostic rereads. Account separately for a baseline
    # that would never request either reading, including the fixed best arm.
    overhead = .16 if retry else .04
    failed = report["failed"]
    report["failure_net_after_sampling"] = failed["policies"]["learned"]["net"] - overhead
    report["after_sampling_minus_no_sampling"] = {}
    for comparator in ("keep", "constant"):
        choice = "retry_plan" if retry else None
        check(all((r[choice] if choice else r)["policies"][comparator] != 1 for r in rows),
              "control also needed diagnostic repeats")
        dif = failed["paired"][comparator]["net"]
        report["after_sampling_minus_no_sampling"][comparator] = dict(
            delta=dif["delta"]-overhead, ci95=[b-overhead for b in dif["ci95"]])
    incidents = [r for r in rows if not r["passed"]]
    plans = [r["retry_plan"] if retry else r for r in incidents]
    report["changed_choice"] = {name: sum(p["policies"]["learned"] != p["policies"][name]
                                         for p in plans) for name in plans[0]["policies"] if name != "learned"}
    report["examples"] = {}
    for title, key in [("improved", "improvement_examples"), ("harmed", "harm_examples")]:
        ids = failed["paired"]["keep"][key]
        if ids:
            r = next(r for r in incidents if r["world"] == ids[0])
            plan, branches = (r["retry_plan"], r["retry"]) if retry else (r, r["branches"])
            arm = plan["policies"]["learned"]
            report["examples"][title] = dict(world=r["world"], family=r["family"], causes=r["causes"],
                minimal=r["minimal"], prediction=r["prediction"], prob=r["prob"], choice=arm,
                corrected=branches[arm], baseline=branches[0], initial=r["initial"], target=r["target"],
                wiring=r["wiring"], targets=r["targets"])
    return report


def evaluate(exe, seed, models):
    raw = subprocess.check_output([exe, "diagnose-test", str(seed), str(BLOCKS)])
    parts, seen = {"test": [], "shift": []}, set()
    for line in raw.splitlines():
        r = json.loads(line)
        w, split = r["world"], r["split"]
        k = w & 0xffffffff
        check(w not in seen and w >> 32 == seed and k < BLOCKS*23 and k % 23 >= 17
              and split == ("test" if k % 23 < 20 else "shift"), "leaking or duplicated world")
        seen.add(w)
        parts[split].append(r)
    output = {}
    for split, rows in parts.items():
        check(len(rows) == 3*BLOCKS and {r["family"] for r in rows}
              == (TRANSFER if split == "shift" else REGULAR), "incomplete split")
        verify_plans(rows, models)
        retry, horizon = describe(rows, True), describe(rows, False)
        diagnosis = horizon.pop("diagnosis")
        check(diagnosis == retry.pop("diagnosis"), "different diagnoses")
        diagnosis["ambiguity"] = ambiguity([r for r in rows if not r["passed"]])
        output[split] = dict(diagnosis=diagnosis, follow_up=horizon, retry=retry, parity=parity(rows, models))
    return dict(sha256=sha256(raw).hexdigest(), splits=output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("weights", type=Path, nargs="?", default=V1)
    args = parser.parse_args()
    torch.set_default_dtype(torch.float64)
    torch.set_num_threads(1)
    _, audit = training_data(args.executable)
    models = {k: load(args.weights, k) for k in ("model", "retry")}
    check(all(data["dataset"] == audit["sha256"] and data == load(V1, k) for k, data in models.items()),
          "fitted model or simulator changed")
    report = dict(dataset=audit["sha256"], confirmation_seed=FINAL,
                  populations={s: evaluate(args.executable, s, models) for s in (SEED, FRESH, FINAL)})
    print(json.dumps(report, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
