"""Learn signed future losses under the last frozen controller at each feasible balance."""
from math import gcd

import numpy as np

from audit import check
from blind_data import CONDITIONS
from horizon_budget import TICKS
from outlook_budget import predictions
from realize_review import active_paths
from realize_value import BINS, accumulate, differences, smooth
from regret_review import continuations, rewards
from regret_train import augment
from scarcity_budget import CASES, STATES, schedule


def risk_state(states, rate):
    # rate is inferred from the common receipt history before the new test.
    return states+STATES*(rate >= .8)


def estimate(scarcity, outlook, realize, demand):
    counts = np.zeros((2*STATES, BINS), int)
    totals = {}
    for key, cases in CASES.items():
        prices, limit = CONDITIONS[cases[-1]]
        totals[key] = np.zeros((*counts.shape, 1+limit//gcd(*prices), 3, 3), int)

    for contexts, (x, hits, order, labels) in demand:
        states = schedule(labels, order)[0]
        history = risk_state(states, x[:, 0, 38].numpy())
        prob, now, later = predictions(outlook, realize, contexts, augment(x, contexts), width=12)
        scores = prob, now.numpy(), later.numpy()
        shared = None
        for key, cases in CASES.items():
            prices, limit = CONDITIONS[cases[-1]]
            steps = np.asarray(prices)//gcd(*prices)
            after, paths = active_paths(scores, realize[key], scarcity[key], order, states, prices, limit)
            reward = rewards(hits, prices)
            sample = np.zeros_like(counts)
            for idx, suffix in continuations(order, after, paths, reward, len(labels)):
                if len(idx):
                    left = TICKS-1-order[idx[0], 1]
                    accumulate(sample, totals[key], history[idx], left, differences(suffix, steps))
            del after, paths
            if shared is None:
                shared = sample
            else:
                check(np.array_equal(shared, sample), "mismatched continuation samples")
        counts += shared
    curves = {}
    for key, total in totals.items():
        values, directions = smooth(counts, total)
        check(not values[:, 0].any() and not directions[:, 0].any(), "nonzero terminal loss")
        curves[key] = values, dict(counts=counts.tolist(), directions=directions.reshape(-1).tolist())
    return curves
