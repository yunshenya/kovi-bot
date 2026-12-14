"""T02-only causal sequence models. One token is one frozen 64-feature snapshot."""
import math
from copy import deepcopy

import torch
from torch import nn

from data import TASKS, check
from heads import loss

STEPS = TASKS["T02"][1]
WIDTH = 16
HEADS = 2
DEPTH = WIDTH // HEADS


class Attention(nn.Module):
    """One post-norm self-attention block, following Vaswani et al. §§3.1–3.5."""

    def __init__(self, history=True, positions=True):
        super().__init__()
        self.project = nn.Linear(64, WIDTH)
        self.qkv = nn.Linear(WIDTH, 3 * WIDTH)
        self.mix = nn.Linear(WIDTH, WIDTH)
        self.norm1 = nn.LayerNorm(WIDTH)
        self.up = nn.Linear(WIDTH, 32)
        self.down = nn.Linear(32, WIDTH)
        self.norm2 = nn.LayerNorm(WIDTH)
        self.out = nn.Linear(WIDTH, 24)
        self.dropout = nn.Dropout(.1)
        t = torch.arange(STEPS, dtype=self.project.weight.dtype)[:, None]
        phase = t / (10000. ** (torch.arange(0, WIDTH, 2, dtype=t.dtype) / WIDTH))
        pe = torch.stack((phase.sin(), phase.cos()), -1).flatten(1)
        self.register_buffer("pe", pe if positions else torch.zeros_like(pe))
        # The current event is known. The next snapshot would reveal the answer.
        allowed = torch.ones(STEPS, STEPS, dtype=torch.bool).tril() if history else torch.eye(STEPS, dtype=torch.bool)
        self.register_buffer("blocked", ~allowed)

    def forward(self, x):
        batch, steps, _ = x.shape
        check(0 < steps <= STEPS, "invalid T02 sequence length")
        x = self.project(x) + self.pe[:steps]
        q, k, v = self.qkv(x).reshape(batch, steps, 3, HEADS, DEPTH).permute(2, 0, 3, 1, 4)
        logits = (q @ k.transpose(-1, -2)) / math.sqrt(DEPTH)
        weights = logits.masked_fill(self.blocked[:steps, :steps], -torch.inf).softmax(-1)
        context = (weights @ v).transpose(1, 2).reshape(batch, steps, WIDTH)
        h = self.norm1(x + self.dropout(self.mix(context)))
        h = self.norm2(h + self.dropout(self.down(self.up(h).relu())))
        return self.out(h)


class Recurrent(nn.Module):
    def __init__(self):
        super().__init__()
        self.project = nn.Linear(64, WIDTH)
        self.gru = nn.GRU(WIDTH, WIDTH, batch_first=True)
        self.out = nn.Linear(WIDTH, 24)

    def forward(self, x):
        h, _ = self.gru(self.project(x))
        return self.out(h)


def sequential(model, x):
    # data.read rejects any group that does not contain exactly STEPS events.
    return model(x.reshape(-1, STEPS, 64)).flatten(0, 1)


def fit_sequence(factory, train, validation, seed):
    torch.manual_seed(seed)
    model = factory()
    optimizer = torch.optim.AdamW(model.parameters(), lr=.001, weight_decay=.0001)
    order = torch.Generator().manual_seed(seed)
    ids = torch.arange(len(train.x)).reshape(len(train.groups), STEPS)
    best = math.inf
    for epoch in range(1, 31):
        model.train()
        for groups in torch.randperm(len(ids), generator=order).split(16):
            i = ids[groups].flatten()
            optimizer.zero_grad(set_to_none=True)
            obj = loss(train, sequential(model, train.x[i]), i)
            obj.backward()
            nn.utils.clip_grad_norm_(model.parameters(), 1., error_if_nonfinite=True)
            optimizer.step()
        model.eval()
        with torch.no_grad():
            value = loss(validation, sequential(model, validation.x), slice(None)).item()
        check(math.isfinite(value), "nonfinite validation loss")
        if value < best:
            best, selected, state = value, epoch, deepcopy(model.state_dict())
        if epoch - selected >= 4:
            break
    model.load_state_dict(state)
    return model, dict(validation_nll=best, best_epoch=selected, epochs=epoch,
                       parameters=sum(p.numel() for p in model.parameters()))
