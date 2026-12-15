"""Check attribution, temporal separation and the Rust choice path without PyTorch."""
from hashlib import sha256
import json
from pathlib import Path
import subprocess
import sys

from audit import verify_source

V1 = Path(__file__).resolve().parent/"v1"


def check(condition, message):
    if not condition:
        raise ValueError(message)


def load(directory, name):
    raw = (directory/(name+".json")).read_bytes()
    meta = json.loads((directory/("fit.json" if name == "model" else "retry_fit.json")).read_bytes())
    check(sha256(raw).hexdigest() == meta["model"] == (directory/(name+".sha256")).read_text().strip(),
          "changed model")
    data = json.loads(raw)
    check(data["dataset"] == meta["audit"]["sha256"], "stale model")
    return data


def best(scores):
    result = 0
    for i, score in enumerate(scores):
        if score > scores[result]+1e-12:
            result = i
    return result


def verify_plans(rows, models):
    for r in rows:
        verify_source(r)
        check(r["retry_plan"]["prob"] == r["prob"], "inconsistent diagnosis")
        check(r["passed"] == (r["x"] == [0.]*20), "unnecessary diagnostic sampling")
    failed = [r for r in rows if not r["passed"]]
    for name, data in models.items():
        def scores(p):
            return [b+sum(a*v for a, v in zip(w, p, strict=True)) for b, w in
                    zip(data["policy"]["bias"], data["policy"]["weight"], strict=True)]

        last = failed[-1]["prob"] if failed else None
        for r in rows:
            plan = r if name == "model" else r["retry_plan"]
            p = plan["prob"]
            check(len(p) == 4 and all(0 <= v <= 1 for v in p), "invalid diagnostic probabilities")
            mask = sum(1 << j for j in range(4) if p[j] >= data["thresholds"][j])
            check(plan["prediction"] == mask, "wrong mask")
            check(all(abs(x-y) < 1e-10 for x, y in zip(plan["values"], scores(p), strict=True)),
                  "response bypassed diagnosis")
            x = r["x"]
            if name == "model":
                heuristic = 2 if x[13] == 1 else 4
            else:
                heuristic = 3 if x[5] == 0 else 2 if x[13] == 1 else 1 if x[4] == 1 else 4
            expected = dict(learned=best(scores(p)), keep=0, reread=1, backup=2, audit=3, rethink=4,
                            constant=data["constant"], direct=best(plan["direct"]), heuristic=heuristic,
                            labelled=best(scores([(r["causes"] >> j) & 1 for j in range(4)])))
            for i, cause in enumerate(("noise", "sensor", "rule", "self")):
                z = list(p)
                z[i] = 0.
                expected["without_"+cause] = best(scores(z))
            if not r["passed"]:
                expected["shuffled"] = best(scores(last))
                last = p
            else:
                expected = dict.fromkeys([*expected, "shuffled"], 0)
            check(plan["policies"] == expected, "wrong correction policy or cross-world mismatch")


def main(executable):
    models = {k: load(V1, k) for k in ("model", "retry")}
    seen = set()
    for mode, n in [("diagnose-fit", 17), ("diagnose-test", 6)]:
        raw = subprocess.check_output([executable, mode, "508", "8"])
        rows = [json.loads(line) for line in raw.splitlines()]
        check(len(rows) == n*8, "incomplete population")
        for r in rows:
            check(r["world"] not in seen, "training/evaluation collision")
            seen.add(r["world"])
            if n == 17:
                verify_source(r)
        if n == 6:
            for split in ("test", "shift"):
                paired = [r for r in rows if r["split"] == split]
                check(len(paired) == 24 and any(not r["passed"] for r in paired), "missing failures")
                verify_plans(paired, models)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
