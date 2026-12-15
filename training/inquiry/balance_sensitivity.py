"""One-device substitutions on the frozen balanced path. No alternate wallet rolls forward."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

from audit import check
from balance_data import ROOT, STREAMS, TEST
from balance_replay import load, terms
from balance_train import predict
from blind_data import CONDITIONS, read_population
from blind_replay import route
from replay import forward
from train import setup


def counterfactuals(model, p, prices, left, cash, recent, schedule):
    """Keep p in the value heads and in the first three correction inputs."""
    rate, fees = terms(model, p, prices, left, cash, recent)
    weight = sum(v*v for v in p)
    maximum = model[schedule]["repeat"]
    repeated = int(maximum*weight+.5)
    raw = forward(model["correction"], [*p, 0., *(v/100 for v in prices)])
    fixed = [min(100, max(0, int(v*100+.5)))+repeated*(i in recent) for i, v in enumerate(raw)]

    def full_repeat(values):
        return [v+(maximum-repeated)*(i in recent) for i, v in enumerate(values)]

    return dict(baseline=(rate, fees), gini_zero=(rate, fixed), concentration_one=(rate, full_repeat(fees)),
                both=(rate, full_repeat(fixed)), no_reserve=(0, fees))


def measure(rows, scores, model, index, schedule):
    totals = dict(failures=len(rows), purchased=0)
    prices, limit = list(CONDITIONS.values())[index]
    stream = None
    for r, gains in zip(rows, scores, strict=True):
        if r["stream"] != stream:
            stream, cash, last = r["stream"], limit, {}
        tick = r["tick"]
        key = tuple(r["x"][0][3:6])
        recent = {i for i in range(3) if tick-last.get((key, i), -10) <= 5}
        run = r["runs"][index]
        c = run["balanced"]
        options = counterfactuals(model, r["snapshot"]["balanced"], prices, 179-tick, cash, recent, schedule)
        rate, fees = options.pop("baseline")
        # predict() already includes first-step option value and the base margin.
        path = route(gains, [0.]*3, 0., prices, rate, cash, fees)
        check(run["prices"] == prices and (cash, rate, path) == (c["before"], c["premium"], c["path"]),
              "different baseline path")
        totals["purchased"] += bool(path)
        for name, (rho, extra) in options.items():
            counts = totals.setdefault(name, dict(hurdle=0, changed=0, start=0, stop=0, different=0, reorder=0))
            counts["hurdle"] += (rho, extra) != (rate, fees)
            alt = route(gains, [0.]*3, 0., prices, rho, cash, extra)
            if path != alt:
                counts["changed"] += 1
                kind = "start" if not path else "stop" if not alt else "different"
                counts["reorder" if sorted(path) == sorted(alt) else kind] += 1
        for k in path:
            cash -= prices[k]
            last[key, k] = tick
        check(c["after"] == cash >= 0, "different baseline balance")
    return totals


def evaluate(exe, seed, audit, base, model):
    streams, observed = read_population(exe, "balance-test", seed, STREAMS, True, False)
    check(observed == audit, "terminal population changed")
    rows = [r for stream in streams for r in stream if not r["passed"]]
    features = []
    for r in rows:
        p = r["snapshot"]["balanced"]
        features.append(dict(x=[x+p+[v*v for v in p] for x in r["x"]]))
    results = {}
    for schedule, _, tensor in predict(features, base):
        scores = tensor.tolist()
        for i, (name, (prices, _)) in enumerate(CONDITIONS.items()):
            if prices == CONDITIONS[schedule][0]:
                results[name] = measure(rows, scores, model, i, schedule)
    check(results.keys() == CONDITIONS.keys(), "missing quote")
    return dict(audit=observed, conditions=results)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    base, _, model, (prior, previous, info) = load()
    raw = (ROOT/"report.json").read_bytes()
    report = json.loads(raw)
    check((report["base"], report["previous"], report["model"]) ==
          (prior["model"], previous["model"], info["model"]), "different frozen models")
    results = {s: evaluate(args.exe, s, report["populations"][str(s)]["audit"], base, model) for s in TEST}
    print(json.dumps(dict(scope="single_device_fixed_history", report=sha256(raw).hexdigest(),
                          model=info["model"], populations=results), indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
