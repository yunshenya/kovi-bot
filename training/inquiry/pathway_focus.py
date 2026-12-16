"""Cost-sensitive auxiliary experiment for rare pairs, kept separate from the main estimates."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch
from torch.nn.functional import binary_cross_entropy_with_logits

from audit import check
from drift_train import packed
from pathway_data import CHILD, CHILD_DEV, OPEN, OPEN_DEV
from pathway_train import combine, follow, read
from regret_train import augment
from sequence_replay import load
from sequence_train import targets
from train import fit, setup

# The three unordered pairs are indexed by the excluded channel.
PAIRS = ((1, 2), (0, 2), (0, 1))
WEIGHT = 100


def initial(data):
    contexts, (x, hits, _, _) = data
    y = targets(hits)
    labels = torch.stack([y[:, 1+i, 12+j] for i, j in PAIRS], -1)
    return augment(x, contexts)[:, 0], labels


def paid(data):
    x, y = follow(data)
    return x, y[..., 6:]


def loss(net, x, y):
    # At the root all three *pairs* are candidates. After i, column j
    # represents a follow-up, so the bought channel is masked.
    available = x[:, :3] == 0
    return binary_cross_entropy_with_logits(net(x)[available], y[available],
                                            pos_weight=x.new_tensor(WEIGHT))


def train(split, dest):
    raw = (dest/"model.json").read_bytes()
    source = sha256(raw).hexdigest()
    check(source == (dest/"model.sha256").read_text().strip(), "wrong pathway parent")
    audits, runs, heads = [], {}, {}

    def examples(seeds, transform):
        values = []
        for audit, data in split(seeds):
            audits.append(audit)
            values.append(transform(data))
        if transform is paid:
            return combine(values)
        return tuple(torch.cat(x) for x in zip(*values, strict=True))

    for key, transform, training, dev in (("after", paid, CHILD, CHILD_DEV), ("root", initial, OPEN, OPEN_DEV)):
        a, b = examples(training, transform), examples(dev, transform)
        net, run = fit(a, b, 17, width=3, objective=loss)
        heads[key] = packed(net)
        runs[key] = dict(**run, positives=int(a[1].sum()), validation_positives=int(b[1].sum()))
        print(key, runs[key], flush=True)
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    model = dict(format="yunxi-pathway-focus/1", domain="synthetic", source=source, dataset=digest, **heads)
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(model=sha256(raw).hexdigest(), audit=audits, runs=runs, positive_weight=WEIGHT,
                torch=str(torch.__version__))
    (dest/"focus.json").write_bytes(raw)
    (dest/"focus.sha256").write_text(info["model"]+"\n")
    (dest/"focus_fit.json").write_text(json.dumps(info, indent=2, sort_keys=True, allow_nan=False)+"\n")
    print(info["model"], flush=True)


def main(exe, dest):
    setup()
    models, joint = load()[:2]

    def split(seeds):
        for seed, count in seeds.items():
            yield read(exe, seed, count, models, joint)

    train(split, dest)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path)
    args = parser.parse_args()
    main(args.exe, args.dest)
