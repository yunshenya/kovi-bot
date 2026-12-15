"""Paired world scores for attributing a failed decision and changing future behavior."""
import numpy as np

CAUSES = ("noise", "sensor", "rule", "self")
CHOICES = ("keep", "reread", "backup", "audit", "rethink")
STEPS, DRAWS, SEED = 4, 1000, 20261215


def _audit(row, names, steps):
    passed, causes, minimal = row["passed"], row["causes"], row["minimal"]
    if (type(passed) is not bool or type(causes) is not int or causes not in range(16)
            or passed != (causes == 0) or type(row["prediction"]) is not int
            or row["prediction"] not in range(16) or len(row["prob"]) != 4
            or any(type(p) not in (int, float) or not 0 <= p <= 1 for p in row["prob"])):
        raise ValueError("invalid diagnostic record")
    union = 0
    for mask in minimal:
        if type(mask) is not int or mask not in range(1, 16):
            raise ValueError("invalid intervention mask")
        union |= mask
    # Each minimal repair may contain only itself among the reported masks.
    if union != causes or any(sum((m & k) == k for k in minimal) != 1 for m in minimal):
        raise ValueError("inconsistent or nonminimal interventions")
    policies, branches = row["policies"], row["branches"]
    if (set(policies) != set(names) or policies["keep"] != 0 or len(branches) != len(CHOICES)
            or any(type(a) is not int or a not in range(len(CHOICES)) or (passed and a != 0)
                   for a in policies.values())):
        raise ValueError("invalid policy or correction after success")
    if any(type(b["hits"]) is not int or b["hits"] not in range(steps+1)
           or type(b["cost"]) is not int or b["cost"] not in range(0, steps*8+1, 8) for b in branches):
        raise ValueError("invalid future outcome or review cost")


def _kind(mask):
    if not mask:
        return "unknown"
    return "multiple" if mask & (mask-1) else CAUSES[mask.bit_length()-1]


def _diagnosis(rows):
    truth = np.asarray([r["causes"] for r in rows])
    prediction = np.asarray([r["prediction"] for r in rows])
    prob = np.asarray([r["prob"] for r in rows])
    exact = prediction == truth
    multiple = (truth & (truth-1)) != 0
    per_cause = {}
    confusion = {k: dict.fromkeys((*CAUSES, "multiple", "unknown"), 0) for k in CAUSES}
    for r in rows:
        label = _kind(r["causes"])
        if label in confusion:
            confusion[label][_kind(r["prediction"])] += 1
    for j, name in enumerate(CAUSES):
        yes = (truth & (1 << j)) != 0
        chosen = (prediction & (1 << j)) != 0
        tp, support, positives = int((yes & chosen).sum()), int(yes.sum()), int(chosen.sum())
        # Undefined ratios count as zero. Always report support and predicted positives.
        per_cause[name] = dict(support=support, positives=positives, precision=tp/max(1, positives),
                               recall=tp/max(1, support), f1=2*tp/max(1, support+positives),
                               brier=float(np.square(prob[:, j]-yes).mean()))
    return dict(exact=float(exact.mean()), macro_f1=sum(v["f1"] for v in per_cause.values())/4,
                per_cause=per_cause, single_confusion=confusion, multiple_worlds=int(multiple.sum()),
                alternative_repairs=sum(len(r["minimal"]) > 1 for r in rows),
                multiple_exact=float(exact[multiple].mean()) if multiple.any() else None)


def _population(worlds, names, scores):
    # Subtract before resampling to preserve the shared world and its four-step horizon.
    delta = scores[:, :1] - scores[:, 1:]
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
        gain = delta[:, j, 1] > 0
        harm = delta[:, j, 1] < 0
        paired[name] = dict(improved=int(gain.sum()), harmed=int(harm.sum()),
                            improvement_examples=worlds[gain][:3].tolist(), harm_examples=worlds[harm][:3].tolist())
        for k, metric in enumerate(("completion", "net")):
            paired[name][metric] = dict(delta=float(delta[:, j, k].mean()), ci95=bounds[:, j, k].tolist())
    policies = {name: dict(completion=float(p), net=float(v))
                for name, (p, v) in zip(names, scores.mean(0), strict=True)}
    return dict(worlds=len(worlds), policies=policies, paired=paired)


def _groups(labels, names, scores, choices):
    groups = {}
    for label in sorted(set(labels.tolist())):
        mask = labels == label
        counts = np.bincount(choices[mask], minlength=len(CHOICES))
        groups[label] = dict(worlds=int(mask.sum()),
                             net=dict(zip(names, scores[mask, :, 1].mean(0).tolist(), strict=True)),
                             choices=dict(zip(CHOICES, counts.tolist(), strict=True)))
    return groups


def summarize(rows, retry=False):
    """Score a single retry or four future actions, never combining the two."""
    if retry:
        rows = [dict(r, branches=r["retry"], **r["retry_plan"]) for r in rows]
    steps = 1 if retry else STEPS
    rows = sorted(rows, key=lambda r: r["world"])
    if (not rows or len({r["world"] for r in rows}) != len(rows) or len({r["split"] for r in rows}) != 1
            or not {"learned", "keep"} <= set(rows[0]["policies"])):
        raise ValueError("expected independent paired worlds from one split")
    names = ["learned", *sorted(set(rows[0]["policies"])-{"learned"})]
    for row in rows:
        _audit(row, names, steps)
    worlds = np.asarray([r["world"] for r in rows], dtype=object)
    failed = np.asarray([not r["passed"] for r in rows])
    incidents = [r for r in rows if not r["passed"]]
    choices = np.asarray([[r["policies"][k] for k in names] for r in rows])
    outcomes = np.asarray([[(b["hits"], b["hits"]*100-b["cost"]) for b in r["branches"]] for r in rows])
    scores = outcomes[np.arange(len(rows))[:, None], choices] / np.array([steps, steps*100])
    families = np.asarray([r["family"] for r in incidents])
    causes = np.asarray([_kind(r["causes"]) for r in incidents])
    return dict(split=rows[0]["split"], worlds=len(rows), bootstrap=dict(unit="world", seed=SEED, draws=DRAWS),
                failed=_population(worlds[failed], names, scores[failed]) if incidents else None,
                all=_population(worlds, names, scores), diagnosis=_diagnosis(incidents) if incidents else None,
                families=_groups(families, names, scores[failed], choices[failed, 0]),
                causes=_groups(causes, names, scores[failed], choices[failed, 0]))
