#!/usr/bin/env python3
"""douyin-spark-agent：抖音续火花的浏览器 sidecar。

它只做三件事：保存登录态、按名字找人、把一句话发出去。**不做定时**——
「几点发、发什么、失败了怎么办」都在机器人那边（`plugins/model`），这样
换发送端时只改这个进程，Rust 侧不用动。

    python agent.py login          # 扫码一次，生成 state.json
    python agent.py serve          # 启动回环 HTTP 服务（默认）
    python agent.py probe 小明      # 看看能不能找到这个人、读到几天火花
    python agent.py send --dry-run --text "在吗" --target 小明

只监听 127.0.0.1；所有请求都要 Bearer token（首次启动生成，权限 0600）。
"""

from __future__ import annotations

import argparse
import json
import os
import random
import secrets
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import Any

from douyin import ChatNotFound, DouyinBrowser, LoginRequired, MockBrowser

DEFAULT_PORT = 6096
MAX_BODY_BYTES = 64 * 1024
MAX_MESSAGES = 20


def home_dir(override: str = "") -> Path:
    if override:
        return Path(override).expanduser()
    return Path(os.environ.get("DOUYIN_SPARK_HOME", Path.home() / ".douyin-spark-agent"))


class AgentState:
    """登录态、发送台账与浏览器实例。"""

    def __init__(self, home: Path, browser, dry_run: bool = False) -> None:
        self.home = home
        self.state_file = home / "state.json"
        self.sent_file = home / "sent.json"
        self.browser = browser
        self.dry_run = dry_run
        self.lock = threading.Lock()
        self.home.mkdir(parents=True, exist_ok=True)

    # ── 台账 ────────────────────────────────────────────────────────────

    def _load_sent(self) -> dict[str, list[str]]:
        try:
            raw = json.loads(self.sent_file.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return {}
        return raw if isinstance(raw, dict) else {}

    def _save_sent(self, ledger: dict[str, list[str]]) -> None:
        tmp = self.sent_file.with_suffix(".tmp")
        tmp.write_text(json.dumps(ledger, ensure_ascii=False, indent=2), encoding="utf-8")
        os.chmod(tmp, 0o600)
        tmp.replace(self.sent_file)

    @staticmethod
    def today() -> str:
        return time.strftime("%Y-%m-%d")

    def already_sent(self, target: str) -> bool:
        return target in self._load_sent().get(self.today(), [])

    def mark_sent(self, target: str) -> None:
        ledger = self._load_sent()
        day = self.today()
        ledger.setdefault(day, [])
        if target not in ledger[day]:
            ledger[day].append(target)
        # 只留最近 14 天，台账不会无限长。
        for key in sorted(ledger)[:-14]:
            del ledger[key]
        self._save_sent(ledger)

    # ── 业务 ────────────────────────────────────────────────────────────

    def status(self, targets: list[str]) -> dict[str, Any]:
        with self.lock:
            if not self.browser.logged_in():
                return {"logged_in": False, "browser": self.browser.name, "targets": []}
            try:
                return self.browser.status(targets)
            except LoginRequired:
                # 过期也是「没登录」：机器人靠这个字段决定「要重新扫码」，
                # 而不是把它当成「找不到会话」去重试。
                return {"logged_in": False, "browser": self.browser.name, "targets": []}

    def login_start(self) -> dict[str, Any]:
        with self.lock:
            return self.browser.start_login()

    def login_poll(self, session_id: str) -> dict[str, Any]:
        with self.lock:
            return self.browser.poll_login(session_id)

    def login_peek(self) -> dict[str, Any]:
        with self.lock:
            return {"sessions": self.browser.peek_logins()}

    def login_screenshot(self, session_id: str) -> dict[str, Any]:
        with self.lock:
            import base64

            return {
                "png_base64": base64.b64encode(
                    self.browser.screenshot_login(session_id)
                ).decode("ascii")
            }

    def login_click(self, session_id: str, text: str, exact: bool = False) -> dict[str, Any]:
        with self.lock:
            return self.browser.click_login(session_id, text, exact)

    def login_type(self, session_id: str, text: str) -> dict[str, Any]:
        with self.lock:
            return self.browser.type_login(session_id, text)

    def login_fill(self, session_id: str, text: str) -> dict[str, Any]:
        with self.lock:
            return self.browser.fill_login(session_id, text)

    def friends(self) -> dict[str, Any]:
        with self.lock:
            if not self.browser.logged_in():
                raise LoginRequired("没有登录态：先扫码登录")
            return self.browser.list_friends()

    def login_code(self, session_id: str, code: str) -> dict[str, Any]:
        with self.lock:
            return self.browser.submit_login_code(session_id, code)

    def send(self, messages: list[dict[str, str]], dry_run: bool) -> dict[str, Any]:
        with self.lock:
            if not self.browser.logged_in():
                raise LoginRequired("没有登录态：先运行 `python agent.py login` 扫码")
            # 结果按请求顺序回填：先占位，跳过的直接写，其余交给浏览器。
            results: list[dict[str, Any]] = [
                {
                    "target": message["target"],
                    "ok": False,
                    "skipped": False,
                    "error": None,
                    "spark_days": None,
                }
                for message in messages
            ]
            pending: list[tuple[int, dict[str, str]]] = []
            for index, message in enumerate(messages):
                if not dry_run and self.already_sent(message["target"]):
                    results[index]["skipped"] = True
                else:
                    pending.append((index, message))
            if pending:
                report = self.browser.send(
                    [message for _, message in pending], dry_run=dry_run
                )
                for (index, _), item in zip(pending, report["results"]):
                    results[index] = item
                    if not dry_run and item.get("ok"):
                        self.mark_sent(item["target"])
            text = messages[-1]["text"] if messages else None
            return {"text": text, "results": results}


def read_token(path: Path, create: bool) -> str:
    if path.exists():
        return path.read_text(encoding="utf-8").strip()
    if not create:
        raise SystemExit(f"token 文件不存在：{path}")
    token = secrets.token_urlsafe(32)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(token + "\n", encoding="utf-8")
    os.chmod(path, 0o600)
    print(f"[douyin-spark-agent] 已生成 token：{path}（权限 0600）")
    print(f"[douyin-spark-agent] token = {token}")
    return token


class Handler(BaseHTTPRequestHandler):
    server_version = "douyin-spark-agent/0.1"
    protocol_version = "HTTP/1.1"
    # 连接上 30 秒没有新请求就关掉：单线程服务器不能被一条空闲连接占死。
    timeout = 30

    # 由 make_server 注入
    state: AgentState
    token: str

    def log_message(self, fmt: str, *args) -> None:  # noqa: A003 - 覆盖基类
        if os.environ.get("DOUYIN_SPARK_VERBOSE"):
            print(f"[agent] {fmt % args}", flush=True)

    # ── 基础 ────────────────────────────────────────────────────────────

    def _json(self, status: int, payload: dict[str, Any]) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        # 单线程 + keep-alive 是灾难：回完一个请求后处理线程会停在这条连接上
        # 等下一个请求，别的客户端（健康检查、后台轮询）全被堵在 accept 外面。
        # 每个响应都显式关连接，线程回到 accept。
        self.send_header("Connection", "close")
        self.close_connection = True
        self.end_headers()
        self.wfile.write(body)

    def _authorized(self) -> bool:
        header = self.headers.get("Authorization", "")
        prefix = "Bearer "
        if not header.startswith(prefix):
            self._json(401, {"error": "缺少 Bearer token"})
            return False
        if not secrets.compare_digest(header[len(prefix) :], self.token):
            self._json(401, {"error": "token 不正确"})
            return False
        return True

    def _body(self) -> dict[str, Any] | None:
        length = int(self.headers.get("Content-Length") or 0)
        if length <= 0 or length > MAX_BODY_BYTES:
            self._json(400, {"error": "请求体为空或过大"})
            return None
        try:
            payload = json.loads(self.rfile.read(length))
        except ValueError as error:
            self._json(400, {"error": f"请求体不是合法 JSON：{error}"})
            return None
        return payload if isinstance(payload, dict) else None

    # ── 路由 ────────────────────────────────────────────────────────────

    def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler 约定
        if self.path != "/health":
            self._json(404, {"error": "没有这个接口"})
            return
        if not self._authorized():
            return
        self._json(
            200,
            {
                "ok": True,
                "logged_in": self.state.browser.logged_in(),
                "browser": self.state.browser.name,
            },
        )

    def do_POST(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler 约定
        if not self._authorized():
            return
        payload = self._body()
        if payload is None:
            return
        try:
            if self.path == "/friends":
                try:
                    self._json(200, self.state.friends())
                except LoginRequired as error:
                    self._json(409, {"error": str(error)})
                return
            if self.path == "/status":
                targets = payload.get("targets") or []
                if not isinstance(targets, list) or not all(
                    isinstance(item, str) for item in targets
                ):
                    self._json(400, {"error": "targets 必须是字符串数组"})
                    return
                self._json(200, self.state.status(targets))
                return
            if self.path == "/login/start":
                self._json(200, self.state.login_start())
                return
            if self.path == "/login/screenshot":
                session_id = payload.get("session_id")
                if not isinstance(session_id, str) or not session_id:
                    self._json(400, {"error": "session_id 不能为空"})
                    return
                self._json(200, self.state.login_screenshot(session_id))
                return
            if self.path == "/login/click":
                session_id = payload.get("session_id")
                text = payload.get("text")
                if not isinstance(session_id, str) or not session_id:
                    self._json(400, {"error": "session_id 不能为空"})
                    return
                if not isinstance(text, str) or not text.strip():
                    self._json(400, {"error": "text 不能为空"})
                    return
                exact = bool(payload.get("exact", False))
                self._json(200, self.state.login_click(session_id, text.strip(), exact))
                return
            if self.path == "/login/code":
                session_id = payload.get("session_id")
                code = payload.get("code")
                if not isinstance(session_id, str) or not session_id:
                    self._json(400, {"error": "session_id 不能为空"})
                    return
                if not isinstance(code, str) or not code.strip():
                    self._json(400, {"error": "code 不能为空"})
                    return
                self._json(200, self.state.login_code(session_id, code.strip()))
                return
            if self.path == "/login/fill":
                session_id = payload.get("session_id")
                text = payload.get("text")
                if not isinstance(session_id, str) or not session_id:
                    self._json(400, {"error": "session_id 不能为空"})
                    return
                if not isinstance(text, str) or not text:
                    self._json(400, {"error": "text 不能为空"})
                    return
                self._json(200, self.state.login_fill(session_id, text))
                return
            if self.path == "/login/type":
                session_id = payload.get("session_id")
                text = payload.get("text")
                if not isinstance(session_id, str) or not session_id:
                    self._json(400, {"error": "session_id 不能为空"})
                    return
                if not isinstance(text, str) or not text:
                    self._json(400, {"error": "text 不能为空"})
                    return
                self._json(200, self.state.login_type(session_id, text))
                return
            if self.path == "/login/peek":
                self._json(200, self.state.login_peek())
                return
            if self.path == "/login/poll":
                session_id = payload.get("session_id")
                if not isinstance(session_id, str) or not session_id:
                    self._json(400, {"error": "session_id 不能为空"})
                    return
                self._json(200, self.state.login_poll(session_id))
                return
            if self.path == "/send":
                messages = payload.get("messages") or []
                if not isinstance(messages, list) or not messages:
                    self._json(400, {"error": "messages 不能为空"})
                    return
                if len(messages) > MAX_MESSAGES:
                    self._json(400, {"error": f"一次最多 {MAX_MESSAGES} 条"})
                    return
                cleaned = []
                for item in messages:
                    if not isinstance(item, dict):
                        self._json(400, {"error": "messages 的每一项必须是对象"})
                        return
                    target = str(item.get("target") or "").strip()
                    text = str(item.get("text") or "").strip()
                    if not target or not text:
                        self._json(400, {"error": "target/text 不能为空"})
                        return
                    cleaned.append({"target": target, "text": text})
                dry_run = bool(payload.get("dry_run"))
                self._json(200, self.state.send(cleaned, dry_run))
                return
            self._json(404, {"error": "没有这个接口"})
        except LoginRequired as error:
            self._json(409, {"error": str(error)})
        except Exception as error:  # noqa: BLE001 - 兜住浏览器异常，回 JSON
            self._json(500, {"error": f"{type(error).__name__}: {error}"})


def serve(args: argparse.Namespace) -> None:
    home = home_dir(args.home)
    token = read_token(home / "api-token", create=True)
    if args.mock:
        browser = MockBrowser()
    else:
        browser = DouyinBrowser(
            state_file=home / "state.json",
            headless=args.headless,
            pacing_seconds=(args.pacing_min, args.pacing_max),
            profile=args.profile,
            proxy=args.proxy,
        )
    state = AgentState(home, browser, dry_run=args.dry_run)
    handler = type("BoundHandler", (Handler,), {"state": state, "token": token})
    # 单线程：Playwright 的同步 API 绑定创建它的线程，跨线程使用会直接报错。
    # 这个 sidecar 只有机器人一个客户端，请求本来就串行，没必要开线程池。
    server = HTTPServer((args.host, args.port), handler)
    print(
        f"[douyin-spark-agent] 监听 http://{args.host}:{args.port} "
        f"（browser={browser.name}, dry_run={args.dry_run}）",
        flush=True,
    )
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
        state.browser.close()


def login(args: argparse.Namespace) -> None:
    home = home_dir(args.home)
    home.mkdir(parents=True, exist_ok=True)
    from playwright.sync_api import sync_playwright

    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(headless=False)
        context = browser.new_context(locale="zh-CN", timezone_id="Asia/Shanghai")
        page = context.new_page()
        page.goto("https://www.douyin.com/", wait_until="domcontentloaded")
        print("浏览器已打开：请用手机抖音扫码登录，登录完成后回到终端按回车。", flush=True)
        input()
        context.storage_state(path=str(home / "state.json"))
        os.chmod(home / "state.json", 0o600)
        browser.close()
    print(f"[douyin-spark-agent] 登录态已保存到 {home / 'state.json'}")


def probe(args: argparse.Namespace) -> None:
    home = home_dir(args.home)
    browser = DouyinBrowser(
        state_file=home / "state.json", headless=args.headless, profile=args.profile,
        proxy=args.proxy,
    )
    try:
        status = browser.status([args.target])
        print(json.dumps(status, ensure_ascii=False, indent=2))
    finally:
        browser.close()


def send_cli(args: argparse.Namespace) -> None:
    home = home_dir(args.home)
    state = AgentState(
        home,
        DouyinBrowser(
            state_file=home / "state.json", headless=args.headless, profile=args.profile,
            proxy=args.proxy,
        ),
    )
    messages = [{"target": target, "text": args.text} for target in args.target]
    try:
        report = state.send(messages, dry_run=args.dry_run)
        print(json.dumps(report, ensure_ascii=False, indent=2))
    finally:
        state.browser.close()


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="抖音续火花 sidecar")
    parser.add_argument("--host", default=os.environ.get("DOUYIN_SPARK_HOST", "127.0.0.1"))
    parser.add_argument(
        "--port", type=int, default=int(os.environ.get("DOUYIN_SPARK_PORT", DEFAULT_PORT))
    )
    parser.add_argument(
        "--headless",
        action="store_true",
        help="无头运行（抖音会返回验证码中间页；服务器上用 xvfb-run 跑有头）",
    )
    parser.add_argument("--dry-run", action="store_true", help="只输入不发送")
    parser.add_argument("--mock", action="store_true", help="不开浏览器，用固定数据")
    parser.add_argument(
        "--profile",
        default=os.environ.get("DOUYIN_SPARK_PROFILE", ""),
        help="浏览器指纹 profile；mac = 伪装成 macOS（实验用）",
    )
    parser.add_argument(
        "--home",
        default=os.environ.get("DOUYIN_SPARK_HOME", ""),
        help="运行数据目录，默认 ~/.douyin-spark-agent",
    )
    parser.add_argument(
        "--proxy",
        default=os.environ.get("DOUYIN_SPARK_PROXY", ""),
        help="浏览器代理，如 socks5://127.0.0.1:11080（实验用）",
    )
    parser.add_argument("--pacing-min", type=float, default=2.0)
    parser.add_argument("--pacing-max", type=float, default=5.0)
    sub = parser.add_subparsers(dest="command")

    sub.add_parser("serve", help="启动 HTTP 服务（默认）")
    sub.add_parser("login", help="扫码登录并保存登录态")

    probe_parser = sub.add_parser("probe", help="测试能否找到某个会话")
    probe_parser.add_argument("target")

    send_parser = sub.add_parser("send", help="直接发一条（绕过机器人）")
    send_parser.add_argument("--text", required=True)
    send_parser.add_argument("--target", action="append", required=True)
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    command = args.command or "serve"
    if command == "serve":
        serve(args)
    elif command == "login":
        login(args)
    elif command == "probe":
        probe(args)
    elif command == "send":
        send_cli(args)
    else:
        raise SystemExit(f"未知命令：{command}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
