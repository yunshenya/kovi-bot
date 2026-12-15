"""Causal duration filter. Only fitting sees the hidden regime probabilities."""
from itertools import product
from math import isfinite
from operator import index

from audit import check
from drift_data import symbol
from return_data import regime

DWELLS = (3, 6, 9)
HAZARDS = (.07, .10, .13, .16, .19)


def valid(model):
    def probability(v):
        return type(v) is float and isfinite(v) and 0 < v < 1
    if not isinstance(model, dict) or set(model) != {"emission", "persistent", "dwell", "hazard"}:
        return False
    e = model["emission"]
    return (type(model["dwell"]) is int and model["dwell"] in DWELLS
            and model["hazard"] in HAZARDS and probability(model["persistent"])
            and isinstance(e, list) and len(e) == 3
            and all(isinstance(r, list) and len(r) == 4 and all(map(probability, r))
                    and abs(sum(r)-1.) < 1e-10 for r in e))


def initial(model):
    p = model["persistent"]
    return [[p/3]*3, [(1-p)/3]*3] + [[0.]*3 for _ in range(model["dwell"])]


def predict(model, state):
    return [sum(col) for col in zip(*state, strict=True)]


def advance(model, state, receipt):
    k = index(receipt)
    check(0 <= k < 4, "invalid receipt")
    return _step(model, state, [row[k] for row in model["emission"]])


def _step(model, state, likelihood):
    # Rows 0/1 are persistent/mobile hypotheses. Other rows count down
    # *latent* residual dwell. A contrary receipt can always change the MAP.
    weights = [[v*p for v, p in zip(row, likelihood, strict=True)] for row in state]
    total = sum(map(sum, weights))
    steady, mobile, due, *rest = [[v/total for v in row] for row in weights]
    # Rare turnover prevents lock-in after a long stable prefix.
    out = [a*.001 for a in steady]
    back = [b*.001/3 for b in mobile]
    moves = [b*model["hazard"] for b in mobile]
    stable = [steady[k]-out[k]+back[k] for k in range(3)]
    free = [mobile[k]+out[k]-back[k]-moves[k]+due[k] for k in range(3)]
    fresh = [(moves[k-1]+moves[k-2])/2 for k in range(3)]
    return [stable, free, *rest, fresh]


def _quality(model, receipts, labels):
    import numpy as np

    # Use the same recursion as scalar replay, with one vector per cell.
    state = [[np.full(len(receipts), v) for v in row] for row in initial(model)]
    emission = np.asarray(model["emission"])
    p = np.empty_like(labels)
    for i, k in enumerate(receipts.T):
        p[:, i] = np.stack(predict(model, state), axis=-1)
        state = _step(model, state, emission[:, k])
    truth, guess = labels.argmax(-1), p.argmax(-1)
    right = guess == truth
    steady = (truth == truth[:, :1]).all(1)
    switches = guess[steady, 1:] != guess[steady, :-1]
    streak = right[:, :-2] & right[:, 1:-1] & right[:, 2:]
    delays = []
    for i, target in enumerate(truth):
        starts = (np.flatnonzero(target[1:] != target[:-1])+1).tolist()
        for a, b in zip(starts, starts[1:]+[len(target)]):
            if labels[i, a, target[a]] == 1.:
                ok = streak[i, a:b-2]
                delays.append(int(ok.argmax())+2 if ok.any() else b-a)
    check(delays and switches.size, "missing abrupt or stable validation streams")
    brier = np.square(p-labels).sum(-1).mean()
    return dict(brier=float(brier), error=float((~right).mean()), switch=float(switches.mean()),
                delay=sum(delays)/len(delays))


def fit(streams):
    import numpy as np

    check(len(streams) == 640 and all(len(s) == 180 for s in streams), "unexpected observer sample")
    x = np.asarray([[symbol(r) for r in s] for s in streams])
    y = np.asarray([[regime(r) for r in s] for s in streams], dtype=float)
    # Laplace smoothing on pure observations only. A mixed label does
    # not specify which component produced a particular receipt.
    pure = y[:512].max(-1) == 1.
    counts = 1 + y[:512][pure].T @ np.eye(4)[x[:512][pure]]
    prior = float((y[:512] == y[:512, :1]).all((1, 2)).mean())
    emission = (counts/counts.sum(1, keepdims=True)).tolist()
    grid = []
    # Stress the calibration by retaining two of every three receipts in
    # a second pass. Neither the clock nor the sampling rate enters the filter.
    for dwell, hazard in product(DWELLS, HAZARDS):
        model = dict(emission=emission, persistent=prior, dwell=dwell, hazard=hazard)
        check(valid(model), "invalid fitted filter")
        scores = [_quality(model, x[512:, idx], y[512:, idx])
                  for idx in (slice(None), np.arange(180) % 3 != 2)]
        objective = sum(q["brier"]+.25*q["error"]+.3*q["switch"]+.035*q["delay"] for q in scores)/2
        grid.append(dict(dwell=dwell, hazard=hazard, regular=scores[0], thinned=scores[1],
                         objective=objective))
    best = min(grid, key=lambda q: q["objective"])
    return dict(emission=emission, persistent=prior, dwell=best["dwell"], hazard=best["hazard"]), dict(
        training=512, validation=128, pure=int(pure.sum()), selected=best, grid=grid)
