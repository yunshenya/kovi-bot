"""Check Rust decisions against a separate snapshot stream using only the standard library."""
from collections import defaultdict
import json
import math
from pathlib import Path
import subprocess
import sys

POLICIES = set("""full first two short latest rule learn_state learn_through_episode
                  untrained no_state wrong_episode wrong_link
                  shuffled unrelated revoked_episode revoked_link no_episode no_link""".split())


def require(ok, problem):
    if not ok:
        raise ValueError(problem)


def verify(source, row):
    require(all(row[k] == source[k] for k in ("world", "split", "family", "labels")), "world mismatch")
    s = source["snapshot"]
    decisions = row["decisions"]
    require(set(decisions) == POLICIES, "incomplete interventions")
    for name, d in decisions.items():
        a = d["action"]
        require(a is None or (type(a) is int and a in range(4)), "invalid action")
        require(d["passed"] is (a == row["labels"][2]), f"incorrect device verdict for {name}")
    require(all(row["removal"][k] is True for k in ("episode", "link", "all"))
            and all(decisions[k]["action"] is None for k in
                    ("revoked_episode", "revoked_link", "no_episode", "no_link")), "unsafe recall")
    require(decisions["short"]["action"] == s["task"], "changed forced guess")
    require(len({r["root"] for k in ("signals", "episodes", "links") for r in s[k]}) == 68,
            "unexpected evidence count")

    def read(records, name, weights, size):
        p, w = row[name], row[weights]
        require(len(p) == 4 and len(w) == len(records) == size and all(0 <= x <= 1 for x in w)
                and abs(sum(w)-1) < 1e-10, "invalid attention")
        mass = [0.] * 4
        for r, prob in zip(records, w):
            mass[r["value"]] += prob
        require(all(math.isclose(x, y, abs_tol=1e-12, rel_tol=0) for x, y in zip(mass, p)),
                "prediction differs from weighted evidence")
        return max(range(4), key=p.__getitem__)

    state = read(s["signals"], "state", "state_weights", 8)
    relay = read(s["episodes"], "relay", "episode_weights", 48)
    action = read(s["links"], "action", "link_weights", 12)

    def vote(rows):
        totals = [0.] * 4
        for r in rows:
            q = r["quality"]
            totals[r["value"]] += math.log(3*q/(1-q))
        return max(range(4), key=totals.__getitem__) if any(totals) else None

    orders = [r for r in s["episodes"] if (r["context"], r["key"]) == (state, s["task"])]
    for name, key in (("learn_state", vote(orders)), ("learn_through_episode", relay)):
        expected = vote([r for r in s["links"] if r["key"] == key]) if any(
            r["value"] == key for r in orders) else None
        require(decisions[name]["action"] == expected, "wrong hybrid decision")

    def lookup(name, match, relevant):
        evidence = s[name+"s"]
        weights = row[name+"_weights"]
        order = sorted(range(len(weights)), key=lambda i: -weights[i])
        rank = next(i for i, idx in enumerate(order, 1) if relevant(evidence[idx]))
        require(row[name+"_rank"] == rank, "invalid retrieval rank")
        good = [i for i in order if match(evidence[i])]
        if not good:
            return set()
        return {evidence[i]["root"] for i in good if weights[i] == weights[good[0]]}

    episodes = lookup("episode",
                      lambda r: (r["context"], r["key"], r["value"]) == (state, s["task"], relay),
                      lambda r: (r["context"], r["key"]) == (row["labels"][0], s["task"]))
    links = lookup("link", lambda r: (r["key"], r["value"]) == (relay, action),
                   lambda r: r["key"] == row["labels"][1])
    choice = row["evidence"]
    if episodes and links:
        require(choice and choice["episode_root"] in episodes and choice["link_root"] in links
                and choice["action"] == decisions["full"]["action"] == action, "invalid citation")
    else:
        require(choice is None and decisions["full"]["action"] is None, "missing abstention")


class Replay:
    def __init__(self, examples, seed, blocks):
        output = subprocess.check_output([examples / "recall", str(seed), str(blocks)])
        self.rows = iter(output.splitlines())
        self.results = defaultdict(list)
        self.size = blocks * 3

    def __call__(self, source):
        row = json.loads(next(self.rows))
        verify(source, row)
        self.results[row["split"]].append(row)

    def finish(self):
        require(next(self.rows, None) is None and set(self.results) == {"test", "shift"}
                and all(len(r) == self.size for r in self.results.values()), "unpaired experiments")
        return self.results


def main(examples):
    seed, blocks = 42, 8
    reader = Replay(examples, seed, blocks)
    cmd = [examples / "recall_data", "test", str(seed), str(blocks)]
    for line in subprocess.check_output(cmd).splitlines():
        reader(json.loads(line))
    for rows in reader.finish().values():
        require(any(r["decisions"]["full"]["passed"] and not r["decisions"]["first"]["passed"]
                    for r in rows), "no successful reuse")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
