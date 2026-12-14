"""sidecar 的 HTTP 契约测试：不开浏览器，不需要抖音账号。

跑法：

    cd tools/douyin-spark-agent
    python3 -m unittest -v

盯住的是机器人真正依赖的那几条性质：鉴权、结果顺序、当天去重、dry-run
不入账、空请求被拒。页面选择器不在这一层，也不该在这一层测。
"""

from __future__ import annotations

import base64
import json
import shutil
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from http.server import HTTPServer
from pathlib import Path

from agent import AgentState, Handler
from douyin import (
    DouyinBrowser,
    LoginRequired,
    MockBrowser,
    detect_login_stage,
    detect_login_wall,
    parse_friend_item,
    strip_zero_width,
)


def _read_http_response(sock):
    """读一条完整的 HTTP/1.x 响应，返回 (头, 体)。"""
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            break
        buf += chunk
    head, _, body = buf.partition(b"\r\n\r\n")
    length = 0
    for line in head.split(b"\r\n"):
        if line.lower().startswith(b"content-length:"):
            length = int(line.split(b":", 1)[1])
    while len(body) < length:
        chunk = sock.recv(4096)
        if not chunk:
            break
        body += chunk
    return head, body


class ContractTest(unittest.TestCase):
    def setUp(self) -> None:
        self.home = Path(tempfile.mkdtemp(prefix="spark-agent-"))
        self.browser = MockBrowser()
        self.state = AgentState(self.home, self.browser)
        self.token = "test-token"
        handler = type("BoundHandler", (Handler,), {"state": self.state, "token": self.token})
        self.server = HTTPServer(("127.0.0.1", 0), handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        shutil.rmtree(self.home, ignore_errors=True)

    def post(self, path: str, payload: dict | None = None, token: str | None = "test-token"):
        body = json.dumps(payload or {}).encode("utf-8")
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.port}{path}",
            data=body,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        if token is not None:
            request.add_header("Authorization", f"Bearer {token}")
        try:
            with urllib.request.urlopen(request, timeout=5) as response:
                return response.status, json.loads(response.read())
        except urllib.error.HTTPError as error:
            with error:
                return error.code, json.loads(error.read())

    # ── 鉴权 ────────────────────────────────────────────────────────────

    def test_missing_token_is_rejected(self):
        status, payload = self.post("/status", {"targets": ["小明"]}, token=None)
        self.assertEqual(status, 401)
        self.assertIn("token", payload["error"])

    def test_wrong_token_is_rejected(self):
        status, _ = self.post("/status", {"targets": ["小明"]}, token="nope")
        self.assertEqual(status, 401)

    def test_a_second_client_is_not_blocked_by_an_idle_connection(self):
        """单线程服务器不能被一条 keep-alive 连接占死。

        回归的是线上真事：HTTP/1.1 默认长连接，处理线程回完一个请求后停在
        那条连接上等下一个请求，健康检查和后台轮询全被堵在 accept 外面。
        """
        import socket

        raw = socket.create_connection(("127.0.0.1", self.port), timeout=3)
        raw.sendall(
            (
                "GET /health HTTP/1.1\r\n"
                f"Host: 127.0.0.1:{self.port}\r\n"
                f"Authorization: Bearer {self.token}\r\n"
                "Connection: keep-alive\r\n\r\n"
            ).encode()
        )
        head, body = _read_http_response(raw)
        self.assertIn(b"Connection: close", head)
        self.assertIn(b'"ok": true', body)
        # 服务端应当主动关掉这条连接，而不是停在这里等下一个请求。
        self.assertEqual(raw.recv(65536), b"")
        raw.close()

        status, _ = self.post("/status", {"targets": []})
        self.assertEqual(status, 200, "另一条连接必须能被处理")

    # ── 状态 ────────────────────────────────────────────────────────────

    def test_status_reports_days_per_target(self):
        status, payload = self.post("/status", {"targets": ["小明", "小红"]})
        self.assertEqual(status, 200)
        self.assertTrue(payload["logged_in"])
        self.assertEqual([item["target"] for item in payload["targets"]], ["小明", "小红"])
        self.assertTrue(all(isinstance(item["spark_days"], int) for item in payload["targets"]))

    def test_status_rejects_non_string_targets(self):
        status, _ = self.post("/status", {"targets": [1, 2]})
        self.assertEqual(status, 400)

    # ── 发送 ────────────────────────────────────────────────────────────

    def test_send_marks_ok_and_preserves_order(self):
        status, payload = self.post(
            "/send",
            {"messages": [{"target": "小明", "text": "早"}, {"target": "小红", "text": "早"}]},
        )
        self.assertEqual(status, 200)
        self.assertEqual([item["target"] for item in payload["results"]], ["小明", "小红"])
        self.assertTrue(all(item["ok"] for item in payload["results"]))
        self.assertEqual(len(self.browser.sent), 2)

    def test_second_send_same_day_is_skipped(self):
        self.post("/send", {"messages": [{"target": "小明", "text": "早"}]})
        status, payload = self.post("/send", {"messages": [{"target": "小明", "text": "晚安"}]})
        self.assertEqual(status, 200)
        self.assertTrue(payload["results"][0]["skipped"])
        self.assertFalse(payload["results"][0]["ok"])
        self.assertEqual(len(self.browser.sent), 1, "同一天不能重复发")

    def test_dry_run_does_not_write_the_ledger(self):
        self.post("/send", {"dry_run": True, "messages": [{"target": "小明", "text": "早"}]})
        self.assertEqual(len(self.browser.sent), 0, "dry-run 不能真的发")
        status, payload = self.post("/send", {"messages": [{"target": "小明", "text": "早"}]})
        self.assertEqual(status, 200)
        self.assertFalse(payload["results"][0]["skipped"], "dry-run 不该占用今天的额度")

    def test_empty_messages_are_rejected(self):
        status, payload = self.post("/send", {"messages": []})
        self.assertEqual(status, 400)
        self.assertIn("messages", payload["error"])

    def test_missing_text_is_rejected(self):
        status, _ = self.post("/send", {"messages": [{"target": "小明", "text": ""}]})
        self.assertEqual(status, 400)

    # ── 扫码登录 ────────────────────────────────────────────────────────

    def test_login_start_returns_a_scannable_png(self):
        status, payload = self.post("/login/start")
        self.assertEqual(status, 200)
        self.assertTrue(payload["session_id"])
        self.assertGreater(payload["expires_in_seconds"], 0)
        raw = base64.b64decode(payload["qr_base64"])
        self.assertTrue(raw.startswith(b"\x89PNG"), "二维码必须是 PNG")

    def test_login_poll_reports_waiting_then_confirmed(self):
        _, started = self.post("/login/start")
        session_id = started["session_id"]
        _, first = self.post("/login/poll", {"session_id": session_id})
        self.assertEqual(first["status"], "waiting")
        _, second = self.post("/login/poll", {"session_id": session_id})
        self.assertEqual(second["status"], "confirmed")

    def test_login_poll_without_session_is_expired(self):
        status, payload = self.post("/login/poll", {"session_id": "nope"})
        self.assertEqual(status, 200)
        self.assertEqual(payload["status"], "expired")

    def test_login_poll_requires_session_id(self):
        status, _ = self.post("/login/poll", {})
        self.assertEqual(status, 400)

    def test_results_follow_request_order_when_some_are_skipped(self):
        self.post("/send", {"messages": [{"target": "小红", "text": "早"}]})
        status, payload = self.post(
            "/send",
            {
                "messages": [
                    {"target": "小明", "text": "早"},
                    {"target": "小红", "text": "早"},
                ]
            },
        )
        self.assertEqual(status, 200)
        self.assertEqual([item["target"] for item in payload["results"]], ["小明", "小红"])
        self.assertFalse(payload["results"][0]["skipped"])
        self.assertTrue(payload["results"][1]["skipped"])


