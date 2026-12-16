"""Inspect orientation, sparse positive detection and same-balance interventions at high cost."""
import argparse
import json
from pathlib import Path

import numpy as np

from audit import check
from blind_data import CONDITIONS
from drift_metrics import draws
from metrics import BOOTSTRAP_SEED, DRAWS
from orient_budget import continuation, positive, rare
from orient_data import ORDERS, REFERENCE, REVERSE, STREAMS, TEST, WEIGHT, population
from orient_evaluate import outputs
from orient_replay import load, priority_order, route
from outlook_budget import opportunities
from pathway_review import compare
from regret_train import augment
from replay import mask
from scarcity_train import batch
from tempo_train import BITS
from train import setup
from trust_metrics import paired

PRICES, _ = CONDITIONS["costly"]
FIRST, LAST = zip(*ORDERS, strict=True)
PAIR = [BITS[i] | BITS[j] for i, j in ORDERS]
COST = np.array([sum(price for j, price in enumerate(PRICES) if m & (1 << j)) for m in range(7)])


def contrast(difference, denominator, stream, weights):
    a = np.bincount(stream, weights=difference, minlength=weights.shape[1])
    b = np.bincount(stream, weights=denominator, minlength=weights.shape[1])
    n = weights@b
    return paired((weights@a)/n) if (n > 0).all() else None


def reference(child, hits):
    # Derive labels independently from the seven executed branches in cents.
    net = 100*hits.sum(-1)-COST
    gap = (net[:, PAIR]-net[:, [0, *BITS]].max(1)[:, None]).clip(min=0)
    eligible, _ = opportunities(hits, PRICES)
    necessary = eligible[:, PAIR] & ~eligible[:, BITS].any(1, keepdims=True)
    scores = continuation(child, REFERENCE)-np.asarray(PRICES)/100
    follow = positive(np.where(np.eye(3), -np.inf, scores))
    realized = gap*(follow[:, FIRST] == LAST)
    return realized/100, necessary & (realized > 0)


def ranking(score, success, training, stream, weights):
    """Compare against always opening the more frequent direction for that pair."""
    winner = success & ~success[:, REVERSE]
    baseline = np.asarray(training)
    reverse = score[:, REVERSE]
    right = ((score > reverse)+.5*(score == reverse))*winner
    fixed = ((baseline > baseline[list(REVERSE)])+.5*(baseline == baseline[list(REVERSE)]))*winner
    n = winner.sum(1)
    return dict(only_one=int(n.sum()), positive_by_order=success.sum(0).tolist(),
                one_way_by_order=winner.sum(0).tolist(), correct=float(right.sum()),
                fixed_correct=float(fixed.sum()), correct_by_order=right.sum(0).tolist(),
                against_half=contrast(right.sum(1)-.5*n, n, stream, weights),
                against_fixed=contrast((right-fixed).sum(1), n, stream, weights))


def average_precision(scores, labels):
    """Evaluate all thresholds, grouping equal scores before computing precision."""
    if not labels.any():
        return None
    # Ignore last-bit differences across inference backends in this diagnostic.
    scores = np.round(scores, decimals=10)
    order = np.argsort(-scores.ravel())
    ordered = scores.ravel()[order]
    end = np.r_[ordered[:-1] != ordered[1:], True]
    hits = labels.ravel()[order].cumsum()[end]
    precision = hits / (1+np.flatnonzero(end))
    return float(precision @ np.diff(hits, prepend=0) / hits[-1])


def detection(scores, labels):
    return dict(base_rate=float(labels.mean()), average_precision=average_precision(scores, labels),
                by_order=[average_precision(s, t) for s, t in zip(scores.T, labels.T, strict=True)])


def forecasting(y, gain, training, stream, weights):
    p = 1/(1+WEIGHT*np.exp(-y[:, 9:15]))
    value = rare(y[:, 9:15], y[:, 15:21])
    hit = gain > 0
    symmetric = (value+value[:, REVERSE])/2
    error = (value-gain)**2
    pooled = (symmetric-gain)**2
    size = (len(value)+199)//200
    top = np.argsort(-value.max(1), kind="stable")[:size]
    order = value[top].argmax(1)
    return dict(candidates=value.size, positives=int(hit.sum()), probability=float(p.mean()),
                mean_positive=float(hit.mean()), brier=float(((p-hit)**2).mean()),
                gain=float(gain.mean()), prediction=float(value.mean()), mse=float(error.mean()),
                symmetric_mse=float(pooled.mean()), zero_mse=float((gain**2).mean()),
                paired_mse=contrast((error-pooled).mean(1), np.ones(len(value)), stream, weights),
                top=dict(count=size, profitable=int(hit[top, order].sum()),
                         reverse_profitable=int(hit[top, np.array(REVERSE)[order]].sum())),
                detection=detection(y[:, 9:15], hit),
                ranking=ranking(value, hit, training, stream, weights))


