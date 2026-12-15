"""Replay paid probes and compare complete trajectories within one price schedule."""
from collections import Counter

PROBES = ("observe", "cross", "experiment")
METRICS = ("net", "retry", "future")
DRAWS, BOOTSTRAP_SEED = 1000, 20261215


def _symbols(values, n):
    return type(values) is list and len(values) == n and all(type(v) is int and v in range(4) for v in values)


def verify_outcomes(row):
    """Return retry and future hit counts per mask, rechecking even unused alternatives."""
    wiring, targets, branches = row.get("wiring"), row.get("targets"), row.get("branches")
    if (not _symbols(wiring, 4) or len(set(wiring)) != 4 or not _symbols(targets, 5)
            or type(branches) is not list or len(branches) != 7):
        raise ValueError("expected a permutation, five targets and seven alternatives")
    outcomes = []
    for branch in branches:
        if type(branch) is not dict or not _symbols(branch.get("actions"), 5):
            raise ValueError("invalid action trace")
        passed = [wiring[a] == target for a, target in zip(branch["actions"], targets, strict=True)]
        if type(branch.get("hits")) is not int or branch["hits"] != sum(passed):
            raise ValueError("hit count disagrees with executed actions")
        outcomes.append((int(passed[0]), sum(passed[1:])))
    return outcomes


def _score(row, names, split, prices):
    policies = row.get("policies")
    if (row.get("split") != split or row.get("prices") != prices
            or any(type(p) is not int for p in row["prices"])
            or type(row.get("family")) is not str or not row["family"]
            or type(row.get("causes")) is not int or row["causes"] not in range(1, 16)
            or row.get("passed", False) is not False or type(policies) is not dict
            or set(policies) != set(names) or policies["stop"] != []):
        raise ValueError("expected paired failures at the same prices with a passive control")
    outcomes = verify_outcomes(row)
    scores = []
    for name in names:
        path = policies[name]
        if (type(path) is not list or len(path) > 2 or any(type(i) is not int or i not in range(3) for i in path)
                or len(set(path)) != len(path)):
            raise ValueError("expected at most two distinct probes")
        mask = sum(1 << i for i in path)
        retry, future = outcomes[mask]
        # A probe is paid once, even if it changes several later decisions.
        cents = sum(prices[i] for i in path)
        scores.append((100*(retry+future)-cents, retry, future, cents))
    return scores


def _frequency(paths):
    def counts(values):
        c = Counter(values)
        return {name: c[i] for i, name in enumerate(PROBES)}

    lengths = Counter(map(len, paths))
    return dict(steps=[lengths[i] for i in range(3)], actions=counts(i for p in paths for i in p),
                first=counts(p[0] for p in paths if p), second=counts(p[1] for p in paths if len(p) == 2))


def _paired(worlds, names, scores):
    import numpy as np

    # One draw selects entire worlds with all policies, including later actions.
    delta = scores[:, :1, :3] - scores[:, 1:, :3]
    rng = np.random.default_rng(BOOTSTRAP_SEED)
    draws = np.empty((DRAWS, len(names)-1, 3))
    block = max(1, 100_000 // len(worlds))
    for start in range(0, DRAWS, block):
        sample = draws[start:start+block]
        idx = rng.integers(len(worlds), size=(len(sample), len(worlds)))
        sample[:] = delta[idx].mean(1)
    scale = np.array([100, 1, 4])
    bounds = np.quantile(draws, [.025, .975], axis=0) / scale
    means = delta.mean(0) / scale
    result = {}
    for j, name in enumerate(names[1:]):
        wins, losses = delta[:, j, 0] > 0, delta[:, j, 0] < 0
        result[name] = dict(improved=int(wins.sum()), harmed=int(losses.sum()),
                            improvement_examples=worlds[wins][:3].tolist(), harm_examples=worlds[losses][:3].tolist())
        for k, key in enumerate(METRICS):
            result[name][key] = dict(delta=float(means[j, k]), ci95=bounds[:, j, k].tolist())
    return result


def summarize(rows):
    """Net is the five-action total after costs. Retry and future are success rates."""
    import numpy as np

    rows = list(rows)
    if (not rows or any(type(r) is not dict or type(r.get("world")) is not int or not 0 <= r["world"] < 2**64
                        for r in rows)
            or len({r["world"] for r in rows}) != len(rows)):
        raise ValueError("expected unique world ids")
    rows.sort(key=lambda r: r["world"])
    split, prices, policies = (rows[0].get(k) for k in ("split", "prices", "policies"))
    if (type(split) is not str or not split or type(prices) is not list or len(prices) != 3
            or any(type(p) is not int or not 0 <= p < 2**16 for p in prices) or type(policies) is not dict
            or not {"learned", "stop"} <= set(policies) or any(type(k) is not str for k in policies)):
        raise ValueError("missing split, nonnegative prices or required policies")
    names = ["learned", *sorted(set(policies)-{"learned"})]
    scores = np.asarray([_score(r, names, split, prices) for r in rows])
    worlds = np.asarray([r["world"] for r in rows], dtype=object)
    overall = {}
    for name, (net, retry, future, cost) in zip(names, scores.mean(0), strict=True):
        paths = [r["policies"][name] for r in rows]
        overall[name] = dict(net=float(net/100), retry=float(retry), future=float(future/4),
                             cost=float(cost/100), **_frequency(paths))
    labels = np.asarray([r["family"] for r in rows])
    families = {}
    for label in sorted(set(labels.tolist())):
        selected = labels == label
        means = scores[selected].mean(0)
        families[label] = dict(worlds=int(selected.sum()), net=dict(zip(names, (means[:, 0]/100).tolist(), strict=True)),
                               future=dict(zip(names, (means[:, 2]/4).tolist(), strict=True)))
    return dict(worlds=len(rows), split=split, prices=prices, policies=overall, families=families,
                paired=_paired(worlds, names, scores),
                bootstrap=dict(unit="world", draws=DRAWS, seed=BOOTSTRAP_SEED))
