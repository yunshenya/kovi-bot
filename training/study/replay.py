"""A/A and shadow control checks. Works with the standard library alone in CI."""
from collections import defaultdict
from hashlib import sha256
import json
import math
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from data import HELD_OUT, TASKS, check, generate

RELEASE = Path(__file__).resolve().parent / "v1"


def decisions(task, values):
    if task == "T02":
        return [int(p >= .5) for p in values]
    if task == "T21":
        return [values.index(max(values))]
    return [int(values[0] > 0.)]


def score(task, raw):
    check(len(raw) == {"T02": 24, "T21": 4, "T27": 1}[task]
          and all(map(math.isfinite, raw)), "incomplete forecast")
    if task != "T02":
        return raw[0]
    return sum(raw[i] * math.prod(raw[2:i:3]) for i in range(0, 12, 3))


def replay(agent, study, directory, embedded):
    model = (directory / "models.json").read_bytes()
    digest = sha256(model).hexdigest()
    check((directory / "models.sha256").read_text().strip() == digest, "bad model checksum")
    audit = study.audit
    actual = defaultdict(list)
    with TemporaryDirectory() as work:
        def run(*args, candidate=None):
            command = [str(agent.resolve()), "study", "shadow", "--seed", str(audit["seed"]),
                       "--blocks", str(audit["blocks"]), *args]
            if candidate is not None:
                command += ["--candidate-sha256", digest]
            return json.loads(subprocess.check_output(command, cwd=work, input=candidate))

        control = run("--off", "all")
        trace = control["rule_trace"]
        check(control["versions"] == [None]*3 and trace == run("--off", "all")["rule_trace"],
              "unstable rule control")
        broken = run(candidate=model[:-1])
        check(broken["load_error"] and broken["rule_trace"] == trace
              and not any(s["suggestions"] for s in broken["streams"]), "unsafe damaged bundle")
        report = run("--export", "shadow", candidate=None if embedded else model)
        check(report["model_sha256"] == digest and not report["load_error"] and
              all(report["versions"]) and trace == report["rule_trace"], "non-neutral shadow")
        for index, disabled in enumerate(TASKS):
            partial = run("--off", disabled, candidate=None if embedded else model)
            expected = report["versions"].copy()
            expected[index] = None
            check(partial["rule_trace"] == trace and partial["versions"] == expected
                  and all(s["rows"].get("disabled", 0) == sum(s["rows"].values())
                          for s in partial["streams"] if s["task"] == disabled), "failed kill switch")

        worlds = {(t, s): iter(study.rows[t][s]) for t in TASKS for s in HELD_OUT}
        with (Path(work) / "target/yunxi-lab/shadow.jsonl").open() as lines:
            for line in lines:
                result = json.loads(line)
                task, split = result["task"], result["split"]
                group, rows = next(worlds[task, split])
                check(result["group"] == group and len(result["forecasts"]) == len(rows),
                      "shadow replay misalignment")
                check(result["actions"] == decisions(task, [r["rule"] for r in rows]),
                      "model affected rule actions")
                raw = [f["raw"] for f in result["forecasts"]]
                actual[task, split].extend(raw)
                scores = [score(task, v) for v in raw]
                proposals = decisions(task, scores)
                eligible = [f["reason"] == "eligible" for f in result["forecasts"]]
                if task == "T02":
                    actual[task, split, "eligible"].extend(eligible)
                    actual[task, split, "corrected"].extend(f["corrected_2s"] for f in result["forecasts"])
                    for f in result["forecasts"]:
                        check((f["reason"] == "drift") == (f["corrected_2s"] is not None),
                              "correction outside veto")
                if task == "T21":
                    eligible = [all(eligible)]
                check(result["proposals"] == [p if ok else None for p, ok in
                                              zip(proposals, eligible, strict=True)], "unsafe proposal")
        check(all(next(source, None) is None for source in worlds.values()), "missing worlds")
    for s in report["streams"]:
        # Latency is a local measurement, never part of a replay signature.
        del s["p95_ns"], s["max_ns"]
        if s["split"] == "test":
            check(s["suggestions"] and s["disagreements"] and not s["drift"], "empty control")
        elif s["task"] == "T02":
            check(s["drift"] and s["rows"]["drift"] > 0, "clock shift undetected")
        else:
            check(not s["suggestions"] and s["rows"]["outside"] == sum(s["rows"].values()),
                  "novel task outside support")
    report.pop("export")
    report["controls"] = ["rule_twice", "corrupted", "one_head_off_each", "rule_actions_per_world"]
    return report, actual


if __name__ == "__main__":
    agent = Path(sys.argv[1])
    study = generate(agent, blocks=24, for_training=False)
    report, _ = replay(agent, study, RELEASE, embedded=True)
    print(json.dumps(report))
