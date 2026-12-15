"""Signed changes in important learning actually captured by a frozen policy."""
from math import gcd

import numpy as np

from audit import check
from blind_data import CONDITIONS
from horizon_budget import TICKS
from regret_review import continuations, frozen_paths, rewards
from scarcity_budget import STATES, schedule

BINS = 19
PRIOR = 96


def bins(left):
    return (left+9)//10


def differences(suffix, steps):
    # The impossible cells are padding. They never contribute a candidate.
    change = np.zeros((*suffix.shape, len(steps)), int)
    for i, step in enumerate(steps):
        change[:, step:, i] = suffix[:, step:]-suffix[:, :-step]
    return change


def accumulate(counts, totals, states, left, change):
    # Sum separately for adverse, unchanged and beneficial budget reductions.
    b = bins(left)
    for state in np.unique(states):
        group = change[states == state]
        counts[state, b] += len(group)
        totals[state, b, ..., 0] += group.sum(0)
        totals[state, b, ..., 1] += (group > 0).sum(0)
        totals[state, b, ..., 2] += (group < 0).sum(0)


def smooth(counts, totals):
    # Shrink each time/state cell toward its pooled time bin. No clipping of
    # signed differences. Round cent predictions to nearest, ties away from zero.
    n = counts[..., None, None, None]
    size = n.sum(0)
    check((size > 0).all(), "missing remaining-time bin")
    denom = (n+PRIOR)*size
    num = totals*size+PRIOR*totals.sum(0)
    scaled = num*np.array([1, 1000, 1000])
    rounded = np.sign(scaled)*((np.abs(scaled)+denom//2)//denom)
    return rounded[..., 0], rounded[..., 1:]


def estimate(scarcity, outlook, regret, demand, key, limit):
    prices = CONDITIONS[key][0]
    unit = gcd(*prices)
    steps = np.asarray(prices)//unit
    counts = np.zeros((STATES, BINS), int)
    totals = np.zeros((*counts.shape, 1+limit//unit, 3, 3), int)
    for data in demand:
        _, (_, hits, order, labels) = data
        schedule(labels, order)
        after, paths = frozen_paths(scarcity, outlook, regret, data, key, limit)
        reward = rewards(hits, prices)
        for idx, future in continuations(order, after, paths, reward, len(labels)):
            if len(idx):
                tick = order[idx[0], 1]
                states = labels[order[idx, 0], tick]
                accumulate(counts, totals, states, TICKS-1-tick, differences(future, steps))
        del after, paths
    loss, directions = smooth(counts, totals)
    check(not loss[:, 0].any() and not directions[:, 0].any(), "nonzero terminal loss")
    return loss, dict(counts=counts.tolist(), directions=directions.reshape(-1).tolist())
