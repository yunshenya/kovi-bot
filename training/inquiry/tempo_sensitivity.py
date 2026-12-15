"""Post-hoc observer substitutions on held streams. No fitting or policy reruns."""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import subprocess

import numpy as np

from audit import check
from blind_metrics import summarize
from drift_metrics import draws, interval
from drift_replay import weights
from metrics import BOOTSTRAP_SEED, DRAWS
from tempo_data import FIT, ROOT, STREAMS, TEST
from tempo_filter import _blend, _filter, symbol, valid

NAMES = ("tempo", "no_echo", "no_mode", "no_uncertainty", "fixed")
FIELDS = ("stream", "tick", "from_id", "to_id", "mix", "expected", "emitted", "passed", "echo")


def read(exe, seed):
    streams = [[] for _ in range(STREAMS)]
    digest = sha256()
    with subprocess.Popen([exe, "tempo-test", str(seed), str(STREAMS)], stdout=subprocess.PIPE) as run:
        for i, line in enumerate(run.stdout):
            digest.update(line)
            r = json.loads(line)
            check((r["stream"], r["tick"]) == divmod(i, 180), "unexpected event order")
            echo = r["echo"]
            check(echo is None if r["passed"] else type(echo) is int and echo in range(5), "invalid echo")
            streams[i//180].append(dict({k: r[k] for k in FIELDS}, forecast=r["snapshot"]["tempo"]))
    check(run.returncode == 0 and len(streams[-1]) == 180, "incomplete tempo-test")
    return streams, digest.hexdigest()


def smooth(raw, rates):
    previous = np.full_like(raw[:, 0], 1/3)
    p = np.empty_like(raw)
    for i in range(raw.shape[1]):
        previous += (raw[:, i]-previous)*rates[:, i, None]
        p[:, i] = previous
    return p


def controls(model, x):
    raw, mode = _filter(model, x)
    floor = model["floor"]
    full, rate = _blend(raw, mode, floor)
    fixed, _ = _blend(raw, mode, floor, model["fixed"])

    # Replace the two gate factors separately. Neither modifies the raw posterior.
    no_mode = smooth(raw, 1-(1-floor)*(raw**2).sum(-1))
    no_uncertainty = smooth(raw, 1-(1-floor)*(mode[:, :, 0]+.5*mode[:, :, 2]))

    # Marginalize the five possible echoes within each failure group.
    # The common 1/5 cancels in Bayes' rule, keeping each emission row normalized.
    e = np.array(model["emission"])
    for group in (slice(2, 7), slice(7, 12)):
        e[:, group] = e[:, group].mean(-1, keepdims=True)
    masked = dict(model, emission=e.tolist())
    check(valid(masked), "invalid marginal distribution")
    no_echo, _ = _blend(*_filter(masked, x), floor)
    predictions = dict(tempo=full, no_echo=no_echo, no_mode=no_mode,
                       no_uncertainty=no_uncertainty, fixed=fixed)
    return predictions, dict(p=full, mode=mode, rate=rate, fixed=fixed)


def evaluate(model, streams):
    x = np.array([[symbol(r) for r in s] for s in streams])
    predictions, expected = controls(model, x)
    errors = {}
    for k, value in expected.items():
        seen = np.array([[r["forecast"][k] for r in s] for s in streams])
        check(seen.shape == value.shape, "wrong forecast shape")
        errors[k] = float(abs(seen-value).max())
        check(errors[k] < 1e-11, "different Rust forecast")
    for i, s in enumerate(streams):
        for j, r in enumerate(s):
            r["snapshot"] = {name: predictions[name][i, j] for name in NAMES}
    result = summarize(streams, NAMES)
    ramp = np.array([[r["mix"] < 1 for r in s] for s in streams])
    truth = np.array([[r["to_id"] if r["mix"] >= .5 else r["from_id"] for r in s] for s in streams])
    w = draws([s[0]["stream"] for s in streams])
    den = w @ ramp.sum(1)
    check(np.all(den > 0), "missing ramps")
    counts = {name: ((p.argmax(-1) != truth) & ramp).sum(1) for name, p in predictions.items()}
    means = {name: float(v.sum()/ramp.sum()) for name, v in counts.items()}
    paired = {name: interval(means["tempo"]-means[name], w @ (counts["tempo"]-counts[name])/den)
              for name in NAMES[1:]}
    result["ramp"] = dict(ticks=int(ramp.sum()), error=means, paired=paired)
    return dict(max_absolute_error=errors, tracking=result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    model, info = weights(ROOT, FIT)
    check(valid(model["speed"]), "invalid observer")
    populations = {}
    for seed in TEST:
        streams, digest = read(args.exe, seed)
        populations[seed] = dict(sha256=digest, **evaluate(model["speed"], streams))
    result = dict(model=info["model"], populations=populations,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED))
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
