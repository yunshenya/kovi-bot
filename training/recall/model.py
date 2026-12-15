"""Three content-addressed reads. Values are observations, never simulator truth."""
import torch
from torch import nn
from torch.nn.functional import one_hot


def symbols(x):
    return one_hot(x.long(), 4).double()


def inputs(worlds):
    # Only public snapshots. Do not use root numbers, family or outcome visibility.
    raw = torch.from_numpy(worlds.raw)
    signal, episode, link = raw.split((8, 48, 12), dim=1)
    query = symbols(torch.from_numpy(worlds.task))

    def memory(records):
        return (symbols(records[:, :, 1]), records[:, :, 3:4], records[:, :, 4:].log1p()/8.)

    return (query,
            torch.cat((symbols(signal[:, :, 2]), signal[:, :, 3:4], signal[:, :, 4:]/7.), -1),
            torch.cat((symbols(episode[:, :, 0]), *memory(episode)), -1),
            symbols(episode[:, :, 2]),
            torch.cat(memory(link), -1), symbols(link[:, :, 2]))


class Read(nn.Module):
    def __init__(self, query_width, key_width):
        super().__init__()
        self.query = nn.Linear(query_width, 16)
        self.hidden = nn.Linear(key_width, 24)
        self.key = nn.Linear(24, 16)

    def forward(self, query, records, values):
        q = self.query(query)
        k = self.key(self.hidden(records).tanh())
        weights = (torch.bmm(k, q.unsqueeze(-1)).squeeze(-1) / 4.).softmax(1)
        return torch.bmm(weights.unsqueeze(1), values).squeeze(1), weights


class Recall(nn.Module):
    def __init__(self):
        super().__init__()
        self.state = Read(6, 6)
        self.episode = Read(8, 10)
        self.link = Read(4, 6)

    def forward(self, task, signals, episodes, relays, links, actions):
        # There is only one decision, after all eight pre-cutoff readings.
        state, sw = self.state(signals[:, -1], signals, signals[:, :, :4])
        relay, ew = self.episode(torch.cat((state, task), -1), episodes, relays)
        action, lw = self.link(relay, links, actions)
        return (state, relay, action), (sw, ew, lw)


def objective(prediction, features, labels):
    # Auxiliary supervision belongs only here. At inference each query is
    # built from the preceding prediction, even when it is wrong.
    (state, relay, action), (_, episodes, links) = prediction
    task, _, ek, _, lk, _ = features
    relevant_episode = ((ek[:, :, :4] == symbols(labels[:, 0])[:, None]).all(-1)
                        & (ek[:, :, 4:8] == task[:, None]).all(-1))
    relevant_link = (lk[:, :, :4] == symbols(labels[:, 1])[:, None]).all(-1)

    def nll(p):
        # All observations can be wrong, leaving no mass on a class.
        return -(p + 1e-6).log().mean()

    def label_loss(p, i):
        return nll(p.gather(1, labels[:, i:i+1]))

    return (label_loss(action, 2) + .5*label_loss(relay, 1) + .5*label_loss(state, 0)
            + .15*nll((episodes*relevant_episode).sum(1)) + .15*nll((links*relevant_link).sum(1)))
