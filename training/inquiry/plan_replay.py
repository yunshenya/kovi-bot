"""Replay every pre-purchase estimate with only information available at that point."""
from hashlib import sha256
import json
import math
from pathlib import Path
import sys

from audit import PRICES, V2, best, check, population
from replay import forward, load, mask, scores

FIT = (13031, 13037, 13043)
TEST = (84311, 95773)
QUOTES = dict(PRICES, novel=[3, 55, 24])
PLAN = Path(__file__).resolve().parent / "planning"


def weights(directory=PLAN):
    raw = (directory/"model.json").read_bytes()
    model = json.loads(raw)
    meta = json.loads((directory/"fit.json").read_bytes())
    check(meta["model"] == sha256(raw).hexdigest() == (directory/"model.sha256").read_text().strip(),
          "changed planning model")
    source = load(V2)[1]["model"]
    digest = sha256((source+"".join(p["sha256"] for p in meta["audit"])).encode()).hexdigest()
    check(meta["dataset"] == model["dataset"] == digest and meta["source"] == source
          and tuple(m["seed"] for m in meta["audit"]) == FIT and meta["prices"] == PRICES,
          "inconsistent planning evidence")
    return model, meta


def path_for(row, model, prices, extra, mode):
    root = row["scores"][0]
    penalty = model["reserve"]*(1-root["trust"]) if mode not in ("unguarded", "legacy") else 0.
    field = "legacy" if mode == "legacy" else "gain"
    path = []
    for step in range(2):
        node = row["scores"][0 if mode == "frozen" else mask(path)]
        values = []
        for j, v in enumerate(node[field]):
            if not step:
                v -= penalty
                if mode not in ("myopic", "legacy"):
                    v += max(0., extra[j])
            values.append(v-prices[j]/100 if j not in path else -math.inf)
        choice = best([0., *values])
        if not choice:
            break
        path.append(choice-1)
    return path


def verify_paths(row, model):
    check(len(row["scores"]) == 7, "wrong number of estimates")
    check(row["free"] == path_for(row, model, [0]*3, row["free_option"], "planned"), "wrong free path")
    for prices, run in zip(QUOTES.values(), row["runs"], strict=True):
        d = run["decision"]
        check(prices == run["prices"], "unexpected quote")
        for mode in ("planned", "legacy", "frozen", "myopic", "unguarded"):
            observed = d["path"] if mode == "planned" else run[mode]
            check(path_for(row, model, prices, run["option"], mode) == observed, "wrong "+mode+" decision")
        m = mask(d["path"])
        check(d["evidence"] == [v if m & (1 << j) else None for j, v in enumerate(row["readings"])],
              "used unpaid evidence")
        check(run["actions"] == row["branches"][m]["actions"], "unmatched paid trajectory")
        state = row["scores"][m]
        p = state["posterior"]
        accepted = model["threshold"] < 1. and state["trust"] >= model["threshold"]
        predicted = p.index(max(p))+1 if accepted else None
        check(predicted == d["cause"], "incorrect rejection or label")


def verify_predictions(row, model, base):
    def close(a, b):
        check(all(abs(x-y) < 1e-10 for x, y in zip(a, b, strict=True)), "inference mismatch")

    for x, s in zip(row["x"], row["scores"], strict=True):
        initial = scores(x, base)
        close(initial["posterior"], s["posterior"])
        close(initial["gain"], s["legacy"])
        close(forward(model["gain"], x), s["gain"])
        logit, = forward(model["trust"], x[:17]+initial["posterior"])
        trust = 1/(1+math.exp(-logit*model["slope"]-model["intercept"]))
        close([trust], [s["trust"]])
    for run in [*row["runs"], dict(prices=[0]*3, option=row["free_option"])]:
        before = [v/100 for v in run["prices"]] + row["x"][0][3:]
        close(forward(model["option"], before), run["option"])


def main(exe):
    model, _ = weights()
    base, _ = load(V2)
    practice, _ = population(exe, 31, False, blocks=16, planning=True)
    check(any(r["family"].startswith("fading") for r in practice["train"]), "missing recovery experience")
    held, _ = population(exe, 31, True, blocks=12, planning=True)
    for rows in held.values():
        check(rows, "missing held-out failures")
        for row in rows:
            verify_predictions(row, model, base)
            verify_paths(row, model)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
