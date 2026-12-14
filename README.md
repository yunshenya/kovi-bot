# kovi-bot

芸汐：跑在 **Kovi + OneBot 11** 上的 QQ 机器人。消息的收、判、回由 **`plugins/surf`** 驱动
（surfcore 社交机制的 Rust 移植：唤醒与潜水、目的机制、记忆卡、表情、黑话、额度与审计）；
**`plugins/model`** 是宿主（模型调用、OneBot 发送、PostgreSQL、管理后台、语料/任务/真值）；
**`crates/yunxi-core`** 是平台无关的领域层，供后台、语料导出与离线 CLI 使用；
**`apps/yunxi-cli`** 是一个不依赖 QQ 的 Fake Host，用来离线验证领域层。

- 消息链路与运维开关： [`docs/surf-rollout.md`](docs/surf-rollout.md)
- 领域层的边界与理由： [`docs/yunxi-core-boundary.md`](docs/yunxi-core-boundary.md)
- 全部文档的现状与阅读顺序： [`docs/README.md`](docs/README.md)
- 数据与隐私： [`docs/privacy.md`](docs/privacy.md)

> `engine` 现在只接受 `"surf"`；legacy 社交引擎已整体退役（2026-11-03），写
> `engine = "legacy"` 会在加载配置时直接解析失败。

## 群聊与自主活动

- 被点名、被引用或收到私聊时优先回应。群友互相聊天时，只有具体的新内容才值得接一句。
  冷场可以继续。普通正文只给直接来信兜底，主动发言必须调用发送工具。
- 群聊中，只有符合口语词表的单条闲聊才有 2% 的概率打错一个同音字，每群至少间隔 24 小时。
  拿到本条消息号后等 1～3 秒尝试撤回。确认撤回后重发原句，撤回失败或超时只补 `*正确词`。
  私聊、代发、提醒、带 @ 或引用的消息不参与。未取得有效发送回执时停止，不猜测消息号或重发。
- 群内短语至少要有两条独立消息佐证，才会在同群相近场合供她参考。互动频率和近期发言量会影响
  她主动接话的意愿，时间久了逐渐回落。切换会话不会带走这些关系和经历。
- 自查可以安排一次只读探索或游戏。工具确有成果才会留下经历，普通任务仍需验证。
  详见 [自我调度](docs/self-scheduling.md)。

## 快速开始

要求：`rust-toolchain.toml` 指定的 Rust、OneBot 11 服务（NapCat）、PostgreSQL，以及兼容
OpenAI Chat Completions 的模型 API。Redis 可选；设置 `REDIS_URL` 后，启动会校验连通性，
运行时提供健康检查。当前 Redis 不保存业务数据。

仓库跟踪不含密钥的 `bot.conf.toml` 发布基准；请沿用其中的人格和提示词，按
`bot.conf.example.toml` 的注释调整配置。只有基准文件不存在时才从模板创建，不要直接覆盖现有文件。
OneBot 配置与环境变量保存在被忽略的本机文件中，首次运行前创建缺少的文件并替换占位值：

```bash
test -e bot.conf.toml || cp bot.conf.example.toml bot.conf.toml
test -e kovi.conf.toml || cp kovi.conf.example.toml kovi.conf.toml
test -e kovi.plugin.toml || cp kovi.plugin.example.toml kovi.plugin.toml
test -e .env || cp .env.example .env
```

- `kovi.conf.toml`：所有者 QQ（`[config] main_admin`）与 OneBot Token（`[server]`）。
- `kovi.plugin.toml`：访问控制开关；名单模式由插件启动时强制为**黑名单**。真正的名单在
  数据库 `surf_block_list`（后台「访问」页维护），空名单 = 全部放行。
- `bot.conf.toml`：模型地址与模型名、`[surf] stage`（**`off` 时不回复任何人**）。

```bash
set -a; . ./.env; set +a
cargo run --locked
```

运行时文件（`bot.conf.override.toml`、`model_profiles.toml`、管理后台 token 等）已在
`.gitignore` 里；数据库使用专用的非超级用户账号。

## 配置

[`bot.conf.example.toml`](bot.conf.example.toml) 是配置的唯一权威（每个键都有注释），这里只列
容易踩的几处：

