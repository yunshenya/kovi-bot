"""Independent checks on the simulator labels shared by training and evaluation."""


def _symbol(value):
    return type(value) is int and 0 <= value < 4


def _verify_branches(branches, wiring, targets, costs):
    if type(branches) is not list or len(branches) != 5:
        raise ValueError("expected all five interventions")
    for branch, allowed in zip(branches, costs, strict=True):
        if type(branch) is not dict:
            raise ValueError("invalid branch")
        actions = branch.get("actions")
        if (type(actions) is not list or len(actions) != len(targets)
                or not all(map(_symbol, actions))):
            raise ValueError("invalid action trace")
        hits = sum(wiring[a] == t for a, t in zip(actions, targets, strict=True))
        if type(branch.get("hits")) is not int or branch["hits"] != hits:
            raise ValueError("verdict disagrees with executed actions")
        if type(branch.get("cost")) is not int or branch["cost"] not in allowed:
            raise ValueError("invalid intervention cost")


def verify_source(row):
    """Recompute minimal successful edits and replay actions against actual wiring."""
    passed, fixes = row.get("passed"), row.get("fixes")
    if (type(passed) is not bool or type(fixes) is not int or not 0 < fixes < (1 << 16)
            or bool(fixes & 1) != passed):
        raise ValueError("invalid incident or counterfactual results")
    # Supersets can fail. Check every proper subset, including the empty intervention.
    wins = [i for i in range(16) if fixes & (1 << i)]
    minimal = [m for m in wins if m and not any(k != m and k & m == k for k in wins)]
    reported = row.get("minimal")
    if (type(reported) is not list or any(type(m) is not int for m in reported)
            or sorted(reported) != minimal):
        raise ValueError("incorrect minimal repairs")
    union = 0
    for m in minimal:
        union |= m
    if type(row.get("causes")) is not int or row["causes"] != union:
        raise ValueError("incorrect cause mask")

    target, targets, wiring = row.get("target"), row.get("targets"), row.get("wiring")
    if (not _symbol(target) or type(targets) is not list or len(targets) != 4
            or not all(map(_symbol, targets)) or type(wiring) is not list
            or not all(map(_symbol, wiring)) or sorted(wiring) != [0, 1, 2, 3]):
        raise ValueError("invalid target or wiring")
    if not _symbol(row.get("initial")) or (wiring[row["initial"]] == target) != passed:
        raise ValueError("initial verdict disagrees with wiring")
    variable = range(0, 33, 8)
    _verify_branches(row.get("branches"), wiring, targets, (variable, (32,), (32,), variable, variable))
    retry = row.get("retry")
    cost = 0 if passed else 8
    _verify_branches(retry, wiring, [target], ((0,), (0,), (cost,), (cost,), (0,)))
    if passed and any(b["actions"][0] != row["initial"] for b in retry):
        raise ValueError("changed an already correct action")
