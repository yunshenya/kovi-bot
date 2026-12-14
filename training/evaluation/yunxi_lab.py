#!/usr/bin/env python3
"""Audit a complete synthetic --evaluate export. Run from the workspace root."""
import hashlib
import itertools
import json
import os
import re
import stat
import sys
from collections import Counter, defaultdict

BASELINES = ("discovery normal noise sparse optimize impossible outside recovery delayed "
             "lost revoked verifierfault reversal").split()
BRANCHES = dict(practice="discovery", retained="transfer", removed="transfer",
                revoked="transfer", shift="shift", reversal="reversal")
EXPECTED = {("baseline", case) for case in BASELINES} | set(BRANCHES.items())
FEATURES = {"independent_batches", "disagreeing_batches", "records", "replayed_records",
            "total_work", "available_skills"}
CAPABILITY = {"effect", "version", "cost", "online", "granted"}
LABEL = {"Pass": True, "Fail": False}
SPLITS = ("train", "validation", "calibration", "test")
PRACTICE_MASK = 0xd1b54a32d192ed03
REST_TICKS = 11  # catalog + eight batches + two replayed deliveries in schema 1


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def uint(value):
    return type(value) is int and 0 <= value < 2**64


def unique_object(fields):
    data = dict(fields)
    require(len(data) == len(fields), "duplicate JSON key")
    return data


def read_slot(name):
    require(re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", name), "invalid slot")
    flags = os.O_RDONLY | os.O_NOFOLLOW
    target = os.open("target", flags | os.O_DIRECTORY)
    try:
        lab = os.open("yunxi-lab", flags | os.O_DIRECTORY, dir_fd=target)
        try:
            fd = os.open(name + ".jsonl", flags | os.O_NONBLOCK, dir_fd=lab)
        finally:
            os.close(lab)
    finally:
        os.close(target)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and
                0 < info.st_size <= 256 << 20, "invalid export file")
        for line in iter(lambda: stream.readline(1 << 20), b""):
            require(line.endswith(b"\n"), "oversize or truncated line")
            row = json.loads(line, object_pairs_hook=unique_object)
            require(uint(row["pair_seed"]), "invalid pair seed")
            yield row


def episode(rows, counts):
    header = rows[0]
    terminal = header["terminal"]
    pair = header["pair_seed"]
    seed = pair ^ PRACTICE_MASK if header["branch"] == "practice" else pair
    events = [r["event"] for r in rows]
    routes = {}
    remaining = 12
    last = 0
    goal = next((e["goal"] for e in events if e["goal"] is not None), None)
    for tick, (row, event) in enumerate(zip(rows, events), 1):
        require(row["source"] == "synthetic" and row["policy"] == "version-space-v1"
                and uint(row["schema"]) and row["schema"] == 1 and uint(row["seed"])
                and row["seed"] == seed and row["initial_budget"] == 12
                and row["terminal"] == terminal and row["paused"] is False, "wrong run metadata")
        d, evidence = event["decision"], event["evidence"]
        require(all(map(uint, (event["sequence"], d["id"], d["cutoff_at"], event["available_at"],
                               event["occurred_at"], evidence["available_at"], d["remaining"])))
                and tick == event["sequence"] == d["id"] == d["cutoff_at"] == event["available_at"]
                and 0 <= event["occurred_at"] <= tick and 0 <= evidence["available_at"] <= tick
                and d["remaining"] == remaining, "sequence, time or budget mismatch")
        x = d["inputs"]
        require(x.keys() == FEATURES | {"capabilities"} and all(uint(x[k]) for k in FEATURES)
                and all(c.keys() == CAPABILITY and c["effect"] in ("Measure", "Check")
                        and uint(c["version"]) and uint(c["cost"])
                        and type(c["online"]) is type(c["granted"]) is bool
                        for c in x["capabilities"]), "unsafe decision inputs")
        action, outcome, end = d["action"], event["outcome"], event["settled_at"]
        verdict = outcome.get("Checked") if isinstance(outcome, dict) else None
        require(row["verified"] is LABEL.get(verdict), "invalid binary label")
        if action is None:
            require(end is None and outcome is None, "orphan result")
            continue
        cap = action["capability"]
        require(goal and goal == event["goal"] and action["goal_id"] == goal["id"]
                and len(set(goal["roots"])) == len(goal["roots"]) > 0 and goal["budget"] == 12
                and tick == action["id"] == action["issued_at"] and action["attempt"] == 1
                and last <= tick < action["expires"] <= goal["deadline"]
                and cap in x["capabilities"] and cap["online"] and cap["granted"]
                and 0 < cap["cost"] <= remaining, "invalid dispatch")
        remaining -= cap["cost"]
        revision = action["revision"]
        require(uint(revision) and revision >= max(routes, default=1)
                and routes.get(revision) is None, "invalid route revision")
        routes[revision] = verdict
        operation = action["operation"]
        require((cap["effect"] == "Measure" and list(operation) == ["Probe"] and verdict is None)
                or (cap["effect"] == "Check" and list(operation) == ["Submit"]
                    and operation["Submit"] in d["candidates"]), "operation mismatch")
        require((end is None) == (outcome is None), "missing settlement")
        if end is None:
            require(terminal == {"Unresolved": "Unknown"} and len(events) >= action["expires"],
                    "unsettled action before timeout")
            last = len(events) + 1
            continue
        require(outcome in ("NoEvidence", "Denied", "Unavailable")
                or (isinstance(outcome, dict) and len(outcome) == 1 and
                    ((cap["effect"] == "Measure" and "Measured" in outcome)
                     or (cap["effect"] == "Check"
                         and verdict in ("Pass", "Fail", "Fault", "Unknown", "Insufficient")))),
                "invalid result kind")
        require(tick < end < action["expires"] and end <= len(events), "invalid settlement time")
        last = end
        if verdict in LABEL or isinstance(outcome, dict) and "Measured" in outcome:
            proof = events[end - 1]["evidence"]
            grade = "Independent" if verdict in LABEL else "Experiment"
            require(proof["action_id"] == tick and proof["grade"] == grade
                    and proof["available_at"] == end and proof["roots"] == goal["roots"],
                    "missing correlated evidence")
        elif verdict is not None:
            require(terminal == {"Unresolved": verdict}, "inconsistent verifier result")

    # A successful replacement cannot relabel the previous plan revision.
    accepted = terminal == "Accepted"
    final = events[-1]["decision"]
    require(accepted == ("Pass" in routes.values()) and final["action"] is None
            and (accepted and final["reason"] == "independent_pass"
                 or terminal == "Observing" and len(events) == REST_TICKS and goal is None
                 or isinstance(terminal, dict) and terminal["Unresolved"]
                 in ("Fail", "Fault", "Unknown", "Insufficient")
                 and final["reason"] not in ("clock", "await_provider")),
            "incomplete episode or inconsistent terminal")
    counts["switches"] += max(0, len(routes) - 1)
    for rev, result in routes.items():
        if result not in LABEL:
            counts["duration_right_censored"] += 1
            if rev != max(routes):
                result = "Aborted"
            elif isinstance(terminal, dict):
                result = terminal["Unresolved"]
            else:
                result = "Unknown"
            require(result in ("Aborted", "Insufficient", "Fault", "Unknown"), "invalid censoring")
        counts[result] += 1
    counts["no_route"] += int(not routes)
    return accepted, 12 - remaining, goal