```toml
engine = "surf"

[surf]
stage = "full"              # off | owner | group | full
purpose_enabled = true      # 目的机制（主动找主人）
greetings_enabled = false   # 早安，默认关
history_enabled = true      # 上线补历史
slang_auto_apply = false    # 只写黑话释义，不把候选标成已确认
ignore_spam_commands = true # 群友的 #短指令 不唤醒（默认开）

# 按 QQ 号的称呼，只对私聊当前对方注入
# [surf.aliases]
# "10001" = "小明"

[server_config]
enabled = true
url = "https://api.deepseek.com"
model_name = "deepseek-v4-flash"
wire_api = "chat_completions"   # 原生 function-calling 只在这条协议上实现
supports_vision = false
api_key_env = "BOT_API_TOKEN"
```

`stage = "off"` 时消息只落库、不回复；`owner` / `group` 只放开对应会话，其余会话不会退回
任何旧链路。`[identity] owner_person_id` 是 canonical owner（core `PersonId`），未配置时兼容
`kovi.conf.toml` 的 `main_admin`。

主人（`main_admin`）的昵称由宿主在运行时解析（群里用群名片、私聊用昵称，查不到就只报 QQ 号），
写进唤醒提示的【管理员】段；主人在对话里发的消息带 `[主人·昵称]` 前缀，所以就算在群里、
换了昵称也能认出是他。按 QQ 号查资料用 `qq_get_user_info`（见下方「工具」一节）。

## 连接 NapCat

`6099` 是 NapCat WebUI 管理端口，不是机器人连接端口。本项目连接 NapCat 的 OneBot 11
WebSocket 服务端（默认 `ws://127.0.0.1:3001`）。NapCat 和机器人同机时两端都只监听
`127.0.0.1`，并配置同一个至少 24 位随机 Token；模板里的占位 Token 故意不可用。

跨主机部署时使用受控私网、VPN 或 WSS，并用防火墙限制来源；不要把无 Token 的 OneBot 端口
暴露到公网。

## 部署

日常发布走本地快速通道 [`scripts/deploy-local.sh`](scripts/deploy-local.sh)：在开发机交叉编译
Linux 二进制，直连服务器上传，复用服务端既有的原子切换、readiness 校验与失败自动回滚。
GitHub Actions 发布已禁用，手动触发也只返回禁用提示。

```bash
./scripts/deploy-local.sh           # 编译 → 打包 → 上传 → 原子切换 → 等 readiness
./scripts/deploy-local.sh --help    # --no-build / --password-auth / --require-clean 等
```

发布包带二进制、`REVISION` 和仅用于缺键提示的 `bot.conf.example.toml`，模板检查后删除。
`.env` 与生产 `*.toml` 由服务端从上一版 release 继承；部署专属覆盖写
`runtime/bot.conf.override.toml`（不随发布重写）。配置 schema 变更时，**同批**清掉旧 release
配置里已删除的键，否则后台保存会以未知键拒收（启动只告警）。

网页抓取的浏览器兜底是**可选**运行时依赖：宿主机装了 Chrome/Chromium（常见路径或
`KOVI_BROWSER_BIN`）就会用，没装也不影响启动——只是 SPA 与反爬站点只能拿到标题/说明。
应急开关：`KOVI_BROWSER_NO_SANDBOX=1`（容器里 Chrome 起不来时）、`KOVI_BROWSER_UA=...`
（站点只认特定 UA 时）。

## 管理后台

随进程启动的 Web 控制面，默认只监听回环地址的 `6098`（NapCat WebUI 占 6099）：

```bash
ssh -L 6098:127.0.0.1:6098 -p 22 ubuntu@<服务器>
```

登录必须带 Token：解析顺序是 `admin.token` → `admin.token_env` 指向的环境变量 → 运行时目录
已有的 `.yunxi-admin-token` → 首次启动现场生成（权限 600，启动日志打印一次）。浏览器用一次性
挑战提交，原始 Token 不上网；脚本可以带 `Authorization: Bearer <token>`。

页面包括概览 / 配置 / 访问 / 记忆 / 模型 / 表情包 / 系统：配置页读写 `bot.conf.toml` 与
`bot.conf.override.toml`，访问页维护"不让她说话的群/私聊"黑名单，模型页负责选服务商、
填密钥、测试连接与切换档案，记忆页读 PostgreSQL 里的长期记忆与语料。逐页说明见
[`docs/admin-dashboard.md`](docs/admin-dashboard.md)。

