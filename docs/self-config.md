# 窄域自调配置

> **状态：** 现状 · 2026-10-24 · 模型只能提议白名单内的调参键，主人私聊确认后才写入覆盖配置

模型可以提议改一小撮调参键。主人在私聊确认之后，才按管理端按字段 patch 的同一条路写入 `bot.conf.override.toml` 并热更新。没确认不落盘。模型不能整份重写 `bot.conf.toml` 或 `bot.conf.override.toml`。

提案只活在宿主进程内存里。重启即失效。提案本身不写进覆盖文件，也不改变「覆盖层叠在主配置之上」。

---

## 复用了什么

| 现成的东西 | 自调怎么用 |
| --- | --- |
| 主人身份（`model/consent.rs` 的 `resolve_owner`，以及 `is_main_admin`） | 只有主人能确认。副管理员和非主人确认不会写入 |
| 确认码形状（8 位十六进制、单次、过期不续期、重复同一份提案不把有效期往后推） | 命令分开。`#同意` 只签发跨群发言、好友私聊、外呼，确认之后不写配置。`#同意配置` 才落盘 |
| 管理端按字段 patch（`admin/config_api.rs`：`toml_edit` 只改点名的键、先校验、先备份、0600 原子写、`config::install`） | 确认成功后只把提案里的键写进运行时覆盖。热更新失败则把覆盖文件回到写入前，提案退回 |
| 宿主执行面比对（`host_execution_change`） | 不走管理端 120 秒 nonce。自调若发现 `world_sensors.sensors` 或 `tools.mcp_servers` 的内容变了，直接拒绝，不落盘 |

增量是：白名单、进程内提案、主人私聊命令 `#同意配置`、工具 `config.tune`（发给模型的名字是 `config_tune`）。管理端三条写配置入口的行为没有改。

---

## 白名单

写死在 `plugins/model/src/config/self_tune.rs`。不在表里的键一律拒绝，整份提案都不收。一次最多 8 个键。值只能是布尔、整数，或 `null`（从覆盖文件里去掉该键，回到主配置）。文本一律拒绝。

自调范围比配置结构自己的校验更窄的地方，以这张表为准（例如心情句子每日上限最多 48，群聊输出 token 最多 400）。跨字段规则仍走 `ModelConfig::validate`，过不了就不记提案、不写盘。

| 键 | 取值 |
| --- | --- |
| `reply_pacing.enabled` | 布尔 |
| `reply_pacing.read_ms` | 0..=30000 |
| `reply_pacing.read_ms_per_100_chars` | 0..=10000 |
| `reply_pacing.type_ms_per_char` | 0..=1000 |
| `reply_pacing.min_ms` | 1..=30000 |
| `reply_pacing.max_ms` | 1..=30000 |
| `reply_pacing.input_status` | 布尔 |
| `reply_pacing.input_status_refresh_ms` | 500..=10000 |
| `message_batch.enabled` | 布尔 |
| `message_batch.complete_delay_ms` | 1..=60000 |
| `message_batch.normal_delay_ms` | 1..=60000 |
| `message_batch.incomplete_delay_ms` | 1..=60000 |
| `message_batch.max_wait_ms` | 1..=60000 |
| `message_batch.max_parts` | 2..=20 |
| `message_batch.max_chars` | 50..=5000 |
| `prompt.portrait_enabled` | 布尔 |
| `prompt.portrait_max_requirement_lines` | 1..=12 |
| `prompt.portrait_max_line_chars` | 16..=200 |
| `prompt.portrait_max_chars` | 16..=2000 |
| `consent.group_message_ttl_secs` | 30..=3600 |
| `consent.private_message_ttl_secs` | 30..=3600 |
| `consent.call_ttl_secs` | 30..=3600 |
| `mood.baseline_min_confidence` | 0..=100 |
| `mood.injection_gates_enabled` | 布尔 |
| `mood.injection_min_confidence` | 0..=100 |
| `mood.injection_min_intensity_delta` | 1..=100 |
| `mood.injection_min_dimension_delta` | 1..=100 |
| `mood.injection_daily_cap` | 1..=48 |
| `qq_voice.max_chars` | 1..=300 |
| `qq_call.max_reply_chars` | 1..=500 |
| `group_interjection.group_max_output_tokens` | 16..=400 |
| `group_interjection.interjection_max_output_tokens` | 16..=400 |

这些键都不在「改完必须重启」的分区里，热更新即可。`prompt` 段只放行 `portrait_` 开头的预算，不放行提示词正文。

确认码自己的有效期是 10 分钟，写死在代码里，不在白名单中。模型不能提议把确认窗拉长。`consent.*_ttl_secs` 改的是 QQ 高风险动作的单次窗口，不是 `#同意配置` 的窗口。

---

## 确认怎么走

1. 工具只在主人私聊里下发（主管理员、非定时任务）。读过不可信文本之后，它和别的对外写工具一样从清单里消失。
2. 模型调用工具，传入 `changes`。非白名单、类型不对、超过 8 个键、或合进主配置后校验失败：拒绝。不记提案，不写盘。
3. 通过之后在内存里记下提案：每个键的旧生效值、新值、8 位确认码、10 分钟 TTL。工具结果明确说还没改，并请主人在私聊发送 `#同意配置 <确认码>`。同一份键值在过期前重复提议，确认码不变，有效期不延长。
4. 主人私聊发送 `#同意配置 <确认码>`。群里这条命令按私聊专用命令丢掉，不写盘。非管理员发了按受限命令静默。副管理员和其他非主人收到「只有主人能确认，这次没有写入」，提案还在。
5. 码不对：不写。过期：不写、不续期，提案丢掉。
6. 主人确认且未过期：只把这些键 patch 进 `bot.conf.override.toml`（没有这个文件就新建，权限 0600），校验通过后热更新内存配置。
7. 写入或热更新失败：覆盖文件回到这次写入之前（原先没有文件就删掉），提案退回。确认码在过期前还可以再用。成功之后同一码不能再用。

`#同意 <确认码>` 不会确认配置提案。`#同意配置 <确认码>` 也不会签发 QQ 动作。

---

## 明确不做

- 不改 `crates/yunxi-core`。
- 不让模型提交整份配置文本，也不提供改 `bot.conf.toml` 的工具。
- 不把 `prompt.system_prompt`、`prompt.private_prompt`、`prompt.persona`、密钥、`access_list`、MCP、世界传感器放进白名单。
- 不把自调并进 QQ 动作同意表，也不改管理端 120 秒 nonce。
- 不做键鼠、`PARTNER.md`、`pet_quiet`、fork session。
- 不部署，不改已经落在运行时覆盖里的提示词正文。