def audit(rows):
    counts, splits, savings = Counter(), dict.fromkeys(SPLITS, 0), Counter()
    seen = set()
    total = 0
    for pair, group in itertools.groupby(rows, lambda r: r["pair_seed"]):
        require(pair not in seen and (pair ^ PRACTICE_MASK) not in seen, "overlapping pair")
        seen.add(pair)
        # All revisions, repeated observations and counterfactuals share a fold.
        bucket = int.from_bytes(hashlib.sha256(str(pair).encode()).digest(), "big") % 100
        fold = ("train" if bucket < 60 else "validation" if bucket < 75 else
                "calibration" if bucket < 85 else "test")
        splits[fold] += 1
        runs = defaultdict(list)
        for row in group:
            key = row["branch"], row["case"]
            require(key in EXPECTED and len(runs[key]) < REST_TICKS + 24, "invalid episode")
            runs[key].append(row)
            total += 1
        require(runs.keys() == EXPECTED, "incomplete or unexpected branch set")
        results = {k: episode(v, counts) for k, v in runs.items()}
        retained, removed, practice = [results[b, BRANCHES[b]] for b in ("retained", "removed", "practice")]
        require(retained[2] == removed[2], "different transfer goals")
        savings["revoked_matches_removal"] += int(
            [r["event"] for r in runs["removed", "transfer"]]
            == [r["event"] for r in runs["revoked", "transfer"]])
        savings["practice_cost"] += practice[1]
        if retained[0] and removed[0]:
            savings["both_pass"] += 1
            savings["gross_saved"] += removed[1] - retained[1]
            savings["cheaper"] += int(removed[1] > retained[1])
        else:
            savings["incomparable"] += 1
    require(seen, "empty export")
    savings["net_one_reuse"] = (None if savings["incomparable"] else
                              savings["gross_saved"] - savings["practice_cost"])
    return {"pairs": len(seen), "rows": total, "split_by_pair": splits, "T21_by_revision": counts,
            "T27_cost_only": savings, "fit_allowed": False,
            "limits": "Only observed routes and paired cost at one reuse. Deterministic synthetic "
                      "policy cannot identify untried route outcomes or long-term learning gains."}


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: python3 training/evaluation/yunxi_lab.py SLOT")
    try:
        print(json.dumps(audit(read_slot(sys.argv[1])), sort_keys=True))
    except (OSError, KeyError, TypeError, ValueError, IndexError, AttributeError, RecursionError) as exc:
        sys.exit(f"invalid lab export: {exc}")
