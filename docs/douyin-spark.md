> **状态：** 现状 · 2026-11-24 · 每日续火花：芸汐定「几点发、发什么、怎么报」，也能在聊天里改时刻和自动名单；浏览器 sidecar 只负责把话发出去

# 抖音续火花

每天到点，替主人给白名单里的几个熟人各发一条私信，把抖音的「火花」续上。

## 1. 分工

| 角色 | 负责 | 不负责 |
|---|---|---|
| 机器人（`plugins/model`） | 什么时候发、发什么、失败怎么办、结果报给谁 | 打开浏览器、登录态、点页面 |
| sidecar（`tools/douyin-spark-agent`） | 保存登录态、按名字找会话、输入并发送、当天去重 | 定时、文案、重试策略 |
| `plugins/surf` | 日计划器（纯函数）、工具契约、文本清洗 | HTTP、浏览器 |

```
background_once（每 60 秒一拍）                    plugins/model/src/surf_entry.rs
  → 读 surf_task_overrides：每日时刻 / 一次性时刻 / 自动发送名单
  → plan_daily_renewal_minutes(now, &DailyRenewal{ hh, mm, jitter, sent_today, retry_at, one_off })
  → POST /status   {targets}                        sidecar
       └ logged_in: false → POST /login/start → 二维码发到主人私聊
                          → 每 3 秒 POST /login/poll，确认后下一拍继续
  → 模型逐目标写一句（原生工具调用 submit_spark_messages）
       └ 失败 → 模板池 render_template
  → POST /send     {messages}                       sidecar
  → deliver_plain → 主人私聊
```

## 2. 配置

全在 `bot.conf.toml` 的 `[douyin_spark]`，每个键的含义见
[`bot.conf.example.toml`](../bot.conf.example.toml)。默认 `enabled = false`。

关键几条：

- `agent_url` 只接受回环地址——token 发到别的机器等于把控制面交出去；
- `targets` 是**会话显示名**（备注优先），最多 20 个；这是**自动发送**的白名单。
  想让芸汐临时发给某个好友，说「给某某发」即可（`dy_spark_send` 带 `target`，
  只发那一个，不进名单）；名单用 `dy_spark_friends` 查。要让某人进每天自动发的
  名单，说「把某某加进自动名单」——她调 `scheduled_tasks` 的 `add_target`，
  落 `surf_task_overrides`，**不改配置文件**。
- `jitter_minutes` 只往后抖，不提前：提前发会让「今天」这个概念错位；
- `catch_up_minutes` 只在当天补跑；过了零点等今晚，不拿昨天的窗口补发；
- `model_text = false` 时只用模板池，不调模型。

## 3. 什么时候会发

1. 到点（`send_hhmm` + 当天固定抖动，见 `surf::spark::daily_jitter_ms`）；
2. 当天错过了，但在补跑窗口内（`Catchup`）；
3. 上一次失败，到了重试时刻（`Retry`，一天只补一次）；
4. 她改过一次性时刻（`scheduled_tasks` 的 `set_once`）：**只覆盖它自己那一天**，
   不叠抖动，也不改每天的时刻。跑完（成功或失败）就清掉，失败交给 `Retry`；
5. 主人说「今天别发」→ `skip`（跳过某一天，不补跑、不重试）；
   说「这周先别发」→ `pause N`（到第 N 天零点自动恢复）；说恢复 → `resume`。
   这两个都是**会自己过期**的临时状态，不需要定时器去解除。

今天已经跑过一轮（含「全部跳过」/「没有可发送的目标」）就等明天。失败分三种：

- **暂时性失败**（sidecar 卡住、HTTP 错误）：当天补一次；补跑也失败就收工，
  不会每 45 分钟刷一条；
- **名单为空 / 一个都没找到**：配置问题，重试不会变好，当天只报一次；
- **登录态失效**：不重试，等主人扫码——重试只会刷日志。

补跑若跨过零点，只把**原来那一轮**记成已跑过，不会吞掉第二天 22:00 的那一轮。

