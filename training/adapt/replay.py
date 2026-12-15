"""Independent causal replay of T25 and trust updates. Standard library only."""
from hashlib import sha256
import json
from pathlib import Path
import subprocess
import sys

ARMS = set("""adaptive bayes bayes_no_review last_only one_receipt no_archive no_review
              always_sense always_test delayed no_feedback independent tracker fixed_mix sensor""".split())


def check(condition, message):
    if not condition:
        raise ValueError(message)


def close(p, q):
    return len(p) == len(q) == 4 and all(abs(x-y) < 1e-10 for x, y in zip(p, q))


def distribution(xs):
    total = sum(xs)
    return [x/total for x in xs]


def likelihood(value, q):
    return [q if r == value else (1-q)/3 for r in range(4)]


def rebuild(row, name):
    history = row["history" if name == "adaptive" else "tracking_history"]
    prior = [.25]*4
    predictions = []
    weight = .5
    for t, event in enumerate(history):
        raw, sense, out = event["signal"], event["sense"], event["outcome"]
        move = row["policies"][name][t]
        relay = row["maps"][t][move["action"]]
        check(out == dict(relay=relay, passed=move["passed"]), "incorrect action receipt")
        check((sense is not None) == (move["review"] == 1), "reused a hidden measurement")
        check(raw == row["history"][t]["signal"], "different primary sensor")
        sensor = likelihood(raw["value"], raw["quality"])
        current = distribution([a*b for a, b in zip(prior, sensor)])
        predictions.append(current)
        if name == "adaptive":
            check(close(current, row["prior"][t]), "feedback timing or sensor drift")
        else:
            check(abs(row["trust"][t]-weight) < 1e-10, "noncausal trust")
            learned = row["tracking_state"][t]
            mixed = [weight*x+(1-weight)*y for x, y in zip(learned, sensor)]
            check(close(mixed, move["state"]), "incorrect mixture")
        visible = likelihood(sense, .94) if sense is not None else [1.]*4
        evidence = [p if (lamp == relay) == out["passed"] else 0. for lamp, p in enumerate(visible)]
        if name == "tracker":
            a = weight*sum(x*y for x, y in zip(evidence, learned))
            b = (1-weight)*sum(x*y for x, y in zip(evidence, sensor))
            weight = .05 + .90*a/(a+b)
        posterior = distribution([x*y for x, y in zip(current, evidence)])
        prior = [.92*x + .08*(1-x)/3 for x in posterior]
    check(len(predictions) == 16, "incomplete history")
    return predictions


def verify(row):
    policies = row["policies"]
    check(set(policies) == ARMS and len(row["maps"]) == len(row["targets"]) == 16, "incomplete arms")
    for name, steps in policies.items():
        check(len(steps) == 16, "missing step")
        for t, d in enumerate(steps):
            a, b, probe = d["action"], d["initial"], d["review"]
            check(a in range(4) and b in range(4) and probe in range(6)
                  and d["passed"] is (row["maps"][t][a] == row["targets"][t]), "incorrect verdict")
            check(probe or a == b, "revised without a probe")
            check(0 <= d["confidence"] <= 1 and abs(sum(d["state"])-1) < 1e-9, "invalid forecast")
            if name in ("no_review", "bayes_no_review"):
                check(probe == 0, "unexpected review")
            if name == "always_sense":
                check(probe == 1, "missed second sensor")
            if name == "always_test":
                check(probe >= 2, "missed hardware test")
    if row["family"] not in ("burst", "compound"):
        check(policies["independent"] == policies["adaptive"], "unrelated intervention changed actions")
    for name in ("bayes", "tracker", "fixed_mix", "delayed", "no_feedback", "last_only"):
        a, b = policies["adaptive"][0], policies[name][0]
        check((a["initial"], a["review"], a["action"]) == (b["initial"], b["review"], b["action"]),
              "first decision used unavailable history")
    rebuild(row, "adaptive")
    return rebuild(row, "tracker")


def main(executable):
    directory = Path(__file__).parent/"v1"
    fit = json.loads((directory/"fit.json").read_bytes())
    check(sha256((directory/"model.json").read_bytes()).hexdigest() == fit["model"], "weight mismatch")
    seen = set()
    for mode, count in [("fit", 17), ("test", 6)]:
        data = subprocess.check_output([executable, mode, "314", "5"])
        check(len(data.splitlines()) == 5*count, "incomplete split")
        for line in data.splitlines():
            r = json.loads(line)
            check(r["world"] not in seen, "overlapping world")
            seen.add(r["world"])
            if mode == "test":
                verify(r)


if __name__ == "__main__":
    main(Path(sys.argv[1]))
