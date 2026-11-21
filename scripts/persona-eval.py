#!/usr/bin/env python3
"""量一个（可带适配器的）模型的说话风格——**每个数都带着它的测量条件**。

需要仓库外那个虚拟环境（`~/models/venv`，见计划 §9.21）：

```text
~/models/venv/bin/python persona-eval.py --model <路径> [--adapter <路径>] --temperature 0.7 \
                --candidates 候选.jsonl [--limit 24]
```

# 为什么要有这个脚本

2026-09-20 那一段里，同一个根的错误出现了**四次**：

| 轮次 | 报的 | 实际 |
|---|---|---|
| §9.30 | "守卫抓不住 `<think>`" | 量的是**绕过守卫的脚本**输出 |
| §9.31 | "蒸馏后 97 字节" | **含思考段残渣**；清掉是 78/86 |
| §9.35 | "模型复读" | 那是**贪心解码**的产物 |
| §9.38 | "被试被训短了" | 实测**被试更长**（123 对 98 字节）|

四次都不是算错，**而是在该量的地方用了推断**：绕过的路径、错的字段、
非生产的解码条件、凭印象的方向。所以这个脚本把四件事做成**结构上难以漏掉**：

1. **`--temperature` 必填，没有默认值。** 不给你"忘了写就按贪心量"的机会——
   §9.35 那个错就是这么来的。
2. **同时报 原始长度 与 可见长度。** 只报一个数时，"量错字段"是看不出来的；
   两个并排摆着，差多少一眼就知道（§9.31）。
3. **每次运行都打一行"测量条件"**：模型、适配器、温度、解码方式、量的字段、
   上下文来源，以及**这条路径是不是生产路径**。最后那一项是 §9.30 的直接产物。
4. **对照时把两臂的均值都打出来**，不让人凭印象推方向（§9.38）。

# 它不回答什么

- **不判好坏**：像不像她、事实对不对，需要单独人工评估。
  历史标注材料可用 `scripts/blind-eval-sheet.py` 整理；Rust `blind-eval` 入口已退役。
  这里只量**可数的东西**：长度分布、复读。
- **不替你决定温度**：它只保证你**必须写下**用了哪个温度。
"""

from __future__ import annotations

import argparse
import collections
import itertools
import json
import pathlib
import re
import statistics
import sys


def visible(text: str) -> str:
    """清掉思考段——**与仓库自己的做法一致**（`core_model` 里的 sanitize）。

    这是"会真正发出去的那部分字"。原始长度与可见长度要一起报，
    否则"量了含残渣的字节"这件事从数字上看不出来（§9.31）。
    """
    return re.sub(r"<think>.*?</think>", "", text, flags=re.S).strip()


def grams(text: str) -> set[str]:
    return {text[i : i + 2] for i in range(len(text) - 1)}


def jaccard(a: str, b: str) -> float:
    ga, gb = grams(a), grams(b)
    return len(ga & gb) / max(1, len(ga | gb))


def describe(replies: list[tuple[str, str]], label: str) -> None:
    """`replies` 是 (原始, 可见) 的列表。"""
    raw = [len(r.encode()) for r, _ in replies]
    vis = [len(v.encode()) for _, v in replies]
    vis_texts = [v for _, v in replies if v]
    pairs = [jaccard(a, b) for a, b in itertools.combinations(vis_texts, 2)]
    near = sum(1 for p in pairs if p > 0.5)
    exact = len(vis_texts) - len(set(vis_texts))
    top = collections.Counter(vis_texts).most_common(1)[0][1] if vis_texts else 0
    print(
        f"{label}: n={len(replies)} | "
        f"原始 均值 {statistics.mean(raw):.0f} / 可见 均值 {statistics.mean(vis):.0f}（两个都报，见 §9.31）| "
        f"两两相似度 {statistics.mean(pairs):.2f} | 近重复 {100 * near / max(1, len(pairs)):.0f}% | "
        f"完全相同 {exact} | 同一句最多 {top}"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--model", required=True)
    parser.add_argument("--adapter", default=None)
    parser.add_argument("--temperature", type=float, required=True,
                        help="**必填**——不给默认值，免得又量出一个非生产条件下的数（§9.35）")
    parser.add_argument("--candidates", required=True)
    parser.add_argument("--limit", type=int, default=24)
    parser.add_argument("--max-tokens", type=int, default=120)
    args = parser.parse_args()

    try:
        from mlx_lm import generate, load
        from mlx_lm.sample_utils import make_sampler
    except ModuleNotFoundError:
        raise SystemExit(
            "没找到 mlx_lm。训练/评测用的工具链装在**仓库外**的虚拟环境里，"
            "用那个解释器跑：\n"
            "  ~/models/venv/bin/python scripts/persona-eval.py …"
        )

    rows = [json.loads(l) for l in pathlib.Path(args.candidates).read_text().splitlines() if l.strip()]
    rows = rows[: args.limit]

    print(f"[条件] 模型={args.model}")
    print(f"[条件] 适配器={args.adapter or '（无）'}")
    print(f"[条件] 温度={args.temperature}  解码={'贪心' if args.temperature <= 0 else '采样'}")
    print("[条件] 量的字段=**可见正文**（已清 <think>）；原始长度同时报出")
    print(f"[条件] 上下文来源={args.candidates}（{len(rows)} 条）")
    print("[条件] 路径=**这个脚本直连模型，不经过机器人，也不经过它的清理与守卫**"
          "——所以这里的数说明不了生产会怎样（§9.30）。")
    print()

    model, tokenizer = load(args.model, adapter_path=args.adapter)
    sampler = make_sampler(temp=args.temperature) if args.temperature > 0 else None
    out = []
    for row in rows:
        prompt = tokenizer.apply_chat_template(row["messages"], add_generation_prompt=True,
                                               tokenize=False)
        kwargs = {"sampler": sampler} if sampler else {}
        raw = generate(model, tokenizer, prompt=prompt, max_tokens=args.max_tokens,
                       verbose=False, **kwargs)
        out.append((raw, visible(raw)))
    describe(out, "本模型")
    print()
    print("对照（同一批上下文、同样温度下量过的参照要写在这里，别凭印象）：")
    print("  她真说过的回复：均值 75 字节 / 中位 66 / 最长 216（§9.28 量）")
    print("  教师采样回复  ：均值 68 字节 / 中位 63 / 最长 177（§9.32 量，T=0.9）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
