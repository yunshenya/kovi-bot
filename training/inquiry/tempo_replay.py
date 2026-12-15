"""Reconstruct causal states, independent wallets and purchase paths without PyTorch."""
import math
from pathlib import Path
import sys

import balance_replay
import plastic
import tempo_filter
from audit import PRICES, check
from blind_data import CONDITIONS
from blind_replay import inputs, premium, replay, snapshot
from drift_data import symbol
from drift_replay import joined, verify_choice, verify_runs, weights
from replay import forward, mask
from return_replay import compare
from tempo_data import FIT, NAMES, ROOT, population


def load():
    base, _, previous, logs = balance_replay.load()
    model, info = weights(ROOT, FIT)
    speed = model["speed"]
    check(model["format"] == "yunxi-tempo/1" and model["domain"] == "synthetic"
          and tempo_filter.valid(speed) and len(model["heads"]) == len(info["runs"]) == 3,
          "invalid tempo model")
    fit = info["observer"]
    winner = min(fit["grid"], key=lambda r: r["objective"])
    check(winner == fit["selected"] and all(speed[k] == winner[k] for k in ("hazard", "ramp", "floor"))
          and speed["fixed"] == winner["control"]["fixed"], "wrong update speed")
    calibration = info["calibration"]
    for quote in ("standard", "costly"):
        ledger = calibration["ledger"][quote]
        trials = ledger["trials"]
        check({(t["weight"], t["scale"]) for t in trials}
              == {(w, s) for w in (0, 15, 35, 65, 100) for s in (0, 25, 50, 75, 100, 125, 150, 200)}
              and len(trials) == 40, "incomplete grid")
        for name in ("tempo", "net_only"):
            policy = model[name]
            key = "net_cents" if name == "net_only" else "objective"
            best = max((r for r in trials if (r["weight"] == 0) == (name == "net_only")), key=lambda r: r[key])
            check(best == calibration["choices"][quote][name]
                  and all(best[k] == policy[quote][k] for k in ("scale", "weight"))
                  and policy["budget"][quote] == ledger["curves"][str(best["weight"])]
                  and policy["budget"]["events"] == 96*180, "wrong purchase schedule")
    return base, previous, model, (*logs, info)


def schedule(policy, prices):
    return policy["standard" if prices == PRICES["standard"] else "costly"]


def history(r, name, observer="tempo"):
    f = r["snapshot"][observer]
    p = r["states"][name][:3]
    return [*p, *f["mode"], f["rate"], 1-sum(a*a for a in p)]


def route(scores, prices, cash, rate, weight):
    path = []
    for _ in range(2):
        v = scores[1+path[0] if path else 0]
        high, choice = 0., None
        for i, cost in enumerate(prices):
            value = v[i]+weight/100*(v[i+3]+.5*min(1., max(0., v[i+6])))
            net = value-cost*(100+rate)/10000
            if i not in path and cost <= cash and net > high+1e-12:
                high, choice = net, i
        if choice is None:
            break
        path.append(choice)
        cash -= prices[choice]
    return path


def forecasts(rows, base, previous, model):
    old, speed = previous["plastic"], model["speed"]
    prior, state = plastic.initial(old), tempo_filter.initial(speed)
    past = []
    for r in rows:
        s = snapshot(base["observer"]["context"], inputs(past))
        s["balanced"] = plastic.predict(old, prior)
        f = tempo_filter.predict(speed, state)
        yield s, f
        past.append(symbol(r))
        prior = plastic.advance(old, prior, past[-1])
        state = tempo_filter.advance(speed, state, tempo_filter.symbol(r))


def verify_stream(rows, base, previous, model):
    accounts = [dict.fromkeys(NAMES, limit) for _, limit in CONDITIONS.values()]
    error = 0.
    for i, (s, f) in enumerate(forecasts(rows, base, previous, model)):
        r = rows[i]
        seen = dict(r["snapshot"])
        error = max(error, compare(seen.pop("tempo"), f), compare(seen, s))
        if r["passed"]:
            continue
        verify_runs(r, NAMES, [p for p, _ in CONDITIONS.values()])
        r["states"] = {}
        for name in NAMES:
            p = {"balanced": s["balanced"], "greedy": s["adaptive"], "fixed": f["fixed"]}.get(name, f["p"])
            r["states"][name] = p+[a*a for a in p]
            for j, (run, wallet) in enumerate(zip(r["runs"], accounts, strict=True)):
                c, prices, cash = run[name], run["prices"], wallet[name]
                if name in NAMES[:3]:
                    policy = model["net_only" if name == "net_only" else "tempo"]
                    rate = premium(policy["budget"], prices, 179-i, cash)*schedule(policy, prices)["scale"]//100
                elif name == "greedy":
                    rate, c["fees"] = 0, [0, 0, 0]
                else:
                    recent = {k for prev in rows[max(0, i-5):i] if not prev["passed"]
                              and prev["x"][0][3:6] == r["x"][0][3:6] for k in prev["runs"][j][name]["path"]}
                    rate, c["fees"] = balance_replay.terms(previous, p, prices, 179-i, cash, recent)
                check(all(type(c[k]) is int for k in ("premium", "before", "after"))
                      and c["premium"] == rate and c["before"] == cash, "wrong premium or cash")
                wallet[name] -= sum(prices[k] for k in c["path"])
                check(c["after"] == wallet[name] >= 0, "wrong charge")
    return error


def verify_head(r, name, base, diagnostic, heads, policy, observer, *, rule=None):
    h = history(r, name, observer)
    scores = []
    for m in (0, 1, 2, 4):
        outputs = [forward(head, r["x"][m]+h) for head in heads]
        scores.append([sum(v)/len(heads) for v in zip(*outputs, strict=True)])
    for run in r["runs"]:
        c, prices = run[name], run["prices"]
        path = rule(r, name, scores[0]) if rule else route(scores, prices, c["before"], c["premium"], schedule(policy, prices)["weight"])
        logits = forward(diagnostic, r["x"][mask(path)]+r["states"][name])
        peak = max(logits)
        confidence = 1/sum(math.exp((v-peak)/base["temperature"]) for v in logits)
        verify_choice(c, path, logits.index(peak)+1, confidence, base["threshold"])


def main(exe):
    base, previous, model, _ = load()
    layers = {key: joined(base[key]) for key in ("gain", "option", "cause")}
    heads = [joined(h) for h in model["heads"]]
    streams, _ = population(exe, 53, 4, held=True)
    for rows in streams:
        verify_stream(rows, base, previous, model)
        for r in rows:
            if r["passed"]:
                continue
            for name in NAMES[3:]:
                replay(r, name, base, layers)
            for name in NAMES[:3]:
                policy = model["net_only" if name == "net_only" else "tempo"]
                verify_head(r, name, base, layers["cause"], heads, policy, "tempo")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
