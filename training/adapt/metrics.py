"""Audit sequential lamp decisions and compare fixed policies on paired worlds."""
import numpy as np

STEPS = 16
COST_CENTS = 8
DRAWS = 1000
SEED = 20261215


def _prob(p):
    return type(p) in (int, float) and 0 <= p <= 1 + 1e-12


def _labels(rows, names):
    answers, intervals = [], []
    for i, row in enumerate(rows):
        targets, maps = row["targets"], row["maps"]
        if (len(targets) != STEPS or len(maps) != STEPS or set(row["policies"]) != set(names)
                or any(len(steps) != STEPS for steps in row["policies"].values())):
            raise ValueError("incomplete trajectory or missing policy")
        if (any(type(t) is not int or t not in range(4) for t in targets)
                or any(any(type(a) is not int for a in m) or sorted(m) != [0, 1, 2, 3] for m in maps)):
            raise ValueError("invalid target or wiring")
        answers.append([m.index(t) for m, t in zip(maps, targets, strict=True)])
        # Simultaneous changes start one interval. Exclude the next change.
        starts = [t for t in range(1, STEPS)
                  if targets[t] != targets[t-1] or maps[t] != maps[t-1]]
        intervals.extend((i, start, end) for start, end in zip(starts, starts[1:] + [STEPS]))
    return np.asarray(answers), intervals


def _recovery(passed, intervals):
    waits = []
    for world, start, stop in intervals:
        hits = np.flatnonzero(passed[world, start:stop])
        if hits.size:
            waits.append(int(hits[0]))
    n = len(intervals)
    return dict(changes=n, immediate=waits.count(0)/n if n else None, recovered=len(waits),
                unrecovered=n-len(waits), mean_wait_recovered=sum(waits)/len(waits) if waits else None)


def _score(rows, name, answers, targets, intervals):
    traces = [r["policies"][name] for r in rows]
    for trace in traces:
        for d in trace:
            a, b, probe = d["initial"], d["action"], d["review"]
            if (type(a) is not int or a not in range(4) or type(b) is not int or b not in range(4)
                    or type(probe) is not int or probe not in range(6) or (probe == 0 and a != b)
                    or type(d["passed"]) is not bool):
                raise ValueError("invalid decision or review")
            p = d["state"]
            if (not _prob(d["confidence"]) or len(p) != 4 or not all(map(_prob, p))
                    or abs(sum(p)-1) > 1e-9):
                raise ValueError("invalid forecast")

    def field(key):
        return np.asarray([[d[key] for d in trace] for trace in traces])

    before = field("initial") == answers
    passed = field("action") == answers
    if not np.array_equal(passed, field("passed")):
        raise ValueError("device verdict disagrees with wiring and target")
    review, state = field("review"), field("state")
    # Count costs in integer hundredths to preserve exact ties.
    cost = (review > 0).sum(1) * COST_CENTS
    hits = passed.sum(1)
    cents = hits * 100 - cost
    scores = dict(
        completion=float(passed.mean()), net=float(cents.mean()/(100*STEPS)),
        initial_accuracy=float(before.mean()), initial_brier=float(np.square(field("confidence")-before).mean()),
        state_accuracy=float((state.argmax(2) == targets).mean()),
        state_brier=float(np.square(state-np.eye(4)[targets]).sum(2).mean()),
        review_rate=float((review > 0).mean()), sense_rate=float((review == 1).mean()),
        test_rate=float((review >= 2).mean()), corrected=int((passed & ~before).sum()),
        spoiled=int((~passed & before).sum()), recovery=_recovery(passed, intervals),
        failure_examples=[rows[i]["world"] for i in np.flatnonzero(hits < STEPS)[:3]])
    return scores, np.column_stack((hits, cents))


def _paired(worlds, names, totals):
    # Resample complete world differences, preserving every step and every arm.
    delta = (totals[:, :1] - totals[:, 1:]) / np.array([STEPS, STEPS*100])
    rng = np.random.default_rng(SEED)
    draws = np.empty((DRAWS, len(names)-1, 2))
    block = max(1, 100_000 // len(worlds))
    for start in range(0, DRAWS, block):
        sample = draws[start:start+block]
        idx = rng.integers(len(worlds), size=(len(sample), len(worlds)))
        sample[:] = delta[idx].mean(1)
    bounds = np.quantile(draws, [.025, .975], axis=0)
    paired = {}
    for j, name in enumerate(names[1:]):
        wins = delta[:, j, 1] > 0
        losses = delta[:, j, 1] < 0
        paired[name] = dict(wins=int(wins.sum()), losses=int(losses.sum()),
                            win_examples=[worlds[i] for i in np.flatnonzero(wins)[:3]],
                            loss_examples=[worlds[i] for i in np.flatnonzero(losses)[:3]])
        for k, metric in enumerate(("completion", "net")):
            paired[name][metric] = dict(delta=float(delta[:, j, k].mean()), ci95=bounds[:, j, k].tolist())
    return paired


def summarize(rows):
    """Report per-step rates, total correction counts and adaptive minus each comparator."""
    rows = sorted(rows, key=lambda r: r["world"])
    worlds = [r["world"] for r in rows]
    if (not worlds or len(set(worlds)) != len(rows) or len({r["split"] for r in rows}) != 1
            or not {"adaptive", "bayes"} <= set(rows[0]["policies"])):
        raise ValueError("expected independent paired worlds from one split")
    names = ["adaptive", *sorted(set(rows[0]["policies"])-{"adaptive"})]
    answers, intervals = _labels(rows, names)
    targets = np.asarray([r["targets"] for r in rows])
    policies, scores = {}, []
    for name in names:
        policies[name], totals = _score(rows, name, answers, targets, intervals)
        scores.append(totals)
    totals = np.stack(scores, axis=1)
    family = np.asarray([r["family"] for r in rows])
    families = {}
    for label in sorted(set(family.tolist())):
        mask = family == label
        rates = totals[mask].mean(0) / np.array([STEPS, STEPS*100])
        families[label] = dict(worlds=int(mask.sum()), policies={
            k: dict(completion=float(p), net=float(v)) for k, (p, v) in zip(names, rates, strict=True)})
    other = ["tracker", "fixed_mix", "sensor", "adaptive", "bayes"]
    follow_up = {}
    if set(other) <= set(names):
        follow_up = _paired(worlds, other, totals[:, [names.index(k) for k in other]])
    return dict(split=rows[0]["split"], worlds=len(rows), steps=len(rows)*STEPS,
                tracker_minus=follow_up,
                review_cost=COST_CENTS/100, bootstrap=dict(seed=SEED, draws=DRAWS, unit="world"),
                policies=policies, families=families, paired=_paired(worlds, names, totals))