「失效」由 sidecar 判定：页面 URL 落到登录/通行证页，或者找不到搜索框且页面上
出现「扫码登录」这类文案，`/status` 就返回 `logged_in: false`。所以 QQ 里的提示
是「要重新扫码」，不会误报成「没找到会话」。

判到失效之后，机器人不是只发一句提示：它调 `/login/start` 拿一张二维码，
把**只含二维码的图片**发到主人私聊（不带说明文字），然后每 3 秒 `/login/poll` 一次。主人扫码并在手机上
确认后，状态清零，下一拍继续发当天那一轮。二维码 120 秒过期；两次二维码之间
至少隔 30 分钟，避免过期后每分钟刷一张。主人也可以在 QQ 里说「续火花」触发
`dy_spark_login` 再要一张。

扫码结果的回收有两道保险：

- 机器人侧：工具发完码后把 `session_id` 记进进程内状态，后台每 5 秒看一眼，
  有人认领就起一个 `/login/poll` 轮询（扫完自动发「登录好了」）；
- sidecar 侧：任何一次 `/status` / `/health` 都会顺手检查还活着的登录会话，
  里面有登录 cookie 就落 `state.json`。轮询没接上时，问一句状态也能收回来。

## 4. 去重为什么分两层

- **sidecar** 记 `sent.json`（日期 → 会话名），同一天同一个会话只发一次；
- **机器人**只记进程内的 `sent_date` / `retry_at`。

进程内状态在重启后会丢，但 sidecar 的台账不会：重启后最多多打一次 `/send`，
返回的是 `skipped: true`，不会真的多发一条。反过来，如果只靠 sidecar 去重，
机器人会在每个补跑窗口里反复打 HTTP——所以两层都要。

### 4.1 进程内状态与 PG

`surf_spark_runtime`（单行表，`id = 1`）保存 `sent_date` / `retry_at` /
`login_offered_at` / `login_polling` / `last_result`。启动时 `Session::open`
之后读一次，之后每轮结束、每次扫码结束时写回。

两个细节：

- **读回来会清掉 `running` / `login_polling`**：它们描述的是「进程内正在做」，
  重启后那个任务已经不在了。不清的话，一个崩溃留下的 `running = true` 会让
  之后每一轮都以为自己还在跑，从此再也不发。
- 写失败只告警，不打断当天的发送（下一轮还会再写一次）。

进程内那份仍是缓存：落库发生在每轮结束，如果进程在一轮中间被杀，这一轮的
`sent_date` 不会落库；但 sidecar 的 `sent.json` 会拦住重复发送，所以最坏
情况只是她显示「今天还没发」，实际不会多发一条。

## 5. 权限

`dy_spark_status`、`dy_spark_send`、`dy_spark_login`、`dy_spark_login_code`、
`dy_spark_friends` 以及改时刻/名单的 `scheduled_tasks` 都只在主人私聊可用：
消息会以主人自己的抖音账号发出，而登录二维码**等同于登录凭据**——谁扫到谁就
能登进这个号。这几个工具都不在 tick 回合的工具集里。

`dy_spark_friends` 只读会话列表（名字 + 火花进度），不发消息；`dy_spark_send`
带 `target` 时只发那一个会话，省略才按 `targets` 名单全员发。

## 6. 排障

| 现象 | 先看 |
|---|---|
| 私聊里收到二维码 | 登录态失效，机器人已经替你出了一张；用手机抖音扫，扫完在手机上确认 |
| 二维码提示过期 | 120 秒没扫完；跟芸汐说「续火花」再要一张（或等下一轮） |
| 日志里「登录态失效，要重新扫码」 | 二维码没生成出来（sidecar 侧看 `login` 是否可用） |
| 日志里「sidecar 返回 409」 | 发送时才发现没有登录态；同上 |
| 日志里「请求 … 失败」 | sidecar 没起、端口不对、token 不匹配 |
| 「没找到：某某」 | 名字和抖音里的显示名不一致；先在 sidecar 上 `probe 某某` |
| 报告没到 QQ | 主人私聊会话没载入（日志有 warn）；或静默门控拦了 |
| 一条都没发 | `targets` 为空、`logged_in: false`、或今天已经发过 |

