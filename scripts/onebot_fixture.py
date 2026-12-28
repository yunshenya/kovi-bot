"""仅供进程回归使用的回环 OneBot 11 替身，支持 Kovi 的 /api 与 /event 两条连接。"""
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
import time


def send_json(stream, body):
    data = json.dumps(body, ensure_ascii=False).encode()
    if len(data) > 65535:
        raise ValueError("unexpected fixture payload")
    header = bytes([len(data)]) if len(data) < 126 else b"\x7e" + len(data).to_bytes(2, "big")
    stream.write(b"\x81" + header + data)


def read_json(stream):
    head = stream.read(2)
    if not head or head[0] == 0x88:
        return None
    if head[0] != 0x81 or not head[1] & 128:
        raise ValueError("expected one masked text frame")
    n = head[1] & 127
    if n == 126:
        n = int.from_bytes(stream.read(2), "big")
    elif n == 127:
        raise ValueError("oversized fixture frame")
    mask = stream.read(4)
    return json.loads(bytes(value ^ mask[i % 4] for i, value in enumerate(stream.read(n))))


class OneBot(ThreadingHTTPServer):
    def __init__(self, token):
        super().__init__(("127.0.0.1", 0), Handler)
        self.token = token
        self.sent = []
        self.hold_replies = {}
        self.friend_retcode = 0
        self.friend_queries = 0
        self.online = False
        self.pending = None
        self.connected = threading.Event()
        self.login_seen = threading.Event()
        self.stopping = threading.Event()

    def private(self, text, mid):
        self.message(text, mid, 404)

    def message(self, text, mid, uid, *, message_type="private", sub_type="friend", segments=None, **fields):
        if segments is None:
            segments = [{"type": "text", "data": {"text": text}}]
        event = dict(time=int(time.time()), post_type="message", message_type=message_type,
                     self_id=905, message_id=mid, user_id=uid, sub_type=sub_type, font=0,
                     raw_message=text, sender=dict(user_id=uid, nickname="测试"),
                     message=segments, **fields)
        send_json(self.pending, event)

    def reply(self, req):
        action = req["action"]
        retcode = 0
        if action == "get_status":
            data = dict(online=self.online, good=True)
        elif action == "get_login_info":
            data = dict(user_id=905, nickname="测试机器人")
            self.login_seen.set()
        elif action == "get_friend_list":
            # NapCat 的好友列表也可能包含机器人自己。
            data = [dict(user_id=404), dict(user_id=406), dict(user_id=905)]
            retcode = self.friend_retcode
            self.friend_queries += 1
        elif action.startswith("send_"):
            self.sent.append(req)
            data = dict(message_id=7000 + len(self.sent))
            if "冲突回执" in json.dumps(req, ensure_ascii=False):
                retcode = 1
        else:
            data = {}
        return dict(status="ok", retcode=retcode, data=data, echo=req["echo"])


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path not in ("/event", "/api") or self.headers.get("Authorization") != f"Bearer {self.server.token}":
            self.send_error(401)
            return
        key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
        self.end_headers()
        self.close_connection = True
        if self.path == "/event":
            self.server.pending = self.wfile
            self.server.connected.set()
            self.server.stopping.wait(timeout=150)
        else:
            # 单独扣住指定收件人的回执。其它帧和平台探活仍在同一连接处理。
            write_lock = threading.Lock()

            def respond(reply, release=None):
                if release and not release.wait(20):
                    return
                with write_lock:
                    if not self.server.stopping.is_set():
                        send_json(self.wfile, reply)

            try:
                while request := read_json(self.rfile):
                    reply = self.server.reply(request)
                    uid = request.get("params", {}).get("user_id")
                    hold = self.server.hold_replies.get(uid)
                    if hold and request["action"] == "send_private_msg" and not hold.is_set():
                        threading.Thread(target=respond, args=(reply, hold), daemon=True).start()
                    else:
                        respond(reply)
            except ConnectionError:
                return
