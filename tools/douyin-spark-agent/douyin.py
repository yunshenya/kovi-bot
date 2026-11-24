"""抖音网页版的浏览器适配层。

这一层是全项目唯一**依赖抖音页面结构**的地方：登录态、找会话、读火花天数、
输入并发送。页面改版时只需要改这里，`agent.py` 的 HTTP 契约不用动。

诚实声明：仓库里没有可验证的抖音账号，所以下面的选择器是按网页版私信的
常见结构写的，并且每个动作都带多个候选。第一次在你自己的账号上跑，建议
先 `python agent.py probe 好友名` 看它到底找到了什么、`--dry-run` 看它准备
输入什么，确认无误再真的发送。
"""

from __future__ import annotations

import base64
import json
import os
import random
import re
import time
from pathlib import Path
from typing import Any

# 会话搜索框。按优先级尝试；抖音改版时通常只需要在这里补一条。
SEARCH_INPUTS = (
    "input[placeholder*='搜索']",
    "input[type='search']",
    "[data-e2e='search-input'] input",
    ".search-input input",
)

# 搜索结果 / 会话列表里的一项。
CHAT_ITEMS = (
    "[data-e2e='conversation-item']",
    "[data-e2e='chat-item']",
    ".conversation-item",
    ".chat-item",
)

# 聊天输入框。
# 只由零宽字符组成的“空输入框”：Slate 的占位实现。
ZERO_WIDTH = "\u200b\u200c\u200d\ufeff"
# 发送按钮：新私信页是 msg-input 里的红色圆形按钮（svg.e2e-send-msg-btn）。
SEND_BUTTONS = (
    ".e2e-send-msg-btn",
    "[class*=publishBtn]",
    "button[class*=send]",
)

CHAT_INPUTS = (
    "div[data-e2e='msg-input'] [contenteditable='true']",
    "div.zone-container[contenteditable='true']",
    "div[data-e2e='chat-input']",
    "[contenteditable='true']",
    "textarea[placeholder]",
)

# 会话标题区（读火花天数用）。取不到就退化成整页文本里找。
CHAT_HEADER = (
    "[data-e2e='chat-header']",
    ".chat-header",
    ".conversation-header",
)

SPARK_DAYS = re.compile(r"(\d+)\s*天")
CHAT_URL = "https://www.douyin.com/chat"

# 登录墙：URL 落到登录/通行证页，或者页面上出现这些文案。
LOGIN_URL_HINTS = ("login", "passport")
LOGIN_TEXT_HINTS = ("扫码登录", "验证码登录", "手机号登录", "登录后查看", "请先登录")

# 伪装成 macOS 浏览器时的固定值，来源是 Mac 上实测的指纹。
# 实验结论：只改 UA/平台/核心数/内存/语言/WebGL 过不了抖音的设备检查——
# 服务器上扫码后仍然卡在「需在手机上进行确认」。保留它是为了下次排查时
# 能一键复现这组对照，不要指望它替代交互式验证（见 docs 第 9 节）。
MAC_PROFILE = {
    "user_agent": (
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 "
        "(KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36"
    ),
    "init_script": r"""
Object.defineProperty(navigator, 'platform', {get: () => 'MacIntel'});
Object.defineProperty(navigator, 'hardwareConcurrency', {get: () => 10});
Object.defineProperty(navigator, 'deviceMemory', {get: () => 16});
Object.defineProperty(navigator, 'languages', {get: () => ['zh-CN', 'zh']});
Object.defineProperty(navigator, 'userAgentData', {get: () => ({
  brands: [
    {brand: 'Google Chrome', version: '148'},
    {brand: 'Chromium', version: '148'},
    {brand: 'Not?A_Brand', version: '24'}
  ],
  mobile: false,
  platform: 'macOS'
})});
(() => {
  const patch = (proto) => {
    if (!proto) return;
    const original = proto.getParameter;
    proto.getParameter = function (name) {
      if (name === 37445) return 'Google Inc. (Apple)';
      if (name === 37446) {
        return 'ANGLE (Apple, ANGLE Metal Renderer: Apple M2 Pro, Unspecified Version)';
      }
      return original.call(this, name);
    };
  };
  patch(window.WebGLRenderingContext && WebGLRenderingContext.prototype);
  patch(window.WebGL2RenderingContext && WebGL2RenderingContext.prototype);
})();
""",
}

# 登录完成判据：抖音扫码并在手机上确认后才会下发这几个 cookie 之一。
LOGIN_COOKIE_HINTS = ("sessionid", "sid_guard", "uid_tt")
# 二维码元素。取不到就退回整页截图（用户也能扫）。
# 登录面板。抖音首页默认不弹；点「登录」之后整块面板出现，二维码在里面。
# 直接截这块面板，比猜二维码元素稳：面板里的二维码可能是 svg、背景图或
# 动态渲染的，换一种实现就换一个选择器。
LOGIN_MODAL_SELECTORS = (
    "[class*=douyin_login]",
    "[class*=login-panel]",
    "[class*=loginPanel]",
)

