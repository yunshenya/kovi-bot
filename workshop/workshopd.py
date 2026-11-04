#!/usr/bin/env python3
"""Sandbox-external workshop daemon.

The bot runs under systemd ProtectHome/NoNewPrivileges and cannot write the
repo or sudo. This daemon runs as ubuntu outside that sandbox, owns the
project workspaces/jobs, and exposes one Unix socket in the bot's writable
runtime directory. It is a backend, not a timer/queue: every job is started by
a chat tool request.
"""

from __future__ import annotations

import json
import os
import socket
import socketserver
import subprocess
import sys
import time
import uuid
from pathlib import Path

SOCKET_PATH = "/home/ubuntu/kovi-bot/runtime/workshop.sock"
JOBS_DIR = Path("/home/ubuntu/kovi-bot/workshop/chat-jobs")
SELF_WORKSPACE = Path("/home/ubuntu/kovi-bot/workshop/chat/self")
SOURCE_REPO = Path("/home/ubuntu/kovi-bot/source.git")
CODE_SCRIPT = "/home/ubuntu/kovi-bot/scripts/workshop/chat-code.sh"
DEFAULT_ROOTS = [
    "/home/ubuntu/kovi-bot",
    "/home/ubuntu/projects",
    "/home/ubuntu/work",
]
MAX_INSTRUCTION = 8000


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
    subprocess.run(
        ["git", "clone", "--quiet", str(SOURCE_REPO), str(SELF_WORKSPACE)],
        check=True,
        env={"PATH": "/usr/local/bin:/usr/bin:/bin", "HOME": "/home/ubuntu"},
    )
    subprocess.run(
        ["git", "-C", str(SELF_WORKSPACE), "config", "user.name", "yunxi-chat"],
        check=True,
    )
    subprocess.run(
        ["git", "-C", str(SELF_WORKSPACE), "config", "user.email", "chat@kovi.local"],
        check=True,
    )
    subprocess.run(
        ["git", "-C", str(SELF_WORKSPACE), "checkout", "-q", "-b", "chat"],
        check=True,
    )
    return SELF_WORKSPACE


def resolve_project(raw: str) -> tuple[Path, bool]:
    value = (raw or "").strip()
    if not value or value == "self":
        return ensure_self_workspace(), True
    if value == str(SELF_WORKSPACE):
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
    allowed = roots()
    if not any(resolved.is_relative_to(root) for root in allowed):
        raise ValueError("项目必须在 KOVI_WORKSHOP_ROOTS 内")
    return resolved, False


def tail(path: Path, limit: int = 24_000) -> str:
    try:
        data = path.read_bytes()
    except OSError:
        return ""
    return data[-limit:].decode("utf-8", errors="replace")


def pid_alive(pid: int) -> bool:
    return pid > 0 and Path(f"/proc/{pid}").exists()


def active_job() -> str | None:
    for job_file in sorted(JOBS_DIR.glob("*/job.json")):
        directory = job_file.parent
        if (directory / "exit").is_file():
            continue
        try:
            job = json.loads(job_file.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        if pid_alive(int(job.get("pid", 0))):
            return str(job.get("job_id") or directory.name)
    return None


def start_job(request: dict) -> dict:
    mode = str(request.get("mode") or "apply").strip()
    if mode not in {"plan", "apply", "deploy"}:
        raise ValueError("mode 必须是 plan/apply/deploy")
    instruction = str(request.get("instruction") or "").strip()
    if len(instruction) < 8:
        raise ValueError("instruction 太短：写清现象、目标、验收")
    if len(instruction) > MAX_INSTRUCTION:
        raise ValueError(f"instruction 超过 {MAX_INSTRUCTION} 字")
    workspace, is_self = resolve_project(str(request.get("project") or "self"))
    if mode == "deploy" and not is_self:
        raise ValueError("deploy 模式只用于 kovi-bot 自身")
    running = active_job()
    if running:
        raise ValueError(f"已有编码任务在跑（{running}）")

    JOBS_DIR.mkdir(parents=True, exist_ok=True)
    job_id = f"{now_ms()}-{uuid.uuid4().hex}"
    job_dir = JOBS_DIR / job_id
    job_dir.mkdir()
    (job_dir / "instruction.txt").write_text(instruction, encoding="utf-8")
    log = job_dir / "agent.log"

    env = {
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "HOME": "/home/ubuntu",
        "LANG": "C.UTF-8",
        "PYTHONDONTWRITEBYTECODE": "1",
    }
    if is_self:
        env["CARGO_TARGET_DIR"] = "/home/ubuntu/kovi-bot/workshop/target"
    with log.open("wb") as output:
        child = subprocess.Popen(
            [CODE_SCRIPT, str(workspace), mode, str(job_dir / "instruction.txt"), str(job_dir)],
            cwd=str(workspace),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=output,
            stderr=output,
            start_new_session=True,
        )
    job = {
        "job_id": job_id,
        "workspace": str(workspace),
        "mode": mode,
        "pid": child.pid,
        "started_at_ms": now_ms(),
        "log": str(log),
    }
    (job_dir / "job.json").write_text(
        json.dumps(job, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    return {
        "ok": True,
        "job_id": job_id,
        "status": "started",
        "project": str(workspace),
        "self_project": is_self,
        "mode": mode,
        "message": "后台编码已开始；用 workshop_job 轮询。",
    }


def job_status(request: dict) -> dict:
    job_id = str(request.get("job_id") or "").strip()
    if not job_id or len(job_id) > 96 or not all(
        ch.isalnum() or ch in "-_" for ch in job_id
    ):
        raise ValueError("jobId 格式无效")
    job_dir = JOBS_DIR / job_id
    try:
        job = json.loads((job_dir / "job.json").read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise ValueError("任务不存在") from error
    exit_file = job_dir / "exit"
    if exit_file.is_file():
        try:
            code = int(exit_file.read_text(encoding="utf-8").strip())
        except ValueError:
            code = -1
        status = "done" if code == 0 else "failed"
    else:
        code = None
        status = "running" if pid_alive(int(job.get("pid", 0))) else "lost"
    return {
        "ok": True,
        "job_id": job_id,
        "status": status,
        "exit_code": code,
        "project": job.get("workspace"),
        "mode": job.get("mode"),
        "log": job.get("log"),
        "output": tail(Path(job.get("log", ""))),
    }


class Handler(socketserver.StreamRequestHandler):
    def handle(self) -> None:
        line = self.rfile.readline(1_000_000)
        try:
            request = json.loads(line.decode("utf-8"))
            if not isinstance(request, dict):
                raise ValueError("请求必须是对象")
            op = request.get("op")
            if op == "start":
                response = start_job(request)
            elif op == "status":
                response = job_status(request)
            else:
                raise ValueError("未知 op")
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