class ZeroWidthTest(unittest.TestCase):
    def test_placeholder_only_counts_as_empty(self):
        self.assertEqual(strip_zero_width("\u200b"), "")
        self.assertEqual(strip_zero_width("abc\u200b"), "abc")


class FriendItemTest(unittest.TestCase):
    """会话列表要能认出名字和火花进度，不然「有哪些好友」就答不出来。"""

    def test_parses_name_and_spark_progress(self):
        text = "未定格的回忆\n点亮中 1/3\n10:29\n[比心][比心][比心]"
        self.assertEqual(parse_friend_item(text), ("未定格的回忆", "点亮中 1/3"))

    def test_plain_conversation_has_no_spark(self):
        self.assertEqual(parse_friend_item("小明\n10:29\n在吗"), ("小明", ""))


class LoginStageTest(unittest.TestCase):
    """扫码后的身份验证页要靠文案认出来：认错就点不到短信、也填不了码。"""

    def test_verification_page_is_recognized(self):
        text = "身份验证\n为保障账号安全，请先完成身份验证\n接收短信验证码\n手机刷脸验证"
        self.assertEqual(detect_login_stage(text), "verification")

    def test_wrong_code_is_a_failure(self):
        self.assertEqual(detect_login_stage("验证码错误，请重新输入"), "failed")

    def test_qr_page_is_not_verification(self):
        self.assertEqual(detect_login_stage("扫码登录\n验证码登录\n密码登录"), "waiting")


