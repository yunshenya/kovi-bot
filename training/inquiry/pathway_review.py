"""Audit joint forecasts and intervene on just the second choice at the same opening balance."""
import argparse
import json
from pathlib import Path

import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws, interval
from outlook_budget import opportunities, predictions
from pathway_budget import positive, second_choice
from pathway_data import STREAMS, TEST, population
from pathway_evaluate import offers, plan, scores
from pathway_replay import load
from regret_train import augment
from replay import mask
from scarcity_train import batch
from tempo_train import BITS
from train import setup

PRICES, _ = CONDITIONS["costly"]
BITS_ARRAY = np.array(BITS)
PAIRS = BITS_ARRAY[:, None] | BITS_ARRAY


def error_stats(target, estimate, alternative, valid, stream, weights):
    """One vote per feasible ordered option. Re-sample whole streams, not cells."""
    actual, forecast, base = target[valid], estimate[valid], alternative[valid]
    loss = (forecast-actual)**2
    reference = (base-actual)**2
    items = np.broadcast_to(stream.reshape((-1,)+(1,)*(valid.ndim-1)), valid.shape)[valid]
    n = np.bincount(items, minlength=weights.shape[1])
    diff = np.bincount(items, weights=loss-reference, minlength=len(n))
    check(len(loss) and (weights@n > 0).all(), "empty price support")
    return dict(count=len(actual), positive=int((actual > 0).sum()), predicted_positive=int((forecast > 0).sum()),
                true_positive=int(((actual > 0) & (forecast > 0)).sum()),
                actual=float(actual.mean()), forecast=float(forecast.mean()), mse=float(loss.mean()),
                zero_mse=float((actual**2).mean()), alternative_mse=float(reference.mean()),
                paired_mse=interval((loss-reference).mean(), (weights@diff)/(weights@n)))


def forecasts(hits, cash, root, child, follow, stream, weights):
    """Reconstruct the realized continuation without taking the best observed branch."""
    valid = follow >= 0
    choice = second_choice(child, follow)
    taken = (choice[..., None] == np.arange(3))
    delta = hits-hits[:, :1]
    value = delta.sum(-1)+.25*delta[..., 1]
    joint, direct = value[:, PAIRS], value[:, BITS]
    continuation = ((joint-direct[..., None]-follow)*taken).sum(-1)
    # Alternative forecasts use information available before any purchase.
    single = root[..., 0]
    fixed = np.where(valid, root[..., 2:5]-single[..., None]-follow, 0.).max(-1)
    sum_single = single[:, :, None]+single[:, None, :]
    price = np.array(PRICES)/100
    single_net = np.where(cash[:, None] >= PRICES, delta[:, BITS].sum(-1)-price, 0.)
    best = single_net.max(-1).clip(min=0)
    gap = delta[:, PAIRS].sum(-1)-price[:, None]-price-best[:, None, None]
    after = child[..., :3]+.25*child[..., 3:6]
    return dict(
        joint_vs_sum=error_stats(joint, root[..., 2:5], sum_single, valid, stream, weights),
        pair_gap_vs_zero=error_stats(gap, root[..., 5:8], np.zeros_like(gap), valid, stream, weights),
        continuation_vs_fixed=error_stats(continuation, root[..., 1], fixed, valid.any(-1), stream, weights),
        conditional_vs_unread=error_stats(joint-direct[..., None], after, root[..., 2:5]-single[..., None],
                                         valid, stream, weights))


def order_effect(hits, follow, child, focus, paths):
    """Force only the first action. Keep the actual wallet and learned follow-up."""
    eligible, _ = opportunities(hits, PRICES)
    required = eligible.any(1) & ~eligible[:, BITS].any(1)
    possible = eligible[:, PAIRS] & (follow >= 0) & required[:, None, None]
    values = child.copy()
    if focus is not None:
        values[..., :3] += 3/(1+np.exp(-focus[:, 1:]))
    second = second_choice(values, follow)
    success = possible & (second[..., None] == np.arange(3))
    chosen = np.array([p[0] if p else -1 for p in paths])[:, None] == np.arange(3)
    offered = possible.any(2)
    can_finish = success.any(2)
    bought = (chosen & offered).any(1)
    complete = (chosen & can_finish).any(1)
    check(np.array_equal(complete, required & eligible[np.arange(len(paths)), [mask(p) for p in paths]]),
          "inconsistent conditional purchase")
    return dict(required=int(required.sum()), affordable=int(offered.any(1).sum()), opened=int(bought.sum()),
                completed=int(complete.sum()), forced_first_possible=int(can_finish.any(1).sum()),
                exactly_one_start=int((can_finish.sum(1) == 1).sum()),
                recoverable_after_wrong_order=int((bought & ~complete & can_finish.any(1)).sum()),
                available_by_order=possible.sum(0).tolist(), completions_by_order=success.sum(0).tolist())


