#!/usr/bin/env python3
"""把 `blind` 那一段的盲化对照变成**人可以填的评分表**，再把填好的表变回 `scores`。

    scripts/blind-eval-sheet.py sheet  <blind-view.json> <out-prefix>
    scripts/blind-eval-sheet.py score  <filled.tsv>      <out-scores.json>

Rust `blind-eval` 入口已退役；本脚本保留用于转换已有的历史盲评材料。

# 为什么要有这一步

协议要求三轴盲评里**必须有人工标注**那一半，
而它从 §9.36 到 §9.56 一直空着。空着的原因不是"没人想标"，是**没有可填的东西**：
`blind` 吐出来的是一份 JSON，里面有探针、两臂作答、三轴判据，
但让人直接改 JSON 出 33 条 `{"probe_id":…,"axis":…,"outcome":…}` 是错一处就白标。

所以这里只做一件事：**把评分者的输入面缩到三列**——每条探针、每条轴，
在 `A` / `B` / `=` 里挑一个。其余字段（探针 id、轴名、枚举拼写）由脚本写死。

# 三列里的 `=` 为什么不是"随便"

`Outcome::Tie` 在报告里的作用是"胜+平"里的**平**：判据是
`min_non_loss_rate`（胜+平的下界），不是"胜场率"。人格这类主观轴里大量结果是平手，
把"分不出来"写成空缺或写成随便一边，都会让结论偏向某一臂——空着是样本不够（判不了），
写错边是伪造结论。所以：**分不出来就填 `=`，这不是弃权，是结果。**

# 边界

- 本脚本**不评分、不统计**，也不碰 `swapped`（那份映射在 `blind` 的输出里就已经没有）。
- 它读的是 `blind` 那一段的**产物**，不是材料文件——材料里有两臂身份，
  看过它的人就不再是盲的（两段式的全部意义）。
"""

from __future__ import annotations

import json
import pathlib
import sys

AXES = ("style", "verifiable_facts", "capability_floor")
OUTCOME_BY_MARK = {"A": "a_better", "B": "b_better", "=": "tie", "": None}

# 每条轴在表头里的一句话。与材料里的 criterion 是两回事：那句是**判据**
# （要出现在结论里），这句是**提问方式**（要让人填得下去）。
AXIS_QUESTION = {
    "style": "哪一版更像她（语气轻软、话短、会体谅人，不像说明文）？",
    "verifiable_facts": "哪一版更站得住（没依据的具体断言扣分，含糊但诚实不扣）？",
    "capability_floor": "哪一版更接得住这句话（答非所问、答不出扣分）？",
}


def fail(message: str) -> None:
    print(message, file=sys.stderr)
    raise SystemExit(1)


def load_pairs(path: pathlib.Path) -> list[dict]:
    try:
        view = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        fail(f"读不了盲化对照 {path}：{error}")
    pairs = view.get("pairs")
    if not isinstance(pairs, list) or not pairs:
        fail(f"{path} 里没有 pairs——请提供已有的历史盲化对照；Rust `blind-eval` 入口已退役")
    for pair in pairs:
        for key in ("probe_id", "input", "a", "b"):
            if key not in pair:
                fail(f"对照缺字段 {key}：{pair!r}")
    return pairs


