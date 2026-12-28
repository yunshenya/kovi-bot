#!/usr/bin/env python3
"""本机进程级门禁。只连回环端口，使用独立目录、离线模型和随机测试令牌。"""
import contextlib
import http.client
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from concurrent.futures import ThreadPoolExecutor

HOST = "127.0.0.1"
BIN = Path(sys.argv.pop(1)).resolve() if len(sys.argv) > 1 else Path("target/debug").resolve()
TOKEN = secrets.token_hex(24)


def bind():
    sock = socket.socket()
    sock.bind((HOST, 0))
    sock.listen(1)
    return sock


def read(port, path):
    conn = http.client.HTTPConnection(HOST, port, timeout=2)
    try:
        conn.request("GET", path)
        r = conn.getresponse()
        return r.status, r.read()
    finally:
        conn.close()


class Bridge(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.marker = self.root / "ready"
        self.log = (self.root / "process.log").open("w+b")
        self.addCleanup(self.log.close)
        with bind() as brain, bind() as health:
            self.brain = brain.getsockname()[1]
            self.health = health.getsockname()[1]

    def logs(self):
        return (self.root / "process.log").read_text(errors="replace")[-1400:].replace(TOKEN, "***")

    def start(self, name, *args, **env):
        config = dict(PATH=os.environ["PATH"], HOME=str(self.root),
                      JARVIS_TOKEN=TOKEN, JARVIS_LLM_OFFLINE="1",
                      KOVI_HEALTH_BIND=f"{HOST}:{self.health}",
                      KOVI_READY_FILE=str(self.marker),
                      YUNXI_JARVIS_URL=f"http://{HOST}:{self.brain}",
                      KOVI_DEPLOY_REVISION="test-pair")
        config.update(env)
        proc = subprocess.Popen([str(BIN / name), *args], cwd=self.root, env=config,
                                stdout=self.log, stderr=subprocess.STDOUT)
        self.addCleanup(self.stop, proc)
        return proc

    @staticmethod
    def stop(proc):
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                raise

    def expect(self, cond, reason, timeout=30):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            try:
                if cond():
                    return
            except (OSError, http.client.HTTPException):
                pass
            time.sleep(.075)
        self.fail(reason + "\n" + self.logs())

    def ready(self, yes):
        status, raw = read(self.health, "/healthz")
        report = json.loads(raw)
        if report["ok"] != yes or status != (200 if yes else 503):
            return False
        if self.marker.exists() != yes:
            return False
        if yes:
            self.assertTrue(all(report[k] for k in ("listening", "authenticated_sse",
                                                     "compatible", "downlink")))
            self.assertEqual(report["revision"], "test-pair")
            self.assertEqual(report["mode"], "headless")
            self.assertIsNone(report["onebot_online"])
            self.assertEqual(self.marker.read_text().strip(), report["revision"])
        return True

    def test_occupied_port_fails_before_ready(self):
        self.marker.write_text("stale")
        with bind() as occupied:
            address = f"{HOST}:{occupied.getsockname()[1]}"
            p = self.start("kovi-bot", "--headless", KOVI_HEALTH_BIND=address)
            self.expect(lambda: p.poll() is not None, "occupied port did not stop startup", 5)
            self.assertNotEqual(p.returncode, 0)
            self.assertFalse(self.marker.exists(), "stale marker remained on failed bind")

    def test_missing_disconnect_and_restart(self):
        bridge = self.start("kovi-bot", "--headless")
        self.expect(lambda: read(self.health, "/livez")[0] == 200, "missing liveness")
        self.assertTrue(self.ready(False), "absent brain reported ready")
        self.assertEqual(read(self.health, "/jarvis/")[0], 404, "redirect cycle")
        for _ in range(2):
            agent = self.start("yunxi-agent", "jarvis", "--bind", f"{HOST}:{self.brain}",
                               "--state-dir", "state", "--config-dir", ".", "--poll-secs", "3600")
            self.expect(lambda: self.ready(True), "pair not ready", 120)
            agent.terminate()
            self.assertEqual(agent.wait(timeout=20), 0, self.logs())
            self.expect(lambda: self.ready(False), "stale readiness after disconnect", 8)
        bridge.send_signal(signal.SIGINT)
        self.assertEqual(bridge.wait(timeout=10), 0, self.logs())

    def api(self, path, body=None, *, method=None, expected=200):
        conn = http.client.HTTPConnection(HOST, self.brain, timeout=15)
        try:
            conn.request(method or ("GET" if body is None else "POST"), "/api/jarvis/" + path,
                         None if body is None else json.dumps(body),
                         {"Content-Type": "application/json", "Authorization": f"Bearer {TOKEN}"})
            response = conn.getresponse()
            self.assertEqual(response.status, expected, path)
            data = response.read()
            return json.loads(data) if data and expected == 200 else None
        finally:
            conn.close()

    def boot_brain(self):
        agent = self.start("yunxi-agent", "jarvis", "--bind", f"{HOST}:{self.brain}",
                           "--state-dir", "state", "--config-dir", ".", "--poll-secs", "3600")
        self.expect(lambda: self.api("outbox")["protocol"] == 2, "brain not ready", 90)
        return agent

    def test_immediate_exit_after_accepting_input_preserves_message_id(self):
        # 重启前不再访问任何 API，避免后续创建房间、领取任务等写入掩盖丢单。
        agent = self.boot_brain()
        webhook = "adapters/onebot/webhook"
        packet = dict(message_type="private", user_id=209, self_id=905, message_id=-7001,
                      plain="别回我", settle=False)
        result = self.api(webhook, packet)
        agent.kill()
        agent.wait(timeout=10)
        self.assertTrue(result["queued"])
        self.assertFalse(result["scheduled"])
        self.boot_brain()
        duplicate = self.api(webhook, dict(packet, plain="重投不应修改原始发言"))
        self.assertTrue(duplicate.get("duplicate"), "accepted input lost on immediate restart")
        self.assertFalse(duplicate["queued"])
        self.assertTrue(self.api(webhook, dict(packet, message_id=-7002))["queued"])
        self.assertIn("qq:private:209", {r["meta"]["id"] for r in self.api("rooms")["rooms"]})

    def test_crash_between_claim_and_receipt_never_reissues_or_loses_neighbor(self):
        # 不启动 QQ 客户端。并发调用真实 HTTP 接口，SIGKILL 仅发给本夹具创建的进程。
        def burst(path, body):
            with ThreadPoolExecutor(max_workers=16) as pool:
                return list(pool.map(lambda _: self.api(path, body), range(16)))

        agent = self.boot_brain()
        webhook = "adapters/onebot/webhook"
        packet = dict(message_type="private", user_id=494, self_id=905, message_id=-43011,
                      plain="别回我", settle=False)
        replies = burst(webhook, packet)
        self.assertEqual(sum(r.get("queued") is True for r in replies), 1, "duplicate accepted")
        self.assertEqual(sum(r.get("duplicate") is True for r in replies), 15)
        self.assertTrue(self.api(webhook, dict(packet, message_id=-43012))["queued"])
        self.assertTrue(self.api(webhook, dict(packet, user_id=495, plain="请别回我"))["queued"])

        title = "  原文 2*3*4=24 **提醒** 🌸  "
        reminder = self.api("reminders", dict(title=title, due_at_ms=1))

        def row():
            return next((r for r in self.api("outbox")["items"] if r["reminder_id"] == reminder["id"]), {})

        def fired():
            return next(r["fired"] for r in self.api("reminders") if r["id"] == reminder["id"])

        self.expect(lambda: row().get("status") == "planned", "not planned")
        claim = dict(protocol=2, channel="qq", account="905", owner_ready=True)
        self.assertIsNone(self.api("outbox/claim", dict(claim, owner_ready=False)))
        winners = [r for r in burst("outbox/claim", claim) if r]
        self.assertEqual(len(winners), 1, "claim not exclusive")
        job = winners[0]
        self.assertEqual(job["text"], title)
        self.assertFalse(fired())
        self.assertEqual(row()["status"], "submitted")
        agent.kill()
        agent.wait(timeout=10)

        agent = self.boot_brain()
        self.assertEqual(row()["status"], "unknown", "lost uncertainty on restart")
        self.assertTrue(self.api(webhook, packet)["duplicate"])
        self.assertFalse(any(burst("outbox/claim", claim)))
        receipt = dict(id=job["id"], attempt=job["attempt"], status="confirmed",
                       platform_message_id=-407, detail="fixture")
        report = "outbox/report"
        self.api(report, dict(receipt, attempt=job["attempt"] + 1), expected=409)
        self.api(report, dict(receipt, platform_message_id=0), expected=400)
        self.api(report, dict(receipt, status="failed"), expected=400)
        self.assertFalse(fired())
        for _ in range(2):
            self.assertTrue(self.api(report, receipt)["ok"])
        self.api(report, dict(receipt, platform_message_id=-408), expected=409)
        self.assertTrue(self.api("rooms/qq:private:494/memory", method="DELETE")["ok"])
        agent.kill()
        agent.wait(timeout=10)

        self.boot_brain()
        self.assertTrue(fired())
        self.assertEqual(row()["status"], "confirmed")
        self.assertEqual(row()["attempt"], 1)
        self.assertEqual(row()["platform_message_id"], -407)
        self.assertFalse(any(burst("outbox/claim", claim)))
        rooms = {r["meta"]["id"] for r in self.api("rooms")["rooms"]}
        self.assertNotIn("qq:private:494", rooms)
        self.assertIn("qq:private:495", rooms, "neighbor missing after restart")

    def platform(self, *, mode="BlackList", friends=(), groups=(), access_control=True):
        from onebot_fixture import OneBot
        server = OneBot(TOKEN)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.addCleanup(server.stopping.set)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        (self.root / "kovi.conf.toml").write_text(
            '[config]\nmain_admin = 492\nadmins = []\ndebug = false\n'
            f'[server]\nhost = "{HOST}"\nport = {server.server_port}\naccess_token = "{TOKEN}"\nsecure = false\n')
        (self.root / "kovi.plugin.toml").write_text(
            f'[model]\nenable_on_startup = true\naccess_control = {json.dumps(access_control)}\n'
            f'list_mode = "{mode}"\n'
            f'[model.access_list]\nfriends = {json.dumps(friends)}\ngroups = {json.dumps(groups)}\n')

        return server

    def boot_qq(self, **access):
        qq = self.platform(**access)
        qq.online = True
        self.boot_brain()
        self.start("kovi-bot")
        self.expect(lambda: read(self.health, "/healthz")[0] == 200, "bridge not ready")
        return qq

    def qq_incoming(self):
        return [(r["meta"]["id"], m["role"], m["text"])
                for r in self.api("rooms")["rooms"] if r["meta"]["platform"] == "qq"
                for m in r["messages"] if m["role"] != "yunxi"]

    def test_qq_accepts_friends_and_groups_without_leaking_temporary_chats(self):
        # 继承旧白名单时，原条目不能变成黑名单，新增好友和群也应通过。
        qq = self.boot_qq(mode="WhiteList", friends=[492], groups=[717])
        # 非零 retcode 携带的好友数据不可信。主人无需依赖名单查询。
        qq.friend_retcode = 1
        qq.private("查询失败时的私聊", 810)
        self.expect(lambda: qq.friend_queries > 0, "friend lookup missing", 5)
        qq.message("主人私聊", 811, 492)
        owner = ("qq:private:492", "owner", "主人私聊")
        self.expect(lambda: owner in self.qq_incoming(), "owner blocked during lookup failure", 5)

        qq.friend_retcode = 0
        qq.message("标为好友的陌生人", 812, 405)
        # 部分临时私信携带来源群号，Kovi 会把它分发到群消息回调。
        qq.message("临时会话", 813, 404, sub_type="group")
        qq.message("带群号的临时会话", 814, 404, sub_type="group", group_id=717, temp_source=0)
        qq.message("机器人私聊回声", 815, 905)
        group = dict(message_type="group", sub_type="normal", group_id=717)
        qq.message("机器人群聊回声", 816, 905, **group)
        qq.private("好友私聊", 817)
        qq.message("非好友的群消息", 818, 405, **group)
        qq.message("新群消息", 819, 405, message_type="group", sub_type="normal", group_id=718)
        expected = [owner, ("qq:private:404", "peer", "好友私聊"),
                    ("qq:group:717", "peer", "非好友的群消息"), ("qq:group:718", "peer", "新群消息")]
        self.expect(lambda: set(expected).issubset(self.qq_incoming()), "friend or group message missing", 5)
        self.assertCountEqual(self.qq_incoming(), expected)

    def test_qq_honors_nonempty_blacklist(self):
        # 即使旧开关关闭，显式黑名单仍需生效。
        qq = self.boot_qq(friends=[404], groups=[717], access_control=False)
        qq.private("已屏蔽好友", 820)
        qq.message("已屏蔽群", 821, 405, message_type="group", sub_type="normal", group_id=717)
        qq.message("其他好友", 822, 406)
        qq.message("其他群", 823, 405, message_type="group", sub_type="normal", group_id=718)
        expected = [("qq:private:406", "peer", "其他好友"), ("qq:group:718", "peer", "其他群")]
        self.expect(lambda: set(expected).issubset(self.qq_incoming()), "unlisted friend or group blocked", 5)
        self.assertCountEqual(self.qq_incoming(), expected)
        self.assertEqual(qq.friend_queries, 1, "blocked private message passed Kovi filtering")

    def test_slow_onebot_receipt_occupies_one_of_four_slots(self):
        server = self.platform()
        for uid in range(510, 514):
            event = threading.Event()
            server.hold_replies[uid] = event
            self.addCleanup(event.set)
        self.boot_brain()
        for uid in range(510, 516):
            status = self.api("adapters/onebot/webhook",
                              dict(message_type="private", user_id=uid, self_id=905, is_owner=True,
                                   message_id=-uid, plain=f"请告诉我小橘{uid}叫什么名字？", settle=True))
            self.assertTrue(status.get("delivery_pending"), status)
        server.online = True
        self.start("kovi-bot")
        self.expect(lambda: read(self.health, "/healthz")[0] == 200, "bridge not ready")
        self.expect(lambda: len(server.sent) >= 4, "a slow receipt blocked other rooms", 7)

        def rows():
            return {r["room_id"]: r["status"] for r in self.api("outbox")["items"]}

        # 正常满载期间再跨一次真实的轮询周期。即使没有 SSE，也不能超领。
        time.sleep(2.2)
        self.assertEqual(len(server.sent), 4, "over-claimed while all slots were busy")
        self.assertCountEqual(rows().values(), ["submitted"] * 4 + ["planned"] * 2)
        server.hold_replies[513].set()
        self.expect(lambda: len(server.sent) == 6 and list(rows().values()).count("confirmed") == 3,
                    "available slot did not drain independent rooms", 5)
        self.assertEqual(rows()["qq:private:510"], "submitted")
        for event in server.hold_replies.values():
            event.set()
        self.expect(lambda: list(rows().values()).count("confirmed") == 6, "missing receipts", 7)
        self.assertCountEqual([p["params"]["user_id"] for p in server.sent], range(510, 516))

    def test_real_bridge_offline_receipt_conflict_and_dedup(self):
        server = self.platform()
        api = self.api

        def status():
            return json.loads(read(self.health, "/healthz")[1])

        def state_for(reminder):
            return next((row for row in api("outbox")["items"] if row["reminder_id"] == reminder["id"]), {})

        self.start("yunxi-agent", "jarvis", "--bind", f"{HOST}:{self.brain}", "--state-dir",
                   "state", "--config-dir", ".", "--poll-secs", "3600")
        bridge = self.start("kovi-bot")
        self.assertTrue(server.connected.wait(12), self.logs())
        self.assertTrue(server.login_seen.wait(10), self.logs())
        self.expect(lambda: status()["downlink"], "bridge disconnected", 60)
        self.assertFalse(status()["onebot_online"])
        self.assertTrue(self.ready(False), "offline OneBot reported ready")
        title = "  保留 **原文** 🌸  "
        first = api("reminders", dict(title=title, due_at_ms=1))
        self.expect(lambda: state_for(first).get("status") == "planned", "offline reminder not retained", 8)
        self.assertFalse(server.sent, "claimed while offline")
        self.assertFalse(api("reminders")[0]["fired"])
        server.online = True
        self.expect(lambda: read(self.health, "/healthz")[0] == 200, "missing QQ readiness", 12)
        self.assertEqual(status()["mode"], "qq")
        self.expect(lambda: state_for(first).get("status") == "confirmed", "missing confirmed receipt", 12)
        self.assertEqual(state_for(first)["platform_message_id"], 7001)
        self.assertTrue(api("reminders")[0]["fired"])
        self.assertEqual(server.sent[0]["action"], "send_private_msg")
        self.assertEqual(server.sent[0]["params"]["user_id"], 492)
        self.assertEqual(server.sent[0]["params"]["message"], [dict(type="text", data=dict(text=title))])

        second = api("reminders", dict(title="冲突回执", due_at_ms=2))
        self.expect(lambda: state_for(second).get("status") == "unknown", "conflicting receipt not quarantined", 12)
        self.assertFalse(next(r for r in api("reminders") if r["id"] == second["id"])["fired"])
        self.assertEqual(state_for(second)["attempt"], 1)
        text = "bluebird 你喜欢这个名字吗？"
        for _ in range(2):
            server.private(text, 718)
        self.expect(lambda: any(r["room_id"] == "qq:private:404" and r["status"] == "confirmed"
                                for r in api("outbox")["items"]), "no private reply", 30)
        server.private(text, 718)
        server.online = False
        self.expect(lambda: self.ready(False), "login loss kept QQ ready", 10)
        self.assertEqual([req["params"]["user_id"] for req in server.sent], [492, 492, 404])
        self.assertEqual(state_for(second)["status"], "unknown")
        self.assertIsNone(bridge.poll(), self.logs())

    @contextlib.contextmanager
    def capture_qq_ingress(self, qq, on_receive=None):
        listening = threading.Event()
        calls = []

        class Receiver(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                listening.set()
                self.send_error(503)

            def do_POST(self):
                if (self.path != "/api/jarvis/adapters/onebot/webhook"
                        or self.headers.get("Authorization") != f"Bearer {TOKEN}"):
                    self.send_error(403)
                    return
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                calls.append(body)
                if on_receive:
                    on_receive(body)
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"{}")

        with ThreadingHTTPServer((HOST, self.brain), Receiver) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                self.start("kovi-bot")
                self.assertTrue(qq.connected.wait(12), self.logs())
                self.assertTrue(listening.wait(6), self.logs())
                yield calls
            finally:
                server.shutdown()

    def test_qq_skips_contentless_segments_but_keeps_text_images_and_mentions(self):
        # 直接核对 webhook 收到了什么，防止只消除 400 日志，或把原始 CQ 码当成正文。
        qq = self.platform()
        group = dict(message_type="group", sub_type="normal", group_id=717)
        face = dict(type="face", data={"id": "14"})
        mention = dict(type="at", data={"qq": "905"})
        reply = dict(type="reply", data={"id": "31"})
        image = dict(type="image", data={"file": "picture.jpg"})
        text = dict(type="text", data={"text": " 收到了😊 "})
        with self.capture_qq_ingress(qq) as calls:
            qq.message("[CQ:face,id=14]", 831, 404, segments=[face], **group)
            qq.message(" ", 832, 404, segments=[reply, mention, dict(type="text", data={"text": "　"})], **group)
            qq.message("[CQ:face,id=14]", 833, 404, segments=[face])
            qq.message("[CQ:image,file=picture.jpg]", 834, 404, segments=[image], **group)
            qq.message("", 835, 404, segments=[mention, face, text], **group)
            qq.message("", 836, 404, segments=[face, image])
            qq.private("接下来呢", 837)
            expected = {834, 835, 836, 837}
            self.expect(lambda: expected.issubset(c["message_id"] for c in calls),
                        "missing image or text after empty segments", 6)
        self.assertCountEqual([c["message_id"] for c in calls], expected)
        by_id = {c["message_id"]: c for c in calls}
        self.assertEqual(by_id[834]["message"], [image])
        self.assertEqual(by_id[834]["plain"], "")
        self.assertEqual(by_id[835]["plain"], "收到了😊")
        self.assertTrue(by_id[835]["mentioned_self"])
        self.assertEqual(by_id[835]["message"], [mention, face, text])
        self.assertEqual(by_id[836]["message"], [face, image])
        self.assertEqual(by_id[837]["plain"], "接下来呢")
        self.assertEqual(qq.friend_queries, 2, "empty event triggered a friend lookup")

    def test_private_recall_follows_original_ingress_and_drops_unrelated_notice_fields(self):
        from onebot_fixture import send_json
        qq = self.platform()
        received, release = threading.Event(), threading.Event()

        def hold_original(body):
            if body.get("message_id") == -71 and body.get("message_type") == "private":
                received.set()
                release.wait(8)

        with self.capture_qq_ingress(qq, hold_original) as calls:
            try:
                qq.private("蓝色方块", -71)
                self.assertTrue(received.wait(5), self.logs())
                notice = dict(post_type="notice", notice_type="friend_recall",
                              user_id=404, self_id=905, message_id=-71)
                send_json(qq.pending, dict(notice, time=int(time.time()), notice_type="group_recall",
                                           group_id=13))
                send_json(qq.pending, dict(notice, time=int(time.time()), comment="unrelated"))
                time.sleep(.15)
                qq.private("接下来呢", -72)
                self.assertEqual(len(calls), 1, "recall bypassed an in-flight message")
                release.set()
                self.expect(lambda: len(calls) >= 3, "recall or next message missing", 6)
                self.assertEqual([c["message_id"] for c in calls], [-71, -71, -72])
                self.assertEqual(calls[1], notice)
            finally:
                release.set()

    def test_unrelated_probe_cannot_grant_readiness(self):
        # 模拟只有 SSE 连接、HTTP 回执正确却没有收到自身 nonce 的故障。
        sent, finish = threading.Event(), threading.Event()
        pending = []
        echoes = []
        self.addCleanup(finish.set)

        class Fake(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                if self.headers.get("Authorization") != f"Bearer {TOKEN}":
                    self.send_error(401)
                    return
                pending.append(self.wfile)
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                finish.wait(20)

            def do_POST(self):
                body = self.rfile.read(int(self.headers["Content-Length"]))
                if self.path != "/api/jarvis/bridge/probe":
                    self.send_error(403)
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(body)
                data = dict(kind="bridge_probe", signal_kind="bad", room_id="")
                echoes.append(json.loads(body)["nonce"])
                pending[0].write(f"data: {json.dumps(data)}\n\n".encode())
                sent.set()

        with ThreadingHTTPServer((HOST, self.brain), Fake) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                self.start("kovi-bot", "--headless")
                self.assertTrue(sent.wait(10), self.logs())
                self.expect(lambda: json.loads(read(self.health, "/healthz")[1])["compatible"],
                            "missing handshake", 4)
                for _ in range(6):
                    time.sleep(.1)
                    self.assertTrue(self.ready(False), "unrelated nonce reported ready")
                data = dict(kind="bridge_probe", signal_kind=echoes[0], room_id="")
                pending[0].write(f"data: {json.dumps(data)}\n\n".encode())
                self.expect(lambda: self.ready(True), "same stream did not accept the correct nonce", 3)
            finally:
                finish.set()
                server.shutdown()


if __name__ == "__main__":
    unittest.main(verbosity=2)