def compare(paths, locked, hits, stream, weights):
    """Apply the precommitment rule to the conditional policy's opening states."""
    check(all(p[:1] == q[:1] for p, q in zip(paths, locked, strict=True)), "different first purchases")
    cost = np.array([sum(p for j, p in enumerate(PRICES) if m & (1 << j)) for m in range(7)])
    a, b = (np.array([mask(p) for p in group]) for group in (paths, locked))
    rows = np.arange(len(paths))
    difference = hits[rows, a]-hits[rows, b]
    spent = cost[a]-cost[b]
    net = 100*difference.sum(-1)-spent
    n = np.bincount(stream, minlength=weights.shape[1])
    sums = np.bincount(stream, weights=net/100, minlength=len(n))
    length = np.array([len(p)-len(q) for p, q in zip(paths, locked, strict=True)])
    return dict(add=int((length > 0).sum()), cancel=int((length < 0).sum()),
                redirect=int(((a != b) & (length == 0)).sum()),
                better=int((net > 0).sum()), worse=int((net < 0).sum()), spent=int(spent.sum()),
                net=int(net.sum()), later=int(difference[:, 1].sum()),
                paired_net=interval(net.mean()/100, (weights@sums)/(weights@n)))


def unread(paths, follow, probability, possible, rare=None):
    """Use the very same conditional network, averaging over lamps before choosing j."""
    paid = np.array([i for i, path in enumerate(paths) if path], dtype=int)
    first = np.array([paths[i][0] for i in paid], dtype=int)
    cost = follow[paid, first]
    gain = possible[..., :3]+.25*possible[..., 3:6]
    if rare is not None:
        gain += 3/(1+np.exp(-rare))
    margin = np.where(cost[:, None] >= 0, gain-cost[:, None], -np.inf)
    actions = positive(margin)
    average = (probability[..., None]*gain).sum(1)
    decision = positive(np.where(cost >= 0, average-cost, -np.inf))
    alternative = [[] for _ in paths]
    for i, a, b in zip(paid, first, decision, strict=True):
        alternative[i] = [int(a)] if b < 0 else [int(a), int(b)]
    varied = (actions != actions[:, :1]).any(1)
    return alternative, dict(purchased=len(paid), sensitive=int(varied.sum()),
                             by_channel=[dict(purchased=int((first == k).sum()),
                                              sensitive=int(((first == k) & varied).sum())) for k in range(3)])


def blind_control(model, observer, focus, paths, follow, rows, features):
    # Index only the first action. Do not reveal any real reading to the observer.
    paid = [i for i, p in enumerate(paths) if p]
    selected = [paths[i][0] for i in paid]
    if not paid:
        return paths, dict(purchased=0, sensitive=0, by_channel=[dict(purchased=0, sensitive=0) for _ in BITS])
    contexts = [rows[i]["context"] for i in paid]
    blank = features[paid, :1]
    prob, _, child = predictions(observer, dict(heads=model["after"]), contexts, blank)
    index = np.arange(len(paid)), selected
    rare = None
    if focus is not None:
        _, _, logit = predictions(observer, dict(heads=[focus["after"]]), contexts, blank, width=3)
        rare = logit.numpy()[index]
    return unread(paths, follow, prob[index], child.numpy()[index], rare)


def review(exe, seed, model, previous, focus, count=STREAMS):
    streams, audit = population(exe, seed, count, held=True)
    rows = [r for s in streams for r in s if not r["passed"]]
    x, hits, order, labels = batch(streams, *previous[:2])
    features = augment(x, [r["context"] for r in rows])
    child, detectors = scores(model, focus, features)
    hits, stream = hits.numpy(), order[:, 0]
    weights = draws(np.arange(count))
    result = dict(audit=audit)
    for name, control in (("pathway", "commit"), ("focused", "locked")):
        runs = [r["runs"][0] for r in rows]
        cash = np.array([r[name]["before"] for r in runs])
        paths = [r[name]["path"] for r in runs]
        curve, start, follow, root = offers(model, previous[2], PRICES, cash[:, None], labels[tuple(order.T)],
                                            179-order[:, 1], features[:, 0].numpy(), [name])
        start, follow, root = start[:, 0], follow[:, 0], root[:, 0]
        locks = []
        for i, run in enumerate(runs):
            args = start[i], follow[i], root[i], child[i], detectors[i]
            check(plan(curve, PRICES, cash[i], name, *args) == paths[i], "review disagrees with Rust")
            route = plan(curve, PRICES, cash[i], control, *args)
            if run[control]["before"] == cash[i]:
                check(route == run[control]["path"], "different commitment at the same balance")
            locks.append(route)
        result[name] = dict(order=order_effect(hits, follow, child, detectors if name == "focused" else None, paths),
                            local=compare(paths, locks, hits, stream, weights))
        blind, sensitivity = blind_control(model, previous[3], focus if name == "focused" else None,
                                           paths, follow, rows, features)
        result[name]["before_reading"] = dict(**sensitivity, **compare(paths, blind, hits, stream, weights))
        if name == "pathway":
            result["forecasts"] = forecasts(hits, cash, root, child, follow, stream, weights)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    model, info, previous, focus, record = load()
    result = dict(model=info["model"], focus=record["model"], prices=PRICES,
                  populations={s: review(args.exe, s, model, previous, focus) for s in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
