# SPDX-License-Identifier: GPL-3.0-only
"""Train locally on synthetic prefixes. Only the exported, frozen tensors run in Rust."""
import argparse
import math
from copy import deepcopy
from pathlib import Path

import torch
from safetensors.torch import save_file
from torch import nn

from data import CHARS, DEADLINE, DEV, TRAIN, WINDOW, dialogues

DIM, HEADS, META = 16, 4, 11
SEEDS = (2718, 3141, 5772)
TRAIN_ROUNDS = 480


def chars(text):
    letters = [c.lower() if c.isascii() else c for c in text.strip()]
    return letters if len(letters) <= CHARS else letters[:CHARS // 2] + letters[-CHARS // 2:]


def encode(samples, vocab):
    # An utterance is encoded only once per batch. No speaker ID or room ID is available.
    table = {line.text for s in samples for line in s.history[-WINDOW:]}
    texts = {text: i for i, text in enumerate(sorted(table))}
    lookup = {c: i + 1 for i, c in enumerate(vocab)}
    words = torch.zeros(len(texts), CHARS, dtype=torch.long)
    lengths = torch.zeros(len(texts), dtype=torch.long)
    for text, i in texts.items():
        seq = [lookup.get(ch, 0) for ch in chars(text)]
        words[i, :len(seq)] = torch.tensor(seq)
        lengths[i] = max(len(seq), 1)
    ids, positions, meta, labels = [], [], [], []
    for s in samples:
        history = s.history[-WINDOW:]
        n = len(history)
        rows = []
        for j, line in enumerate(history):
            elapsed = s.idle if j == n - 1 else 0
            gap = max(line.gap, 0) if j else 0
            text = line.text.rstrip()
            rows.append([
                float(line.me), float(line.unread),
                gap / (gap + 3000), min(2., math.log1p(gap / 1000) / 4),
                math.log1p(len(chars(line.text))) / 3,
                min(1., elapsed / DEADLINE), float(elapsed >= DEADLINE),
                float(text.endswith(("?", "？"))),
                float(text.endswith(("，", ",", "：", ":"))),
                float(text.endswith(("…", "..."))),
                float(line.has_media),
            ])
        ids.append([texts[line.text] for line in history] + [0] * (WINDOW - n))
        positions.append(n - 1)
        meta.append(rows + [[0.] * len(rows[0])] * (WINDOW - n))
        labels.append(s.target)
    return words, lengths, torch.tensor(ids), torch.tensor(positions), torch.tensor(meta), torch.tensor(labels)


class Block(nn.Module):
    """Matches attention_core::TransformerEncoderBlock, with last-position readout."""
    def __init__(self):
        super().__init__()
        for key in "qkvo":
            setattr(self, key, nn.Linear(DIM, DIM, bias=False))
        self.ln1 = nn.LayerNorm(DIM)
        self.ln2 = nn.LayerNorm(DIM)
        self.ff1 = nn.Linear(DIM, DIM * 2)
        self.ff2 = nn.Linear(DIM * 2, DIM)
        angle = torch.arange(CHARS)[:, None] / (10000 ** (torch.arange(0, DIM, 2) / DIM))
        self.register_buffer("pe", 0.35 * torch.stack([angle.sin(), angle.cos()], -1).flatten(1), persistent=False)

    def forward(self, x, position=True, attention=True):
        batch, n, _ = x.shape
        if position:
            x = x + self.pe[:n]

        def project(layer):
            return layer(x).reshape(batch, n, HEADS, DIM // HEADS).transpose(1, 2)

        if attention:
            ctx = nn.functional.scaled_dot_product_attention(
                project(self.q), project(self.k), project(self.v), is_causal=True)
            x = x + self.o(ctx.transpose(1, 2).reshape(batch, n, DIM))
        x = self.ln1(x)
        return self.ln2(x + self.ff2(nn.functional.silu(self.ff1(x))))


class Policy(nn.Module):
    def __init__(self, vocab):
        super().__init__()
        self.embedding = nn.Embedding(len(vocab) + 1, DIM)
        nn.init.normal_(self.embedding.weight, std=0.35)
        self.letters = Block()
        self.metadata = nn.Linear(META, DIM)
        self.turns = nn.ModuleList([Block(), Block()])
        self.readout = nn.Linear(DIM, 3)
        self.register_buffer("vocab", torch.tensor(list(map(ord, vocab)), dtype=torch.int32))
        self.register_buffer("temperature", torch.tensor([1.]))

    def forward(self, data, select, ablate=""):
        words, lengths, ids, positions, meta, _ = data
        slots, end, features = ids[select], positions[select], meta[select]
        rows = torch.arange(len(select))
        if ablate == "last":
            slots, features = slots[rows, end, None], features[rows, end, None]
            end = torch.zeros_like(end)
        unique, index = slots.unique(return_inverse=True)
        size = lengths[unique]
        letters = words[unique, :size.max()]
        if self.training:
            letters = letters.masked_fill(torch.rand(letters.shape) < 0.045, 0)
        hidden = self.letters(self.embedding(letters))
        text = hidden[torch.arange(len(unique)), size - 1]
        if ablate == "clock":
            features[:, :, [2, 3, 5, 6]] = 0.
        x = 0.5 * text[index] + self.metadata(features)
        for i, block in enumerate(self.turns):
            x = block(x, position=(i == 0), attention=ablate != "attention")
        return self.readout(x[rows, end]) / self.temperature


def train_member(seed, epochs):
    if epochs < 1:
        raise ValueError("training needs at least one epoch")
    torch.set_num_threads(2)
    torch.manual_seed(seed)
    torch.use_deterministic_algorithms(True)
    train_rows = dialogues(TRAIN, TRAIN_ROUNDS, 2718)
    dev_rows = dialogues(DEV, 52, 2719)
    # Augmentation can recreate a reserved phrase (for example, repeated letters).
    reserved = {s.history[-1].text for s in dev_rows}
    train_rows = [s for s in train_rows if all(line.text not in reserved for line in s.history)]
    assert not {s.history for s in train_rows} & {s.history for s in dev_rows}
    for rows in (train_rows, dev_rows):
        assert len({(s.history, s.idle) for s in rows}) == len(rows), "conflicting labels"
    vocab = sorted({c for s in train_rows for line in s.history for c in chars(line.text)})
    data, dev = encode(train_rows, vocab), encode(dev_rows, vocab)
    model = Policy(vocab)
    opt = torch.optim.AdamW(model.parameters(), lr=0.004, weight_decay=0.015)
    sched = torch.optim.lr_scheduler.CosineAnnealingLR(opt, epochs, eta_min=0.0007)
    best_nll = math.inf
    best = None
    print(f"train={len(train_rows)} dev={len(dev_rows)} chars={len(vocab)} params={sum(p.numel() for p in model.parameters())}")
    for epoch in range(epochs):
        model.train()
        for idx in torch.randperm(len(train_rows)).split(128):
            opt.zero_grad(set_to_none=True)
            loss = nn.functional.cross_entropy(model(data, idx), data[-1][idx], label_smoothing=0.015)
            loss.backward()
            nn.utils.clip_grad_norm_(model.parameters(), 1.)
            opt.step()
        sched.step()
        model.eval()
        with torch.no_grad():
            out = model(dev, torch.arange(len(dev_rows)))
            pred = out.argmax(1)
            acc = (pred == dev[-1]).float().mean().item()
            nll = nn.functional.cross_entropy(out, dev[-1]).item()
            print(f"epoch={epoch+1} dev={acc:.4f} nll={nll:.4f}", flush=True)
            if nll < best_nll:
                best_nll = nll
                best = (epoch + 1, acc, deepcopy(model.state_dict()))
    with torch.no_grad():
        if best is None or best[1] < .95:
            raise SystemExit("development accuracy too low to export")
        print(f"seed={seed} selected_epoch={best[0]} dev={best[1]:.4f} nll={best_nll:.4f}")
        model.load_state_dict(best[2])
        out = model(dev, torch.arange(len(dev_rows)))
        # Calibration sees only development cases, never the independent challenge.
        grid = torch.linspace(.75, 3., 91)
        losses = [nn.functional.cross_entropy(out / t, dev[-1]) for t in grid]
        model.temperature[0] = grid[torch.stack(losses).argmin()]
        print("temperature", model.temperature.item())
        for ablate in ("", "attention", "last", "clock"):
            pred = model(dev, torch.arange(len(dev_rows)), ablate).argmax(1)
            print(ablate or "full", torch.bincount(dev[-1]*3 + pred,minlength=9).reshape(3, 3).tolist())
    return model


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("destination", type=Path, help="candidate .safetensors file")
    parser.add_argument("--epochs", type=int, default=28)
    args = parser.parse_args()
    members = nn.ModuleList([train_member(seed, args.epochs) for seed in SEEDS])
    save_file(members.state_dict(), args.destination)