后台等同于机器人自身的控制面，默认拒绝监听非回环地址；确需远程访问时设置
`admin.allow_non_loopback = true`，并只放在受控私网、VPN 或反向代理之后。

## 模型与 API Key

「模型」页：选服务商 → 填密钥 → **测试连接** → 应用。写进去的仍是 `[server_config]`，配置页、
概览页看到的是同一份真相。也可以手写 `bot.conf.toml` 或用环境变量。

- **API Key 只写不读**：`server_config.api_key` → `server_config.api_key_env` 指向的环境变量；
  后台从不回显，留空表示沿用。
- **模型档案**：每套端点一张卡片，点卡片即切换、无需重启；正在用的那套不能删（409）。
  档案存在运行时目录的 `model_profiles.toml`（**0600**）。
- **协议**：结构化回复动作与注册表工具都走原生 function-calling，所以必须
  `wire_api = "chat_completions"`；`responses` 下宿主发不出 tools。
- 密钥不要写进 `bot.conf.toml`——那是随发布走的主配置。

## 图片与视觉

`supports_vision = true` 时，surf 会把本轮入站消息（以及它引用的消息）里的图片按媒体上限
附到模型请求上；模型也可以调用 `qq_get_message_images` 按需取图。图片下载有来源校验与大小
/像素上限，失败时按工具错误返回，不会把"看不到"说成看到了。

`[model.intrinsic]` 中的 `max_images_per_turn`、`max_image_bytes`、`max_image_pixels` 仍控制
Surf 的图片上限，即使 `enabled = false` 也生效。其余内置模型字段和 `[model.fallback]`
仅用于兼容旧配置，不会启动本地推理或触发回退。

## 表情包

表情由 surf 的表情库维护：入库时编号、打情绪语义标签，唤醒提示里带清单；模型用
`qq_send_sticker` 发表情、`qq_collect_sticker` 收藏、`qq_list_stickers` / `qq_get_sticker_image`
查看。别人发来的原图想转发出去用 `qq_send_image`（按 messageId 取那张消息的图片，不用先收藏）。
表情与聊天记录一样受访问名单和发送闸门约束。

## 语音

`qq_call` 让芸汐接 QQ 语音电话：桥负责来电信令与隔离的 PulseAudio 设备，本机
`tools/speech-service` 负责识别与合成，通话回合走 surf 的 agent loop。默认关闭，
依赖仓库外的 NapCat AV 桥；声线可换（ZipVoice 克隆 / Matcha / VITS），机器人只按
响应头里的采样率播放。

`qq_voice` 支持收发 QQ 语音条。收到的新语音经 NapCat 和本机 ASR 转写后，按原发送者
进入当前会话。模型根据上下文决定回复内容，调用 `qq_send_voice` 时由 TTS 合成语音。
配置、数据流、延迟实测与排查见 [`docs/qq-call.md`](docs/qq-call.md)。

## 工具

模型可调用的工具面是**白名单**，不在名单里的调用在执行期直接拒绝（fail-closed）：

- surf 的 `qq_*` 群/私聊工具：收发、引用、拍一拍、表情、历史、成员、已读、唤醒配置、
  记忆卡、黑话、状态；
- `qq_relay_group_message`仅在主人当次私聊明确要求代发时开放，例如「去南竹那个群发一句：在吗」。
  目标可以写群号，也可以写群里的人/群名关键词——只在机器人已知的群里解析，唯一命中才发，
  多个命中会列出候选、不会猜。目标群必须在允许名单内，每次授权仅供一次代发调用，每次投递都写 `sends`
  审计；其它会话调用一律拒绝；
- `qq_get_user_info`：按 QQ 号查昵称/群名片，并判定「是不是主人」（主人 QQ 来自 `kovi.conf.toml`
  的 `main_admin`）；省略 `userId` 就查主人自己。群聊里会先问群名片，所以返回的就是群里看到的那个名字；
