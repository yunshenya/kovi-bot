#!/usr/bin/env python3
"""探测一个 OpenAI 兼容端点**能不能顶替 Core 这条链路**。

# 为什么需要它

计划第 2 步要把内核换成自己的模型。生产路由已经是配置项
（`bot.conf.toml` 的 `[server_config].url`），所以"换到本地/GPU 机器"本身
不需要改代码——**但换之前有三个问题必须先答**，而这三个问题都不该在生产上试：

1. **它收不收我们这种报文形状？** Core 一轮下来是 **11–12 段 system** 消息
   （人格 + 各条宿主指令 + 世界/关系/情绪口径），而不少模型的 chat template
   **拒绝多条 system**（实测 `Qwen3.5-4B` 直接 500：`System message must be at
   the beginning`）。这一条不通，端点再快也没用。
2. **一遍 prompt 要多久？** 实测真实报文是 **23472–28793 字节 ≈ 7000 token**。
   纯 CPU 读一遍是分钟级，GPU 是秒级——**换之前要有数**。
3. **它认不认 `[[BUBBLE]]` / 结构化输出？** 这只做形状探测，不做语义判定。

# 用法

    scripts/probe-model-endpoint.py --url http://127.0.0.1:8080 --report
    scripts/probe-model-endpoint.py --url https://api.example.com --api-key-env MY_KEY

退出码：**三个形状里任何一个不通就是非零**——这是"能不能换"的判据，不是提示。

# 没做的事情（如实说明）

- 不判质量。回答得像不像她、事实对不对，需要单独人工评估。
  历史人工标注材料可用 `scripts/blind-eval-sheet.py` 整理；Rust `blind-eval` 入口已退役。
- 不读生产库、不读生产配置、不碰生产。prompt 用的是**脱敏夹具**，
  形状（条数、段数、字节量级）照真实报文，内容全是占位文本。
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request

# 真实报文的形状（2026-09-20 生产审计行实测）：
#   message_count 17–19、system_count 11–12、total_bytes 23472–28793
REAL_SYSTEM_COUNT = 11
REAL_TOTAL_BYTES = 24000
FILLER = "宿主下发的口径说明，用来把这段撑到真实报文的量级。"


def build_messages(system_count: int, target_bytes: int, merged: bool) -> list[dict]:
    """造一份**形状**贴近真实报文的夹具。

    内容全是占位文本：这个脚本回答的是"形状收不收、要多久"，
    不是"答得像不像她"——后者拿真语料去测，不在这里。
    """
    per_block = max(1, (target_bytes - 200) // max(1, system_count))
    blocks = []
    for index in range(system_count):
        body = FILLER * max(1, per_block // (len(FILLER.encode()) or 1))
        blocks.append(f"Core 指令 {index}：{body}")
    if merged:
        head = [{"role": "system", "content": "\n\n".join(blocks)}]
    else:
        head = [{"role": "system", "content": block} for block in blocks]
    return head + [
        {"role": "user", "content": "今天群里聊了好多事情，你怎么看？"},
        {"role": "assistant", "content": "在呢，怎么啦？"},
        {"role": "user", "content": "你说说看嘛。"},
    ]


def call(url: str, api_key: str | None, messages: list[dict], timeout: float) -> dict:
    endpoint = url.rstrip("/")
    if not endpoint.endswith("/chat/completions"):
        endpoint = endpoint + "/v1/chat/completions"
    payload = json.dumps(
        {"messages": messages, "max_tokens": 96, "temperature": 0.7}
    ).encode()
    headers = {"Content-Type": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    request = urllib.request.Request(endpoint, data=payload, headers=headers)
    started = time.time()
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            body = json.load(response)
    except urllib.error.HTTPError as error:
        # **HTTP 错误正文里才有模板报的那句话**（"System message must be at the
        # beginning"），只报状态码等于把唯一有用的线索丢掉。
        detail = error.read().decode("utf-8", "replace")[:400]
        return {"ok": False, "error": f"HTTP {error.code}: {detail}", "wall": time.time() - started}
    except Exception as error:  # noqa: BLE001 - 网络层什么都能抛，这里只做分类
        return {"ok": False, "error": f"{type(error).__name__}: {error}", "wall": time.time() - started}
    return {"ok": True, "body": body, "wall": time.time() - started}


def visible_text(body: dict) -> tuple[str, str]:
    """取 (可见正文, 思考段)。

    分开取是因为**"HTTP 200 但可见正文是空的"是这条链路上最阴的一种失败**：
    有些模型默认把全部输出放进 `reasoning_content`，`content` 是空串。
    仓库里已经有守卫（`model/utils.rs` 那条用例断言"只有思考段"要当**错误**，
    不能当静默的空成功），所以探测时也要把它认出来——否则会得出
    "形状通了"的结论，接上去才发现她一个字都不说。
    """
    message = (body.get("choices") or [{}])[0].get("message") or {}
    content = message.get("content") or ""
    reasoning = message.get("reasoning_content") or message.get("reasoning") or ""
    return content, reasoning


def describe(result: dict) -> str:
    if not result["ok"]:
        return f"不通（{result['wall']:.1f}s）：{result['error']}"
    timings = result["body"].get("timings") or {}
    prompt_n = timings.get("prompt_n")
    prompt_ps = timings.get("prompt_per_second")
    gen_n = timings.get("predicted_n")
    gen_ps = timings.get("predicted_per_second")
    if prompt_ps and gen_ps:
        return (
            f"通（{result['wall']:.1f}s）prompt {prompt_n} tok @ {prompt_ps:.1f} tok/s、"
            f"生成 {gen_n} tok @ {gen_ps:.1f} tok/s"
        )
    # 端点不回 timings（多数云 API 不回）：只报墙钟，别编一个速度出来。
    return f"通（{result['wall']:.1f}s，端点没回 timings，只有墙钟）"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--url", required=True, help="端点根地址或完整 /chat/completions")
    parser.add_argument("--api-key-env", default=None, help="从这个环境变量读 key")
    parser.add_argument("--timeout", type=float, default=900.0, help="单次请求超时（秒）")
    parser.add_argument("--report", action="store_true", help="多打几行读数")
    args = parser.parse_args()

    api_key = os.environ.get(args.api_key_env) if args.api_key_env else None
    if args.api_key_env and not api_key:
        print(f"环境变量 {args.api_key_env} 是空的——key 没读到，先修这个", file=sys.stderr)
        return 2

    shapes = [
        ("① 单条 system（合过）", build_messages(REAL_SYSTEM_COUNT, REAL_TOTAL_BYTES, merged=True)),
        (f"② {REAL_SYSTEM_COUNT} 条 system（当前装配的真实形状）",
         build_messages(REAL_SYSTEM_COUNT, REAL_TOTAL_BYTES, merged=False)),
        ("③ system 夹在中间", [
            {"role": "system", "content": "第一条"},
            {"role": "user", "content": "你好"},
            {"role": "system", "content": "第三条"},
            {"role": "user", "content": "你怎么看？"},
        ]),
    ]

    failures = []
    for label, messages in shapes:
        raw = sum(len(m["content"].encode()) for m in messages)
        result = call(args.url, api_key, messages, args.timeout)
        print(f"{label}（{raw} 字节）：{describe(result)}")
        if not result["ok"]:
            failures.append(label)
            continue
        content, reasoning = visible_text(result["body"])
        if not content.strip():
            print(
                "    **可见正文是空的**"
                + (
                    f"（全部输出跑进了思考段，{len(reasoning)} 字）"
                    if reasoning.strip()
                    else "（思考段也是空的）"
                )
                + " —— 接上去她会一个字都不说：把思考关掉，或换模型。"
            )
            failures.append(label + "（可见正文为空）")
        elif args.report:
            print(f"    回答前 60 字：{content[:60]!r}")

    if failures:
        print()
        print("结论：**这个端点顶不了现在这条链路**——上面不通的形状就是原因。")
        print("两个修法：把多段 system 合成一段（改装配），或换一个模板宽松的模型。")
        return 1
    print()
    print("结论：三种形状都通，这个端点可以作为 Core 的候选路由。")
    print("仍然没答的问题：答得像不像她（那要跑三轴盲评）。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
