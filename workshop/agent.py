#!/usr/bin/env python3
"""工坊里的小型 coding loop：读/改/跑测试，用 DeepSeek 的 OpenAI 兼容接口。

它只改一个独立工作副本（`WORKSHOP_WORKSPACE`）；模型 key 只在环境变量里，
`run` 工具执行命令时不会把它传给子进程。
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

WORKSPACE = Path(os.environ.get("WORKSHOP_WORKSPACE", ".")).resolve()
API_URL = os.environ.get(
    "WORKSHOP_API_URL", "https://api.deepseek.com/chat/completions"
)
API_KEY = os.environ.get("WORKSHOP_API_KEY", "")
MODEL = os.environ.get("WORKSHOP_MODEL", "deepseek-v4-flash")
TASK = os.environ.get("WORKSHOP_TASK", "")
MAX_ROUNDS = int(os.environ.get("WORKSHOP_MAX_ROUNDS", "24"))
MAX_SECONDS = int(os.environ.get("WORKSHOP_MAX_SECONDS", "1800"))
MAX_OUTPUT = 20_000
STARTED = time.time()


def fail(message: str) -> None:
    print(f"workshop: {message}", file=sys.stderr)
    sys.exit(1)


def tool_specs() -> list[dict]:
    def fn(name: str, desc: str, props: dict, required: list[str]) -> dict:
        return {
            "type": "function",
            "function": {
                "name": name,
                "description": desc,
                "parameters": {
                    "type": "object",
                    "properties": props,
                    "required": required,
                    "additionalProperties": False,
                },
            },
        }

    return [
        fn(
            "read_file",
            "Read a UTF-8 file in the workspace, with line numbers.",
            {
                "path": {"type": "string", "description": "Relative path under the workspace root"},
                "offset": {"type": "integer", "minimum": 1, "default": 1},
                "limit": {"type": "integer", "minimum": 1, "maximum": 600, "default": 200},
            },
            ["path"],
        ),
        fn(
            "list_dir",
            "List files/directories under a path in the workspace.",
            {"path": {"type": "string", "default": "."}},
            [],
        ),
        fn(
            "write_file",
            "Create or replace a UTF-8 text file in the workspace.",
            {
                "path": {"type": "string", "description": "Relative path under the workspace root"},
                "content": {"type": "string"},
            },
            ["path", "content"],
        ),
        fn(
            "run",
            "Run a shell command in the workspace root (cargo, git, rg, tests). Returns exit code and output.",
            {
                "command": {"type": "string"},
                "timeout_sec": {"type": "integer", "minimum": 1, "maximum": 900, "default": 180},
            },
            ["command"],
        ),
        fn(
            "finish",
            "Stop and report what changed and which checks passed.",
            {"summary": {"type": "string"}},
            ["summary"],
        ),
    ]


def resolve_path(raw: str) -> Path:
    if not isinstance(raw, str) or not raw.strip():
        raise ValueError("path 不能为空")
    path = (WORKSPACE / raw).resolve()
    if path != WORKSPACE and WORKSPACE not in path.parents:
        raise ValueError("path 必须位于工作区内")
    return path


def read_file(args: dict) -> dict:
    path = resolve_path(args["path"])
    if not path.is_file():
        raise ValueError("文件不存在")
    offset = max(1, int(args.get("offset", 1)))
    limit = min(600, max(1, int(args.get("limit", 200))))
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    chunk = lines[offset - 1 : offset - 1 + limit]
    numbered = "\n".join(f"{offset + i:>5} {line}" for i, line in enumerate(chunk))
    return {
        "path": str(path.relative_to(WORKSPACE)),
        "start": offset,
        "total_lines": len(lines),
        "content": numbered,
    }


def list_dir(args: dict) -> dict:
    path = resolve_path(args.get("path", "."))
    if not path.is_dir():
        raise ValueError("目录不存在")
    entries = []
    for child in sorted(path.iterdir(), key=lambda p: p.name):
        if child.name in {".git", "target"}:
            continue
        entries.append(
            {"name": child.name, "type": "dir" if child.is_dir() else "file"}
        )
        if len(entries) >= 300:
            break
    return {"path": str(path.relative_to(WORKSPACE)), "entries": entries}


def write_file(args: dict) -> dict:
    path = resolve_path(args["path"])
    if ".git" in path.parts:
        raise ValueError("不允许改 .git")
    content = args["content"]
    if len(content.encode("utf-8")) > 1_000_000:
        raise ValueError("文件超过 1MB")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    return {"path": str(path.relative_to(WORKSPACE)), "bytes": len(content.encode())}


def run(args: dict) -> dict:
    command = args["command"]
    timeout = min(900, max(1, int(args.get("timeout_sec", 180))))
    home = os.environ.get("HOME", "/home/ubuntu")
    env = {
        "PATH": os.environ.get(
            "PATH", f"{home}/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
        ),
        "HOME": home,
        "CARGO_HOME": os.environ.get("CARGO_HOME", f"{home}/.cargo"),
        "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", f"{home}/.rustup"),
        "RUSTUP_TOOLCHAIN": os.environ.get("RUSTUP_TOOLCHAIN", "1.97.1"),
        "CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS", "2"),
        "CARGO_NET_RETRY": "3",
        "RUST_BACKTRACE": "1",
        "TERM": "dumb",
        "LANG": "C.UTF-8",
    }
    if os.environ.get("CARGO_TARGET_DIR"):
        env["CARGO_TARGET_DIR"] = os.environ["CARGO_TARGET_DIR"]
    try:
        done = subprocess.run(
            command,
            shell=True,
            cwd=WORKSPACE,
            env=env,
            text=True,
            capture_output=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return {"exit_code": 124, "output": f"命令超时（>{timeout}s）"}
    output = (done.stdout or "") + (done.stderr or "")
    if len(output) > MAX_OUTPUT:
        output = output[:MAX_OUTPUT] + f"\n...[截断，原长 {len(output)}]"
    return {"exit_code": done.returncode, "output": output}


def call_model(messages: list[dict]) -> dict:
    if not API_KEY:
        fail("缺少 WORKSHOP_API_KEY")
    payload = {
        "model": MODEL,
        "messages": messages,
        "tools": tool_specs(),
        "tool_choice": "auto",
        "temperature": 0.2,
        "max_tokens": 4096,
    }
    data = json.dumps(payload).encode("utf-8")
    last = None
    for attempt in range(3):
        try:
            request = urllib.request.Request(
                API_URL,
                data=data,
                headers={
                    "Content-Type": "application/json",
                    "Authorization": f"Bearer {API_KEY}",
                },
                method="POST",
            )
            with urllib.request.urlopen(request, timeout=180) as response:
                return json.loads(response.read().decode("utf-8"))
        except urllib.error.HTTPError as error:
            body = error.read().decode("utf-8", errors="replace")[:2000]
            last = f"HTTP {error.code}: {body}"
        except (urllib.error.URLError, TimeoutError, json.JSONDecodeError) as error:
            last = str(error)
        time.sleep(1 + attempt)
    fail(f"模型请求失败: {last}")


SYSTEM = """你是芸汐调用的编码 agent，是一个工具，不是芸汐本人。
你的输出只作为工具日志给她看；不要用她的口吻和主人聊天，也不要假装是她。

