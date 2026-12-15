"""Causal mixture over sustained regimes, abrupt changes and directed ramps."""
from itertools import product
from math import isfinite

from audit import check
from return_data import regime

HAZARDS = (.06, .09, .12, .15, .18)
RAMPS = (.1, .25, .4, .55, .7)
FLOORS = (.1, .35, .6, .85)
CONSTANTS = (.4, .65, .85, 1.)
SHOCK, RAMP = 6, 12
PURE = 2+SHOCK


def symbol(r):
    changed = int(r["expected"] != r["emitted"])
    return changed if r["passed"] else 2+changed*5+r["echo"]


def valid(model):
    if not isinstance(model, dict) or set(model) != {"emission", "persistent", "hazard", "ramp", "floor", "fixed"}:
        return False
    e = model["emission"]
    return (model["hazard"] in HAZARDS and model["ramp"] in RAMPS and model["floor"] in FLOORS
            and type(model["fixed"]) is float and model["fixed"] in CONSTANTS
            and type(model["persistent"]) is float and 0 < model["persistent"] < 1
            and isinstance(e, list) and len(e) == 3 and all(isinstance(row, list) and len(row) == 12
            and all(type(v) is float and isfinite(v) and 0 < v < 1 for v in row)
            and abs(sum(row)-1) < 1e-10 for row in e))


def initial(model):
    p = model["persistent"]
    rows = [[p/3]*3, [(1-p)/3]*3]+[[0.]*3 for _ in range(SHOCK+RAMP*2)]
    return rows, [1/3]*3, [1/3]*3


def _components(rows):
    # Ramp lanes represent both cyclic offsets, hence every ordered pair.
    p = [sum(col) for col in zip(*rows[:PURE], strict=True)]
    mode = [sum(map(sum, group)) for group in (rows[:2], rows[2:PURE], rows[PURE:])]
    for i, row in enumerate(rows[PURE:]):
        offset, k = divmod(i, RAMP)
        f = k/RAMP
        for j in range(3):
            p[j] += (1-f)*row[j]+f*row[j-offset-1]
    return p, mode


def _step(model, rows, likelihood):
    w = [[v*p for v, p in zip(row, likelihood, strict=True)] for row in rows[:PURE]]
    for i, row in enumerate(rows[PURE:]):
        offset, k = divmod(i, RAMP)
        f = k/RAMP
        w.append([v*((1-f)*likelihood[j]+f*likelihood[(j+offset+1)%3]) for j, v in enumerate(row)])
    total = sum(map(sum, w))
    w = [[v/total for v in row] for row in w]
    steady, mobile = w[:2]
    moves = [v*model["hazard"]/2 for v in mobile]
    drift = model["ramp"]
    # Small exchange between the persistent and changeable hypotheses
    # keeps either one recoverable after a long run.
    out = [[v*.999+mobile[j]*.001/3 for j, v in enumerate(steady)],
           [v*(1-.001/3)+steady[j]*.001-2*moves[j]+w[PURE-1][j]
            +w[PURE+RAMP-1][j-1]+w[-1][j-2] for j, v in enumerate(mobile)],
           [(moves[j-1]+moves[j-2])*(1-drift) for j in range(3)], *w[2:PURE-1]]
    for at in (PURE, PURE+RAMP):
        out.extend([[v*drift for v in moves], *w[at:at+RAMP-1]])
    return out


def _gate(p, mode, floor):
    # Concentrated stable beliefs resist revisions. Ambiguity, ramp mass
    # and especially recent jumps release progressively more of the update.
    return 1-(1-floor)*(mode[0]+.5*mode[2])*sum(v*v for v in p)


def predict(model, state):
    rows, p, fixed = state
    q, mode = _components(rows)
    return dict(p=p, mode=mode, rate=_gate(q, mode, model["floor"]), fixed=fixed)


def advance(model, state, receipt):
    check(type(receipt) is int and 0 <= receipt < 12, "bad tempo symbol")
    rows, prev, fixed = state
    rows = _step(model, rows, [r[receipt] for r in model["emission"]])
    p, mode = _components(rows)
    def blend(old, rate):
        return [o+(v-o)*rate for v, o in zip(p, old, strict=True)]
    return rows, blend(prev, _gate(p, mode, model["floor"])), blend(fixed, model["fixed"])


def _filter(model, x):
    import numpy as np

    e = np.asarray(model["emission"])
    rows = [[np.full(len(x), v) for v in row] for row in initial(model)[0]]
    states = []
    for indices in x.T:
        states.append(_components(rows))
        rows = _step(model, rows, e[:, indices])
    return np.array(states).transpose(1, 3, 0, 2)