sidecar 侧：`probe`、`send --dry-run`、`serve --mock`，见它的 README。

## 7. 芸汐知道什么

工具 schema 每次 chat 请求都会带过去，所以她「看得见」这几个动作；但光有 schema
只知道有动作，不知道有后台任务。所以装了 sidecar（`enabled = true`）时，唤醒
提示词里会多一段【抖音续火花】（口吻是「她每天会做这件事」，不是「有个后台任务」）：

- 每天到点有一个后台任务在用主人自己的抖音号发私信；
- 被问「今天续了吗」先查 `dy_spark_status`，不要凭印象答；
- 主人说「续火花」时：没登录发码、登录着就发；
- 名单/时间/失败原因以工具返回为准。

她还能改定时任务本身：`scheduled_tasks`（只在她和主人的私聊里可用）。

**她可以自己决定的**：主人说得模糊时（「早点」「别太晚」「那会儿我在忙」），
她按当天的情况自己定一个具体时刻，不反问「几点」。提示词刻意**不写固定时段表**，
也不要求「回执改成了几点」——只要求聊到相关的话顺口提一句。工具不做窗口限制，
主人明确要求的时刻（哪怕很怪）照样能改。

**她不能自己决定的**：往名单里加人。加人等于用主人的号给第三方发私信，
必须主人点名；`add_target` / `remove_target` 只是执行，不是授权。

| action | 作用 |
|---|---|
| `list` | 早安 + 续火花的每日时刻、一次性时刻、`next_run`、自动发送名单 |
| `set_daily` | 改「以后每天」的时刻（`task` + `hhmm`） |
| `set_once` | 只改某一天的一次（`task` + `hhmm`，`date` 省略=明天） |
| `skip` | 跳过某一天（`date` 省略=今天），不补跑、不重试 |
| `pause` / `resume` | 暂停 `days` 天（1–30，第 N 天零点恢复）/ 提前恢复 |
| `clear` | `what=daily/once/targets`，撤销工具改过的值，回落到配置 |
| `add_target` / `remove_target` | 改每天自动续火花的名单 |

覆盖存在 `surf_task_overrides`（`pg::schedule`），优先级：
一次性 > 每日覆盖 > 配置；名单：工具覆盖（含显式空）> 配置。配置仍是底座，
管理后台改 `[douyin_spark]` 依然生效（没有覆盖时）。所以「明天九点发」不需要
重启、也不需要改 `runtime/bot.conf.override.toml`。

`dy_spark_status` 返回两类东西：

| 字段 | 含义 |
|---|---|
| `logged_in` / `browser` | sidecar 的登录态 |
| `send_hhmm` | 配置的发送时刻 |
| `targets[]` | 每个人的 `spark_days / found / state` |
| `runtime.sent_today` | 今天是否已经跑过一轮（按本地日期比对） |
| `runtime.last_result` | 上一轮的 `at_text / ok / summary`，和 QQ 里那条报告同一句话 |
| `runtime.retry_at_text` | 下一次重试的时刻（空表示没有） |
| `runtime.login_polling` | 是否正在等主人扫码 |
| `one_off` / `next_run` / `next_mode` | 一次性时刻与下一次真正会跑的时刻（与 `scheduled_tasks` 同一份计算） |

后台发出去的文案会被记进对话历史（`origin: bot`、`sender: 我`），所以她知道
「自己说过」；**二维码图片不进文本历史**，历史里只有那句说明。

她仍然不知道的：sidecar 是怎么实现的、进程重启会丢进程内状态（发送台账在
sidecar 里兜底）、二维码的 `session_id`。这些也不需要她知道。