LOGIN_QR_SELECTORS = (
    "img[src*='qrcode']",
    "[class*='qrcode'] img",
    "[class*='qrcode']",
    "canvas",
)
# 一张二维码给多久。抖音自己的码大约 1 分钟刷新一次；这里管的是**登录会话**
# （浏览器 context）保留多久，页面里的码会自己刷新，扫窗口里当前那张就行。
LOGIN_TTL_SECONDS = float(os.environ.get("DOUYIN_SPARK_LOGIN_TTL_SECONDS", "120"))
# 等二维码加载出来最多多久。走代理时页面会明显变慢，可以用环境变量调大。
QR_WAIT_SECONDS = float(os.environ.get("DOUYIN_SPARK_QR_WAIT_SECONDS", "25"))


def detect_login_stage(text: str) -> str:
    """把登录页文案归类：到了身份验证页 / 验证失败 / 还没到。

    抖音扫码后对陌生环境会插一页「身份验证」（刷脸/收短信码/发短信）。
    这一步必须人点，但脚本可以替人点「接收短信验证码」并把码填回去。
    """
    if any(hint in text for hint in ("验证码错误", "验证失败", "校验失败", "操作过于频繁")):
        return "failed"
    if "身份验证" in text and ("接收短信验证码" in text or "手机刷脸验证" in text):
        return "verification"
    return "waiting"


def strip_zero_width(text: str) -> str:
    """去掉 Slate 编辑器里的零宽占位符，再判断是不是真的空。"""
    for char in ZERO_WIDTH:
        text = text.replace(char, "")
    return text.strip()


def parse_friend_item(text: str) -> tuple[str, str]:
    """从会话条目文案里取「名字 + 火花进度」。

    抖音私信列表一条大概长这样：
        未定格的回忆
        点亮中 1/3
        10:29
        [比心][比心][比心]
    """
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    if not lines:
        return "", ""
    name = lines[0]
    spark = ""
    for line in lines[1:]:
        match = re.search(r"(点亮中\s*\d+/\d+|已点亮|火花[^\s]*)", line)
        if match:
            spark = match.group(1)
            break
    return name, spark


def detect_login_wall(
    url: str,
    has_search_box: bool,
    visible_texts: list[str],
) -> bool:
    """页面是不是登录墙。

    纯函数，方便测：URL 命中登录/通行证页直接判定；否则只有在**找不到搜索框**
    时才看文案——正常聊天页的侧边栏也可能出现「登录」二字，有搜索框就说明
    已经进来了。
    """
    lowered = (url or "").lower()
    if any(hint in lowered for hint in LOGIN_URL_HINTS):
        return True
    if has_search_box:
        return False
    return any(
        hint in text for text in visible_texts for hint in LOGIN_TEXT_HINTS
    )


class LoginRequired(RuntimeError):
    """登录态缺失或失效。调用方应当让主人重新扫码，而不是重试。"""


class ChatNotFound(RuntimeError):
    """在会话列表/搜索结果里找不到这个人。"""