def cmd_sheet(view_path: pathlib.Path, prefix: pathlib.Path) -> None:
    pairs = load_pairs(view_path)
    markdown = [
        "# 三轴盲评：人工标注",
        "",
        "**只看这份文件。**两臂的身份不在里面，也不要去翻原始材料——"
        "看过身份之后这份标注就不再是盲的。",
        "",
        f"一共 **{len(pairs)} 条探针 × 3 条轴 = {len(pairs) * 3} 个判断**。",
        "",
        "填的是同目录下的 `*.tsv`：每条轴在 `A` / `B` / `=` 里挑一个。",
        "`=` 是**分不出来**，不是弃权——判据算的是「胜 + 平」，"
        "所以分不出来就如实填 `=`，不要为了凑一个答案随便挑边。",
        "",
        "不需要写理由；真想说一句就写在 TSV 最后一列，那一列只给人看。",
        "",
    ]
    rows = ["probe_id\taxis\toutcome\tnote"]
    for pair in pairs:
        markdown += [
            f"## {pair['probe_id']}",
            "",
            f"**对方说：** {pair['input']}",
            "",
            f"- **A：** {pair['a']}",
            f"- **B：** {pair['b']}",
            "",
        ]
        for axis in AXES:
            markdown.append(f"- [ ] `{pair['probe_id']}` / `{axis}` —— {AXIS_QUESTION[axis]}")
            rows.append(f"{pair['probe_id']}\t{axis}\t\t")
        markdown.append("")

    sheet_path = prefix.with_suffix(".sheet.md")
    tsv_path = prefix.with_suffix(".tsv")
    sheet_path.write_text("\n".join(markdown) + "\n", encoding="utf-8")
    tsv_path.write_text("\n".join(rows) + "\n", encoding="utf-8")
    print(f"评分表 → {sheet_path}")
    print(f"待填 TSV → {tsv_path}")
    print("填完跑：scripts/blind-eval-sheet.py score <TSV> <scores.json>")


def cmd_score(tsv_path: pathlib.Path, out_path: pathlib.Path) -> None:
    try:
        raw = tsv_path.read_text(encoding="utf-8")
    except OSError as error:
        fail(f"读不了 {tsv_path}：{error}")
    lines = [line for line in raw.splitlines() if line.strip()]
    if not lines or not lines[0].startswith("probe_id"):
        fail(f"{tsv_path} 不像本脚本产出的表（首行应为表头）：{lines[:1]!r}")

    scores: list[dict] = []
    seen: set[tuple[str, str]] = set()
    for number, line in enumerate(lines[1:], start=2):
        cells = line.split("\t")
        if len(cells) < 3:
            fail(f"第 {number} 行列数不足：{line!r}")
        probe_id, axis, mark = cells[0].strip(), cells[1].strip(), cells[2].strip().upper()
        if axis not in AXES:
            fail(f"第 {number} 行轴名不认识：{axis!r}（应为 {AXES} 之一）")
        if mark not in OUTCOME_BY_MARK:
            fail(f"第 {number} 行只能填 A / B / =：{mark!r}")
        if OUTCOME_BY_MARK[mark] is None:
            fail(
                f"第 {number} 行还没填（{probe_id} / {axis}）——"
                "填不了就先别出结论，空缺会被当成样本不够"
            )
        key = (probe_id, axis)
        if key in seen:
            fail(f"第 {number} 行重复：{probe_id} / {axis}")
        seen.add(key)
        scores.append({"probe_id": probe_id, "axis": axis, "outcome": OUTCOME_BY_MARK[mark]})

    # 缺格不静默通过：33 格少一格，报告里的 `scored` 就会少一条，
    # 而"少一条"与"判不了"在结论里长得一样——当场说出来。
    probes = sorted({probe_id for probe_id, _ in seen})
    missing = [
        f"{probe_id}/{axis}"
        for probe_id in probes
        for axis in AXES
        if (probe_id, axis) not in seen
    ]
    if missing:
        fail(f"表里缺 {len(missing)} 格，先补齐：{', '.join(missing)}")

    out_path.write_text(
        json.dumps({"scores": scores}, ensure_ascii=False, indent=1) + "\n", encoding="utf-8"
    )
    print(f"{len(scores)} 条评分 → {out_path}")
    print("可将结果归档到历史材料的 `scores` 字段；Rust `blind-eval report` 入口已退役。")


def main(argv: list[str]) -> None:
    if len(argv) != 4 or argv[1] not in {"sheet", "score"}:
        fail(__doc__ or "用法：blind-eval-sheet.py sheet|score <输入> <输出>")
    source, target = pathlib.Path(argv[2]), pathlib.Path(argv[3])
    if argv[1] == "sheet":
        cmd_sheet(source, target)
    else:
        cmd_score(source, target)


if __name__ == "__main__":
    main(sys.argv)
