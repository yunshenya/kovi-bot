"""Chronological trial of one hypothesis against a continuing background observer."""
from replay import forward
from switch_filter import prefer, top

OPEN = (-.2, -.15, -.1, -.05, 0., .05, .1, .15, .2, .3, .5, 2.)
KEEP = (-.2, -.1, -.05, 0., .05, .1, .2)
GROUPS = (0, 3, 6, 9, 17, 20, 23, 26, 29)


def inputs(x, proposal, a, b, age):
    z = x.copy()
    z[3:6] = proposal
    z[15] = age/3
    for j in GROUPS:
        z[j:j+3] = [z[j+k] for k in (a, b, 3-a-b)]
    return z


def step(model, state, x, proposal):
    base = x[:3]
    current, mode = top(base), top(x[12:15])
    a, b, age, undone = state or (current, top(proposal), 0, False)
    gain, event, p, hold = 0., "idle", base, base
    after = None
    if a != b:
        gain, = forward(model["net"], inputs(x, proposal, a, b, age))
        if not age and gain < model["open"][mode]:
            event = "skip"
        else:
            hold = prefer(base, b)
            if undone:
                event = "rest"
            elif age and current != b and gain < model["keep"]:
                event, undone = "undo", True
            else:
                event, p = ("keep" if age else "open"), hold
            if age < 3:
                after = a, b, age+1, undone
    return dict(p=p, hold=hold, event=event, target=b, age=age, mode=mode, gain=gain), after


def quality(row):
    return row["weighted"], row["net"], -row["opens"]


def equal_quality(row):
    return row["net"], row["weighted"], -row["opens"]


def sweep(score, rank=quality):
    # One coordinate sweep for each common continuation threshold. Carry the
    # winning earlier coordinates so that overlapping proposals compete.
    grid = []
    for keep in KEEP:
        limits = [OPEN[-1]]*3
        for mode in range(3):
            trials = []
            for margin in OPEN:
                limits[mode] = margin
                trial = dict(keep=keep, open=limits.copy(), **score(keep, limits))
                trials.append(trial)
                grid.append(trial)
            limits[mode] = max(zip(trials, OPEN, strict=True), key=lambda p: (rank(p[0]), p[1]))[1]
    return grid
