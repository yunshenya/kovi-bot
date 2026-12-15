"""Replay regime probabilities, probe paths and invoices using only the standard library."""
import math
from pathlib import Path
import sys

from audit import check
from drift_replay import joined, verify_choice, weights
from joint_data import COST, DYNAMIC, FIT, QUOTA, ROOT, population
from lead_filter import valid_net
from replay import forward, mask
from return_replay import compare
from revert_data import BLOCK, ROOT as REVERT
from revert_replay import forecasts, load as parents, quota_rule, verify_accounts
from tempo_replay import verify_head


def validate(model, info, source):
    check(set(model) == {"format", "domain", "dataset", "source", "balance", "joint", "detached"}
          and model["format"] == "yunxi-joint/1" and model["domain"] == "synthetic"
          and model["source"] == source and model["balance"] == (REVERT/"balance.sha256").read_text().strip(),
          "wrong joint model lineage")
    a, b, dev, timing = info["audit"]
    check(info["counts"] == [a["failures"]+b["failures"], dev["failures"], timing["failures"]]
          and all(0 < r["failures"] <= r["events"] == r["streams"]*180 for r in info["audit"])
          and (info["seed"], info["batch"], info["epochs"], info["patience"]) == (67, 2048, 32, 6)
          and set(info["runs"]) == {"joint", "detached"}, "wrong training split or settings")
    for key, run in info["runs"].items():
        net = model[key]
        cuts, scores = net["cutoffs"], run["scores"]
        check(set(net) == {"observer", "action", "cutoffs"} and valid_net(net["observer"], 6)
              and valid_net(net["action"], 21) and len(cuts) == BLOCK-1
              and all(type(v) is float and math.isfinite(v) for v in cuts)
              and sorted(cuts) == cuts == run["cutoffs"], "wrong joint network or timing")
        check(0 < len(scores) <= info["epochs"] and all(math.isfinite(v) for v in scores)
              and min(scores) == run["validation"] and scores.index(min(scores))+1 == run["epoch"],
              "wrong validation selection")
        best = 0
        for i, value in enumerate(scores):
            if value < scores[best]:
                best = i
            stopped = i-best >= info["patience"]
            check(not stopped or i+1 == len(scores), "trained past early stop")
        check(stopped or len(scores) == info["epochs"], "incomplete training")


def load():
    models, logs, reviewer, previous = parents(True)
    model, info = weights(ROOT, FIT)
    validate(model, info, previous["model"])
    return models, model, logs, reviewer, previous, info


def update(prior, delta):
    logits = [math.log(p)+v for p, v in zip(prior, delta, strict=True)]
    weights = [math.exp(v-max(logits)) for v in logits]
    return [v/sum(weights) for v in weights]


def prediction(net, z):
    residual = forward(net["observer"], z)
    now, later = (update(z[:3], v) for v in (residual[:3], residual[3:]))
    return dict(p=[.8*a+.2*b for a, b in zip(now, later, strict=True)], now=now, later=later)


def predictions(rows, models, model):
    for r, (x, result, _, seen, past, gap) in zip(rows, forecasts(rows, *models), strict=True):
        z = x[:3]+result["p"]+x[6:]
        estimate = prediction(model["joint"], z)
        estimate["detached"] = prediction(model["detached"], z)["p"]
        error = max(gap, compare(seen.pop("joint"), estimate), compare(seen, past))
        yield r, estimate, x[:3], result["p"], error


def verify_stream(rows, models, model, *, cost=False):
    dynamic, quota = (COST, ()) if cost else (DYNAMIC, QUOTA)
    error = 0.
    for r, estimate, original, previous, gap in predictions(rows, models, model):
        error = max(error, gap)
        if not r["passed"]:
            priors = [estimate["p"], estimate["detached"], original, [1/3]*3, previous]
            values = [*priors[:4], priors[0], priors[4]] if cost else priors*2
            r["priors"] = dict(zip(dynamic+quota, values, strict=True))
    verify_accounts(rows, models[2], models[3], models[-3]["policy"], dynamic, quota)
    return error


def bid(net, x, prior, weight):
    out = forward(net["action"], x)
    posterior = update(prior, out[:3])
    return [sum(p*(out[3+6*i+k]+weight*out[6+6*i+k]) for i, p in enumerate(posterior)) for k in range(3)]


def choose(r, run, name, bids, cuts):
    if name in QUOTA:
        if name not in r["available"]:
            return []
        pos = r["ordinal"] % BLOCK
        return [2] if pos == BLOCK-1 or bids[0][2] >= cuts[-1-pos] else []
    record, prices = run[name], run["prices"]
    path, cash = [], record["before"]
    for _ in range(2):
        values = bids[1+path[0] if path else 0]
        high, take = 0., None
        for i, cost in enumerate(prices):
            value = values[i]-cost*(100+record["premium"])/10000
            if cost <= cash and i not in path and value > high+1e-12:
                high, take = value, i
        if take is None:
            break
        path.append(take)
        cash -= prices[take]
    return path


def arms(cost):
    # The two wallets in each original pair see the same beliefs and bids.
    for i, (name, slot) in enumerate(zip(DYNAMIC[:-1], QUOTA[:-1], strict=True)):
        key = "detached" if name == "detached" else "joint"
        if cost:
            yield (COST[i],), key, 1
        else:
            yield (name, slot), key, 3
    if cost:
        yield ("joint",), "joint", 3


def verify_arms(r, base, diagnostic, model, controls):
    for names, key, weight in controls:
        net = model[key]
        state = r["states"][names[0]]
        bids = [bid(net, r["x"][m], state[:3], weight) for m in (0, 1, 2, 4)]
        for arm in names:
            for run in r["runs"]:
                path = choose(r, run, arm, bids, net["cutoffs"])
                logits = forward(diagnostic, r["x"][mask(path)]+state)
                peak = max(logits)
                confidence = 1/sum(math.exp((v-peak)/base["temperature"]) for v in logits)
                verify_choice(run[arm], path, logits.index(peak)+1, confidence, base["threshold"])


def replay(exe, cost):
    models, model, *_ = load()
    base, policy = models[0], models[-3]["policy"]
    heads = [joined(h) for h in policy["heads"]]
    diagnostic = joined(base["cause"])
    quota = quota_rule(models[-1]["cutoffs"])
    streams, _ = population(exe, 53, 4, held=True, cost=cost)
    for rows in streams:
        verify_stream(rows, models, model, cost=cost)
        for r in rows:
            if r["passed"]:
                continue
            verify_head(r, "legacy", base, diagnostic, heads, policy, "horizon")
            if not cost:
                verify_head(r, "previous", base, diagnostic, heads, policy, "horizon", rule=quota)
            verify_arms(r, base, diagnostic, model, arms(cost))


if __name__ == "__main__":
    for intervention in (False, True):
        replay(Path(sys.argv[1]), intervention)
