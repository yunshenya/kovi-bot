#!/usr/bin/env python3
"""Sandbox-external hands for the bot's own coding turns.

The bot service runs with ProtectHome=read-only / NoNewPrivileges, so it cannot
write the repo or sudo. This daemon runs as ubuntu outside that sandbox and
exposes file/exec/deploy primitives over one Unix socket. The *model in the QQ
chat* reads and edits; this process never calls a model.
"""

from __future__ import annotations

import json
import os
import re
import socket
import socketserver
import subprocess
import threading
import time
import uuid
from pathlib import Path

SOCKET_PATH = "/home/ubuntu/kovi-bot/runtime/workshop.sock"
JOBS_DIR = Path("/home/ubuntu/kovi-bot/workshop/chat-jobs")
SELF_WORKSPACE = Path("/home/ubuntu/kovi-bot/workshop/chat/self")
SOURCE_REPO = Path("/home/ubuntu/kovi-bot/source.git")
DEPLOY_SCRIPT = "/home/ubuntu/kovi-bot/scripts/workshop/chat-deploy.sh"
AGENT_SCRIPT = "/home/ubuntu/kovi-bot/workshop/agent.py"
DEFAULT_ROOTS = [
    "/home/ubuntu/kovi-bot",
    "/home/ubuntu/projects",
    "/home/ubuntu/work",
]
MAX_READ_LINES = 600
MAX_WRITE_BYTES = 1_000_000
MAX_OUTPUT = 24_000
SESSIONS: dict[str, dict] = {}
LOCK = threading.Lock()


def now_ms() -> int:
    return int(time.time() * 1000)


def roots() -> list[Path]:
    raw = os.environ.get("KOVI_WORKSHOP_ROOTS", ":".join(DEFAULT_ROOTS))
    result = []
    for part in raw.split(":"):
        if not part.strip():
            continue
        try:
            result.append(Path(part.strip()).resolve(strict=True))
        except OSError:
            continue
    return result


def ensure_self_workspace() -> Path:
    if (SELF_WORKSPACE / ".git").is_dir():
        return SELF_WORKSPACE
    SELF_WORKSPACE.parent.mkdir(parents=True, exist_ok=True)
    env = {"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/home/ubuntu"}
    subprocess.run(
        ["git", "clone", "--quiet", str(SOURCE_REPO), str(SELF_WORKSPACE)],
        check=True,
        env=env,
    )
    for key, value in (("user.name", "yunxi-chat"), ("user.email", "chat@kovi.local")):
        subprocess.run(
            ["git", "-C", str(SELF_WORKSPACE), "config", key, value], check=True
        )
    subprocess.run(
        ["git", "-C", str(SELF_WORKSPACE), "checkout", "-q", "-b", "chat"],
        check=True,
    )
    return SELF_WORKSPACE


def resolve_project(raw: str) -> tuple[Path, bool]:
    value = (raw or "").strip()
    if not value or value == "self" or value == str(SELF_WORKSPACE):
        return ensure_self_workspace(), True
    candidate = Path(value)
    if not candidate.is_absolute():
        candidate = Path("/home/ubuntu/projects") / candidate
    try:
        resolved = candidate.resolve(strict=True)
    except OSError as error:
        raise ValueError(f"项目路径不存在或不可访问: {error}") from error
    if not resolved.is_dir():
        raise ValueError("项目路径不是目录")
    if not any(resolved.is_relative_to(root) for root in roots()):
        raise ValueError("项目必须在 KOVI_WORKSHOP_ROOTS 内")
    return resolved, False


def session_of(request: dict) -> dict:
    sid = str(request.get("sessionId") or "").strip()
    with LOCK:
        session = SESSIONS.get(sid)
    if not session:
        raise ValueError("会话不存在或 workshopd 已重启；先 workshop_open")
    return session


def safe_path(session: dict, raw: str, writing: bool = False) -> Path:
    root: Path = session["root"]
    text = (raw or ".").strip()
    if not text:
        text = "."
    path = (root / text).resolve()
    if path != root and root not in path.parents:
        raise ValueError("path 必须在项目内")
    if writing and ".git" in path.parts:
        raise ValueError("不允许改 .git")
    return path


def tail(path: Path, limit: int = MAX_OUTPUT) -> str:
    try:
        data = path.read_bytes()
    except OSError:
        return ""
    return data[-limit:].decode("utf-8", errors="replace")


