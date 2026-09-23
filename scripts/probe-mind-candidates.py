#!/usr/bin/env python3
"""离线量一条常驻指令的**实际效果**：模型会不会用它列出的那些字段。

# 为什么需要它

2026-09-23：`CORE_MIND_CANDIDATES_INSTRUCTION`（那段每轮都付费的候选协议）被改写成
"五个字段各有一个最小例子"（§9.186）。判据是"模型开始填 `open_question` 等字段"，
而**在真机上量它要等群里有人说话**——那一等就是几十分钟到几小时，而且窗口里还得正好有回合。

这个脚本把同一件事搬到**离线**：拿真正在跑的那段指令（**从源码里读**，不抄一份，
免得改了两处漂开）+ 若干条真实入站消息，问模型 N 遍，数它用了哪些字段。

# 它测什么、不测什么

- 测：**给这段指令，模型会不会填那些字段**（以及填了哪些）；
- 不测：生产会怎么解析（那是 `parse_mind_candidates` 的用例）、也不测她在真群里会不会照做
  （那要看真机读数）。它只回答"这段指令本身有没有把模型引到那几个字段上"。

# 用法（在能连到模型端点的地方跑；生产机上最方便）

    scripts/probe-mind-candidates.py --runs 10
    scripts/probe-mind-candidates.py --runs 10 --url http://... --api-key-env MY_KEY
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import re
import sys
import urllib.error
import urllib.request

SOURCE = pathlib.Path(os.environ.get(
    "KOVI_PROBE_SOURCE",
    pathlib.Path(__file__).resolve().parent.parent / "plugins/model/src/yunxi/core_model.rs",
))
CONST = "CORE_MIND_CANDIDATES_INSTRUCTION"

# 几条"有话可说"的输入：模型要能对它们产生看法/偏好/兴趣/疑问，才谈得上填字段。
# 故意混入两条"没什么可说"的（"哦哦""好的"）——那段指令写着"没有就省略，别硬凑"，
# 所以**这两条应该尽量不出候选**；把它们一起量，才知道新例子有没有把模型带成"逢话必填"。
PROBES = [
    "你觉得现在这帮人天天吹的 AI 智能体，到底靠谱吗",
    "我最近在学 Rust，感觉所有权那块挺绕的",
    "你们说，人到底为什么要工作啊",
    "有没有人知道这个报错怎么修：cannot borrow as mutable",
    "我最讨厌别人半夜发消息了",
    "哦哦",
    "好的",
]


# 「像生产」模式用的占位正文：形状贴近真实报文（多段 system + 一小段对话），
# 内容全是占位——这个模式回答的是"**在生产的报文形状下**模型会不会填那些字段"，
# 不是"答得像不像她"（后者要拿真语料测，不在这里）。
FILLER = "（占位正文，用来把报文撑到生产的形状与体量。）"


def catalogue_messages(instruction: str, probe: str, limit: int) -> list[dict]:
    """用仓库里真实的指令常量拼 system（含那段候选协议），再加一小段对话。"""
    blocks = [value for value in catalogue_from_source() if value != instruction][:limit]
    head = [{"role": "system", "content": value} for value in blocks]
    head.append({"role": "system", "content": instruction})
    return head + [
        {"role": "user", "content": "在吗"},
        {"role": "assistant", "content": "在的，怎么啦？"},
        {"role": "user", "content": probe},
    ]


def production_like_messages(instruction: str, probe: str, blocks: int, target_bytes: int) -> list[dict]:
    """多段 system（**那段指令是其中一段**，生产就是这样）+ 一小段对话。"""
    per_block = max(1, (target_bytes - 200) // max(1, blocks))
    fill = FILLER * max(1, per_block // (len(FILLER.encode()) or 1))
    head = [{"role": "system", "content": f"Core 指令 {i}：{fill}"} for i in range(max(1, blocks - 1))]
    head.append({"role": "system", "content": instruction})
    return head + [
        {"role": "user", "content": "在吗"},
        {"role": "assistant", "content": "在的，怎么啦？"},
        {"role": "user", "content": probe},
    ]


def catalogue_from_source() -> list[str]:
    """把仓库里那些**指令常量**的正文取出来——生产那份 system 主要就是它们。

    为什么用它们当夹具：它们**全是公开文本、不含任何用户数据**，而形状与体量
    与生产接近（生产 system 约 11 段 / 28KB）。用占位废话撑体量是另一回事：
    模型面对一屏废话时的行为，不等于面对一屏真指令时的行为（2026-09-23 实测过差别很大）。
    取不到就返回空表（脚本会退回占位模式）。
    """
    text = SOURCE.read_text(encoding="utf-8")
    values: list[str] = []
    for raw in re.findall(r'const (CORE_[A-Z0-9_]+): &str = "(.*?)";\n', text, re.S):
        values.append(raw[1].replace('\\"', '"').replace("\\\\", "\\"))
    return values


def instruction_from_source() -> str:
    """从源码里读那段指令（**不抄一份**：抄了就会与真正在跑的那份漂开）。"""
    text = SOURCE.read_text(encoding="utf-8")
    match = re.search(rf'const {CONST}: &str = "(.*?)";\n', text, re.S)
    if not match:
        sys.exit(f"在 {SOURCE} 里找不到 {CONST}")
    raw = match.group(1)
    # 源码里是 Rust 字符串字面量：把转义还原成真正发出去的文本。
    return raw.replace('\\"', '"').replace("\\\\", "\\")


def endpoint(url: str) -> str:
    return url if url.rstrip("/").endswith("/chat/completions") else url.rstrip("/") + "/chat/completions"


def call(
    url: str, api_key: str | None, model: str, messages: list[dict], timeout: float
) -> str:
    payload = json.dumps(
        {"model": model, "messages": messages, "max_tokens": 256, "temperature": 0.7}
    ).encode()
    request = urllib.request.Request(endpoint(url), data=payload, method="POST")
    request.add_header("Content-Type", "application/json")
    if api_key:
        request.add_header("Authorization", f"Bearer {api_key}")
    with urllib.request.urlopen(request, timeout=timeout) as response:
        body = json.loads(response.read().decode("utf-8", "replace"))
    return body["choices"][0]["message"].get("content") or ""


FIELDS = ("belief", "preference", "interest", "open_question", "curiosity")


def used_fields(content: str) -> set[str]:
    """这一条回复用了哪些候选字段（在 `[[INTERACTION_CUES]]` 那段里找键名）。"""
    match = re.search(r"\[\[INTERACTION_CUES\]\](.*?)\[\[/INTERACTION_CUES\]\]", content, re.S)
    if not match:
        return set()
    return {name for name in FIELDS if f'"{name}"' in match.group(1)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--url", default=os.environ.get("KOVI_MODEL_URL"))
    parser.add_argument("--api-key-env", default="KOVI_MODEL_KEY")
    parser.add_argument("--runs", type=int, default=5, help="每条输入问几遍")
    parser.add_argument("--model", default=os.environ.get("KOVI_MODEL_NAME", "deepseek-chat"))
    parser.add_argument("--from-catalogue", action="store_true",
                        help="system 用仓库里真实的指令常量拼（含候选协议）")
    parser.add_argument("--like-production", action="store_true",
                        help="用生产的报文形状（多段 system + 一小段对话，约 24KB）")
    parser.add_argument("--blocks", type=int, default=8, help="像生产时的 system 段数")
    parser.add_argument("--target-bytes", type=int, default=24_000, help="像生产时的报文体量")
    parser.add_argument("--timeout", type=float, default=60.0)
    args = parser.parse_args()

    if not args.url:
        print("需要 --url（或环境变量 KOVI_MODEL_URL）：模型端点根地址", file=sys.stderr)
        return 2
    api_key = os.environ.get(args.api_key_env) if args.api_key_env else None
    instruction = instruction_from_source()
    print(f"指令长度：{len(instruction)} 字（源码里的那一份）")
    print(f"每条输入问 {args.runs} 遍，共 {len(PROBES) * args.runs} 次\n")

    tally = {name: 0 for name in FIELDS}
    total = 0
    for probe in PROBES:
        hits: list[set[str]] = []
        for _ in range(args.runs):
            messages = (
                catalogue_messages(instruction, probe, args.blocks)
                if args.from_catalogue
                else production_like_messages(instruction, probe, args.blocks, args.target_bytes)
                if args.like_production
                else [
                    {"role": "system", "content": "你是芸汐，一个在 QQ 群里聊天的女孩子。" + instruction},
                    {"role": "user", "content": probe},
                ]
            )
            try:
                content = call(args.url, api_key, args.model, messages, args.timeout)
            except (urllib.error.URLError, KeyError, json.JSONDecodeError) as error:
                print(f"  调用失败：{error}", file=sys.stderr)
                continue
            total += 1
            fields = used_fields(content)
            for name in fields:
                tally[name] += 1
            hits.append(fields)
        shown = "／".join("+".join(sorted(h)) if h else "（没出候选）" for h in hits)
        print(f"「{probe[:24]}」→ {shown}")

    print()
    if total == 0:
        print("一次都没调成——先检查端点与 key。")
        return 1
    print(f"合计 {total} 次调用，字段使用次数：")
    for name in FIELDS:
        print(f"  {name:<14}{tally[name]:>3} / {total}")
    print()
    print("判读：`open_question` / `preference` / `interest` 只要**明显非 0**，")
    print("      就说明那段指令的例子起了作用（真机判据见 §9.186：Mind decision 行的计数）。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