class StatusPathTest(unittest.TestCase):
    """登录之后的只读路径不能因为一个未定义变量就 500。"""

    def test_status_with_no_targets_does_not_touch_an_undefined_page(self):
        with tempfile.TemporaryDirectory() as tmp:
            browser = DouyinBrowser(state_file=Path(tmp) / "state.json", headless=True)
            browser._require_login = lambda: None  # 不真的开浏览器
            self.assertEqual(
                browser.status([]),
                {"logged_in": True, "browser": "chromium", "targets": []},
            )


class HarvestTest(unittest.TestCase):
    """扫码结果不能只活在内存里：没有轮询者时也要能落盘。"""

    class FakeContext:
        def __init__(self, cookies):
            self._cookies = cookies
            self.closed = False

        def cookies(self):
            return self._cookies

        def storage_state(self, path):
            Path(path).write_text('{"cookies": []}', encoding="utf-8")

        def close(self):
            self.closed = True

    def test_status_harvests_a_confirmed_scan(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "state.json"
            browser = DouyinBrowser(state_file=state, headless=True)
            context = self.FakeContext([{"name": "sessionid", "value": "abc123"}])
            browser._logins = {"s1": {"context": context, "started": 0.0}}
            self.assertFalse(state.exists(), "还没收割时不该有 state.json")
            self.assertTrue(browser.logged_in(), "有登录 cookie 就该算已登录")
            self.assertTrue(state.exists(), "扫码结果必须落盘")
            self.assertEqual(browser._logins, {}, "收完要把登录现场清掉")
            self.assertTrue(context.closed)

    def test_status_does_not_harvest_an_unscanned_qr(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "state.json"
            browser = DouyinBrowser(state_file=state, headless=True)
            context = self.FakeContext([{"name": "ttwid", "value": "guest"}])
            browser._logins = {"s1": {"context": context, "started": 0.0}}
            self.assertFalse(browser.logged_in())
            self.assertFalse(state.exists(), "没登录不能写出一个假的 state.json")
            self.assertIn("s1", browser._logins, "没确认的会话留给下面的轮询")

    def test_poll_login_confirms_and_persists(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "state.json"
            browser = DouyinBrowser(state_file=state, headless=True)
            context = self.FakeContext([{"name": "sid_guard", "value": "x"}])
            browser._logins = {"s1": {"context": context, "started": time.monotonic()}}
            self.assertEqual(browser.poll_login("s1"), {"status": "confirmed"})
            self.assertTrue(state.exists())
            self.assertEqual(browser._logins, {})


class LoginWallTest(unittest.TestCase):
    """登录墙判定是纯函数，不需要浏览器。"""

    def test_login_url_is_a_wall_regardless_of_search_box(self):
        self.assertTrue(
            detect_login_wall("https://www.douyin.com/login/?redirect=chat", True, [])
        )
        self.assertTrue(detect_login_wall("https://passport.douyin.com/x", False, []))

    def test_search_box_wins_over_stray_login_text(self):
        # 正常聊天页的侧边栏也可能有「登录」字样；有搜索框就说明已经进来了。
        self.assertFalse(
            detect_login_wall("https://www.douyin.com/chat", True, ["扫码登录"])
        )

    def test_no_search_box_plus_login_text_is_a_wall(self):
        self.assertTrue(
            detect_login_wall("https://www.douyin.com/chat", False, ["扫码登录"])
        )
        self.assertTrue(
            detect_login_wall("https://www.douyin.com/chat", False, ["请先登录后查看"])
        )

    def test_no_search_box_without_login_text_is_not_a_wall(self):
        # 加载慢、弹窗遮住搜索框：交给后续的「找不到会话」，不要误报登录失效。
        self.assertFalse(
            detect_login_wall("https://www.douyin.com/chat", False, ["全部", "朋友"])
        )


class ExpiredBrowser(MockBrowser):
    def status(self, targets):
        raise LoginRequired("state.json 过期")


class ExpiredLoginTest(unittest.TestCase):
    def test_expired_state_reports_logged_out_not_empty_targets(self):
        home = Path(tempfile.mkdtemp(prefix="spark-expired-"))
        try:
            state = AgentState(home, ExpiredBrowser())
            payload = state.status(["小明"])
            self.assertFalse(payload["logged_in"], "过期必须报 logged_in: false")
            self.assertEqual(payload["targets"], [])
        finally:
            shutil.rmtree(home, ignore_errors=True)


if __name__ == "__main__":
    unittest.main(verbosity=2)
