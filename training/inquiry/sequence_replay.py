"""Reconstruct the full ordered decisions from public receipts, without NumPy or Torch."""
from hashlib import sha256
import json
from math import exp, gcd, isfinite
from pathlib import Path
import sys

from audit import PRICES, check
from drift_replay import joined, weights
import outlook_replay as earlier
import realize_replay as prior
from regret_data import extra
import regret_replay as regret_check
from scarcity_replay import rate, valid_head
from sequence_data import FIT, GRID, NAMES, PARAMS, RARE_FIT, ROOT, population
from tempo_replay import schedule, verify_head

CURRENT = (*NAMES[:7], "rare")
CHARGES = dict(stacked=(100, 100), wait_only=(100, 0), residual=(0, 100))


def validate(model, info, source):
    check(set(model) == {"format", "domain", "dataset", "source", "heads", "standard", "costly"}
          and model["format"] == "yunxi-sequence/1" and model["domain"] == "synthetic"
          and model["source"] == source and len(model["heads"]) == 3
          and all(valid_head(h, 18, history=16) for h in model["heads"])
          and [r["seed"] for r in info["runs"]] == [17, 43, 97]
          and all(1 <= r["epoch"] <= r["epochs"] <= 48 and isfinite(r["validation"])
                  for r in info["runs"]), "invalid sequence weights")
    for key, width in (("standard", 301), ("costly", 241)):
        curve, trials = model[key], info["trials"][key]
        check(set(curve) == {*PARAMS, "losses"}
              and [r["params"] for r in trials] == [dict(zip(PARAMS, p, strict=True)) for p in GRID],
              "invalid sequence grid")
        unit = gcd(*PRICES[key])
        table = curve["losses"]
        check(len(table) == 12 and all(len(t) == 19 and all(len(row) == width and all(
            len(v) == 3 and all(type(x) is int and abs(x) <= 125300 and
                                (x == 0 or (b > 0 and j*unit >= PRICES[key][i])) for i, x in enumerate(v))
            for j, v in enumerate(row)) for b, row in enumerate(t)) for t in table),
            "invalid signed losses")
        forecast = info["forecasts"][key]
        signs = forecast["directions"]
        check(len(signs) == 12*19*width*6 and all(type(v) is int and 0 <= v <= 1000 for v in signs)
              and all(a+b <= 1001 for a, b in zip(signs[::2], signs[1::2], strict=True)),
              "invalid direction forecasts")
        for row in trials:
            check(set(row["cases"]) == ({"standard"} if key == "standard" else {"costly", "larger"}),
                  "invalid sequence conditions")
            total = 0
            for halves in row["cases"].values():
                check(len(halves) == 2 and halves[1]["early_exhausted"] == 0 and all(
                    set(h) == {"net", "future", "spent", "unrealized", "unhelpful", "pair_realized", "early_exhausted"}
                    and all(type(n) is int and (k in ("net", "future") or n >= 0)
                            for k, n in h.items()) for h in halves), "invalid sequence accounts")
                pair = [h["net"]+50*h["future"]-25*h["unrealized"]-10*h["unhelpful"]
                        +100*(h["pair_realized"]-h["early_exhausted"]) for h in halves]
                total += sum(pair)+min(pair)
            check(row["score"] == total, "wrong sequence objective")
        check(max(trials, key=lambda r: r["score"])["params"] == {k: curve[k] for k in PARAMS},
              "wrong selected sequence policy")


def rare_weights(source):
    raw = (ROOT/"rare.json").read_bytes()
    model = json.loads(raw)
    info = json.loads((ROOT/"rare_fit.json").read_text())
    digest = sha256("".join(a["sha256"] for a in info["audit"]).encode()).hexdigest()
    check(sha256(raw).hexdigest() == info["model"] == (ROOT/"rare.sha256").read_text().strip()
          and [(a["seed"], a["streams"]) for a in info["audit"]] == list(RARE_FIT.items())
          and model["dataset"] == digest and model["source"] == source
          and model["domain"] == "synthetic" and model["format"] == "yunxi-sequence-rare/1"
          and info["positive_weight"] == 100 and info["run"]["seed"] == 17
          and 1 <= info["run"]["epoch"] <= info["run"]["epochs"] <= 48
          and isfinite(info["run"]["validation"]) and valid_head(model["head"], 3, history=16),
          "invalid rare detector")
    return model["head"], info


def load():
    models, joint, scarcity, outlook, regret, realize, source, *logs = prior.load()
    model, info = weights(ROOT, FIT)
    validate(model, info, source["model"])
    detector, rare_info = rare_weights(info["model"])
    return models, joint, scarcity, outlook, regret, realize, model, detector, info, rare_info, source, logs


def charges(curve, name):
    blend = curve["blend"]
    return CHARGES.get(name, (100-blend, blend))


