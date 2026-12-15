"""Standard-library audit of live inquiry paths and the published weights."""
from hashlib import sha256
import json
import math
from pathlib import Path
import sys

from audit import FIT, PRICES, V1, V2, best, check, population


def load(path):
    raw = (path/"model.json").read_bytes()
    model = json.loads(raw)
    meta = json.loads((path/"fit.json").read_bytes())
    check(meta["model"] == sha256(raw).hexdigest() == (path/"model.sha256").read_text().strip(),
          "changed inquiry model")
    digest = sha256("".join(p["sha256"] for p in meta["audit"]).encode()).hexdigest()
    check(meta["dataset"] == model["dataset"] == digest and tuple(m["seed"] for m in meta["audit"]) == FIT
          and meta["threshold"] == model["threshold"] and meta["temperature"] == model["temperature"],
          "inconsistent training records")
    return model, meta


def forward(head, inputs):
    def linear(layer, inputs):
        return [sum(a*b for a, b in zip(w, inputs, strict=True))+bias
                for w, bias in zip(layer["weight"], layer["bias"], strict=True)]

    hidden = list(map(math.tanh, linear(head["hidden"], inputs)))
    return linear(head["output"], hidden)


def scores(x, model):
    logits = forward(model["cause"], x)
    mass = [math.exp((v-max(logits))/model["temperature"]) for v in logits]
    posterior = [v/sum(mass) for v in mass]
    return dict(posterior=posterior, gain=forward(model["gain"], x[:17]+posterior),
                blind=forward(model["gain"], x[:17]+[1/15]*15))


def mask(path):
    return sum(1 << j for j in path)


def decide(row, prices, *, blind=False, frozen=False):
    path = []
    for _ in range(2):
        values = row["scores"][0 if frozen else mask(path)]["blind" if blind else "gain"]
        net = [v-p/100 if i not in path else -math.inf
               for i, (v, p) in enumerate(zip(values, prices, strict=True))]
        chosen = best([0., *net])
        if not chosen:
            break
        path.append(chosen-1)
    return path


def verify_paths(row, model, *, check_weights=False):
    if check_weights:
        for x, values in zip(row["x"], row["scores"], strict=True):
            for k, expected in scores(x, model).items():
                check(all(abs(a-b) < 1e-10 for a, b in zip(expected, values[k], strict=True)), "inference mismatch")
    check(row["free"] == decide(row, [0]*3), "incorrect price ablation")
    for prices, run in zip(PRICES.values(), row["runs"], strict=True):
        decision = run["decision"]
        path = decide(row, prices)
        m = mask(path)
        check(run["prices"] == prices and decision["path"] == path, "incorrect inquiry path or price")
        check(decision["evidence"] == [v if i in path else None for i, v in enumerate(row["readings"])],
              "unpaid reading")
        check(run["actions"] == row["branches"][m]["actions"], "live action differs from evidence replay")
        check(run["blind"] == decide(row, prices, blind=True) and run["frozen"] == decide(row, prices, frozen=True),
              "wrong ablation")
        p = row["scores"][m]["posterior"]
        predicted = p.index(max(p))+1 if max(p) >= model["threshold"] else None
        check(decision["cause"] == predicted, "incorrect attribution or forced guess")


def replay(exe, version):
    model, _ = load(version)
    for held in (False, True):
        parts, _ = population(exe, 31, held, blocks=12, diverse=version == V2)
        if version == V2 and not held:
            check(any(r["family"].startswith("ring") for r in parts["train"]), "no four-cycle practice")
        for rows in parts.values():
            check(rows, "missing inquiry incidents")
            if held:
                for row in rows:
                    verify_paths(row, model, check_weights=True)


if __name__ == "__main__":
    for directory in (V1, V2):
        replay(Path(sys.argv[1]), directory)
