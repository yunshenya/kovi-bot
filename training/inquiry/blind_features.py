"""Build training tensors exclusively from preceding receipts."""
import torch
from torch.nn import functional as F

from drift_data import symbol
from return_data import regime


def windows(streams):
    """Each feature at time n excludes receipt n, even for the nearest matching key."""
    labels = torch.tensor([[symbol(r) for r in s] for s in streams])
    onehot = F.one_hot(labels, 4).double()
    total = F.pad(onehot.cumsum(1), (0, 0, 1, 0))
    n = torch.arange(labels.shape[1])
    freq = [(total[:, n]-total[:, (n-k).clamp_min(0)])/n.clamp(1, k)[:, None] for k in (2, 5, 12, 32)]
    length = (n.clamp_max(32)/32)[None, :, None].expand(len(labels), -1, 1)
    recall = onehot.new_zeros((*labels.shape, 5))
    keys = labels.unfold(1, 5, 1)
    # Compare n-5..n with t-5..t, then read the next five completed symbols at t.
    t = n[5:-12]
    if len(t):
        scores = (keys[:, 12:-1, None, :] == keys[:, None, :len(t), :]).double().mean(-1)
        scores.masked_fill_(t[None, :] > n[17:, None]-12, -torch.inf)
        values = (total[:, t+5]-total[:, t])/5
        recall[:, 17:, :4] = (6*scores).softmax(-1) @ values
        recall[:, 17:, 4] = scores.amax(-1)
    return torch.cat((*freq, length, recall), -1)


def examples(streams):
    x = windows(streams).flatten(0, 1)
    y = torch.tensor([regime(r) for s in streams for r in s])
    # A matched training subset without retrieval keeps this ablation in support.
    local = x[::4].clone()
    local[:, 17:] = 0
    return torch.cat((x, local)), torch.cat((y, y[::4]))


@torch.no_grad()
def augment(streams, observer, training):
    x = windows(streams)
    p = observer(x).softmax(-1)
    x[:, :, 17:] = 0.
    local = observer(x).softmax(-1)
    blank = observer(torch.zeros(22)).softmax(-1)
    rows = []
    for i, s in enumerate(streams):
        for j, r in enumerate(s):
            if r["passed"]:
                continue
            states = [p[i, j]]
            if training and j % 4 == 0:
                states.append(blank if j % 8 == 0 else local[i, j])
            for v in states:
                history = torch.cat((v, v.square())).tolist()
                rows.append(dict(x=[a+history for a in r["x"]], causes=r["causes"], branches=r["branches"]))
    return rows
