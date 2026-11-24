# douyin-spark-agent

抖音续火花的浏览器 sidecar：保存登录态、按名字找人、把一句话发出去。

它**不做定时**，也不决定发什么。「几点发、发什么、失败了怎么办」都在机器人
那边（`[douyin_spark]` + `plugins/model/src/host/douyin_spark.rs`）。这样换发送端
（真机 AutoJS、云手机、别的开源项目）只需要换这个进程，Rust 侧不用动。

它**只监听 127.0.0.1**，所有请求都要 Bearer token。

## 依赖

- Python 3.9+
- Playwright + Chromium
- **Xvfb**（服务器上必须）：抖音对无头浏览器直接返回「验证码中间页」，
  无头截图只会得到一张空白页。所以 sidecar 默认**有头**运行，靠 Xvfb 提供显示。

```bash
sudo apt-get install -y xvfb
cd tools/douyin-spark-agent
python3 -m venv .venv
.venv/bin/pip install -r requirements.txt
.venv/bin/python -m playwright install --with-deps chromium
```

## 一、扫码登录（只做一次）

```bash
xvfb-run -a .venv/bin/python agent.py login   # 服务器上
```

浏览器会打开抖音首页，用手机扫码登录，登录完成后回到终端按回车；登录态写到
`~/.douyin-spark-agent/state.json`（0600）。

服务器没有桌面时，两条路：

1. 在自己的电脑上跑 `login`，把 `state.json` 拷到服务器同一路径（更简单）；
2. 服务器上装 Xvfb，`xvfb-run .venv/bin/python agent.py login`，再用 VNC 看屏幕。

登录态一般能维持几天到几周。每次冷启动和每一轮发送之前，sidecar 都会先确认
页面真的进了聊天页：URL 落到登录/通行证页，或者找不到搜索框且页面上出现
「扫码登录」这类文案，就判为登录失效，`/status` 直接返回 `logged_in: false`。
机器人因此报的是「要重新扫码」，而不是「找不到会话」。

这个判定同样依赖页面结构，第一次用请在真账号上确认一次（`probe` 就能看到结果）。

掉登录之后不用再跑 `login`：机器人会调 `/login/start` 拿一张二维码发到你的
QQ 私聊，扫完在手机上确认即可；它每 3 秒问一次 `/login/poll`，成功后自己
继续当天那一轮。二维码 120 秒过期，过期了跟芸汐说「续火花」会再发一张。

扫码结果有两道回收：机器人后台每 5 秒轮询一次；sidecar 自己也会在任何一次
`/status` / `/health` 时检查活着的登录会话，有登录 cookie 就写 `state.json`。
所以即使轮询没接上，问一句状态也能把登录态收下来。

> 服务是**单线程**的：Playwright 的同步 API 绑定创建它的线程，开线程池会让
> 浏览器对象在别的线程里被使用。这个 sidecar 只有机器人一个客户端，请求本来
> 就串行，不需要并发。

## 二、启动服务

```bash
xvfb-run -a .venv/bin/python agent.py serve
```

（`--headless` 只用于调试；真连抖音时会被拦。）

首次启动会生成 `~/.douyin-spark-agent/api-token`（0600）并打印一次。把这个
token 交给机器人：

- 方式一：环境变量 `DY_SPARK_TOKEN`（systemd 里用 `Environment=` 注入）；
- 方式二：留空 `[douyin_spark].token_env`，让机器人直接读
  `~/.douyin-spark-agent/api-token`。

机器人侧对应配置：

```toml
[douyin_spark]
enabled = true
agent_url = "http://127.0.0.1:6096"
token_env = "DY_SPARK_TOKEN"
targets = ["小明", "小红"]
```

## 三、HTTP 契约

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| GET | `/health` | — | `{"ok":true,"logged_in":bool,"browser":"chromium"}` |
| POST | `/status` | `{"targets":["小明"]}` | `{"logged_in":true,"browser":"chromium","targets":[{"target":"小明","found":true,"spark_days":58,"state":"今天已互动"}]}` |
| POST | `/send` | `{"messages":[{"target":"小明","text":"早"}],"dry_run":false}` | `{"text":"早","results":[{"target":"小明","ok":true,"skipped":false,"error":null,"spark_days":58}]}` |
| POST | `/login/start` | `{}` | `{"session_id":"…","qr_base64":"iVBOR…","expires_in_seconds":120}` |
| POST | `/login/poll` | `{"session_id":"…"}` | `{"status":"waiting"|"confirmed"|"expired"}` |

约定：

- `skipped: true` 表示**今天已经发过**（sidecar 自己记账，`sent.json`），不是失败；
- `dry_run` 只输入不回车，也不占当天额度；
- 登录态失效返回 409，其他异常 500，响应体都是 `{"error":"..."}`；
- 一次最多 20 条，target/text 不能为空。

## 四、调试

```bash
# 能不能找到这个人、读到几天火花
.venv/bin/python agent.py probe 小明

# 只输入不发送
.venv/bin/python agent.py send --dry-run --text "在吗" --target 小明

# 不开浏览器，用固定数据（联调机器人链路时用）
.venv/bin/python agent.py serve --mock

# 看每个 HTTP 请求
DOUYIN_SPARK_VERBOSE=1 .venv/bin/python agent.py serve
```

## 五、systemd

```bash
sudo useradd -r -m -d /opt/douyin-spark douyin-spark   # 若还没有专用用户
sudo -u douyin-spark git clone <repo> /opt/douyin-spark/app   # 或只拷本目录
sudo -u douyin-spark /opt/douyin-spark/app/.venv/bin/python -m playwright install chromium
sudo cp douyin-spark-agent.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now douyin-spark-agent
journalctl -u douyin-spark-agent -f
```

服务以 `douyin-spark` 用户运行，登录态与 token 都在它的 `$HOME` 下；不要用 root。

## 六、安全

- `state.json` 等同于你的抖音登录凭据，`api-token` 等同于控制面密码：两者都
  是 0600，都不要提交、不要上传到任何面板。
- 只监听回环地址。确实要跨机时用 SSH 隧道，不要把端口暴露到公网。
- 机器人侧会校验 `agent_url` 必须是回环地址（`config/douyin_spark.rs`），
  这是同一条约束的另一半。

## 七、局限（先读这一段）

- **抖音会拦无头浏览器**：无头访问首页会得到「验证码中间页」，二维码是空白。
  sidecar 因此默认有头，服务器上必须用 Xvfb（systemd 单元里已经写好 `xvfb-run`）。
- **页面选择器没有在真实账号上验证过。** 仓库里没有可用的抖音账号，所以
  `douyin.py` 里的选择器是按网页版私信的常见结构写的，每个动作都带多个候选和
  一层退路。第一次用之前请先 `probe` / `--dry-run`，确认它找到的是对的人、
  输入的是对的话，再打开真发。
- 抖音网页改版会让选择器失效，症状是「找不到搜索框 / 找不到会话 / 找不到输入
  框」。改 `douyin.py` 顶部的几个选择器元组即可，`agent.py` 的契约不用动。
- 这是浏览器自动化，模拟的是你手动操作。抖音社区公约不允许这么做，有被限流
  甚至封号的可能。**只建议给自己的小号、几个熟人用，一天一条**，不要拿去批量
  营销。频率、文案、名单都由机器人侧的配置控制，默认已经是最保守的取值。
- 它只负责「替你这边发一条」。火花能不能点亮，取决于抖音的判定和对方回不回。
