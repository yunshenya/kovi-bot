"""High-price diagnostics at the launch account's pre-purchase balance."""
import argparse
import json
from pathlib import Path

import numpy as np
import torch

from audit import PRICES, best, check
from drift_metrics import draws
from launch_budget import scores
from launch_data import STREAMS, TEST, population
from launch_replay import load
from launch_train import forecast, inputs, networks, offer, prepare
from metrics import BOOTSTRAP_SEED, DRAWS
from orient_data import ORDERS
from orient_review import contrast
from orient_train import predict, tagged
from outlook_budget import opportunities
from pathway_budget import positive, tariff
from replay import mask
from scarcity_train import batch
from tempo_train import BITS
from train import setup

P = np.array(PRICES["costly"])
COST = np.array([sum(v for i, v in enumerate(P) if m & (1 << i)) for m in range(7)])


def measure(y, total, extra, available, group, stream, weights):
    win = total > 0
    p = 1/(1+np.exp(-y[..., 0]))
    up, down = y[..., 1].clip(0, 5), y[..., 2].clip(0, 7)
    inc = np.where(available, y[..., 4], 0.)
    solo = y[..., 3]
    risk = p*up-(1-p)*down
    mean = (risk+solo+inc)/2

    def avg(values, selected=group):
        return float(values[selected].mean()) if selected.any() else None

    def diff(a, b):
        delta = np.where(group, (a-total)**2-(b-total)**2, 0.)
        return contrast(delta.sum(1), group.sum(1), stream, weights)

    return dict(count=int(group.sum()), wins=int((group & win).sum()),
                predicted_probability=avg(p), actual_probability=avg(win),
                brier=avg((p-win)**2), predicted_win=avg(up, group & win), win=avg(total, group & win),
                predicted_loss=avg(down, group & ~win), loss=avg(-total, group & ~win),
                predicted_downside=avg((1-p)*down), downside=avg((-total).clip(min=0)),
                predicted_net=avg(mean), net=avg(total), predicted_extra=avg(inc), extra=avg(extra),
                extra_mse=avg((inc-extra)**2), zero_extra_mse=avg(extra**2),
                net_mse=avg((mean-total)**2), versus_solo_mse=diff(mean, solo),
                versus_optimistic_mse=diff(mean, (p*up+solo+inc)/2))


def diagnose(hits, follow, bids, value, first, cash, chosen, stream, weights):
    # Price every affordable first action using its actual frozen follow-up.
    # Independently recover path outcomes in cents, including negative extensions.
    second = positive(np.where(follow >= 0, bids-follow, -np.inf))
    path = np.array(BITS) | np.array([*BITS, 0])[second]
    net = 100*hits.sum(-1)-COST
    rows = np.arange(len(hits))
    actual = net[rows[:, None], path]
    total = (actual-net[:, :1])/100
    added = (actual-net[:, BITS])/100
    affordable = cash[:, None] >= P
    selected = first[:, None] == np.arange(3)
    check((~selected | affordable).all() and np.array_equal(np.where(first < 0, 0, path[rows, first]), chosen),
          "launch path inconsistent with realized continuation")
    eligible, minimum = opportunities(hits, P)
    necessary = eligible.any(1) & ~eligible[:, BITS].any(1) & (minimum <= cash)
    reachable = eligible[rows[:, None], path] & affordable & necessary[:, None]
    options = reachable.sum(1)
    available = (follow >= 0).any(-1)
    summary = {name: measure(value, total, added, available, group, stream, weights)
               for name, group in (("affordable", affordable), ("launched", selected),
                                   ("continued", selected & (second >= 0)))}
    summary["necessary"] = dict(affordable=int(necessary.sum()), reachable=int((options > 0).sum()),
                                one_way=int((options == 1).sum()), missed_at_gate=int(((options > 0) & (first < 0)).sum()),
                                completed=int((reachable & selected).sum()))
    # Post-hoc only. Even with no reserve, floor or loss multiplier, does the
    # model give a positive net estimate to any actually reachable opening?
    missed = (options > 0) & (first < 0)
    raw = scores(value, 0., available, 100, 0, 0)
    summary["missed_gate"] = dict(
        any_reachable_positive=int((missed & (reachable & (raw > 1e-12)).any(1)).sum()),
        all_reachable_nonpositive=int((missed & ~(reachable & (raw > 1e-12)).any(1)).sum()))
    return summary


def review(exe, seed, model, previous, count=STREAMS):
    streams, audit = population(exe, seed, count, held=True)
    parent, _, priority, _, path = previous
    parents = path[2]
    rows = [r for s in streams for r in s if not r["passed"]]
    contexts = [r["context"] for r in rows]
    wallets = [r["runs"][0]["launch"] for r in rows]
    cash = np.array([w["before"] for w in wallets])
    opening = np.array([w["premium"] for w in wallets])
    data = batch(streams, *parents[:2])
    empty, hits, bids, order, labels = prepare((contexts, data), parent, "costly")
    follow = offer(P.tolist(), cash, tariff(parents[2]["costly"]), labels[tuple(order.T)], 179-order[:, 1])
    value = forecast(networks(model["heads"]), inputs(empty, True, follow))
    curve = model["costly"]
    estimate = scores(value, opening[:, None]*P/10000, (follow >= 0).any(-1),
                      curve["loss"], curve["future"], curve["floor"])
    first = positive(np.where(cash[:, None] >= P, estimate, -np.inf))
    check(first.tolist() == [(w["path"] or [-1])[0] for w in wallets], "inconsistent launch gate")
    weights = np.vstack((np.ones(count, int), draws(np.arange(count))))
    result = diagnose(hits, follow, bids, value, first, cash, np.array([mask(w["path"]) for w in wallets]),
                      order[:, 0], weights)
    logits = predict(priority["heads"], tagged(torch.from_numpy(empty), True))
    winner = np.array([best(row) for row in logits])
    i, j = np.array(ORDERS)[winner].T
    active = (logits[np.arange(len(value)), winner] >= priority["costly"]) & (P[i]+P[j] <= cash)
    v = value[np.arange(len(value)), i]
    downside = (1-1/(1+np.exp(-v[:, 0])))*v[:, 2].clip(0, 7)
    result["alerts"] = dict(affordable=int(active.sum()), passed=int((active & (downside <= .25)).sum()))
    return dict(audit=audit, **result)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    model, info, previous = load()
    report = dict(model=info["model"], prices=P.tolist(),
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={s: review(args.exe, s, model, previous) for s in TEST})
    print(json.dumps(report, sort_keys=True, indent=2, allow_nan=False))
