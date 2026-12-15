"""Calibration of the probability that the entire predicted cause set is correct."""
from itertools import accumulate
from math import ceil, fsum

from metrics import BOOTSTRAP_SEED, DRAWS

HIGH = .8


def transitions(rows):
    """Count changes to accepted cause sets between the initial and final evidence."""
    seen = set()
    counts = dict(worlds=0, paid=0, withdrawn=0, restored=0, revised=0, withdrawn_wrong=0,
                  restored_correct=0, revised_before_correct=0, revised_after_correct=0)
    for r in rows:
        if (type(r) is not dict or type(r.get("world")) is not int or not 0 <= r["world"] < 2**64
                or r["world"] in seen or type(r.get("paid")) is not bool
                or type(r.get("truth")) is not int or r["truth"] not in range(1, 16)
                or any(k not in r or (r[k] is not None and (type(r[k]) is not int or r[k] not in range(1, 16)))
                       for k in ("before", "after"))):
            raise ValueError("invalid or duplicated cause transition")
        seen.add(r["world"])
        before, after, truth = r["before"], r["after"], r["truth"]
        counts["worlds"] += 1
        counts["paid"] += r["paid"]
        if before == after:
            continue
        if not r["paid"]:
            raise ValueError("diagnosis changed without new evidence")
        if after is None:
            counts["withdrawn"] += 1
            counts["withdrawn_wrong"] += before != truth
        elif before is None:
            counts["restored"] += 1
            counts["restored_correct"] += after == truth
        else:
            counts["revised"] += 1
            counts["revised_before_correct"] += before == truth
            counts["revised_after_correct"] += after == truth
    return counts


def _scores(values, right, accepted):
    n = len(values)
    residuals = [[] for _ in range(10)]
    losses = []
    high = errors = 0
    for probability, correct in zip(values, right, strict=True):
        residual = probability - correct
        losses.append(residual**2)
        # [0, .1), ..., [.9, 1]. Summing residuals weights each bin by its size.
        residuals[min(9, int(probability*10))].append(residual)
        if probability >= HIGH:
            high += 1
            errors += not correct

    # Stable sort preserves world-id order on ties, independent of correctness.
    ranked = sorted(range(n), key=values.__getitem__, reverse=True)
    hits = list(accumulate((right[i] for i in ranked), initial=0))
    curve = []
    for target in (.25, .5, .75, 1.):
        k = ceil(target*n)
        curve.append(dict(target=target, count=k, coverage=k/n, risk=(k-hits[k])/k))
    wrong = n - hits[-1]
    report = dict(brier=fsum(losses)/n, ece=fsum(abs(fsum(b)) for b in residuals)/n,
                  mean_confidence=fsum(values)/n, high_confidence=high, overconfident_errors=errors,
                  high_confidence_given_error=errors/wrong if wrong else None,
                  equal_coverage_accuracy=hits[accepted]/accepted if accepted else None, risk_coverage=curve)
    return report, losses


def _paired_brier(raw, calibrated):
    import numpy as np

    delta = np.asarray(calibrated) - np.asarray(raw)
    rng = np.random.default_rng(BOOTSTRAP_SEED)
    draws = np.empty(DRAWS)
    block = max(1, 100_000 // len(delta))
    for start in range(0, DRAWS, block):
        sample = draws[start:start+block]
        idx = rng.integers(len(delta), size=(len(sample), len(delta)))
        sample[:] = delta[idx].mean(1)
    return dict(delta=float(delta.mean()), ci95=np.quantile(draws, [.025, .975]).tolist())


def summarize_trust(rows):
    """Compare raw and calibrated trust on the same worlds, including rejected predictions."""
    rows = list(rows)
    if not rows:
        raise ValueError("expected at least one failed world")
    seen = set()
    for r in rows:
        if (type(r) is not dict or type(r.get("world")) is not int or not 0 <= r["world"] < 2**64
                or r["world"] in seen or type(r.get("accepted")) is not bool
                or any(type(r.get(k)) is not int or r[k] not in range(1, 16) for k in ("truth", "prediction"))
                or any(type(r.get(k)) not in (float, int) or not 0 <= r[k] <= 1 for k in ("confidence", "trust"))):
            raise ValueError("invalid or duplicated world in trust evaluation")
        seen.add(r["world"])

    rows.sort(key=lambda r: r["world"])
    right = [r["truth"] == r["prediction"] for r in rows]
    n = len(rows)
    accepted = sum(r["accepted"] for r in rows)
    correct = sum(ok and r["accepted"] for r, ok in zip(rows, right, strict=True))
    unknown = n - accepted
    unknown_errors = unknown - (sum(right) - correct)
    raw, before = _scores([r["confidence"] for r in rows], right, accepted)
    calibrated, after = _scores([r["trust"] for r in rows], right, accepted)
    return dict(worlds=n, accepted=accepted, correct=correct, coverage=accepted/n,
                accepted_accuracy=correct/accepted if accepted else None, unknown=unknown,
                unknown_error_rate=unknown_errors/unknown if unknown else None,
                forced_accuracy=sum(right)/n, high_confidence_threshold=HIGH,
                raw=raw, calibrated=calibrated, paired_brier=_paired_brier(before, after),
                bootstrap=dict(unit="world", draws=DRAWS, seed=BOOTSTRAP_SEED))