class DouyinBrowser:
    """一个进程内复用的浏览器实例。

    Playwright 的启动是秒级的，而 HTTP 请求可能一分钟才来一次；所以实例
    懒启动，并在两次请求之间保持存活。所有页面操作串行（`agent.py` 用一把
    锁保证），不做并发标签页。
    """

    name = "chromium"

    def __init__(
        self,
        state_file: Path,
        headless: bool = True,
        pacing_seconds: tuple[float, float] = (2.0, 5.0),
        profile: str = "",
        proxy: str = "",
    ) -> None:
        self.state_file = state_file
        self.headless = headless
        self.pacing_seconds = pacing_seconds
        # `mac`：把 Linux 服务器伪装成 macOS 浏览器（UA/平台/核心数/内存/
        # 语言/WebGL），用于验证抖音的设备风控到底看哪些字段。
        self.profile = profile
        # 实验用：`socks5://127.0.0.1:11080` 之类，强制浏览器从指定出口走。
        self.proxy = proxy
        self._playwright = None
        self._browser = None
        self._context = None
        self._page = None
        self._logins: dict[str, dict[str, Any]] = {}

    # ── 生命周期 ────────────────────────────────────────────────────────

    def logged_in(self) -> bool:
        if self.state_file.exists():
            return True
        # 扫码确认后的 cookie 落在登录 context 里。轮询没接上时（比如工具路径
        # 发完码就结束了），任何一次状态查询都顺手把结果收下来，否则登录态
        # 只活在内存里，state.json 永远不出现。
        return self.harvest_pending_login()

    def harvest_pending_login(self) -> bool:
        for session_id, session in list(self._logins.items()):
            if not self._session_has_login(session):
                continue
            self._persist_login(session)
            self._close_login(session_id)
            self._reset_page()
            return True
        return False

    def _session_has_login(self, session) -> bool:
        try:
            cookies = session["context"].cookies()
        except Exception:  # noqa: BLE001 - context 已关闭就当没登录
            return False
        return any(
            any(hint in cookie.get("name", "").lower() for hint in LOGIN_COOKIE_HINTS)
            and cookie.get("value")
            for cookie in cookies
        )

    def _persist_login(self, session) -> None:
        session["context"].storage_state(path=str(self.state_file))
        try:
            os.chmod(self.state_file, 0o600)
        except OSError:
            pass

    def _reset_page(self) -> None:
        """丢掉用旧登录态建的主 context，下次请求用新 state 重开。"""
        if self._context is not None:
            try:
                self._context.close()
            except Exception:  # noqa: BLE001 - 关不掉也不影响结论
                pass
        self._context = None
        self._page = None

    def close(self) -> None:
        for session_id in list(self._logins):
            self._close_login(session_id)
        for close in (
            lambda: self._context and self._context.close(),
            lambda: self._browser and self._browser.close(),
            lambda: self._playwright and self._playwright.stop(),
        ):
            try:
                close()
            except Exception:  # noqa: BLE001 - 关闭失败不该掩盖主流程
                pass
        self._page = self._context = self._browser = self._playwright = None

    def _ensure_browser(self) -> None:
        if self._browser is not None:
            return
        from playwright.sync_api import sync_playwright

        self._playwright = sync_playwright().start()
        launch_options = {}
        if self.proxy:
            launch_options["proxy"] = {"server": self.proxy}
        self._browser = self._playwright.chromium.launch(
            headless=self.headless,
            **launch_options,
            args=(
                # 抖音对无头浏览器的判定很直接：无头直接给「验证码中间页」。
                # 有头 + Xvfb 才拿得到真正的首页和登录面板。
                "--disable-blink-features=AutomationControlled",
                "--no-sandbox",
                "--disable-dev-shm-usage",
            ),
        )

    def _new_context(self, storage_state: str | None):
        options = {
            "storage_state": storage_state,
            "locale": "zh-CN",
            "timezone_id": "Asia/Shanghai",
            "viewport": {"width": 1280, "height": 860},
        }
        init_script = "Object.defineProperty(navigator, 'webdriver', {get: () => undefined})"
        if self.profile == "mac":
            options["user_agent"] = MAC_PROFILE["user_agent"]
            options["extra_http_headers"] = {"Accept-Language": "zh-CN,zh;q=0.9"}
            init_script += MAC_PROFILE["init_script"]
        context = self._browser.new_context(**options)
        # Playwright 默认 navigator.webdriver = true，抖音会拿它做判定。
        context.add_init_script(init_script)
        return context

    def list_friends(self) -> dict[str, Any]:
        """读私信列表：名字 + 火花进度。只读，不发消息。"""
        page = self._ensure_page()
        friends: list[dict[str, str]] = []
        seen: set[str] = set()
        for selector in (
            "[class*=conversation]",
            "[class*=chat-item]",
            "[class*=session]",
        ):
            locator = page.locator(selector)
            count = locator.count()
            if count == 0:
                continue
            for index in range(min(count, 80)):
                try:
                    text = locator.nth(index).inner_text(timeout=1_000).strip()
                except Exception:  # noqa: BLE001 - 列表滚动时节点可能消失
                    continue
                name, spark = parse_friend_item(text)
                if not name or name in seen:
                    continue
                seen.add(name)
                friends.append({"name": name, "spark": spark})
            if friends:
                break
        return {"friends": friends}

    def _ensure_page(self):
        if self._page is not None:
            return self._page
        if not self.state_file.exists():
            raise LoginRequired(
                f"没有登录态：先在能开窗口的机器上运行 `python agent.py login` 生成 {self.state_file}"
            )
        self._ensure_browser()
        self._context = self._new_context(str(self.state_file))
        self._context.set_default_timeout(15_000)
        self._page = self._context.new_page()
        self._page.goto(CHAT_URL, wait_until="domcontentloaded")
        # 先判登录墙，再关弹窗：关弹窗可能把扫码框一起关掉，反而看不见了。
        self._assert_not_login_wall(5_000)
        self._dismiss_popups()
        return self._page

    def _dismiss_popups(self) -> None:
        """关掉「打开 App」「升级提示」这类挡视线的东西，失败也无所谓。"""
        for label in ("以后再说", "暂不", "关闭", "知道了", "取消"):
            try:
                self._page.get_by_text(label, exact=True).first.click(timeout=1_500)
            except Exception:  # noqa: BLE001 - 弹窗不是每次都有
                continue

    # ── 登录态 ──────────────────────────────────────────────────────────

    def _wait_for(self, selectors: tuple[str, ...], timeout_ms: int):
        """在 `timeout_ms` 内轮询，等某个选择器真的可见。"""
        deadline = time.monotonic() + timeout_ms / 1000
        while time.monotonic() < deadline:
            found = self._first(selectors)
            if found is not None:
                return found
            self._page.wait_for_timeout(250)
        return None

    def _visible_login_texts(self) -> list[str]:
        texts = []
        for hint in LOGIN_TEXT_HINTS:
            try:
                locator = self._page.get_by_text(hint, exact=False).first
                if locator.count() > 0 and locator.is_visible():
                    texts.append(hint)
            except Exception:  # noqa: BLE001 - 元素在检查途中消失
                continue
        return texts

    def _assert_not_login_wall(self, wait_ms: int) -> None:
        """确认页面已经进了聊天页；登录墙就抛 `LoginRequired`。

        `wait_ms > 0` 用于冷启动（首帧可能还没渲染完，先给搜索框一点时间）；
        已打开的页面传 0，只做一次快速检查。判据见 [`detect_login_wall`]。

        命中时把浏览器整个关掉：下次调用会重新载入 `state.json`，主人补好
        登录态之后不用重启进程。
        """
        box = (
            self._wait_for(SEARCH_INPUTS, wait_ms)
            if wait_ms > 0
            else self._first(SEARCH_INPUTS)
        )
        if box is not None:
            return
        if detect_login_wall(self._page.url, False, self._visible_login_texts()):
            self.close()
            raise LoginRequired(
                "登录态已失效：state.json 过期了，需要重新运行 `python agent.py login` 扫码"
            )

    def _require_login(self) -> None:
        if self._page is None:
            # 冷启动：_ensure_page 内部已经做过带等待的登录墙检查。
            self._ensure_page()
            return
        self._assert_not_login_wall(0)

    def start_login(self) -> dict[str, Any]:
        """开一个不带登录态的 context，截一张二维码给调用方。

        调用方（机器人）负责把图片发给主人；这边只管把码截下来并保留现场，
        等 `poll_login` 确认。
        """
        import base64
        import uuid

        self._ensure_browser()
        # 新码就是最新意图：旧会话的页面全部关掉，既省资源也避免二维码
        # 因为多个页面抢渲染而迟迟加载不出来。
        self._close_all_logins()
        context = self._new_context(None)
        page = context.new_page()
        page.set_default_timeout(15_000)
        page.goto("https://www.douyin.com/", wait_until="domcontentloaded")
        self._open_login_modal(page)
        image = self._capture_qr(page)
        session_id = uuid.uuid4().hex
        self._logins[session_id] = {
            "context": context,
            "page": page,
            "started": time.monotonic(),
            "polls": 0,
            "cookies": [],
        }
        return {
            "session_id": session_id,
            "qr_base64": base64.b64encode(image).decode("ascii"),
            "expires_in_seconds": LOGIN_TTL_SECONDS,
        }

    def poll_login(self, session_id: str) -> dict[str, Any]:
        session = self._logins.get(session_id)
        if session is None:
            return {"status": "expired"}
        session["polls"] = session.get("polls", 0) + 1
        if session["polls"] == 1:
            print(f"[login] 开始轮询 {session_id[:8]}", flush=True)
        if time.monotonic() - session["started"] > LOGIN_TTL_SECONDS:
            print(f"[login] {session_id[:8]} 过期", flush=True)
            self._close_login(session_id)
            return {"status": "expired"}
        names = sorted(
            {cookie.get("name", "") for cookie in self._cookie_list(session) if cookie.get("name")}
        )
        if names != session.get("cookies"):
            session["cookies"] = names
            print(f"[login] {session_id[:8]} cookies={names}", flush=True)
        modal = self._login_modal_text(session)
        if modal != session.get("modal"):
            session["modal"] = modal
            print(f"[login] {session_id[:8]} 面板={modal!r}", flush=True)
        if self._session_has_login(session):
            print(f"[login] {session_id[:8]} 确认登录，写入 state.json", flush=True)
            self._persist_login(session)
            self._close_login(session_id)
            # 主 context 还是旧的未登录状态：关掉它，下次请求会用新 state 重开。
            self._reset_page()
            return {"status": "confirmed"}
        stage = detect_login_stage(self._login_page_text(session))
        if stage == "failed":
            print(f"[login] {session_id[:8]} 验证失败", flush=True)
            return {"status": "failed"}
        if stage == "verification" and not session.get("sms_clicked"):
            page = session.get("page")
            locator = (
                page.get_by_text("接收短信验证码", exact=False).first
                if page is not None
                else None
            )
            if locator is not None and locator.count() > 0:
                locator.evaluate("e => e.click()")
                session["sms_clicked"] = True
                time.sleep(2)
                match = re.search(r"1\d{2}\*{4,}\d{2}", self._login_page_text(session))
                session["sms_phone"] = match.group(0) if match else ""
                print(
                    f"[login] {session_id[:8]} 已点短信验证 phone={session['sms_phone']}",
                    flush=True,
                )
                return {"status": "sms_sent", "phone": session["sms_phone"]}
        return {"status": "waiting"}

    def _login_page_text(self, session) -> str:
        page = session.get("page")
        if page is None:
            return ""
        try:
            return page.locator("body").inner_text(timeout=2_000)
        except Exception:  # noqa: BLE001 - 页面可能已经关了
            return ""

    def _cookie_list(self, session) -> list[dict]:
        try:
            return session["context"].cookies()
        except Exception:  # noqa: BLE001 - context 已关闭
            return []

    def _session_page(self, session_id: str):
        session = self._logins.get(session_id)
        if session is None:
            raise RuntimeError("登录会话已过期")
        page = session.get("page")
        if page is None:
            raise RuntimeError("登录会话没有页面")
        return page

    def screenshot_login(self, session_id: str) -> bytes:
        """截当前登录页面：Xvfb 里看不见的验证界面，用它给人看。"""
        return self._session_page(session_id).screenshot()

    def click_login(self, session_id: str, text: str, exact: bool = False) -> dict[str, Any]:
        page = self._session_page(session_id)
        locator = page.get_by_text(text, exact=exact).first
        if locator.count() == 0:
            raise RuntimeError(f"页面上没有「{text}」")
        label = (locator.inner_text() or "").strip()[:40]
        # 用 JS click：页面上可能有透明层拦截 pointer events，普通 click 会超时。
        locator.evaluate("e => e.click()")
        return {"clicked": label}

    def _fill_visible_input(self, page, text: str) -> None:
        for selector in (
            "input[placeholder*=验证码]",
            "input[placeholder*=手机]",
            "input[type=tel]",
            "input:visible",
        ):
            locator = page.locator(selector).first
            if locator.count() > 0 and locator.is_visible():
                locator.evaluate(
                    """(el, value) => {
                      const setter = Object.getOwnPropertyDescriptor(
                        HTMLInputElement.prototype, 'value'
                      ).set;
                      setter.call(el, value);
                      el.dispatchEvent(new Event('input', {bubbles: true}));
                      el.dispatchEvent(new Event('change', {bubbles: true}));
                      el.dispatchEvent(new Event('blur', {bubbles: true}));
                    }""",
                    text,
                )
                return
        raise RuntimeError("页面上没有可见输入框")

    def fill_login(self, session_id: str, text: str) -> dict[str, Any]:
        """用原生 setter 写受控输入框。

        `fill()` 直接改 DOM value，React 的值追踪器会认为"没变"而不触发
        onChange，渲染回 placeholder；必须走 proto 上的原生 setter，再派发
        input/change，React 才会把状态更新。
        """
        self._fill_visible_input(self._session_page(session_id), text)
        return {"filled": len(text)}

    def submit_login_code(self, session_id: str, code: str) -> dict[str, Any]:
        """填验证码并点「验证」：扫码后的身份验证页就这一步。"""
        page = self._session_page(session_id)
        self._fill_visible_input(page, code)
        button = page.get_by_text("验证", exact=True).first
        if button.count() == 0:
            raise RuntimeError("页面上没有「验证」按钮")
        button.evaluate("e => e.click()")
        return {"submitted": True}

    def type_login(self, session_id: str, text: str) -> dict[str, Any]:
        page = self._session_page(session_id)
        for selector in (
            "input[placeholder*=验证码]",
            "input[placeholder*=短信]",
            "input[type=tel]",
            "input:visible",
        ):
            locator = page.locator(selector).first
            if locator.count() > 0 and locator.is_visible():
                # 这套验证码框只认真实鼠标点击：focus() 之后键盘输入进不去。
                # 用 page.mouse 点输入框中心（绕开 Playwright 的命中目标检查），
                # 再发真实键盘事件。
                box = locator.bounding_box()
                if box is not None:
                    page.mouse.click(
                        box["x"] + box["width"] / 2, box["y"] + box["height"] / 2
                    )
                else:
                    locator.focus()
                page.keyboard.type(text, delay=60)
                return {"typed": len(text)}
        raise RuntimeError("页面上没有可见输入框")

    def _login_modal_text(self, session) -> str:
        page = session.get("page")
        if page is None:
            return ""
        try:
            text = page.evaluate(
                """() => {
                  const m = document.querySelector('[class*=douyin_login]');
                  return m ? (m.innerText || '').slice(0, 120) : '';
                }"""
            )
        except Exception:  # noqa: BLE001 - 页面正在重渲染
            return ""
        return (text or "").strip()

    def peek_logins(self) -> list[dict[str, Any]]:
        """调试用：看看每个登录会话里现在有哪些 cookie、页面停在哪。"""
        now = time.monotonic()
        rows = []
        for session_id, session in self._logins.items():
            names = sorted(
                {cookie.get("name", "") for cookie in self._cookie_list(session) if cookie.get("name")}
            )
            page = session.get("page")
            rows.append(
                {
                    "session_id": session_id,
                    "age_seconds": round(now - session.get("started", now), 1),
                    "polls": session.get("polls", 0),
                    "cookies": names,
                    "logged_in": self._session_has_login(session),
                    "url": page.url if page is not None else "",
                    "modal": self._login_modal_text(session),
                }
            )
        return rows

    def _login_entry(self, page):
        """页头的「登录」入口。

        **必须精确匹配**：`text=登录` 是子串匹配，会先命中「登录后免费畅享」
        这类文案，点上去毫无反应——线上就是这样连续失败了几轮。
        """
        for locator in (
            page.get_by_text("登录", exact=True),
            page.locator("[data-e2e='login-button']"),
            page.get_by_role("button", name="登录", exact=True),
        ):
            try:
                first = locator.first
                if first.count() > 0 and first.is_visible():
                    return first
            except Exception:  # noqa: BLE001 - 换下一个候选
                continue
        return None

    def _open_login_modal(self, page) -> None:
        """点开「登录」面板。

        三个坑：
        1. `domcontentloaded` 时页头还没渲染，先给页面 3 秒稳定，再等入口可见；
        2. `text=登录` 是子串匹配，会点到「登录后免费畅享」那种文案，必须精确匹配；
        3. 用 JS click 而不是 locator.click：点完之后抖音会起一次导航等待，
           Playwright 的自动等待会卡在那里（实测 5 秒超时，但面板其实已经开了）。
        """
        page.wait_for_timeout(3_000)
        entry = None
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            entry = self._login_entry(page)
            if entry is not None:
                break
            page.wait_for_timeout(400)

        # 点两次的机会：偶尔第一次点在了还没挂好的节点上。
        for _ in range(2):
            if self._login_modal_visible(page):
                break
            if entry is not None:
                try:
                    entry.evaluate("e => e.click()")
                except Exception:  # noqa: BLE001 - 节点被重渲染掉了
                    pass
            page.wait_for_timeout(1_500)

        # 面板出现后二维码还要 8~10 秒才加载（先显示 logo 占位），
        # 这里不再傻等固定时长，交给 `_wait_for_qr_data` 盯着。

    def _login_modal_visible(self, page) -> bool:
        for selector in LOGIN_MODAL_SELECTORS:
            try:
                modal = page.locator(selector).first
                if modal.count() > 0 and modal.is_visible():
                    return True
            except Exception:  # noqa: BLE001 - 面板还没挂上
                continue
        return False

    def _capture_qr(self, page) -> bytes:
        """取二维码：等它真正加载出来，再拿 512×512 的原图。

        坑：面板刚出现时二维码位置只有一个 logo 占位，真实二维码要 8~10 秒
        才以 `data:image/png` 的形式挂进来。之前等 2 秒就截面板，发出去的是
        空白占位图。这里直接读 `img.src` 的 data URL，比截 178px 的显示尺寸清楚。
        """
        data_url = self._wait_for_qr_data(page, timeout_seconds=QR_WAIT_SECONDS)
        if data_url is None:
            # 宁可不发，也不要把占位 logo 当成二维码发出去。
            raise RuntimeError("二维码没加载出来（抖音登录面板只有占位图），稍后再试")
        try:
            return base64.b64decode(data_url.split(",", 1)[1])
        except (IndexError, ValueError) as error:
            raise RuntimeError(f"二维码图片解不开：{error}") from error

    def _wait_for_qr_data(self, page, timeout_seconds: float) -> str | None:
        deadline = time.monotonic() + timeout_seconds
        while time.monotonic() < deadline:
            try:
                data_url = page.evaluate(
                    """() => {
                      const modal = document.querySelector('[class*=douyin_login]');
                      if (!modal) return null;
                      for (const img of modal.querySelectorAll('img')) {
                        const src = img.currentSrc || img.src || '';
                        if (src.startsWith('data:image/')
                            && img.naturalWidth >= 200 && img.clientWidth >= 120) {
                          return src;
                        }
                      }
                      return null;
                    }"""
                )
            except Exception:  # noqa: BLE001 - 页面正在重渲染
                data_url = None
            if data_url:
                return data_url
            page.wait_for_timeout(500)
        return None

    def _expire_logins(self) -> None:
        """清掉超时未扫的登录现场，避免 context 越积越多。"""
        now = time.monotonic()
        for session_id, session in list(self._logins.items()):
            if now - session["started"] > LOGIN_TTL_SECONDS:
                self._close_login(session_id)

    def _close_all_logins(self) -> None:
        for session_id in list(self._logins):
            self._close_login(session_id)

    def _close_login(self, session_id: str) -> None:
        session = self._logins.pop(session_id, None)
        if session is None:
            return
        try:
            session["context"].close()
        except Exception:  # noqa: BLE001 - 关闭失败不影响结论
            pass

    # ── 动作 ────────────────────────────────────────────────────────────

    def status(self, targets: list[str]) -> dict[str, Any]:
        self._require_login()
        out = []
        for target in targets:
            entry: dict[str, Any] = {
                "target": target,
                "found": False,
                "spark_days": None,
                "state": None,
            }
            try:
                self._open_chat(target)
                entry["found"] = True
                entry["spark_days"] = self._read_spark_days()
                entry["state"] = self._read_state_text()
            except ChatNotFound:
                entry["state"] = "没找到会话"
            except Exception as error:  # noqa: BLE001 - 单个目标失败不该中断整轮
                entry["state"] = f"读取失败：{error}"
            out.append(entry)
            time.sleep(random.uniform(0.8, 1.6))
        return {"logged_in": True, "browser": self.name, "targets": out}

    def send(
        self,
        messages: list[dict[str, str]],
        dry_run: bool = False,
    ) -> dict[str, Any]:
        self._require_login()
        results = []
        last_text = None
        for index, message in enumerate(messages):
            target = message["target"]
            text = message["text"]
            last_text = text
            result: dict[str, Any] = {
                "target": target,
                "ok": False,
                "skipped": False,
                "error": None,
                "spark_days": None,
            }
            try:
                self._open_chat(target)
                result["spark_days"] = self._read_spark_days()
                self._type_message(text, submit=not dry_run)
                result["ok"] = True
            except ChatNotFound:
                result["error"] = "没找到会话"
            except LoginRequired:
                raise
            except Exception as error:  # noqa: BLE001 - 逐目标报错
                result["error"] = str(error)
            results.append(result)
            if index + 1 < len(messages):
                time.sleep(random.uniform(*self.pacing_seconds))
        return {"text": last_text, "results": results}

    # ── 页面细节 ────────────────────────────────────────────────────────

    def _open_chat(self, target: str) -> None:
        """搜索并打开会话；页面状态旧时重开一次再试。

        2026-11-24 线上：长时间运行的主页面里会话条目还在 DOM，但被判定
        「element is not visible」，普通 click 会一直重试到超时。重开主
        context 后同一条目就正常了；点条目本身也改用 JS click，绕开可见性
        检查，再用 header 校验有没有点错人。
        """
        last_error: Exception | None = None
        for _ in range(2):
            self._ensure_page()
            try:
                # 私信列表本来就把最近会话列出来了，先直接找；找不到再搜。
                # 2026-11-24 线上：先往搜索框里打字反而把列表过滤没了。
                item = self._find_item(target)
                if item is None:
                    box = self._first(SEARCH_INPUTS)
                    if box is None:
                        raise ChatNotFound("页面上没有搜索框（可能没进到私信页，或登录态已失效）")
                    box.click()
                    box.fill("")
                    box.type(target, delay=60)
                    time.sleep(1.5)
                    item = self._find_item(target)
                if item is None:
                    raise ChatNotFound(f"搜索结果里没有 {target}")
                if not item.is_visible():
                    # 主页面跑久了会进入「条目在 DOM 但不可见」的状态；JS click
                    # 点不开聊天面板（实测），只能重开主 context 再来。
                    raise ChatNotFound("会话条目不可见（主页面状态旧）")
                item.click()
                if self._wait_for(CHAT_INPUTS, 8_000) is None:
                    # 点了条目但聊天面板没出来：多半还是旧页面状态，重开再来。
                    raise ChatNotFound("聊天面板没打开（输入框没出现）")
                time.sleep(0.8)
                self._assert_header(target)
                return
            except ChatNotFound as error:
                last_error = error
                self._reset_page()
            except Exception as error:  # noqa: BLE001 - 旧页面元素不可见也重开一次
                last_error = ChatNotFound(f"打开会话失败：{error}")
                self._reset_page()
        raise last_error if last_error is not None else ChatNotFound(f"没找到会话 {target}")

    def _find_item(self, target: str):
        for selector in CHAT_ITEMS:
            locator = self._page.locator(selector).filter(has_text=target)
            if locator.count() > 0:
                return locator.first
        # 退路：按可见文本精确点。
        exact = self._page.get_by_text(target, exact=True)
        if exact.count() > 0:
            return exact.first
        return None

    def _assert_header(self, target: str) -> None:
        """确认右侧打开的确实是这个人，避免发错人。"""
        for selector in CHAT_HEADER:
            header = self._page.locator(selector).first
            if header.count() > 0:
                text = header.inner_text()
                if target not in text:
                    raise ChatNotFound(f"打开的会话不是 {target}（标题：{text.strip()[:40]}）")
                return
        # 没有可靠标题区时，用「页面上还能看到这个名字」做弱校验。
        if self._page.get_by_text(target, exact=False).count() == 0:
            raise ChatNotFound(f"打开会话后页面上看不到 {target}")

    def _header_text(self) -> str:
        for selector in CHAT_HEADER:
            header = self._page.locator(selector).first
            if header.count() > 0:
                return header.inner_text()
        return ""

    def _read_spark_days(self) -> int | None:
        text = self._header_text()
        match = SPARK_DAYS.search(text)
        return int(match.group(1)) if match else None

    def _read_state_text(self) -> str | None:
        text = self._header_text().strip()
        if not text:
            return None
        # 标题里除名字之外的那点信息（「今天已互动」「重燃中」之类）。
        return text.splitlines()[-1].strip()[:40] or None

    def _type_message(self, text: str, submit: bool) -> None:
        box = self._first(CHAT_INPUTS)
        if box is None:
            raise RuntimeError("找不到聊天输入框")
        box.click()
        # 新私信页是 Slate（contenteditable + beforeinput）：keyboard.type 在
        # Xvfb 里不产生 input 事件，写不进去；insert_text 走 Input.insertText。
        self._page.keyboard.insert_text(text)
        time.sleep(0.6)
        if not strip_zero_width(box.inner_text()):
            raise RuntimeError("文字没写进输入框")
        if not submit:
            # dry-run 不能把草稿留在框里，重开主页面把它丢掉。
            self._reset_page()
            return
        button = self._first(SEND_BUTTONS)
        if button is None:
            self._page.keyboard.press("Enter")
        else:
            button.click()
        time.sleep(1.5)
        # 发出去之后输入框应该被清空；没清空就当失败，避免「以为发了」。
        if strip_zero_width(box.inner_text()):
            self._reset_page()
            raise RuntimeError("点了发送但输入框里还有内容，可能没发出去")

    def _first(self, selectors: tuple[str, ...]):
        for selector in selectors:
            locator = self._page.locator(selector).first
            try:
                if locator.count() > 0 and locator.is_visible():
                    return locator
            except Exception:  # noqa: BLE001 - 元素在检查途中消失
                continue
        return None