你在一个独立工作区里工作。项目可能是 kovi-bot（Rust）或主人的其他项目。

规则：
- 先读相关文件，做最小、正确的改动；不要大范围重写。
- 工具调用要省：用 `rg`/`git log`/`sed` 一次拿一批证据，不要逐文件读。
  轮次预算见任务消息；到预算前必须决定"改"还是"不改"，然后 finish。
- `run` 已经以工作区根目录为 cwd，不要再 `cd /work`；工作区实际路径见用户消息。
- 验证用项目自己的命令：Rust 项目跑 `cargo fmt --all`、`cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`、
  受影响的 `cargo test -p <crate> <test>`；其他项目用它的测试/构建命令。
- 不要改 `.git/`；不要读取或输出任何密钥；没有生产数据库/QQ 凭据。
- 不要求你部署；通过测试后调用 finish，写清改了哪些文件、跑了哪些命令、结果如何。
- 如果无法完成，调用 finish 说明卡点，不要假装通过。
"""


def main() -> None:
    if not TASK.strip():
        fail("缺少 WORKSHOP_TASK")
    if not WORKSPACE.is_dir():
        fail(f"工作区不存在: {WORKSPACE}")
    messages: list[dict] = [
        {"role": "system", "content": SYSTEM},
        {"role": "user", "content": f"工作区根目录：{WORKSPACE}\n\n{TASK}"},
    ]
    for step in range(1, MAX_ROUNDS + 1):
        if time.time() - STARTED > MAX_SECONDS:
            fail(f"超过时间预算 {MAX_SECONDS}s")
        response = call_model(messages)
        try:
            message = response["choices"][0]["message"]
        except (KeyError, IndexError):
            fail(f"模型响应格式异常: {json.dumps(response, ensure_ascii=False)[:1000]}")
        messages.append(message)
        calls = message.get("tool_calls") or []
        if not calls:
            print(f"[workshop] 模型结束（无工具调用）:\n{message.get('content') or ''}")
            return
        for call in calls:
            function = call.get("function") or {}
            name = function.get("name")
            try:
                args = json.loads(function.get("arguments") or "{}")
                if not isinstance(args, dict):
                    raise ValueError("参数不是对象")
                if name == "read_file":
                    result = read_file(args)
                elif name == "list_dir":
                    result = list_dir(args)
                elif name == "write_file":
                    result = write_file(args)
                elif name == "run":
                    result = run(args)
                elif name == "finish":
                    print(f"[workshop] finish: {args.get('summary', '')}")
                    return
                else:
                    raise ValueError(f"未知工具: {name}")
                content = json.dumps({"ok": True, "result": result}, ensure_ascii=False)
            except Exception as error:  # 工具错误回给模型，不终止
                content = json.dumps({"ok": False, "error": str(error)}, ensure_ascii=False)
            messages.append(
                {
                    "role": "tool",
                    "tool_call_id": call.get("id", ""),
                    "content": content,
                }
            )
        print(
            f"[workshop] step {step}: {len(calls)} tool call(s), "
            f"elapsed {int(time.time() - STARTED)}s",
            flush=True,
        )
    fail(f"超过最大轮数 {MAX_ROUNDS}")


if __name__ == "__main__":
    main()
