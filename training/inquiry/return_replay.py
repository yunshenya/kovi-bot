"""Independently replay visits, memory decisions and purchases without PyTorch."""
from hashlib import sha256
import json
import math
from pathlib import Path
import sys

from audit import check
from drift_data import start, symbol, update
from drift_replay import check_adaptive, joined, verify_runs, weights
from replay import forward
from return_data import FIT, ROOT, context, inputs, population, visits

VARIANTS = ("selected", "fresh", "fixed", "soft")


def predict(memory, x):
    logits = forward(memory["fresh"], x)
    p = [math.exp(v-max(logits)) for v in logits]
    return [v/sum(p) for v in p]


def compare(observed, expected):
    check(observed.keys() == expected.keys(), "unexpected state fields")
    error = 0.
    for key, wanted in expected.items():
        actual = observed[key]
        if wanted is None or type(wanted) is bool:
            check(actual is wanted, f"wrong {key}")
        elif isinstance(wanted, list):
            check(isinstance(actual, list) and len(actual) == len(wanted)
                  and all(type(v) in (int, float) and math.isfinite(v) for v in actual), f"wrong {key}")
            error = max(error, *(abs(a-b) for a, b in zip(actual, wanted, strict=True)))
        else:
            check(type(actual) in (int, float) and math.isfinite(actual), f"wrong {key}")
            error = max(error, abs(actual-wanted))
    check(error < 1e-9, "wrong chronological estimate")
    return error


def confirmation(source):
    raw = (ROOT/"confirm.json").read_bytes()
    c = json.loads(raw)
    log = json.loads((ROOT/"confirm_fit.json").read_text())
    check(sha256(raw).hexdigest() == log["model"] == (ROOT/"confirm.sha256").read_text().strip()
          and c["model"] == log["source"] == source and c["format"] == "yunxi-confirm/1"
          and c["dataset"] == log["audit"]["sha256"] and log["audit"]["seed"] == 30127
          and log["audit"]["streams"] == 256, "wrong confirmation calibration")
    grid = log["grid"]
    check(set(map(int, grid)) == set(range(2, 13)) and c["patience"] == min(
        range(2, 13), key=lambda n: grid[str(n)]["brier"]+.10*grid[str(n)]["wrong"]),
        "wrong confirmation interval")
    return c, log


def confirmed(history, old, p, soft, patience):
    # Construct the decision from the entire weak/strong history independently
    # of Rust's incremental streak counter.
    present = old is not None
    low = history[-1]
    expired = any(all(history[j:j+patience]) for j in range(len(history)-patience))
    active = present and not expired
    erased = active and len(history) >= patience and all(history[-patience:])
    active = active and not erased
    resumed = active and not low and len(history) > 1 and history[-2]
    return dict(active=active, erased=erased, suspended=active and low, resumed=resumed,
                selected=soft if active and not low else p)


def verify_stream(stream, model, previous, patience=None):
    memory = model["observer"]
    observer = previous["observer"]
    state = start(observer)
    archive = {}
    error = 0.
    for rows in visits(stream):
        site = rows[0]["site"]
        old = archive.pop(site, None)
        active = old is not None
        weak = []
        features = list(inputs(rows))
        for r, x in zip(rows, features[:-1], strict=True):
            p = predict(memory, x)
            soft = fixed = p
            w = 0.
            if old is not None:
                z, = forward(memory["gate"], x+p+old)
                w = 1/(1+math.exp(-z))
                soft = [w*a+(1-w)*b for a, b in zip(old, p, strict=True)]
                fixed = [.8*a+.2*b for a, b in zip(old, p, strict=True)]
            erased = active and w < memory["drop"]
            active = active and not erased
            estimates = dict(selected=soft if active else p, fresh=p, fixed=fixed, soft=soft)
            snapshot = dict(old=old, active=active, erased=erased, x=x, weight=w, **estimates)
            error = max(error, compare(r["memory"], snapshot), compare(r["prior"], state))
            check(("confirmed" in r) == bool(patience), "unexpected confirmation mode")
            if patience:
                weak.append(w < memory["drop"])
                decision = confirmed(weak, old, p, soft, patience)
                error = max(error, compare(r["confirmed"], decision))
                estimates["confirmed"] = decision["selected"]
            if not r["passed"]:
                verify_runs(r, (*estimates, "drift"))
                r["states"] = {k: context(x, v) for k, v in estimates.items()}
                r["states"]["drift"] = state["belief"]+state["local"]
            state = update(observer, state, symbol(r))
        archive[site] = predict(memory, features[-1])
    return error


def main(exe):
    model, source = weights(ROOT, FIT)
    previous, _ = weights()
    config, _ = confirmation(source["model"])
    heads = [{k: joined(m[k]) for k in ("gain", "option", "cause")} for m in (model, previous)]
    population(exe, 30103, 4)
    population(exe, 47, 4)
    for patience in (None, config["patience"]):
        names = (*VARIANTS, "confirmed") if patience else VARIANTS
        held, _ = population(exe, 47, 4, held=True, confirm=bool(patience))
        for stream in held:
            verify_stream(stream, model, previous, patience)
            for r in stream:
                if not r["passed"]:
                    for net, keys, layers in ((model, names, heads[0]), (previous, ("drift",), heads[1])):
                        row = dict(r, states={k: r["states"][k] for k in keys})
                        check_adaptive(row, net, layers)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
