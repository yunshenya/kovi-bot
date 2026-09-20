#!/usr/bin/env python3
"""蒸馏第二步：让**教师模型**给每条候选补一个"她会怎么回"。

```text
persona-distill-teacher.py --candidates 候选.jsonl --out 示范.jsonl \
    --persona-file bot.conf.toml --api-key-env BOT_API_TOKEN
```

# 它在这条链路的哪个位置

```
/api/corpus/export → persona-distill → **本脚本** → mlx_lm.lora
  真语料             候选上下文        教师补回复      人格 LoRA
```

计划 §9.20 量出：靠"等她说话"攒不出人格 LoRA 要的示范量
（17 条样本、回复共 1281 字节；按 28 token/条算，10^5 token 要 ~3,500 条）。
用户拍板走**离线蒸馏**：用教师模型在**真实上下文**上按人格生成回复。

# 教师的提示词用哪一份人格

**用她今天真实在用的那一份**（`bot.conf.toml` 的 `prompt.persona`）。
理由：蒸馏要的是"**她今天会怎么说**"，而今天她的身份就是这份配置。
计划 §6 说的那个 ≤80 token 的**身份锚点**是**学生运行时**的输入，
不是教师的提示词——两者别混。这一点写在这里，免得下一个人以为教师该用短锚点。

# 三条纪律

1. **可续跑**：`--out` 里已经有的行不重跑（按行号对齐），断了接着跑。
2. **失败不吞**：某一条调用失败就**不写那一行**并计数，最后报出来；
   宁可少几条，也不要往示范集里塞一条假回复。
3. **不写空回复**：教师返回空白（想到思考段去了、被截断等）算失败，不算示范。

# 成本

会真的花钱：每条候选一次调用。跑之前先看 `--limit`，先小批试。
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import re
import sys
import time
import urllib.error
import urllib.request


def read_prompt_key(path: pathlib.Path, key: str) -> str:
    """从 `bot.conf.toml` 的 `[prompt]` 段里取一个单行 TOML 字符串。

    只认单行写法——这个仓库里这几个键都是单行。
    取不到就报错，**不许拿一个空提示词去生成示范**（那训出来的东西会是谁都像、
    又谁都不像，而事后从数据上看不出来）。
    """
    for line in path.read_text().splitlines():
        match = re.match(rf'\s*{key}\s*=\s*"(.*)"\s*$', line)
        if match:
            return match.group(1)
    raise SystemExit(f"{path} 里没找到单行的 prompt.{key}")


def teacher_system_prompt(path: pathlib.Path) -> str:
    """教师看到的 system = **人格 + 场景差异**，与生产下发的口径一致。

    # 为什么必须带上 `system_prompt`（踩过一次）

    第一版只用了 `persona`。结果教师产出的回复**平均 274 字节**，
    而她真说过的平均 **75 字节**——**3.6 倍长**。

    原因很直接：管"说多长"的那些话不在 `persona` 里，在 `system_prompt` 里
    （"默认只发一条"、"能短说就不要写成长文"、"不要为了显得完整而铺开"）。
    只给人格不给场景口径，教师就按自己的默认习惯长篇作答——
    **而拿它训出来的学生会比她啰嗦三倍**，正好与人格想要的方向相反。
    更坏的是这种错**在训练里看不出来**：loss 会照常下降。

    所以这里按产物用途选场景段：候选来自**群聊历史**，用 `system_prompt`。
    将来若要蒸馏私聊，得换 `private_prompt`。
    """
    persona = read_prompt_key(path, "persona")
    scene = read_prompt_key(path, "system_prompt")
    return f"{persona}\n\n{scene}"


# 风格约束：**把生产已经在发的那条规则写成可量的长度期望**。
#
# 为什么非要写死一句：§9.27 量到教师产出的回复平均 193 字节，而她真说过的
# 平均 75 字节——**2.6 倍**。管长度的话本来就在 `system_prompt` 里
# （"默认只发一条"、"能短说就不要写成长文"），但那些话是给人读的规则，
# 模型照着做时仍会按自己的习惯铺开。把期望写成一个**数字区间**之后，
# 它才变成一件可以量、可以判的事。
#
# 这段话**不是新规则**：每一条都是从 `prompt.system_prompt` 里摘出来的，
# 只是补了一个可量的范围。范围取自她真说过的分布（均值 75 字节 ≈ 25 个汉字，
# 最长 216 字节 ≈ 72 字）。
STYLE_HINT = (
    "\n\n【回复长度】像在群里随手接一句话那样回：通常 10~40 个汉字，"
    "一句话说完就停。不要分点、不要小标题、不要为了显得完整而铺开，"
    "不要总结对方的话，也不要反问式地追问一串。只有对方明确要求解释时才写长一点。"
)


def call(url: str, api_key: str, model: str, messages: list[dict], timeout: float,
         max_tokens: int) -> tuple[str, dict]:
    endpoint = url.rstrip("/")
    if not endpoint.endswith("/chat/completions"):
        endpoint = endpoint + "/chat/completions"
    # **必须关掉思考。** 生产侧同一个坑：`server.thinking_mode = "disabled"`
    # （见 `model/utils.rs::apply_thinking_mode`）——DeepSeek v4 的隐藏推理会占满
    # `max_tokens`，于是 HTTP 200、`content` 是空串。第一版没带这个参数，
    # 两条候选都"返回空正文"，看起来像教师不肯说话。
    payload = json.dumps({
        "model": model,
        "messages": messages,
        "max_tokens": max_tokens,
        "temperature": 0.9,
        "thinking": {"type": "disabled"},
    }).encode()
    headers = {"Content-Type": "application/json", "Authorization": f"Bearer {api_key}"}
    request = urllib.request.Request(endpoint, data=payload, headers=headers)
    with urllib.request.urlopen(request, timeout=timeout) as response:
        body = json.load(response)
    message = (body.get("choices") or [{}])[0].get("message") or {}
    content = (message.get("content") or "").strip()
    return content, body.get("usage") or {}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--candidates", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--persona-file", required=True)
    parser.add_argument("--url", default="https://api.deepseek.com/chat/completions")
    parser.add_argument("--model", default="deepseek-v4-flash")
    parser.add_argument("--api-key-env", default="BOT_API_TOKEN")
    parser.add_argument("--limit", type=int, default=0, help="只跑前 N 条（0 = 全跑）")
    parser.add_argument("--timeout", type=float, default=120.0)
    parser.add_argument("--max-tokens", type=int, default=300)
    parser.add_argument("--sleep", type=float, default=0.5, help="每条之间歇一下")
    parser.add_argument("--no-style-hint", action="store_true",
                        help="不加风格约束（用于对照：量它到底有没有用）")
    parser.add_argument("--samples-per-candidate", type=int, default=1,
                        help="同一条候选生成几条回复（见下面的说明）")
    args = parser.parse_args()

    api_key = os.environ.get(args.api_key_env)
    if not api_key:
        print(f"环境变量 {args.api_key_env} 是空的——key 没读到，先修这个", file=sys.stderr)
        return 2

    persona = teacher_system_prompt(pathlib.Path(args.persona_file))
    if not args.no_style_hint:
        persona += STYLE_HINT
    candidates = [
        json.loads(line)
        for line in pathlib.Path(args.candidates).read_text().splitlines()
        if line.strip()
    ]
    if args.limit:
        candidates = candidates[: args.limit]

    # 同一条候选采多条：**这是有实测依据的**，不是"多凑几条"。
    # 三个不同长度的上下文各采 5 条，两两 2-gram 相似度均值只有 0.04~0.07
    # （最高 0.16~0.22），长度也差一倍——教师对同一个上下文给出的确实是
    # **不同的接法**，不是同一句话的复读。
    #
    # 但要如实说清代价：**上下文被重复了 k 次，输入分布被加权了**。
    # 所以 k 不宜大（这条路上限按 8 走），而且新语料进来要优先配新上下文，
    # 不要一味把老上下文乘大。
    repeats = max(1, args.samples_per_candidate)

    out_path = pathlib.Path(args.out)
    done = 0
    if out_path.exists():
        done = len([l for l in out_path.read_text().splitlines() if l.strip()])
        print(f"续跑：{out_path} 里已经有 {done} 条，从第 {done + 1} 条接着来")

    failures = 0
    prompt_tokens = 0
    completion_tokens = 0
    started = time.time()
    with out_path.open("a") as handle:
        for index, candidate in enumerate(candidates):
            if index < done:
                continue
            messages = [{"role": "system", "content": persona}] + candidate["messages"]
            made_this_round = 0
            for _ in range(repeats):
                try:
                    content, usage = call(args.url, api_key, args.model, messages,
                                          args.timeout, args.max_tokens)
                except urllib.error.HTTPError as error:
                    detail = error.read().decode("utf-8", "replace")[:200]
                    print(f"  [{index + 1}] HTTP {error.code}：{detail}", file=sys.stderr)
                    failures += 1
                    continue
                except Exception as error:  # noqa: BLE001 - 网络层什么都能抛
                    print(f"  [{index + 1}] {type(error).__name__}：{error}", file=sys.stderr)
                    failures += 1
                    continue
                if not content:
                    # 空回复多半是"全部输出跑进了思考段"。**不能当示范写进去**：
                    # 一条空的 assistant 轮会让模型学"该说话的时候不说话"。
                    print(f"  [{index + 1}] 教师返回空正文，跳过", file=sys.stderr)
                    failures += 1
                    continue
                prompt_tokens += usage.get("prompt_tokens", 0)
                completion_tokens += usage.get("completion_tokens", 0)
                sample = {"messages": candidate["messages"] + [
                    {"role": "assistant", "content": content}
                ]}
                handle.write(json.dumps(sample, ensure_ascii=False) + "\n")
                handle.flush()
                made_this_round += 1
                if repeats > 1:
                    time.sleep(args.sleep)
            if (index + 1) % 10 == 0:
                print(f"  已生成 {index + 1 - done + done}/{len(candidates)}…")
            time.sleep(args.sleep)

    made = len([l for l in out_path.read_text().splitlines() if l.strip()]) - done
    elapsed = time.time() - started
    print(f"\n本批生成 {made} 条，失败 {failures} 条，用时 {elapsed:.0f} 秒")
    if prompt_tokens or completion_tokens:
        print(f"token：输入 {prompt_tokens}、输出 {completion_tokens}")
    print(f"示范集：{out_path}（累计 {done + made} 条）")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
