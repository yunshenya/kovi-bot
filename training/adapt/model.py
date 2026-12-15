"""T25 residual state estimator shared by the four lamp hypotheses."""
import torch
from torch import nn

WINDOW = 6
STEPS = 16


def features(rows):
    # Only the current primary measurement is visible at t. The result and
    # any secondary measurement from t may first enter a token at t+1.
    history = [row["history"] for row in rows]
    prior = torch.tensor([row["prior"] for row in rows], dtype=torch.float64)
    raw = torch.tensor([[[e["signal"]["value"], e["signal"]["quality"],
                          -1 if e["sense"] is None else e["sense"],
                          e["outcome"]["relay"], int(e["outcome"]["passed"])]
                         for e in h] for h in history], dtype=torch.float64)
    if (prior.shape != (len(rows), STEPS, 4) or raw.shape != (len(rows), STEPS, 5)
            or not (prior > 0).all() or not torch.allclose(prior.sum(-1), torch.ones_like(prior[..., 0]))
            or not torch.isfinite(raw).all()):
        raise ValueError("invalid trajectory or prior")
    symbol = torch.arange(4)
    now = raw[:, :, :1]
    time = torch.arange(STEPS)[:, None]
    age = torch.arange(1, WINDOW+1)
    mask = (time >= age).expand(len(rows), -1, -1)
    lagged = raw[:, (time-age).clamp_min(0)]
    previous, quality, sense, relay, passed = [x[..., None] for x in lagged.unbind(-1)]
    q = torch.stack(torch.broadcast_tensors(prior, now == symbol, raw[:, :, 1:2], prior.log()/8), -1)
    tokens = torch.stack(torch.broadcast_tensors(
        previous == symbol, quality, relay == symbol, passed,
        sense >= 0, sense == symbol, age[:, None]/float(WINDOW),
        previous == relay, previous == now.unsqueeze(-2)), -1)
    # Each row scores all four hypotheses using a shared network.
    tokens = tokens.transpose(2, 3).masked_fill(~mask[:, :, None, :, None], 0.)
    return tuple(x.flatten(0, 1) for x in (prior, q, tokens, mask))


class State(nn.Module):
    def __init__(self):
        super().__init__()
        self.query = nn.Linear(4, 8)
        self.key = nn.Linear(9, 8)
        self.value = nn.Linear(9, 8)
        self.hidden = nn.Linear(12, 12)
        self.delta = nn.Linear(12, 1)

    def forward(self, prior, q, tokens, mask):
        score = (self.query(q).unsqueeze(2)*self.key(tokens)).sum(-1) / 8**.5
        active = mask[:, None, :]
        weight = score.masked_fill(~active, -1e9).softmax(2) * active
        memory = (weight.unsqueeze(-1)*self.value(tokens).tanh()).sum(2)
        fused = self.hidden(torch.cat((q, memory), -1)).tanh()
        correction = self.delta(fused).squeeze(-1)
        # With no completed transition, keep the analytical state unchanged.
        return prior.log() + correction * mask.any(1, keepdim=True)