早安同理：`HostCfg::greeting_hhmm` 的默认值是 08:00（没有配置键），
`scheduled_tasks` 的 `set_daily` / `set_once` 对它同样生效；启用与否仍由
`[surf].greetings_enabled` 决定，工具只显示状态、不改开关。

## 8. 已知局限

- **服务器必须装 Xvfb**：抖音对无头浏览器返回「验证码中间页」，无头截出来的
  二维码是空白页。sidecar 默认有头，systemd 单元用 `xvfb-run` 提供显示。
- **页面选择器没有在真实账号上验证过**（仓库里没有可用账号）。`douyin.py` 顶部
  集中了所有选择器并带多候选与退路；第一次用之前先 `probe` / `--dry-run`。
- 抖音网页改版会让选择器失效；改 `douyin.py` 即可，HTTP 契约与 Rust 侧不动。
- 浏览器自动化模拟的是手动操作，抖音社区公约不允许，有限流/封号风险。默认取值
  已经是最保守的（一天一条、只对白名单、随机间隔）。
- 它只负责「替你这边发一条」。火花能否点亮取决于抖音的判定和对方回不回。

## 9. 扫码之后的「身份验证」

抖音对陌生环境会在扫码后插一页「身份验证」（手机刷脸 / 接收短信验证码 / 发送短信验证）。
这个页面在 sidecar 的浏览器里，**默认走自动填码**：

1. `poll_login` 用页面文案认出「身份验证」页（`detect_login_stage`），
   自动点「接收短信验证码」，返回 `{"status":"sms_sent","phone":"132****49"}`；
2. 后台轮询看到 `sms_sent`，让芸汐在 QQ 里说「验证码发到你手机了，把 6 位码发我」；
3. 主人把码发来 → 调 `dy_spark_login_code`（owner 私聊专用）→
   sidecar `/login/code` 用**原生 setter + input 事件**写进受控输入框，再 JS 点「验证」；
4. 下一拍 `poll_login` 拿到 `sessionid` → 写 `state.json`，返回 `confirmed`。

为什么不能用普通的 `fill` / `click`：

- 输入框是 React 受控组件，`fill` 直接改 DOM `value` 不触发 `onChange`，
  渲染回 placeholder；必须走 `HTMLInputElement.prototype.value` 的原生 setter，
  再派发 `input`/`change`；
- 页面上有一层透明 div 拦截 pointer events，Playwright 的 `click()` 会一直重试到超时；
  按钮用 `locator.evaluate("e => e.click()")`，绕开命中检查。

### 9.1 noVNC 兜底

页面改版或验证方式变成必须人工时，可以让人直接操作那台浏览器：

1. 服务器装 `x11vnc` + `novnc`：`douyin-spark-vnc.service` 把 `:99` 投到
   `127.0.0.1:5900`，`douyin-spark-novnc.service` 再把 5900 转成
   `127.0.0.1:6080` 的网页；
2. 本机用 SSH 隧道把 6080 映射过来：
   `ssh -N -L 127.0.0.1:6080:127.0.0.1:6080 <server>`，然后打开
   `http://127.0.0.1:6080/vnc.html?autoconnect=1&resize=scale`；
3. 画面里就是服务器浏览器的实时桌面。

前提是 sidecar 跑在**固定 display** 上（`run-with-display.sh` 用 `:99`）——
`xvfb-run -a` 每次会挑不同 display，x11vnc 接不上。`LOGIN_TTL_SECONDS` 默认
120 秒，人工验证时调到 600（unit 里已设）。

安全：VNC 没有密码，但只监听 `127.0.0.1`，必须经过 SSH 隧道访问；**不要**把
5900/6080 暴露到公网——那等于把服务器浏览器的完全控制权交出去。

排障接口：`/login/screenshot`（当前页面 PNG）、`/login/click`（按文字点击）、
`/login/type`（键盘输入）、`/login/fill`（原生 setter 写值）、`/login/code`
（填码并点验证），都要求 owner token。
