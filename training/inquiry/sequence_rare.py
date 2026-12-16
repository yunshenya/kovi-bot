"""A separate cost-sensitive detector, evaluated at a fixed one-point incentive."""
import argparse
from hashlib import sha256
import json
from pathlib import Path

import torch
from torch.nn.functional import binary_cross_entropy_with_logits

from audit import check
from drift_train import packed
from realize_replay import load
from sequence_data import RARE_DEV, RARE_TRAIN
from sequence_train import examples, read
from train import fit, setup

POS_WEIGHT = 100


def pairs(data):
    x, y = examples(data)
    paid = x[:, :3].sum(1) == 1
    return x[paid], y[paid, 12:15]


def loss(net, x, y):
    available = x[:, :3] == 0
    return binary_cross_entropy_with_logits(net(x)[available], y[available],
                                            pos_weight=x.new_tensor(POS_WEIGHT))


def train(training, dev, audits, dest):
    net, run = fit(training, dev, 17, width=3, objective=loss)
    digest = sha256("".join(a["sha256"] for a in audits).encode()).hexdigest()
    source = sha256((dest/"model.json").read_bytes()).hexdigest()
    check(source == (dest/"model.sha256").read_text().strip(), "wrong parent policy")
    model = dict(format="yunxi-sequence-rare/1", domain="synthetic", dataset=digest,
                 source=source, head=packed(net))
    raw = (json.dumps(model, separators=(",", ":"), allow_nan=False)+"\n").encode()
    info = dict(audit=audits, run=run, positive_weight=POS_WEIGHT, torch=str(torch.__version__),
                model=sha256(raw).hexdigest(),
                training_positives=int(training[1].sum()), dev_positives=int(dev[1].sum()))
    (dest/"rare.json").write_bytes(raw)
    (dest/"rare.sha256").write_text(info["model"]+"\n")
    (dest/"rare_fit.json").write_text(json.dumps(info, sort_keys=True, indent=2, allow_nan=False)+"\n")
    print(info, flush=True)


def main(exe, dest):
    setup()
    models, joint, *_ = load()
    audits = []

    def split(seeds):
        for seed, count in seeds.items():
            audit, data = read(exe, seed, count, models, joint)
            audits.append(audit)
            yield data

    train(pairs(split(RARE_TRAIN)), pairs(split(RARE_DEV)), audits, dest)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("dest", type=Path, help="directory containing the frozen sequence model")
    args = parser.parse_args()
    main(args.exe, args.dest)
