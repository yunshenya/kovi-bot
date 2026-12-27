# kovi-bot · 芸汐

芸汐使用两个独立的 Rust 进程。**`yunxi-agent`** 维护房间、连续调度、推理、记忆、工具审批与发件箱。**`kovi-bot`** 通过 Kovi 连接 OneBot 11，负责 QQ 收发、平台回执和探活。

> **紧急停发 QQ** 请停止 `kovi-bot.service`，同时检查是否还有其他桥接实例。`[surf] stage=off` 对当前桥接无效。已提交的平台请求可能仍会完成。停止桥接期间大脑可能保留待投递动作，恢复前请核查发件箱和到期提醒。

## 先在本机运行

使用 [仓库指定的工具链](rust-toolchain.toml)。先在仓库根目录启动离线大脑，保持终端运行。

```bash
cargo build --workspace --locked
JARVIS_LLM_OFFLINE=1 target/debug/yunxi-agent jarvis \
  --bind 127.0.0.1:7098 --state-dir runtime/jarvis --config-dir .
```

浏览器访问 [本机控制台](http://127.0.0.1:7098/)。未显式指定令牌时，服务在状态目录读写 `jarvis.token`。妥善保管令牌和该目录，它们能访问会话、私有数据与工具权限。勿将管理端口直接暴露到公网。

另开终端，从同一目录启动无头桥。它不连接 OneBot，不领取任何 QQ 动作。

```bash
target/debug/kovi-bot --headless
```

| 检查 | 通过条件 |
|---|---|
| `GET http://127.0.0.1:6098/livez` | 探活 HTTP 可用 |
| `GET http://127.0.0.1:6098/healthz` | 大脑已鉴权，协议与版本一致，本次连接收到自己发送的 SSE 探针。QQ 模式还要验证平台在线与登录账号 |
| `GET /api/jarvis/status`（7098） | 使用大脑 Bearer 令牌，查看运行版本、房间和故障状态 |
| `GET /api/jarvis/neural/status`（7098） | 查看已加载网络、训练候选与测量覆盖范围 |

桥接未就绪时 `/healthz` 返回 503。无头模式的 200 只表示与大脑通信正常。控制台由 7098 的根路径提供，使用反向代理时需同时转发 API 和 SSE。

## 接入 QQ

准备好以下文件，填入有效的主账号、访问名单和随机 OneBot 令牌。启动前停止同端口的无头桥。

```bash
test -e kovi.conf.toml || cp kovi.conf.example.toml kovi.conf.toml
test -e kovi.plugin.toml || cp kovi.plugin.example.toml kovi.plugin.toml
```

- NapCat 的 OneBot 11 WebSocket 服务端默认示例为 `ws://127.0.0.1:3001`，两侧使用同一令牌。跨主机请使用受控网络和加密传输。
- `kovi.conf.toml` 的 `[config] main_admin` 必须是有效的主人 QQ 号，普通提醒按原文投递到该账号。名单由 Kovi 插件配置管理。
- 桥默认连接 `http://127.0.0.1:7098`，可用 `YUNXI_JARVIS_URL` 指定地址。令牌可用 `YUNXI_JARVIS_TOKEN`、共同的 `JARVIS_TOKEN` 或 `YUNXI_JARVIS_TOKEN_FILE` 指定。显式文件错误时不会搜索其他文件。
- 确认环境中未启用 `KOVI_NO_QQ` 后启动 `target/debug/kovi-bot`。此操作会连接配置的平台并可能发言。
- `JARVIS_LLM_OFFLINE=1` 控制模型调用，不能停发 QQ。启用在线模型时使用 `JARVIS_LLM_URL`、`JARVIS_LLM_API_KEY` 和 `JARVIS_LLM_MODEL`，也可通过大脑的 `--config-dir` 提供 `bot.conf.override.toml` 或 `bot.conf.toml`。人设来源见 [persona.rs](apps/yunxi-agent/src/jarvis/persona.rs)。

## 发送与对账

群聊与私聊按账号、会话、消息 ID 去重，保留每条输入和附件的归属。发件箱先持久化意图，再由桥在平台在线、队列有空位时领取。审核记录可从控制台或鉴权后的 `GET /api/jarvis/outbox` 查看。

| 状态 | 操作 |
|---|---|
| `planned` | 等待可用渠道，未交给平台。可继续领取 |
| `submitted` | 已授权一次发送，等待回执。禁止重复领取 |
| `confirmed` | 平台明确接收。此时才回填外发历史和符合授权条件的学习记录，不代表对方已读 |
| `unknown` | 请求超时、回执矛盾或发送期间重启。核对平台记录后在控制台确认结果，禁止自动重发 |
| `failed`、`cancelled` | 明确失败或已取消，保留记录 |

只有确认送达才结束普通提醒。自主复查由大脑单独处理。其他前端使用发件箱协议时，按 [共享契约](crates/yunxi-contracts/src/delivery.rs) 和 [领取、回报实现](apps/yunxi-agent/src/jarvis/server/outbox.rs) 绑定渠道、账号、动作 ID 及尝试序号。不得把 SSE 通知当成再次发送的命令。

审批与执行结果分开。对状态为未知的外部操作，先核查真实执行结果，避免重复执行。部署前请备份整个状态目录。启动报文件损坏时，保留现场并使用一致备份恢复。

带消息 ID 的 QQ 入站、网页房间文字、图片说明与语音转写在大脑确认前写入同一份限量恢复日志，日志中不保存图片和音频字节。稳定消息 ID 在 24 小时和 8192 条键的范围内去重，无 ID 时仅按内容去重 5 秒。重启会标记待处理的原图已失效。备份时连同 `jarvis-ingress.json` 一起保存，详见[入站恢复与备份](docs/privacy.md#平台入站恢复)。

快照中的房间索引只保留标识、显示标题、平台和群规模等会话信息。重启时按运行时空间恢复列表，旧快照缺索引时用房间 ID 显示。界面的消息窗口和游标只在当前进程内有效，重启后重新取窗口，不从其他房间拼接聊天记录。短期上下文、未决发件箱和已授权的学习记录仍可能包含正文，应按[隐私与存储说明](docs/privacy.md)保护本机状态目录。

## 房间调度与负载

同一房间一次只运行一轮推理，跨房间最多同时运行 4 轮。每个房间用一个到期标记合并输入，每次取最早到期的 16 个可调度房间，窗口外的标记留给后续轮次。16 是选取窗口，房间总数仍取决于接入规模。每个房间的近期上下文保留 24 行。QQ 桥独立等待最多 4 份 OneBot 发送回执，同房后续动作仍须遵守发送次序与气泡间隔。

房间已有输入等待处理或正在推理时，主动发言检查会让出房间。主人私聊忙碌或推理位已满时，自主复查留在提醒表中。传感器变化照常通过事件流通知，交给大脑的部分按类别保留最近一批，空闲后再合并处理。普通提醒仍直接进入发件箱。

同步提交返回 `queued: true` 时，输入已经接收，请勿重发。控制台监听 `GET /api/jarvis/events`，收到回复或 `turn_settled` 后按当前房间游标刷新。断线重连也补取一次。`GET /api/jarvis/rooms?room_id=…` 的 `turn_state` 为 `queued`、`running`、`idle` 或 `timeout`。它描述当前房间的推理进度，平台送达情况以发件箱为准。

整轮时限从占用推理位开始，按模型请求超时的两倍计算，最短 30 秒，最长 120 秒。超时会停止未完成的推理、释放执行位并记录本轮结果，保留已执行的工具和待核对动作。后到的输入仍可单独触发下一轮。排队、入站媒体预处理和平台对账各有自己的生命周期。

在 `GET /api/jarvis/status` 查看 `runtime_load`。

| 读数 | 用途 |
|---|---|
| `active`、`pending_rooms`、`due_rooms`、`oldest_due_ms` | 区分正在推理、尚未到期和已到期待处理的房间。到期延迟持续增加时结合模型和磁盘读数排查 |
| `deferred_sync`、`timeouts`、`outbox` | 查看同步请求转排队次数、整轮超时次数和各状态待发量 |
| `first_reply`、`schedule_lag`、`lock_wait`、`snapshots.latency` | 直达消息首答、到期至派工、业务锁等待和快照写入的累计直方图。分位值是微秒桶上界，最大值是实测值，空样本返回空值 |
| `trace_len`、`training` | 最多 256 条诊断轨迹，情境卡各取前 192 个字符。训练仅占一个计算位，`stale_results` 记录因状态变化被拒绝的结果 |

周期快照在业务锁内取副本，交给同一写线程按序落盘。取消、擦除、领取和回执等需要耐久确认的操作仍等待写入完成。训练在锁外计算，发布前重新核验授权、数据与模型版本。自动训练遇忙跳过，人工训练串行执行，结果过期返回 HTTP 409。训练期间收到的新消息和新增记忆由服务中的当前状态保留。

## 评估与验收

```bash
cargo build --workspace --release --locked
for mode in benchmark shadow train-habit train-jepa compare-workspace; do
  target/release/yunxi-agent loop --"$mode"
done
```

行为回放使用合成场景。影子对照按假定的旧流程计算调用次数，真实模型用量取服务进程的调用记录，缺失 token 单独报告。习惯网分开拟合、校准和留出组。JEPA 分开报告从后态反推动作、按事前目标决策和有执行凭据的结果。工作空间对照逐场景留一，并给出多种子误差。没有独立验收集时保留当前运行版本，训练候选只供对照。

## 验证与发布

- [CI 正本](.github/workflows/ci.yml) 由 `scripts/ci-local.sh` 在本机读取执行，包含集成任务。需要 Ruby、Python 3.11+、Node.js、已锁定的 Rust 与安全工具，以及有建库权限的本机 PostgreSQL 连接。服务本身不依赖该测试库。
- `KOVI_LOCAL_CI_ADMIN_URL` 可覆盖本机 PostgreSQL 管理连接，`--keep-db` 仅保留此次创建的夹具库。可用 `KOVI_TRAINING_PYTHON` 指定已装训练依赖的解释器。
- [本地发布与回滚](.github/deploy/README.md) 同时验证两个二进制。只做本地构建和打包请用 `./scripts/deploy-local.sh --dry-run`。禁止通过 GitHub Actions 发布。
- [历史文档索引](docs/README.md) 中的 Surf、旧 Core、旧管理后台与实验方案供追溯。原有 [Surf 时代的 README](https://github.com/yunshenya/kovi-bot/blob/a3cf78b92d6e9cf90ce2625ca04366d50e11edf8/README.md) 保留在历史版本。
