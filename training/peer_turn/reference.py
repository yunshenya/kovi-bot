# SPDX-License-Identifier: GPL-3.0-only
"""Export calibrated scores for the Rust parity test, without expected action labels."""
import argparse
import json
from dataclasses import asdict
from pathlib import Path

from data import Line, Sample
from evaluate import load, predict
from train import encode


def reference(weights, destination):
    members, vocabulary = load(weights)
    pairs = [
        ("早", "要不要听下去？", "嗯嗯", 640),
        ("早", "我已经到家了。", "嗯嗯", 640),
        ("你在吗？", "在呀，怎么啦？", "在不在？", 780),
        ("你在吗？", "在呀，怎么啦？", "在不在？", 6000),
        ("Hello", "现在有空哦", "🙂", -1),
    ]
    rows = [Sample((Line("你好呀"),), 2250, 0)]
    for start, reply, tail, ms in pairs:
        rows.append(Sample((
            Line(start, False, False),
            Line(reply, True, False, 2300),
            Line(tail, gap=ms),
        ), 3300, 0))
    rows.append(Sample((Line("今天不太舒服……"),), 18800, 0))
    rows.append(Sample((Line("我其实想问你一件事，我自己想了很久，还是决定跟你说说，我有一点点担心……"),), 2650, 0))
    rows.append(Sample((Line(""), Line("头一次来，请多指教", gap=200)), 900, 0))
    scores = predict(members, encode(rows, vocabulary))
    data = [
        dict(turns=[asdict(line) for line in row.history], idle=row.idle, logits=values.tolist())
        for row, values in zip(rows, scores)
    ]
    destination.write_text("[\n" + ",\n".join(json.dumps(d, ensure_ascii=False) for d in data) + "\n]\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("weights", type=Path)
    parser.add_argument("destination", type=Path)
    reference(**vars(parser.parse_args()))
