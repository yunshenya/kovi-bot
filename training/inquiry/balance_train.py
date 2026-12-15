"""Fit a receipt filter, channel-specific risk corrections, and a spending rule."""
import argparse
from hashlib import sha256
from itertools import product
import json
from pathlib import Path

import torch

import plastic
from audit import PRICES, check
from balance_data import FIT
from blind_budget import PREMIUM
from blind_data import CONDITIONS, ROOT, FIT as BASE_FIT, population
from blind_replay import premium, route
from drift_data import symbol
from drift_evaluate import head
from drift_replay import weights
from plan_train import buy, hits, quoted
from replay import mask
from train import encode, export, select, setup

QUOTES = ("costly", "standard")
BITS = (1, 2, 4)


def examples(streams, filter_model):
    rows = []
    for stream in streams:
        state = plastic.initial(filter_model)
        for row in stream:
            if not row["passed"]:
                p = plastic.predict(filter_model, state)
                history = p+[v*v for v in p]
                rows.append(dict(x=[a+history for a in row["x"]], branches=row["branches"],
                                 tick=row["tick"], stream=row["stream"]))
            state = plastic.advance(filter_model, state, symbol(row))
    return rows


def conditions(p, prices):
    # Gini impurity is zero for a point mass, 2/3 for an even three-way split.
    return torch.cat((p, 1.-p.square().sum(-1, keepdim=True), prices.expand(len(p), -1)), -1)


@torch.no_grad()
def predict(rows, net):
    x = encode(rows)
    values = head(net, "gain", 3)(x)
    option = head(net, "option", 3)
    for name in QUOTES:
        price = torch.tensor(PRICES[name])/100
        inputs = conditions(x[:, 0, 32:35], price)
        scores = values.clone()
        scores[:, 0] += option(quoted(x, price)).clamp_min(0.)-net["reserve"]
        yield name, inputs, scores


def training(rows, net):
    # What if the first reading had to justify itself without a second one?
    # Learn the possible overstatement of continuation value only on bids
    # which could actually clear the physical price, before budget rationing.
    outcomes = hits(rows)
    gain = outcomes[:, BITS]-outcomes[:, :1]
    xs, ys = [], []
    for name, inputs, scores in predict(rows, net):
        price = torch.tensor(PRICES[name])/100
        eligible = scores[:, 0] > price+1e-12
        xs.append(inputs)
        ys.append(torch.cat((scores[:, 0]-gain, eligible), -1))
    return torch.cat(xs), torch.cat(ys)


def loss(net, x, y):
    return (net(x)-y[:, :3]).square()[y[:, 3:].bool()].mean()


def curve(scores, fees, prices):
    # Empirical demand before any same-symptom surcharge. Do not assume
    # monotonicity: a different first choice may change the second choice.
    bits = torch.tensor(BITS)
    demand = []
    for rate in PREMIUM:
        net = scores-(prices*(100+rate)/10000+fees/100)[:, None, :]
        first = buy(net[:, 0])
        second = buy(net[:, bits].masked_fill(torch.eye(3, dtype=torch.bool), -torch.inf))
        paid = first | (second*(first[:, None] == bits)).sum(-1)
        demand.append(int(((paid[:, None] & bits != 0)*prices).sum()))
    return demand


def simulate(rows, quote, budget, scale, repeat):
    prices, limit = CONDITIONS[quote]
    money = purchases = waste = benefit = 0
    stream = None
    for i, tick, key, scores, fees, certainty, outcomes in rows:
        if stream != i:
            stream, cash, last = i, limit, {}
        rate = premium(budget, prices, 179-tick, cash)*scale//100
        fee = int(repeat*certainty+.5)
        extra = [v+fee*(tick-last.get((key, k), -10) <= 5) for k, v in enumerate(fees)]
        path = route(scores, [0.]*3, 0., prices, rate, cash, extra)
        paid = mask(path)
        for k in path:
            money += prices[k]
            cash -= prices[k]
            purchases += 1
            waste += 100*(outcomes[paid]-outcomes[paid ^ (1 << k)]) <= prices[k]
            last[key, k] = tick
        benefit += 100*(outcomes[paid]-outcomes[0])
    return dict(net=benefit-money, spend=money, probes=purchases, waste=waste)


@torch.no_grad()
def calibrate(streams, observer, model, correction):
    check(len(streams) == 192, "expected two disjoint calibration halves")
    rows = examples(streams, observer)
    n = sum(row["stream"] < 96 for row in rows)
    outcomes = hits(rows).int().tolist()
    budget = dict(events=96*180, premium=PREMIUM)
    grid, selected = {}, {}
    for name, x, scores in predict(rows, model):
        fees = (correction(x).clamp(0., 1.)*100+.5).floor().int()
        budget[name] = curve(scores[:n], fees[:n], torch.tensor(PRICES[name]))
        events = [(r["stream"], r["tick"], tuple(r["x"][0][3:6]), g, f, s, h)
                  for r, g, f, s, h in zip(rows[n:], scores[n:].tolist(), fees[n:].tolist(),
                                           (1-x[n:, 3]).tolist(), outcomes[n:], strict=True)]
        grid[name] = []
        for scale, repeat in product((0, 25, 50, 75, 100, 125, 150, 175, 200), (0, 10, 20, 35)):
            trials = {k: simulate(events, k, budget, scale, repeat)
                      for k in (("costly", "larger") if name == "costly" else ("standard",))}
            # Within each quote, prefer actual net return. A small training
            # cost for unproductive probes is never deducted at evaluation.
            objective = sum(v["net"]-5*v["waste"] for v in trials.values())
            grid[name].append(dict(scale=scale, repeat=repeat, trials=trials, objective=objective))
        selected[name] = max(grid[name], key=lambda r: r["objective"])
    policy = {k: {f: v[f] for f in ("scale", "repeat")} for k, v in selected.items()}
    return dict(budget=budget, **policy), dict(grid=grid, selected=selected)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    setup()
    model, base = weights(ROOT, BASE_FIT)
    logs = []

    def batch(seed):
        streams, audit = population(args.exe, seed, FIT[seed])
        logs.append(audit)
        print(audit, flush=True)
        return streams

    observer, fit = plastic.fit(batch(50101))
    streams = batch(50111)
    parts = dict(train=examples(streams[:256], observer), validation=examples(streams[256:], observer))
    del streams
    correction, stats = select(parts, lambda rows: training(rows, model), width=3, hidden=12, objective=loss)
    del parts
    terms, calibration = calibrate(batch(50123), observer, model, correction)
    digest = sha256("".join(a["sha256"] for a in logs).encode()).hexdigest()
    result = dict(format="yunxi-balance/1", domain="synthetic", source=base["model"], dataset=digest,
                  plastic=observer, correction=export(correction), **terms)
    raw = (json.dumps(result, separators=(",", ":"), allow_nan=False)+"\n").encode()
    meta = dict(model=sha256(raw).hexdigest(), audit=logs, prices=PRICES, source=base["model"],
                torch=str(torch.__version__), observer=fit, correction=stats, calibration=calibration)
    args.dest.mkdir(exist_ok=False)
    (args.dest/"model.json").write_bytes(raw)
    (args.dest/"model.sha256").write_text(meta["model"]+"\n")
    (args.dest/"fit.json").write_text(json.dumps(meta, sort_keys=True, indent=2, allow_nan=False)+"\n")
    print(meta["model"], calibration["selected"], flush=True)


if __name__ == "__main__":
    main()
