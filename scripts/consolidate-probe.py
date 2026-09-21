#!/usr/bin/env python3
"""§7.5 那两轮巩固探针：**权重这一根支柱到底会不会积累**。

    scripts/consolidate-probe.py build <候选(带时间).jsonl> <示范.jsonl> <输出目录>
    scripts/consolidate-probe.py verdict <预登记.json> <A 的 test loss> <B 的 test loss>

# 它在回答什么问题

计划 §7.5 把这条写成"最便宜的反证实验"，而且**先把判据登记好**：

> 两批各约 200 条按时间排序的样本，第一轮训 A、第二轮在其上继续训 B，
> 另备约 100 条从不参与训练与选型的探针。
> **若第二轮 ≤ 第一轮，说明"积累"没有发生**——权重支柱降级为"只做教师蒸馏"，
> "终身学习"落到上下文 + 参数 + 技能库三层。

这是整个 v2 架构里**唯一一条预先写好失败条件的实验**：它失败不是说模型不好，
而是说"接着训就会更好"这个前提不成立，于是"终身学习"必须落到别的地方。

# 三条纪律

1. **判据先登记**：`build` 在**任何训练之前**写下判据、指标与三个文件的 SHA-256。
   训练之后再定判据，就是给自己留后门。
2. **探针从不参与训练与选型**：它们只出现在两份 `test.jsonl` 里，两臂看到的是
   **同一批**。哪一臂的 test loss 更低，才谈得上"更好"。
3. **样本量按实际说，不按设计说**：§7.5 设想的是两批各约 200 条、探针约 100 条；
   实到多少就写多少，并把**时间跨度**一起写进预登记——两批落在同两小时里，
   与"跨月积累"根本不是同一件事，这个界不写清，结论会被读大。
"""

from __future__ import annotations

import hashlib
import json
import pathlib
import sys

# 探针抽法：每 N 组抽一组。用"每第 N 组"而不是随机，是为了**可复现且与时间无关**
# ——随机要记种子，而带种子的随机在样本这么少时容易抽出偏斜的批次。
PROBE_EVERY = 10


def fail(message: str) -> None:
    print(message, file=sys.stderr)
    raise SystemExit(1)