def premium(model, scarcity, r, name, prices, cash):
    curve = schedule(model, prices)
    wait = charges(curve, name)[0]
    base = rate(scarcity, None, r, "adaptive", prices, 179-r["tick"], cash)
    return base*wait//100+(curve["early"] if r["tick"] < 90 else 0)


def verify_stream(rows, models, joint, scarcity, outlook, regret, realize, model):
    override = dict.fromkeys(CURRENT, lambda *args: premium(model, scarcity, *args))
    override["realize"] = lambda *args: prior.premium(realize, scarcity, *args)
    override["regret"] = lambda *args: regret_check.premium(regret, outlook, scarcity, *args)
    return earlier.verify_stream(rows, models, joint, scarcity, outlook, names=NAMES, override=override)


def route(model, scarcity, r, run, name, prob, scores, simulated, *, commit_second=False):
    prices, cash = run["prices"], run[name]["before"]
    curve = schedule(model, prices)
    state = r["bucket"]+6*int(r["snapshot"]["horizon"]["rate"] >= .8)
    losses = curve["losses"][state][(188-r["tick"])//10]
    value = charges(curve, name)[1]

    def margin(y, j, balance, first=None):
        def clip(offset):
            return max(0., min(1., y[offset+j]))

        fee = premium(model, scarcity, r, name, prices, balance)
        reserve = value*losses[balance//gcd(*prices)][j]
        price = (prices[j]*(100+fee)+reserve)/10000
        incentive = 0.
        if first is None:
            incentive = .25*clip(9)
        elif name != "no_bonus":
            incentive = curve["bonus"]/100*(clip(6)+clip(12)-prices[first]/100*clip(15))
            if name == "rare":
                incentive += 1/(1+exp(-y[18+j]))
        return y[j]+curve["weight"]*y[3+j]/100+incentive-price

    path = []
    for _ in range(1 if name == "single" else 2):
        high, take = 0., None
        for i, cost in enumerate(prices):
            if cost > cash or i in path:
                continue
            if path and commit_second:
                # Intervention after choosing the same first purchase. Commit
                # to one continuation (possibly stop) before seeing its result.
                first = path[0]
                net = sum(p*margin(y, i, cash, first)
                          for p, y in zip(prob[first], simulated[first], strict=True))
            elif path:
                net = margin(scores[1+path[0]], i, cash, path[0])
            else:
                net = margin(scores[0], i, cash)
                if name not in ("single", "no_preview"):
                    allowed = [j for j, p in enumerate(prices) if i != j and p <= cash-cost]
                    gain = sum(p*max([0.]+[margin(y, j, cash-cost, i) for j in allowed])
                               for p, y in zip(prob[i], simulated[i], strict=True))
                    net += curve["option"]*gain/100
            if net > high+1e-12:
                high, take = net, i
        if take is None:
            break
        path.append(take)
        cash -= prices[take]
    return path


def attach(prediction, rare):
    prob, now, later = prediction
    _, x, y = rare
    return (prob, [a+b for a, b in zip(now, x, strict=True)],
            [[a+b for a, b in zip(c, d, strict=True)] for c, d in zip(later, y, strict=True)])


def replay(exe):
    args = load()
    models, _, scarcity, outlook, regret, realize, model, detector = args[:8]
    base = models[0]
    diagnostic = joined(base["cause"])
    old, predictors, previous, frozen, heads = ([joined(h) for h in m["heads"]]
                                                for m in (scarcity, outlook, regret, realize, model))
    rare = [joined(detector)]
    streams, _ = population(exe, 53, 4, held=True)
    for rows in streams:
        verify_stream(rows, *args[:7])
        for r in rows:
            if r["passed"]:
                continue
            verify_head(r, "adaptive", base, diagnostic, old, scarcity, "horizon")
            original = earlier.scalar(r, old, predictors)
            history = extra(r["context"])
            past = earlier.scalar(r, previous, predictors, extra=history)
            last = earlier.scalar(r, frozen, predictors, extra=history)
            current = attach(earlier.scalar(r, heads, predictors, extra=history),
                             earlier.scalar(r, rare, predictors, extra=history))
            earlier.verify_paths(r, base, diagnostic, ("outlook",), lambda run, name:
                                 earlier.route(outlook, scarcity, r, run, name, *original))
            earlier.verify_paths(r, base, diagnostic, ("regret",), lambda run, name:
                                 regret_check.route(regret, outlook, scarcity, r, run, name, *past))
            earlier.verify_paths(r, base, diagnostic, ("realize",), lambda run, name:
                                 prior.route(realize, scarcity, r, run, name, *last))
            earlier.verify_paths(r, base, diagnostic, CURRENT, lambda run, name:
                                 route(model, scarcity, r, run, name, *current))


if __name__ == "__main__":
    replay(Path(sys.argv[1]))