def pid_alive(pid: int) -> bool:
    return pid > 0 and Path(f"/proc/{pid}").exists()


def active_job(session_id: str) -> str | None:
    for job_file in sorted(JOBS_DIR.glob("*/job.json")):
        if (job_file.parent / "exit").is_file():
            continue
        try:
            job = json.loads(job_file.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        if job.get("session_id") == session_id and pid_alive(int(job.get("pid", 0))):
            return str(job.get("jobId") or job_file.parent.name)
    return None


def job_status(request: dict) -> dict:
    job_id = str(request.get("jobId") or "").strip()
    if not job_id or len(job_id) > 96 or not re.fullmatch(r"[A-Za-z0-9_-]+", job_id):
        raise ValueError("jobId 格式无效")
    directory = JOBS_DIR / job_id
    try:
        job = json.loads((directory / "job.json").read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ValueError("任务不存在") from error
    exit_file = directory / "exit"
    if exit_file.is_file():
        try:
            code = int(exit_file.read_text(encoding="utf-8").strip())
        except ValueError:
            code = -1
        status = "done" if code == 0 else "failed"
    else:
        code = None
        status = "running" if pid_alive(int(job.get("pid", 0))) else "lost"
    result = {
        "ok": True,
        "jobId": job_id,
        "status": status,
        "exitCode": code,
        "kind": job.get("kind"),
        "output": tail(Path(job.get("log", ""))),
    }
    if status == "running":
        result["hint"] = "还在跑：可以继续查很多次；不要重复启动，不要发空消息"
    return result


def spawn_job(
    session: dict,
    kind: str,
    argv: list[str],
    *,
    cwd: Path | None = None,
    shell: bool = False,
    env: dict | None = None,
) -> dict:
    if active_job(session["id"]):
        raise ValueError("这个会话已有命令在跑；先用 workshop_job 轮询")
    JOBS_DIR.mkdir(parents=True, exist_ok=True)
    job_id = f"{now_ms()}-{uuid.uuid4().hex}"
    directory = JOBS_DIR / job_id
    directory.mkdir()
    log = directory / "output.log"
    env = env or {"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/home/ubuntu", "LANG": "C.UTF-8"}
    with log.open("wb") as output:
        child = subprocess.Popen(
            argv,
            cwd=str(cwd or session["root"]),
            env=env,
            shell=shell,
            stdin=subprocess.DEVNULL,
            stdout=output,
            stderr=output,
            start_new_session=True,
        )
    job = {
        "jobId": job_id,
        "session_id": session["id"],
        "kind": kind,
        "pid": child.pid,
        "started_at_ms": now_ms(),
        "log": str(log),
    }
    (directory / "job.json").write_text(
        json.dumps(job, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )

    def record_exit() -> None:
        code = child.wait()
        (directory / "exit").write_text(f"{code}\n", encoding="utf-8")

    threading.Thread(target=record_exit, daemon=True).start()
    return {"ok": True, "jobId": job_id, "status": "started"}


def tool_env(session: dict) -> dict:
    env = {
        "PATH": "/home/ubuntu/.cargo/bin:/usr/local/bin:/usr/bin:/bin",
        "HOME": "/home/ubuntu",
        "LANG": "C.UTF-8",
        "CARGO_HOME": "/home/ubuntu/.cargo",
        "RUSTUP_HOME": "/home/ubuntu/.rustup",
        "RUSTUP_TOOLCHAIN": "1.97.1",
        "CARGO_BUILD_JOBS": "2",
    }
    if session["self"]:
        env["CARGO_TARGET_DIR"] = "/home/ubuntu/kovi-bot/workshop/target"
    return env


def run_foreground(session: dict, command: str, timeout: int) -> dict:
    env = tool_env(session)
    try:
        done = subprocess.run(
            command,
            shell=True,
            cwd=session["root"],
            env=env,
            text=True,
            capture_output=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return {"ok": True, "exitCode": 124, "output": f"命令超时（>{timeout}s）"}
    output = (done.stdout or "") + (done.stderr or "")
    return {"ok": True, "exitCode": done.returncode, "output": output[-MAX_OUTPUT:]}


def open_project(request: dict) -> dict:
    root, is_self = resolve_project(str(request.get("project") or "self"))
    sid = uuid.uuid4().hex
    with LOCK:
        SESSIONS[sid] = {"id": sid, "root": root, "self": is_self}
    entries = []
    for child in sorted(root.iterdir(), key=lambda p: p.name):
        if child.name in {".git", "target"}:
            continue
        entries.append({"name": child.name, "type": "dir" if child.is_dir() else "file"})
        if len(entries) >= 80:
            break
    git = None
    if (root / ".git").is_dir():
        result = subprocess.run(
            ["git", "-C", str(root), "status", "--short", "--branch"],
            text=True,
            capture_output=True,
            env={"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/home/ubuntu"},
        )
        git = result.stdout[-4000:]
    return {
        "ok": True,
        "sessionId": sid,
        "project": str(root),
        "self": is_self,
        "entries": entries,
        "git": git,
    }


def fs(request: dict) -> dict:
    session = session_of(request)
    op = str(request.get("action") or "").strip()
    path = safe_path(session, str(request.get("path") or "."), writing=op in {"write", "replace"})
    if op == "list":
        if not path.is_dir():
            raise ValueError("目录不存在")
        entries = []
        for child in sorted(path.iterdir(), key=lambda p: p.name):
            if child.name in {".git", "target"}:
                continue
            entries.append({"name": child.name, "type": "dir" if child.is_dir() else "file"})
            if len(entries) >= 300:
                break
        return {"ok": True, "path": str(path.relative_to(session["root"])), "entries": entries}
    if op == "read":
        if not path.is_file():
            raise ValueError("文件不存在")
        offset = max(1, int(request.get("offset") or 1))
        limit = min(MAX_READ_LINES, max(1, int(request.get("limit") or 200)))
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        chunk = lines[offset - 1 : offset - 1 + limit]
        return {
            "ok": True,
            "path": str(path.relative_to(session["root"])),
            "offset": offset,
            "totalLines": len(lines),
            "content": "\n".join(f"{offset + i:>5} {line}" for i, line in enumerate(chunk)),
        }
    if op == "write":
        content = str(request.get("content") or "")
        if len(content.encode("utf-8")) > MAX_WRITE_BYTES:
            raise ValueError("文件超过 1MB")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return {"ok": True, "path": str(path.relative_to(session["root"])), "bytes": len(content.encode("utf-8"))}
    if op == "replace":
        old = str(request.get("old") or "")
        new = str(request.get("new") or "")
        if not old:
            raise ValueError("old 不能为空")
        text = path.read_text(encoding="utf-8")
        count = text.count(old)
        if count == 0:
            raise ValueError("没有找到 old")
        path.write_text(text.replace(old, new), encoding="utf-8")
        return {"ok": True, "path": str(path.relative_to(session["root"])), "replacements": count}
    raise ValueError("action 必须是 list/read/write/replace")


def run_command(request: dict) -> dict:
    session = session_of(request)
    command = str(request.get("command") or "").strip()
    if not command:
        raise ValueError("command 不能为空")
    if request.get("background"):
        job = spawn_job(
            session,
            "run",
            ["/bin/bash", "-lc", command],
            shell=False,
            env=tool_env(session),
        )
        return {**job, "kind": "run", "message": "后台命令已开始；用 workshop_job 轮询。"}
    timeout = max(1, min(300, int(request.get("timeoutSec") or 120)))
    return run_foreground(session, command, timeout)


def diff(request: dict) -> dict:
    session = session_of(request)
    if not (session["root"] / ".git").is_dir():
        raise ValueError("项目不是 git 仓库")
    stat = subprocess.run(
        ["git", "-C", str(session["root"]), "diff", "--no-ext-diff", "--stat"],
        text=True,
        capture_output=True,
        env={"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/home/ubuntu"},
    )
    patch = subprocess.run(
        ["git", "-C", str(session["root"]), "diff", "--no-ext-diff", "--"],
        text=True,
        capture_output=True,
        env={"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/home/ubuntu"},
    )
    return {"ok": True, "stat": stat.stdout[-6000:], "patch": patch.stdout[-16000:]}


def deploy(request: dict) -> dict:
    session = session_of(request)
    if not session["self"]:
        raise ValueError("deploy 只用于 kovi-bot 自身")
    message = str(request.get("message") or "chat: deploy").strip()[:200]
    job = spawn_job(
        session,
        "deploy",
        [DEPLOY_SCRIPT, str(session["root"]), message],
        shell=False,
        env=tool_env(session),
    )
    return {**job, "kind": "deploy", "message": "门禁/自部署已开始；用 workshop_job 轮询。"}


def bot_api_key() -> str:
    try:
        for line in Path("/home/ubuntu/kovi-bot/current/.env").read_text(encoding="utf-8").splitlines():
            if line.startswith("BOT_API_TOKEN="):
                return line.split("=", 1)[1].strip().strip('"')
    except OSError:
        pass
    raise ValueError("current/.env 缺少 BOT_API_TOKEN")


def agent_run(request: dict) -> dict:
    session = session_of(request)
    task = str(request.get("task") or "").strip()
    if len(task) < 8:
        raise ValueError("task 太短：写清目标、文件和验收")
    mode = str(request.get("mode") or "apply").strip()
    if mode not in {"plan", "apply"}:
        raise ValueError("mode 必须是 plan/apply")
    if active_job(session["id"]):
        raise ValueError("这个会话已有任务在跑；先用 workshop_job 轮询")
    env = tool_env(session)
    env.update(
        {
            "WORKSHOP_WORKSPACE": str(session["root"]),
            "WORKSHOP_API_KEY": bot_api_key(),
            "WORKSHOP_MODEL": "deepseek-flash",
            "WORKSHOP_TASK": (
                ("只读分析，不要改文件；完成后 finish 汇总。" if mode == "plan" else
                 "实施最小改动并跑测试；完成后 finish 汇总。")
                + "\n\n" + task
            ),
            "WORKSHOP_MAX_ROUNDS": "10" if mode == "plan" else "28",
            "WORKSHOP_MAX_SECONDS": "600" if mode == "plan" else "1800",
        }
    )
    job = spawn_job(session, "agent", ["/usr/bin/python3", AGENT_SCRIPT], env=env)
    return {
        **job,
        "kind": "agent",
        "mode": mode,
        "message": "独立编码 agent 已启动；用 workshop_job 反复查。",
    }


def computer_run(request: dict) -> dict:
    command = str(request.get("command") or "").strip()
    if not command:
        raise ValueError("command 不能为空")
    raw_cwd = str(request.get("cwd") or "/home/ubuntu").strip()
    cwd = Path(raw_cwd)
    if not cwd.is_absolute():
        cwd = Path("/home/ubuntu") / cwd
    try:
        cwd = cwd.resolve(strict=True)
    except OSError as error:
        raise ValueError(f"cwd 不存在: {error}") from error
    if not cwd.is_dir():
        raise ValueError("cwd 不是目录")
    fake = {"id": "computer-" + uuid.uuid4().hex, "root": cwd, "self": False}
    if request.get("background"):
        job = spawn_job(
            fake,
            "computer",
            ["/bin/bash", "-lc", command],
            shell=False,
            env=tool_env(fake),
        )
        return {**job, "kind": "computer", "message": "后台命令已开始；用 workshop_job 查。"}
    timeout = max(1, min(300, int(request.get("timeoutSec") or 120)))
    return run_foreground(fake, command, timeout)


OPS = {
    "open": open_project,
    "fs": fs,
    "run": run_command,
    "job": job_status,
    "diff": diff,
    "deploy": deploy,
    "agent": agent_run,
    "computer": computer_run,
}


class Handler(socketserver.StreamRequestHandler):
    def handle(self) -> None:
        line = self.rfile.readline(1_000_000)
        try:
            request = json.loads(line.decode("utf-8"))
            if not isinstance(request, dict):
                raise ValueError("请求必须是对象")
            op = str(request.get("op") or "")
            handler = OPS.get(op)
            if handler is None:
                raise ValueError("未知 op")
            response = handler(request)
        except Exception as error:  # noqa: BLE001 - return a clean socket error
            response = {"ok": False, "error": str(error)}
        self.wfile.write(json.dumps(response, ensure_ascii=False).encode("utf-8") + b"\n")


class Server(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


def main() -> None:
    os.umask(0o077)
    Path(SOCKET_PATH).parent.mkdir(parents=True, exist_ok=True)
    try:
        os.unlink(SOCKET_PATH)
    except FileNotFoundError:
        pass
    server = Server(SOCKET_PATH, Handler)
    os.chmod(SOCKET_PATH, 0o600)
    print(f"workshopd listening on {SOCKET_PATH}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