def local_paths(rows, states, model, priority, scarcity, predictions):
    root, child, blind = (x.tolist() for x in predictions)
    names = ("orient", "symmetric", "reverse", "blind", "selective", "flipped")
    paths = {k: [] for k in names}
    chosen = np.full(len(rows), -1)
    possible = np.zeros(len(rows), bool)
    for i, row in enumerate(rows):
        run = row["runs"][0]
        cash = run["orient"]["before"]
        r = dict(tick=row["tick"], bucket=int(states[i]))
        y, logits = root[i][:21], root[i][21:]
        selected = priority_order(logits, priority["costly"], PRICES, sum(PRICES))
        if selected is not None:
            chosen[i] = ORDERS.index(selected)
            possible[i] = sum(PRICES[k] for k in selected) <= cash
        for name in names:
            path = route(model, priority, scarcity, r, PRICES, cash, name, y, child[i], logits, blind[i])
            if run[name]["before"] == cash:
                check(path == run[name]["path"], "same-wallet ordering disagrees with Rust")
            paths[name].append(path)
    return paths, chosen, possible


def difference(a, b, hits, stream, weights):
    ia, ib = (np.array([mask(p) for p in group]) for group in (a, b))
    row = np.arange(len(a))
    change = hits[row, ia]-hits[row, ib]
    spent = COST[ia]-COST[ib]
    net = 100*change.sum(1)-spent
    return dict(first_changed=sum(x[:1] != y[:1] for x, y in zip(a, b, strict=True)),
                evidence_changed=int((ia != ib).sum()), better=int((net > 0).sum()), worse=int((net < 0).sum()),
                spent=int(spent.sum()), net=int(net.sum()), later=int(change[:, 1].sum()),
                paired_net=contrast(net/100, np.ones(len(a)), stream, weights))


def triggered(paths, chosen, possible, hits, target, stream, weights):
    active = np.flatnonzero(possible)
    eligible, _ = opportunities(hits, PRICES)
    needed = eligible.any(1) & ~eligible[:, BITS].any(1)
    net = 100*hits.sum(-1)-COST
    best = net[:, [0, *BITS]].max(1)
    kept = chosen >= 0
    result = dict(above=int(kept.sum()), affordable=len(active), labels=int(target.sum()),
                  above_by_order=np.bincount(chosen[kept], minlength=6).tolist(),
                  hits=int(target[kept, chosen[kept]].sum()),
                  affordable_by_order=np.bincount(chosen[active], minlength=6).tolist())
    for name in ("selective", "flipped"):
        action = [paths[name][i] for i in active]
        m = np.array([mask(p) for p in action], dtype=int)
        gain = net[active, m]-net[active, 0]
        result[name] = dict(second=sum(len(p) == 2 for p in action),
                            realized=int((needed[active] & eligible[active, m]).sum()),
                            rare=int((net[active, m] > best[active]).sum()),
                            unhelpful=int((gain <= 0).sum()), spent=int(COST[m].sum()), net=int(gain.sum()))
    check(all((a != b) == bool(p) for a, b, p in zip(paths["selective"], paths["flipped"], possible, strict=True)),
          "inconsistent priority intervention")
    result["change"] = difference(paths["selective"], paths["flipped"], hits, stream, weights)
    return result


def review(exe, seed, model, info, priority, previous, count=STREAMS):
    streams, audit = population(exe, seed, count, held=True)
    rows = [r for s in streams for r in s if not r["passed"]]
    _, _, scarcity, observer = previous[2][:4]
    x, hits, order, labels = batch(streams, *previous[2][:2])
    contexts = [r["context"] for r in rows]
    features = augment(x, contexts)
    chunks = [outputs(model, priority, observer, contexts[i:i+1024], features[i:i+1024], "costly")
              for i in range(0, len(rows), 1024)]
    forecasts = tuple(np.concatenate(parts) for parts in zip(*chunks, strict=True))
    hits, stream = hits.numpy(), order[:, 0]
    weights = np.vstack((np.ones(count, int), draws(np.arange(count))))
    gain, target = reference(forecasts[1], hits)
    paths, chosen, possible = local_paths(rows, labels[tuple(order.T)], model, priority, scarcity, forecasts)
    main = paths["orient"]
    return dict(audit=audit,
                necessary_detection=detection(forecasts[0][:, 21:], target),
                forecast=forecasting(forecasts[0], gain, info["support"]["open"]["one_way"], stream, weights),
                priority=triggered(paths, chosen, possible, hits, target, stream, weights),
                blind=compare(main, paths["blind"], hits, stream, weights[1:]),
                **{name: difference(main, paths[name], hits, stream, weights) for name in ("symmetric", "reverse")})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    setup()
    model, info, priority, record, previous = load()
    result = dict(model=info["model"], priority=record["model"], prices=PRICES, orders=ORDERS,
                  bootstrap=dict(unit="stream", stratified=True, draws=DRAWS, seed=BOOTSTRAP_SEED),
                  populations={s: review(args.exe, s, model, info, priority, previous) for s in TEST})
    print(json.dumps(result, sort_keys=True, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