def digest(path: pathlib.Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def load_jsonl(path: pathlib.Path) -> list[dict]:
    try:
        return [
            json.loads(line)
            for line in path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
    except (OSError, json.JSONDecodeError) as error:
        fail(f"读不了 {path}：{error}")


def context_key(messages: list[dict]) -> str:
    return json.dumps(messages, ensure_ascii=False, sort_keys=True)


def cmd_build(candidates: pathlib.Path, demos: pathlib.Path, out: pathlib.Path) -> None:
    # 候选是**按时间升序**的（`persona-distill` 保证，见 corpus_export 的注释）。
    rows = load_jsonl(candidates)
    if not rows:
        fail(f"{candidates} 是空的")
    if any("occurred_at" not in row for row in rows):
        fail(
            f"{candidates} 里有候选没有 occurred_at——**按时间分批的实验不能靠文件顺序猜**，"
            "先重新导出语料再挖一次（导出要带时间，见 corpus_export 的文档）"
        )
    stamps = [row["occurred_at"] for row in rows]
    if stamps != sorted(stamps):
        fail(f"{candidates} 不是按时间升序的——上游排序坏了，先修它再跑实验")
    order = {context_key(row["messages"]): index for index, row in enumerate(rows)}
    if len(order) != len(rows):
        fail("候选里有重复的上下文，无法按时序定位示范")

    groups: dict[int, list[str]] = {}
    for demo in load_jsonl(demos):
        messages = demo["messages"]
        key = context_key(messages[:-1])
        if key not in order:
            fail(
                "示范里出现了候选表里没有的上下文——两边不是同一批数据，"
                "先把 mine/demos 重跑一遍再来"
            )
        groups.setdefault(order[key], []).append(json.dumps(demo, ensure_ascii=False))
    missing = [index for index in order.values() if index not in groups]
    if missing:
        fail(f"有 {len(missing)} 个候选一条示范都没有（教师那一步没跑完？）")

    indexes = sorted(groups)
    probes = [index for position, index in enumerate(indexes) if position % PROBE_EVERY == 0]
    rest = [index for index in indexes if index not in set(probes)]
    if len(rest) < 2:
        fail("可训练的上下文太少，切不出两批")
    half = len(rest) // 2
    early, late = rest[:half], rest[half:]
    probe_lines = [line for index in probes for line in groups[index]]

    out.mkdir(parents=True, exist_ok=True)
    written: dict[str, pathlib.Path] = {}
    for name, selection in (("a", early), ("b", late)):
        directory = out / name
        directory.mkdir(exist_ok=True)
        train = [line for index in selection for line in groups[index]]
        # 每批的 valid 取自己最后 10%（训练内部早停用，与探针无关）。
        cut = max(1, len(train) // 10)
        (directory / "train.jsonl").write_text(
            "\n".join(train[:-cut]) + "\n", encoding="utf-8"
        )
        (directory / "valid.jsonl").write_text(
            "\n".join(train[-cut:]) + "\n", encoding="utf-8"
        )
        # **两臂的 test.jsonl 是同一批探针**：不同就不是同一个判据了。
        (directory / "test.jsonl").write_text(
            "\n".join(probe_lines) + "\n", encoding="utf-8"
        )
        written[name] = directory / "train.jsonl"
    written["probe"] = out / "a" / "test.jsonl"

    criterion = {
        "metric": "探针集上的 test loss（mlx_lm.lora --test 自报）",
        "decision": "loss_B < loss_A ⇒ 积累发生了；loss_B >= loss_A ⇒ 按 §7.5 降级权重支柱",
        "secondary": "复读率 / 长度 / 与她的相似度（persona-eval.py），**次要**：主判据只有一个数",
    }
    registration = {
        "criterion": criterion,
        "counts": {
            "candidates": len(rows),
            "groups_trained": len(rest),
            "batch_a_groups": len(early),
            "batch_b_groups": len(late),
            "probe_groups": len(probes),
            "probe_samples": len(probe_lines),
        },
        "time_span": {
            "first": stamps[0],
            "last": stamps[-1],
            "note": (
                "两批落在这一段里。§7.5 设想的是跨时间的积累，**这一段只有上面这些分钟**——"
                "所以这条实验证明的是「同一分布上继续训会不会积累」，不是「跨月积累」"
            ),
        },
        "hashes": {name: digest(path) for name, path in written.items()},
    }
    (out / "pre-registration.json").write_text(
        json.dumps(registration, ensure_ascii=False, indent=1) + "\n", encoding="utf-8"
    )
    print(f"批 A {len(early)} 组 / 批 B {len(late)} 组 / 探针 {len(probes)} 组（{len(probe_lines)} 条）")
    print(f"时间跨度 {stamps[0]} → {stamps[-1]}")
    print(f"预登记 → {out/'pre-registration.json'}")


def cmd_verdict(registration: pathlib.Path, loss_a: str, loss_b: str) -> None:
    data = json.loads(registration.read_text(encoding="utf-8"))
    a, b = float(loss_a), float(loss_b)
    happened = b < a
    print(f"判据：{data['criterion']['decision']}")
    print(f"探针 {data['counts']['probe_samples']} 条；A={a:.4f}  B={b:.4f}")
    print(
        "结论：**积累发生了**（第二轮更好）" if happened
        else "结论：**积累没有发生**（第二轮不更好）⇒ 按 §7.5 把权重支柱降级为「只做教师蒸馏」"
    )
    # 退出码：积累没发生是**实验的成功**（它回答了问题），不是失败。永不非零。
    return 0


def main(argv: list[str]) -> None:
    if len(argv) == 5 and argv[1] == "build":
        cmd_build(pathlib.Path(argv[2]), pathlib.Path(argv[3]), pathlib.Path(argv[4]))
        return
    if len(argv) == 5 and argv[1] == "verdict":
        cmd_verdict(pathlib.Path(argv[2]), argv[3], argv[4])
        return
    fail(__doc__ or "用法：consolidate-probe.py build|verdict …")


if __name__ == "__main__":
    main(sys.argv)