- `web_search` / `web_fetch`：宿主注入的联网搜索与抓取（公网 HTTP/HTTPS，抓取侧做 SSRF
  校验并把连接钉在校验过的地址上）。HTML 正文不足 2000 字时，`web_fetch` 会用本机无头
  Chrome 再渲染一次（渲染结果更长，或源码没有正文根而渲染后有了，才采用）；浏览器同样只经进程内正向代理访问公网，
  只放行 80/443，见 `plugins/model/src/host/browser.rs`。`mcp__web-search-safe__*` 的旧拼写
  会映射到这两个名字；
- `mc_bot_*`：Minecraft 具身后端（Node + mineflayer sidecar，默认关闭，见 `[minecraft]`）。
  `mc_bot_status` 在任何允许会话可用；`mc_bot_chat` / `mc_bot_goto` / `mc_bot_follow` /
  `mc_bot_mine` / `mc_bot_stop` / `mc_bot_goal` **只在主人私聊可用**，每次调用带 25 秒硬超时，
  sidecar 只监听回环地址；`mc_bot_goal` 下的是**长期目标**（`block` + `count` + `note`），
  由 sidecar 的目标执行器持续推进（连续失败三次标 stalled，等那颗脑子改主意），`clear=true` 清空；
  游戏内聊天与主人私聊共用会话锁，游戏上下文不包含 QQ 聊天记录。访客只能获得游戏内回复，
  回复走 `mc_bot_chat`，禁止把斜杠命令当聊天发出。sidecar 按状态变化
  `POST /api/mc/tick` 递一张情境卡，由她调一个 `mc_bot_*` 动作（见 `deploy/mc-agent/README.md`）；
- `ask_user_question`（发到当前会话并等待回答）、`todo_write`、`qq_set_reminder`；
- `blog_*` / `qzone_*`：把内容发到主人的博客与 QQ 空间（说说、文章草稿、摘抄、
  图片）。只在主人私聊可用，默认关闭；权限、配置与上线步骤见
  [`docs/blog-authoring.md`](docs/blog-authoring.md)。

没有本地命令执行、文件读写或通用 MCP 客户端。工具结果进入下一轮对话，发送类工具统一走宿主
的发送闸门与审计。

## 记忆

`surf` 的记忆卡分两类：**衰减卡**（会按清晰度遗忘、有容量与压缩）与**全量卡**（append-only），
按群/私聊作用域隔离，唤醒时把摘要注入提示；`qq_memory_*` 工具可以查、增、删。管理后台的
记忆页读的是 legacy `yunxi_*` 历史归档（2026-11-03 退役后不再写入）。当前记忆卡、
花费与投递失败在概览页的「surf 运行态」（`GET /api/surf/state`）；`GET /api/corpus/export`
导出的是历史语料，新语料不再产生。需要初始化历史表时设置 `KOVI_LEGACY_STORES=1`。
此开关不会恢复归档数据，恢复步骤见[旧存储下线记录](docs/legacy-yunxi-retirement.md)。

## 测试与 CI

Core 的本地权重推理后端已退役。CI 通过 `scripts/ci-check-dependency-weight.sh` 检查默认依赖：
Core 与 CLI 禁止引入 `candle-core`、`tokenizers`、`image`；QQ 宿主禁止引入 `candle-core`、
`tokenizers`，媒体处理继续使用 `image`。

CI 正本是 [`.github/workflows/ci.yml`](.github/workflows/ci.yml)；本地按同一套跑：

```bash
scripts/ci-local.sh            # workflow 结构+自检 / fmt / clippy / 平台依赖 / 依赖体积 /
                               # wired / 门禁名 / 测试 / SSRF / boundary / 忽略用例 /
                               # 文档 / 日志 / 配置读者 / release / 供应链 / 真库门禁（用完删临时库）
scripts/ci-local.sh --keep-db  # 留下 kovi_local_ci 供事后查
```

不是所有用例都能在本机跑（真库那批需要 PostgreSQL 与专用测试角色），`#[ignore]` 用例必须
在 CI 里被按名字点名，否则 `ci-check-ignored-tests.py` 会红。

## 交叉编译

部署用的是 Linux x86_64。macOS 上先装 target 与 linker：

```bash
rustup target add x86_64-unknown-linux-gnu
# macOS: brew install mingw-w64 / 使用 Zig 或 cross 提供链接器
cargo build --release --locked --target x86_64-unknown-linux-gnu
```

`scripts/deploy-local.sh` 会带上目标三元组与链接器参数，并按 `REVISION` 记录版本。
