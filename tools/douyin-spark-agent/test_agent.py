"""sidecar 的 HTTP 契约测试：不开浏览器，不需要抖音账号。

跑法：

    cd tools/douyin-spark-agent
    python3 -m unittest -v

盯住的是机器人真正依赖的那几条性质：鉴权、结果顺序、当天去重、dry-run
不入账、空请求被拒。页面选择器不在这一层，也不该在这一层测。
"""

from __future__ import annotations

import json
import shutil
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path

from agent import AgentState, Handler
from douyin import MockBrowser


class ContractTest(unittest.TestCase):
    def setUp(self) -> None:
        self.home = Path(tempfile.mkdtemp(prefix="spark-agent-"))
        self.browser = MockBrowser()
        self.state = AgentState(self.home, self.browser)
        self.token = "test-token"
        handler = type("BoundHandler", (Handler,), {"state": self.state, "token": self.token})
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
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
            return error.code, json.loads(error.read())

    # ── 鉴权 ────────────────────────────────────────────────────────────

    def test_missing_token_is_rejected(self):
        status, payload = self.post("/status", {"targets": ["小明"]}, token=None)
        self.assertEqual(status, 401)
        self.assertIn("token", payload["error"])

    def test_wrong_token_is_rejected(self):
        status, _ = self.post("/status", {"targets": ["小明"]}, token="nope")
        self.assertEqual(status, 401)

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


if __name__ == "__main__":
    unittest.main(verbosity=2)