def _blend(p, mode, floor, fixed=None):
    import numpy as np

    rate = (np.full(p.shape[:2], fixed) if fixed is not None
            else _gate(p.transpose(2, 0, 1), mode.transpose(2, 0, 1), floor))
    result = np.empty_like(p)
    previous = np.full_like(p[:, 0], 1/3)
    for i in range(p.shape[1]):
        previous = previous+(p[:, i]-previous)*rate[:, i, None]
        result[:, i] = previous
    return result, rate


def predict_all(streams, model):
    import numpy as np

    raw, mode = _filter(model, np.asarray([[symbol(r) for r in s] for s in streams]))
    p, rate = _blend(raw, mode, model["floor"])
    fixed, _ = _blend(raw, mode, 0, model["fixed"])
    return [[dict(p=a, mode=b, rate=c, fixed=d) for a, b, c, d in zip(*row, strict=True)]
            for row in zip(p.tolist(), mode.tolist(), rate.tolist(), fixed.tolist(), strict=True)]


def _quality(p, m, y, z, ramp):
    import numpy as np

    truth, guess = y.argmax(-1), p.argmax(-1)
    right = guess == truth
    steady = (truth == truth[:, :1]).all(1)
    switches = guess[steady, 1:] != guess[steady, :-1]
    streak = right[:, :-2] & right[:, 1:-1] & right[:, 2:]
    delays = [[], []]
    for i, target in enumerate(truth):
        starts = (np.flatnonzero(target[1:] != target[:-1])+1).tolist()
        for a, b in zip(starts, starts[1:]+[len(target)]):
            ok = streak[i, a:b-2]
            delays[int(ramp[i, a])].append(int(ok.argmax())+2 if ok.any() else b-a)
    check(all(delays) and switches.size, "missing validation condition")
    a, b = [sum(s)/len(s) for s in delays]
    brier = np.square(p-y).sum(-1).mean()
    by_mode = [float((m.argmax(-1)[z == k] == k).mean()) for k in range(3)]
    score = (brier+.25*(~right).mean()+.3*(~right)[ramp].mean()+.3*switches.mean()
             +.018*(a+b)+.15*(1-sum(by_mode)/3))
    return dict(objective=float(score), delay=a, drift_delay=b, switch=float(switches.mean()),
                error=float((~right).mean()), drift_error=float((~right)[ramp].mean()),
                brier=float(brier), recall=by_mode)


def _labels(streams):
    import numpy as np

    mode = np.zeros((len(streams), len(streams[0])), dtype=int)
    ramp = np.zeros_like(mode, dtype=bool)
    for i, s in enumerate(streams):
        for j, r in enumerate(s):
            if not j or r["to_id"] != s[j-1]["to_id"]:
                start = j
                gradual = r["mix"] == 0
            ramp[i, j] = gradual
            if gradual:
                mode[i, j] = 2 if r["mix"] < 1 else 0
            elif r["from_id"] != r["to_id"] and j-start < SHOCK:
                mode[i, j] = 1
    return mode, ramp


def fit(streams):
    import numpy as np

    check(len(streams) == 768 and all(len(s) == 180 for s in streams), "unexpected tempo sample")
    x = np.asarray([[symbol(r) for r in s] for s in streams])
    y = np.asarray([[regime(r) for r in s] for s in streams], dtype=float)
    pure = y[:640].max(-1) == 1.
    counts = 1 + y[:640][pure].T @ np.eye(12)[x[:640][pure]]
    persistent = float((y[:640] == y[:640, :1]).all((1, 2)).mean())
    base = dict(emission=(counts/counts.sum(-1, keepdims=True)).tolist(), persistent=persistent)
    z, ramp = _labels(streams[640:])
    grid = []
    for hazard, drift in product(HAZARDS, RAMPS):
        model = dict(base, hazard=hazard, ramp=drift)
        traces = []
        for idx in (slice(None), np.arange(180) % 3 != 2):
            traces.append((*_filter(model, x[640:, idx]), y[640:, idx], z[:, idx], ramp[:, idx]))

        def score(floor, fixed=None):
            metrics = [_quality(_blend(p, m, floor, fixed)[0], m, *labels) for p, m, *labels in traces]
            return dict(objective=sum(q["objective"] for q in metrics)/2, regular=metrics[0], thinned=metrics[1])

        fixed = min((dict(fixed=f, **score(0, f)) for f in CONSTANTS), key=lambda k: k["objective"])
        for floor in FLOORS:
            grid.append(dict(hazard=hazard, ramp=drift, floor=floor, control=fixed, **score(floor)))
    best = min(grid, key=lambda k: k["objective"])
    result = dict(base, hazard=best["hazard"], ramp=best["ramp"], floor=best["floor"],
                  fixed=best["control"]["fixed"])
    check(valid(result), "invalid tempo model")
    return result, dict(training=640, validation=128, pure=int(pure.sum()), selected=best, grid=grid)
