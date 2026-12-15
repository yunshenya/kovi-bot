"""One held-out split of paired Rust verdicts. Only the verifier awards success."""
import numpy as np

SEED = 20261215
DRAWS = 1000


def _rates(passed, acted, names):
    # Error and completion share the all-world denominator. Abstention contributes to neither.
    return {name: dict(completion=float(p.mean()), coverage=float(a.mean()),
                       error=float((a & ~p).mean()),
                       acted_accuracy=float(p[a].mean()) if a.any() else None)
            for name, p, a in zip(names, passed.T, acted.T, strict=True)}


def _paired(worlds, passed, acted, names):
    # Use the same sampled worlds for every comparison, keeping all interventions paired.
    delta = passed[:, :1].astype(np.int8) - passed[:, 1:]
    rng = np.random.default_rng(SEED)
    draws = np.empty((DRAWS, delta.shape[1]))
    block = max(1, 200_000 // len(worlds))
    for start in range(0, DRAWS, block):
        sample = draws[start:start + block]
        ids = rng.integers(len(worlds), size=(len(sample), len(worlds)))
        sample[:] = delta[ids].mean(axis=1)
    bounds = np.quantile(draws, [.025, .975], axis=0)
    comparisons = {}
    for i, name in enumerate(names[1:]):
        rescued = delta[:, i] > 0
        lost = delta[:, i] < 0
        harmed = lost & acted[:, 0]
        comparisons[name] = dict(
            delta=float(delta[:, i].mean()), ci95=bounds[:, i].tolist(),
            rescued=int(rescued.sum()), lost=int(lost.sum()),
            corrected_errors=int((rescued & acted[:, i+1]).sum()), new_errors=int(harmed.sum()),
            harm_examples=[worlds[j] for j in np.flatnonzero(harmed)[:3]])
    return comparisons


def _predictions(rows):
    # Score the raw beliefs, even if the final policy abstained. Multiclass Brier
    # sums squared errors across four classes before averaging across worlds.
    labels = np.asarray([r["labels"] for r in rows])
    if labels.shape != (len(rows), 3) or labels.dtype.kind not in "iu" or not np.isin(labels, range(4)).all():
        raise ValueError("invalid state, relay or action labels")
    results = {}
    for name, y in zip(("state", "relay", "action"), labels.T, strict=True):
        p = np.asarray([r[name] for r in rows], dtype=float)
        if (p.shape != (len(rows), 4) or not ((0 <= p) & (p <= 1)).all()
                or not np.allclose(p.sum(1), 1., atol=1e-6, rtol=0)):
            raise ValueError(f"invalid {name} probabilities")
        results[name] = dict(accuracy=float((p.argmax(1) == y).mean()),
                             brier=float(np.square(p - np.eye(4)[y]).sum(1).mean()))
    return results


def summarize(rows):
    """Completion gain is full minus comparator. Intervals are pointwise at fixed weights."""
    rows = sorted(rows, key=lambda r: r["world"])
    worlds = [r["world"] for r in rows]
    if not worlds or len(set(worlds)) != len(rows) or len({r["split"] for r in rows}) != 1:
        raise ValueError("expected one nonempty split with independent worlds")
    names = ["full", *sorted(set(rows[0]["decisions"]) - {"full"})]
    if len(names) < 2 or any(set(r["decisions"]) != set(names) for r in rows):
        raise ValueError("incomplete paired policies")
    decisions = [[r["decisions"][name] for name in names] for r in rows]
    if any(type(d["passed"]) is not bool or (d["action"] is not None and d["action"] not in range(4))
           for row in decisions for d in row):
        raise ValueError("invalid decision or verdict")
    passed = np.asarray([[d["passed"] for d in row] for row in decisions])
    acted = np.asarray([[d["action"] is not None for d in row] for row in decisions])
    if (passed & ~acted).any():
        raise ValueError("abstention counted as success")
    families = {}
    family = np.asarray([r["family"] for r in rows])
    for f in sorted(set(family.tolist())):
        mask = family == f
        families[f] = dict(worlds=int(mask.sum()), policies=_rates(passed[mask], acted[mask], names))
    retrieval = {}
    for name in ("episode", "link"):
        rank = np.asarray([r[name + "_rank"] for r in rows])
        if rank.dtype.kind not in "iu" or (rank < 1).any():
            raise ValueError("expected one-based retrieval ranks")
        retrieval[name] = dict(recall_at_1=float((rank == 1).mean()),
                               recall_at_3=float((rank <= 3).mean()), mrr=float((1 / rank).mean()))
    removal = {k: dict(failures=sum(r["removal"][k] is not True for r in rows))
               for k in ("episode", "link", "all")}
    # Post-hoc diagnostics. Keep the order fixed and change one more stage at a time.
    sequence = ["rule", "learn_state", "learn_through_episode", "full"]
    stages = {}
    for prior, current in zip(sequence, sequence[1:]):
        cols = [names.index(k) for k in (current, prior)]
        stages[current] = _paired(worlds, passed[:, cols], acted[:, cols], [current, prior])[prior]
    collateral = sum(r["decisions"]["unrelated"]["action"] != r["decisions"]["full"]["action"]
                     for r in rows)
    return dict(worlds=len(rows), split=rows[0]["split"], families=families,
                stages=stages, unrelated_action_changes=collateral,
                policies=_rates(passed, acted, names), predictions=_predictions(rows),
                paired=_paired(worlds, passed, acted, names), retrieval=retrieval, removal=removal,
                bootstrap=dict(seed=SEED, draws=DRAWS, unit="world"),
                failure_examples=[worlds[i] for i in np.flatnonzero(~passed[:, 0])[:5]])
