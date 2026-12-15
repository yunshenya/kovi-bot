"""Replay live decisions with the standard library, from receipts in chronological order."""
from hashlib import sha256
import json
import math
from pathlib import Path
import sys

from audit import PRICES, V2, best, check
from drift_data import FIT, QUOTES, ROOT, population, start, symbol, update
from guard_replay import calibration
from guard_train import allowed
from plan_replay import path_for
from replay import forward, load, mask

ADAPTIVE = ("dynamic", "reset", "no_local")
POLICIES = (*ADAPTIVE, "planned", "guarded")


def weights(root=ROOT):
    raw = (root/"model.json").read_bytes()
    model = json.loads(raw)
    meta = json.loads((root/"fit.json").read_text())
    check(sha256(raw).hexdigest() == meta["model"] == (root/"model.sha256").read_text().strip(),
          "wrong sequential weights")
    digest = sha256("".join(a["sha256"] for a in meta["audit"]).encode()).hexdigest()
    check([(a["seed"], a["streams"]) for a in meta["audit"]] == list(FIT.items())
          and meta["prices"] == PRICES and model["dataset"] == digest, "wrong training evidence")
    return model, meta


def joined(head):
    w = [a+b for a, b in zip(head["hidden"]["weight"], head["history"], strict=True)]
    return dict(hidden=dict(weight=w, bias=head["hidden"]["bias"]), output=head["output"])


def states(snapshot, prior):
    b, local = snapshot["belief"], snapshot["local"]
    return dict(dynamic=b+local, reset=prior["belief"]+prior["local"], no_local=b+prior["local"])


def verify_stream(rows, model):
    observer = model["observer"]
    initial = state = start(observer)
    error = 0.
    for r in rows:
        seen = r["prior"]
        for key in ("belief", "local", "trust"):
            a, b = seen[key], state[key]
            if key == "trust":
                a, b = [a], [b]
            for x, y in zip(a, b, strict=True):
                check(abs(x-y) <= 1e-10, "prior does not match past receipts")
                error = max(error, abs(x-y))
        check(seen["learning"] is state["learning"], "wrong learning gate")
        if not r["passed"]:
            for prices, run in zip(QUOTES.values(), r["runs"], strict=True):
                check(run["prices"] == prices, "quote mismatch")
                for name in POLICIES:
                    c = run[name]
                    path = c["path"]
                    check(len(path) <= 2 and len(set(path)) == len(path)
                          and all(type(i) is int and i in range(3) for i in path), "invalid purchase")
                    check(c["evidence"] == [v if j in path else None for j, v in enumerate(r["readings"])],
                          "unpaid evidence")
                    check(c["actions"] == r["branches"][mask(path)]["actions"], "wrong live trajectory")
                    check(0 <= c["confidence"] <= 1 and c["prediction"] in range(1, 16)
                          and c["cause"] in (c["prediction"], None), "invalid claim")
            r["states"] = states(state, initial)
        state = update(observer, state, symbol(r))
    return error


def verify_choice(observed, path, prediction, confidence, threshold):
    claim = prediction if threshold < 1 and confidence >= threshold else None
    check(observed["path"] == path and observed["prediction"] == prediction and observed["cause"] == claim
          and abs(observed["confidence"]-confidence) < 1e-9, "inference or path mismatch")


def choose(gain, bonus, prices, reserve):
    path = []
    for i in range(2):
        net = [v-price/100 if j not in path else -math.inf
               for j, (price, v) in enumerate(zip(prices, gain[mask(path)], strict=True))]
        if not i:
            net = [v+max(0., b)-reserve for v, b in zip(net, bonus, strict=True)]
        index = best([0., *net])
        if not index:
            break
        path.append(index-1)
    return path


def check_adaptive(r, model, heads):
    for name, history in r["states"].items():
        gain = [forward(heads["gain"], x+history) for x in r["x"]]
        for run in r["runs"]:
            prices = run["prices"]
            quoted = [v/100 for v in prices]+r["x"][0][3:]+history
            path = choose(gain, forward(heads["option"], quoted), prices, model["reserve"])
            logits = forward(heads["cause"], r["x"][mask(path)]+history)
            peak = max(logits)
            confidence = 1/sum(math.exp((v-peak)/model["temperature"]) for v in logits)
            verify_choice(run[name], path, logits.index(peak)+1, confidence, model["threshold"])


def check_old(r, planner, guard, v2, review):
    scores = []
    for x in r["x"]:
        logits = forward(v2["cause"], x)
        mass = [math.exp((v-max(logits))/v2["temperature"]) for v in logits]
        p = [v/sum(mass) for v in mass]
        z, = forward(planner["trust"], x[:17]+p)
        probability = 1/(1+math.exp(-z*planner["slope"]-planner["intercept"]))
        scores.append(dict(gain=forward(planner["gain"], x), trust=probability, posterior=p))
    view = dict(scores=scores)
    for run in r["runs"]:
        prices = run["prices"]
        bonus = forward(planner["option"], [v/100 for v in prices]+r["x"][0][3:])
        path = path_for(view, planner, prices, bonus, "planned")
        buy = allowed(view, dict(decision=dict(path=path), option=bonus, prices=prices), guard)
        p = scores[mask(run["dynamic"]["path"])]["posterior"]
        second = p.index(max(p))+1
        check(second == run["second_opinion"], "wrong review evidence")
        d = run["dynamic"]
        k = sum(d["confidence"] >= x for x in (.60, .75, .90))-1
        permitted = k >= 0 and review[int(r["prior"]["learning"])][int(second == d["prediction"])][k]
        check(run["reviewed"] == dict(cause=d["cause"] if permitted else None), "wrong final review")
        cutoff = guard["threshold"][int(r["x"][0][3])]
        for name, actual, limit in (("planned", path, planner["threshold"]), ("guarded", path if buy else [], cutoff)):
            node = scores[mask(actual)]
            p = node["posterior"]
            verify_choice(run[name], actual, p.index(max(p))+1, node["trust"], limit)


def main(exe):
    from drift_review import policy

    review = policy()[0]["allow"]
    model, _ = weights()
    heads = {k: joined(model[k]) for k in ("gain", "option", "cause")}
    planner, guard, _ = calibration()
    base, _ = load(V2)
    population(exe, 37, 4)
    held, _ = population(exe, 37, 4, True, review=True)
    for rows in held:
        verify_stream(rows, model)
        for r in rows:
            if not r["passed"]:
                check_adaptive(r, model, heads)
                check_old(r, planner, guard, base, review)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
