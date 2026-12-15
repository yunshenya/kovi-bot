"""Learn latent reliability states from streams of first-action receipts only."""

from operator import index


def step(model, belief, symbol):
    """Condition the current prior on a receipt, then predict the next prior."""
    symbol = index(symbol)
    if not 0 <= symbol < 4:
        raise ValueError("invalid receipt")
    weights = [p*row[symbol] for p, row in zip(belief, model["emission"], strict=True)]
    total = sum(weights)
    posterior = [p/total for p in weights]
    return [sum(p*t for p, t in zip(posterior, column, strict=True))
            for column in zip(*model["transition"], strict=True)]


def trust(model, belief):
    # Symbol = 2 * wiring mismatch + pass. Both odd outcomes count as passes.
    return sum(p*(row[1]+row[3]) for p, row in zip(belief, model["emission"], strict=True))


def _expectations(events, initial, transition, emission):
    """Scaled forward/backward over independent streams. Smoothing is training-only."""
    import numpy as np

    streams, ticks = events.shape
    likelihood = emission.T[events.T]
    filtered = np.empty_like(likelihood)
    scales = np.empty((ticks, streams, 1))
    prior = initial
    for t in range(ticks):
        weights = prior*likelihood[t]
        scales[t] = weights.sum(axis=1, keepdims=True)
        filtered[t] = weights/scales[t]
        prior = filtered[t] @ transition

    # beta[t] uses only receipts after t. Do not connect the last tick of
    # one stream to the first tick of the next when accumulating transitions.
    beta = np.ones_like(filtered[-1])
    moves = np.zeros_like(transition)
    counts = np.empty_like(filtered)
    counts[-1] = filtered[-1]
    for t in range(ticks-1, 0, -1):
        tail = beta*likelihood[t]/scales[t]
        moves += transition*(filtered[t-1].T @ tail)
        beta = tail @ transition.T
        counts[t-1] = filtered[t-1]*beta

    symbols = events.T.ravel()
    emitted = np.stack([np.bincount(symbols, weights=c.ravel(), minlength=4)
                        for c in counts.transpose(2, 0, 1)])
    return np.log(scales).sum(), counts[0].sum(axis=0), moves, emitted


def _smooth(counts):
    # Half a count for every outcome keeps rare or missing receipts possible.
    adjusted = counts + .5
    return adjusted/adjusted.sum(axis=-1, keepdims=True)


def fit(events):
    """Baum-Welch with twelve fixed starts. No change times or labels enter fit."""
    import numpy as np

    events = np.asarray(events)
    if (events.ndim != 2 or events.shape[1] != 96 or not len(events)
            or events.dtype.kind not in "iu" or events.min() < 0 or events.max() > 3):
        raise ValueError("expected nonempty streams of 96 integer receipts in 0..3")
    events = events.astype(np.intp, copy=False)
    best = -np.inf
    for seed in range(12):
        stay = (.90, .95, .98)[seed % 3]
        initial = np.full(4, .25)
        transition = np.full((4, 4), (1-stay)/3)
        np.fill_diagonal(transition, stay)
        emission = np.random.default_rng(seed).dirichlet(np.ones(4), size=4)
        last = -np.inf
        for iteration in range(49):
            score, starts, moves, emitted = _expectations(events, initial, transition, emission)
            if iteration and score > best:
                best = score
                selected = initial, transition, emission
            if abs(score-last) < 1e-8*events.size:
                break
            last = score
            initial, transition, emission = map(_smooth, (starts, moves, emitted))

    if not np.isfinite(best):
        raise ValueError("no finite filter fit")
    initial, transition, emission = selected
    order = np.argsort(-(emission[:, 1]+emission[:, 3]), kind="stable")
    return dict(initial=initial[order].tolist(), transition=transition[order][:, order].tolist(),
                emission=emission[order].tolist())