# 1×1 的合法 PNG：联调时当二维码用，够验证「能不能把图发出去」。
MOCK_QR_PNG_BASE64 = (
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8/5+hHgAHggJ/PzWvWQAAAABJRU5ErkJggg=="
)


class MockBrowser:
    """不开浏览器的替身：给联调、CI 和「先跑通链路」用。"""

    name = "mock"

    def __init__(self, logged_in: bool = True) -> None:
        self.sent: list[dict[str, str]] = []
        self._logged_in = logged_in
        self._login_polls = 0

    def logged_in(self) -> bool:
        return self._logged_in

    def start_login(self) -> dict[str, Any]:
        self._login_polls = 0
        return {
            "session_id": "mock-login",
            "qr_base64": MOCK_QR_PNG_BASE64,
            "expires_in_seconds": 60,
        }

    def poll_login(self, session_id: str) -> dict[str, Any]:
        if session_id != "mock-login":
            return {"status": "expired"}
        self._login_polls += 1
        # 第一次轮询仍在等，第二次确认——模拟「人扫码需要一点时间」。
        if self._login_polls >= 2:
            self._logged_in = True
            return {"status": "confirmed"}
        return {"status": "waiting"}

    def close(self) -> None:
        return None

    def status(self, targets: list[str]) -> dict[str, Any]:
        return {
            "logged_in": True,
            "browser": self.name,
            "targets": [
                {
                    "target": target,
                    "found": True,
                    "spark_days": (sum(ord(ch) for ch in target) % 400) + 1,
                    "state": "今天已互动",
                }
                for target in targets
            ],
        }

    def send(
        self,
        messages: list[dict[str, str]],
        dry_run: bool = False,
    ) -> dict[str, Any]:
        results = []
        for message in messages:
            if not dry_run:
                self.sent.append(dict(message))
            results.append(
                {
                    "target": message["target"],
                    "ok": True,
                    "skipped": False,
                    "error": None,
                    "spark_days": 1,
                }
            )
        return {
            "text": messages[-1]["text"] if messages else None,
            "results": results,
        }
