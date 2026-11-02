# QQ 高风险动作分级同意 + TTL（设计草案）

> **状态：** 在办方案 · 2026-10-24 · 分级表仍是草案；第一期只落地了三个模型工具的单次闸（文末「已实现范围」），其余动作没有加闸

不接 LLM 同意对话，不把闸放进 `send_msg` / `delete_msg` / `dial_peer`，不改 `crates/yunxi-core`。键鼠控制同意、`PARTNER.md`+git、`pet_quiet`、fork session 不在范围内。本文是本仓库原创说明，不包含需要另授权的外部实现文本。

盘点日期以本文件提交时的 `main` 为准。每一行都能回到下面写明的函数；仓库里搜不到的 OneBot 写 API 集中在第 4 节，避免把「没做」写成「已有」。

---

## 1. 这篇草案要拍板什么

芸汐是 Kovi / OneBot 11 机器人。模型今天已经能以她的身份做几件对外可见的事：在当前会话说话、撤回自己刚发的消息、去另一个已授权群发言、给好友发私聊、给当前说话的人打电话。另有一批能力只存在于管理员命令或管理端，模型摸不到。

Coopanion 式同意要补的是第三道门，插在已有两道门之后：

1. **能不能碰到这个场合**：群白名单、私聊白名单、通话名单、好友列表（见第 6 节）。
2. **这一轮允不允许写**：`ToolAllowance`（`plugins/model/src/model/tool_access.rs` 的 `WriteScope` / `ToolAllowance`）。读过不可信文本之后，对外写工具会从清单里消失。
3. **主人是否明确同意这一类（或这一次）动作，以及这份同意是否过期**。这道门还不存在。

草案建议：低档不询问；中档以「当轮明确指令」为同意，只有少数类需要短时窗口；高档是单次确认窗，用过即废；禁止档永不从模型路径放行。

---

## 2. 盘点方法

写动作的定义：调用会改变 QQ 上别人看得到的状态，或改变「机器人接下来对谁、在哪说话」。只读的 `get_friend_list`、`get_group_member_list`、`get_group_list`、`get_group_info`、`get_image`、`get_forward_msg`、`get_login_info`、`get_status`、`get_version_info` 不进表。

OneBot 写调用在本仓库里只有三条，外加一条不走 OneBot、走通话桥的外呼/挂断：

| 平台动作 | 唯一（或主）出口 |
| --- | --- |
| `send_msg` | `MessageTransport::send` / `send_redacted` → `send_msg_with_backoff_bookkeeping`（`plugins/model/src/model/message_transport.rs`） |
| `delete_msg` | `recall_bot_messages` 的 `send_api_return("delete_msg", …)`，以及 `handle_recalled_message` 里的 `bot.delete_msg`（`plugins/model/src/model/recall.rs`） |
| `set_input_status` | `send_input_status`（`plugins/model/src/model/reply_pacing.rs`） |
| 外呼 / 挂断 | `qq_call::dial_peer` → `BridgeClient::dial`（`POST /v1/calls/dial`）；挂断 `BridgeClient::hangup`（`POST /v1/calls/hangup`）。注释写明 `dial_peer` 是 `#打给我` 与 `call.start` 的唯一外呼入口（`plugins/model/src/qq_call/mod.rs`） |

可见消息的段类型由宿主组装后仍走 `send_msg`：文字、`reply`（引用）、`at`、`image`（表情包 `base64://`）、`record`（语音 / 唱歌）。出站没有 `file`、`video`、`poke`、`forward`、`json`、`xml` 段。

「触达」列的含义：

- **模型工具**：`ToolRegistry::initialize` 注册，经 `execute_builtin` 执行。通话中若 `phone_tools_enabled`，`PhoneTools` 以 `ToolAllowance::Full` 挂同一张表（`plugins/model/src/qq_call/session.rs` 的 `PhoneTools::build`）。`#通话自检` 走 `PhoneToolMode::Rehearsal`，有副作用的只记录不执行。
- **回复字段**：模型填 `quote_message_id` / `at_user_ids` / 语音 / 表情，宿主清洗后由 `execute_reply_plan` 或 Core 投递 `outbound_message` 发出。
- **确定性命令**：`#…` 在进模型之前处理。非管理员会被静默丢掉（`is_restricted_command`）。
- **调度器**：到点才发，创建那一刻模型可能参与过。
- **管理端**：HTTP，会话 cookie，模型不可达。
- **不可达**：代码里没有这条调用。

---

## 3. 动作表

档位与 TTL 是建议，不是现码。低档的 TTL 写「不适用」表示不设同意闸。

### 3.1 会打到 QQ 的写动作

| 动作 | 调用入口 | 现有确认 / 白名单 | 建议档 | 建议默认 TTL | 触达 | 备注 |
| --- | --- | --- | --- | --- | --- | --- |
| 当前会话文字回复 | `execute_reply_plan`（`model/message_actions.rs`）；Core 投递 `QqDelivery::execute` → `outbound_message`（`yunxi/delivery.rs`）；底层都是 `MessageTransport::send`。管理员 `#系统信息` / `#健康检查` 走 `send_sys_info` / `send_health_status`，同样是当前会话的 `send_msg` | 群发送前 `group_access::authorize_group_send`。私聊靠 Kovi 好友白名单挡事件，发送时不再查一次名单。`ToolAllowance` 在工具跟进轮收窄对外写。`#系统信息` 仅管理员 | 低 | 不适用 | 回复字段；命令回执。主动开口与提醒另见下行 | 群/私聊都有。谁都能触发「她回复当前对话」，但是否开口由现有注意力/授权决定。这是她的本职，套同意会让每句话都停 |
| 引用某条消息 | `sanitize_reply_action_for_sender` 过滤 `quote_message_id`，`build_outbound_message` / `outbound_message` 写 `reply` 段 | 只能引用本会话候选列表里的 `message_id`。私聊默认丢掉「引用刚刚那一条」 | 低 | 不适用 | 回复字段 | 仅当前群或当前私聊。不能引用任意历史 id |
| @ 指定群成员 | `group.members.search` → `at_user_ref`；`sanitize_reply_action_for_sender` 还原成真实 QQ；`build_outbound_message` 写 `at` 段。上限 `MAX_AT_USERS = 8` | 候选白名单。对不上 ref 的 id 丢掉。没有把 `qq=all` 写进出站段的路径 | 低 | 不适用 | 回复字段；搜索工具只在群聊 | 只在群。@ 的是当前群成员，不是全员 |
| 当前会话发表情包 | 模型标签 → `sticker_library::build_sticker_segment`（`image` + `base64://`），贴在 `execute_reply_plan` / `outbound_message`。管理员命令 `#发表情` → `handle_sticker_library_command` | 标签必须命中素材库文件名。`#发表情` 是受限命令，仅管理员。不转发别人的图，不发商城 `mface` | 低 | 不适用 | 回复字段；另有管理员命令 | 群/私聊。图片发不出就退回文字或跳过空气泡 |
| 当前会话语音 | `voice_reply::build_voice_message` 产 `record` 段，`file://` 指向 NapCat 可见路径 | 合成失败退回文字。与引用、@、表情互斥（`record` 整条替换） | 低 | 不适用 | 回复字段 | 群/私聊。承载方式，不是另一条社交动作 |
| 当前会话唱歌 | `sing_reply::build_sing_message`，失败则 `voice_reply` 念歌词，再失败退文字 | 与语音同一出口 | 低 | 不适用 | 回复字段 | 同上 |
| 私聊「正在输入」 | `TypingIndicator::start` → `send_input_status` → `set_input_status` | 配置 `reply_pacing.enabled` 且 `input_status`。只在私聊停顿窗口刷新 | 低 | 不适用 | **模型不可达**（宿主装饰） | 群聊没有这条（NapCat 实现写死 C2C）。失败只打 DEBUG，不挡回复 |
| 撤回自己刚发的消息 | 工具 `message.recall` / `message.recall_candidates` → `recall_own_messages` → `recall_bot_messages` → `delete_msg`。常量 `BOT_RECALL_WINDOW_SECS = 110`，一次最多 8 条 | id 必须在本会话机器人发送白名单内，且未超过约 110 秒。`WriteScope::UserScoped`：跟进轮仍可用。不能撤别人的消息 | 中 | 不持久化。当轮明确说「撤回」即同意。模型自发撤回若要闸：单次、2 分钟、绑定 `message_id` | 模型工具（群/私聊/通话工具表） | 群和私聊同一实现。窗口只有约两分钟，同意往返一旦超过窗口，动作会自然失败，应如实说撤不了，而不是再等主人 |
| 用户撤回后连带删掉自己的在途回复 | `recall_notice_event` → `handle_recalled_message` → `bot.delete_msg` | 只删「回复来源就是这条被撤消息」的已发送气泡 | 低 | 不适用 | **模型不可达**（跟随对方的撤回通知） | 群 `group_recall`、私聊 `friend_recall` / `private_recall`。这是清理，不是她主动撤 |
| 跨群发纯文本 | 工具 `group.message.send` → `agent_runtime::execute_send_group_message`，或通话里无 `source_message_id` 时直接 `send_tracked_plain_text`。命令 `#群问答` 同一控制面 | 仅主管理员、仅私聊（通话里目标会话也被标成私聊）。目标群必须在 `kovi_bot_authorized_groups` 且机器人仍在群内。`revalidate_tool_effect` 在发送前再查一轮。带 `collect_replies_minutes` 时还会建收集任务 | 高 | 单次、10 分钟、绑定 `group_id` + 正文指纹。用过即废 | 模型工具（主管理员私聊或主管理员通话）；群里的 `#群问答` 命令被忽略 | 观众不在当前对话里。通话里不能收集回复。定时任务清单里没有这个工具 |
| 跨群问答的私聊汇报 | `agent_tasks::dispatch_due` → `send_tracked_message_with_revalidation_guard`，目标 `Private(task.actor_user_id)`，发送前 `authorize_main_admin_commit` | 汇报对象必须仍是主管理员。群授权丢了会失败任务 | 中（第一期不另设闸） | 不适用。同意若要做，做在创建那一次，到期不再问 | **模型不可达**（调度器）。创建任务的那一步是高档跨群发送 | 发回给下命令的主人，不是发到群里 |
| 给好友发私聊 | 工具 `private.message.send`；找人用 `private.contacts.search` → `get_friend_list`（只读） | 仅主管理员、仅私聊或通话。`friend_by_user_id`：不在好友列表就拒绝。正文最多 1000 字 | 高 | 单次、10 分钟、绑定 `user_id` + 正文指纹 | 模型工具 | 对方没在这次对话里。好友列表是安全边界，不是主人同意 |
| 提醒到期后的 `send_msg` | `reminder.create` 登记；`reminders::dispatch_due` → `send_tracked_message_with_revalidation`，`OutgoingSource::Reminder` | 创建时绑定当前群或当前私聊、当前用户。定时任务轮不能再创建/取消提醒。群若后来被取消授权，发送路径仍会撞上群授权 | 中（问在创建，不问在投递） | 创建：单次、10 分钟、绑定参数指纹。投递：不再问 | 创建是模型工具（谁都能在当前会话提出）；投递是调度器 | `kind=task` 到点还会跑一次模型再把结果发回同一会话。第一期不要在投递时再拦，否则人睡着了提醒就废了 |
| 持续监测命中后的私聊通知 | `agent.run.create` 登记；`agent_runs::begin_notification` 发到 `run.owner_user_id` | 仅主管理员私聊可创建。URL 限制公网 HTTP(S)、标准端口。取消走 `agent.run.cancel` | 中（问在创建） | 同提醒：创建单次 10 分钟；通知本身不再问 | 创建是模型工具；通知是调度器 | 通知回到主人自己，不向第三人发言。监测本身会对外发 HTTP GET，那不是 QQ 动作 |
| 主动开口 | `proactive_chat` 的 `initiate_group_chat` / `initiate_private_chat` / `try_initiate_main_admin_chat`，经 Core 规划后仍走投递 | 群必须仍在白名单；有冷却、日额度、安静承诺、场合打扰代价。主人那条有单独额度 | 中（第一期不套同意闸） | 不适用 | **模型工具不可达**（调度器 + Core） | 套「每句都问主人」会取消主动开口。维持现有限频 |
| 外呼（打电话） | `call.start` → `start_call` → `qq_call::dial_peer` → `BridgeClient::dial`。命令 `#打给我` / `#打电话给我` → `request_outgoing_call` → 同一个 `dial_peer` | 目标不是模型参数：工具路径只能打给本轮 `actor_user_id`。对方须在通话名单（主人、副管理员、`#授权通话`）。另有静默时段、频次、`outgoing_enabled`、已在通话中。桥受理后还要等 AVSDK 回执 | 高 | 单次、5 分钟、绑定对方 QQ。`#打给我` 这条命令本身就是同意，不再弹第二层 | 模型工具（`qq_call.enabled && outgoing_enabled` 才注册）；管理员私聊命令。名单里的非管理员发 `#打给我` 会被静默丢掉 | 群聊里工具打给的是发言者本人。定时任务明确排除 `CallStart`。响铃比一条消息更难忽略 |
| 挂断当前通话 | 通话回复里出现 `[[挂断]]` / `[[HANGUP]]`（`wants_hangup`）后，会话收尾调用 `BridgeClient::hangup` | `qq_call.hangup_enabled`（默认开）。只挂当前这一通 | 中 | 与本次通话同寿，不跨通，不写成长 TTL | 通话模型。`#通话自检` 不执行 | 对方已经在电话里。挂断失败只告警 |
| 发给主人的运维私聊 | `report_empty_reply_incident`、`report_vision_failure`（`owner_user_id`）；表情候选 `sticker_memory::notify_candidate`；漏接 `qq_call::notify_missed_call`（这里用的是 `get_main_admin`，不是规范主人解析） | 多数带 `【系统】` 前缀，10 分钟合并。漏接还有 `notify_missed_calls` 开关与幂等键 | 低 | 不适用 | **模型不可达**（故障/调度通知） | 发到主人私聊，不是发到出事的那个群。第一期不询问，否则故障通知会卡在同意上 |

### 3.2 改变「接下来对谁说话」，但不是 OneBot 群管 API

这些都不调用 `set_group_ban` / `set_group_kick` / `set_group_card`。模型若说出「禁言他」「踢他」「改名片」，今天没有对应工具。

| 动作 | 调用入口 | 现有确认 / 白名单 | 建议档 | 建议默认 TTL | 触达 | 备注 |
| --- | --- | --- | --- | --- | --- | --- |
| 暂停本群自动回复 | `#禁言` → `group_pause_command` → `set_group_paused(true)`（内存 + Redis `group_paused`）。工具 `group.pause` 同一函数 | 仅管理员，仅群聊。非管理员命令静默。暂停后非管理员回合不再走模型；管理员仍可 `#结束禁言`。工具跟进轮在 `ToolAllowance::UserScoped` 下**不能**调用它（`WriteScope::Outbound`） | 中 | 命令即同意，不二次确认。模型工具若加闸：单次、5 分钟、绑定 `group_id` | 管理员命令；管理员在群里的模型工具 | 名字叫禁言，效果是她自己闭嘴。QQ 对成员的禁言不存在 |
| 恢复本群自动回复 | `#结束禁言` 或 `group.resume` → `set_group_paused(false)`，并清掉发送被拒退避 | 同上。群处于暂停时，工具清单里只留 `group.resume` | 中 | 同暂停 | 同暂停 | 可逆 |
| QQ 风控/禁言导致的发送退避 | `send_msg` 被拒 → `send_guard::record_rejection`；`is_group_paused` 把它和 `#禁言` 或在一起 | 无主人确认。成功发送或显式 `#结束禁言` 才清 | 低 | 不适用 | **模型不可达**（平台拒绝的副作用） | 这是退避，不是她去禁言别人 |
| 授权 / 取消授权群 | `#授权群` / `#取消授权群` → `group_access::handle_command` → `update_group` → Postgres `kovi_bot_authorized_groups` + `apply_groups` → `set_plugin_access_control_list` | 受限命令，管理员可执行（不必是主人）。无二次确认短语。白名单整体覆盖写 | 高 | 今天命令即同意。**禁止**做成模型工具。若将来有工具：单次、5 分钟、绑定群号 | **模型不可达**（群聊或私聊的管理员命令） | 决定机器人在哪些群接收事件、能否发言 |
| 授权 / 取消授权好友（私聊白名单） | `#授权好友` / `#取消授权好友` → `update_friend` → `kovi_bot_authorized_friends` + `apply_admins` 里对好友名单的 `set_plugin_access_control_list` | **仅主人**（`command_requires_main_admin`）。这不是 QQ「加好友」，只是允许该号的私聊事件进入插件 | 高 | 命令即同意。禁止模型工具。若有工具：单次、5 分钟、绑定 QQ | **模型不可达** | 副管理员不能改这张表 |
| 授权 / 取消管理员 | `#授权管理员` / `#取消授权管理员` → `update_admin` → `kovi_bot_authorized_admins` + `set_deputy_admins` | 仅主人。主管理员不能把自己写入副管理员名单 | 禁止（对模型） / 高（对主人命令） | 命令即同意，不设可复用窗口。永不向模型暴露 | **模型不可达** | 副管理员能下 `#禁言`、`#授权群`、`#授权通话`。把这件事交给模型等于交出发号权 |
| 授权 / 取消通话 | `#授权通话` / `#取消授权通话` → `update_caller` → `kovi_bot_authorized_callers`，并 `publish_caller_allowlist` 写桥可读 JSON | 管理员即可（不要求主人）。主人与副管理员默认在有效名单里。未授权来电必须在接通前拦住 | 高 | 命令即同意。禁止模型工具 | **模型不可达** | 名单决定谁的电话会响到机器人、以及 `dial_peer` 肯拨给谁 |
| 删除我的数据 | 私聊 `#删除我的数据` 先回提示，`#删除我的数据 确认` → `delete_private_user_data` | 两步固定短语，无 TTL。任何私聊用户可删**自己的**数据（这条不是受限命令） | 高 | 保持两步短语，**不要**改成「30 分钟内可删」 | **模型不可达** | 删的是记忆/身份/关系，不是 QQ 好友关系。无过期：过一会儿另发一句「确认」今天仍会执行，这是现码的缺口，见第 5 节 |
| 删除本群数据 | 群内 `#删除本群数据` / `#删除本群数据 确认` → `delete_group_data` | 两步短语。仅管理员，仅群 | 高 | 同私聊删除 | **模型不可达** | 同上 |

### 3.3 管理端写配置

管理端在 `plugins/model/src/admin/mod.rs` 的 `router`，`auth::require_session` 之后才写。模型与 QQ 对话都进不去。

| 动作 | 入口 | 现有确认 | 建议档 | TTL | 触达 |
| --- | --- | --- | --- | --- | --- |
| 改 `bot.conf.toml` / `bot.conf.override.toml` / `kovi.conf.toml` / `kovi.plugin.toml` | `PUT /api/config/file/{name}` → `config_api::write_raw`；`POST /api/config/patch`；`POST /api/config/restore` | 先校验再落盘，写前备份。密钥打码写回会还原。`world_sensors.sensors` 与 `tools.mcp_servers` 的内容变化必须带一次性 nonce（`require_host_execution_confirmation`，`CHALLENGE_TTL = 120` 秒，`admin/auth.rs`）。指纹不符、过期、复用都拒绝 | 高（宿主执行面） / 中（其余配置） | **沿用 120 秒 nonce，不并入 QQ 同意表** | 管理端 |
| 热重载 | `POST /api/config/reload` | 会话 | 中 | 不适用 | 管理端 |
| 切换模型 / 删 profile | `POST /api/model/apply`，`DELETE /api/model/profiles/{id}` | 会话 | 中 | 不适用 | 管理端 |
| 表情包上传 / 删除 | `POST /api/stickers`，`DELETE /api/stickers/file/{name}` | 会话。上传的是本地素材，发到 QQ 仍走第 3.1 节的表情包行 | 低 | 不适用 | 管理端 |
| OAuth 账号增删切换 | `oauth_api` 的 login / complete / activate / remove | 会话；凭据在 `runtime/oauth.json` | 高 | 不适用（不进 QQ 同意） | 管理端 |
| 任务注册 / 运行 / 换预算、资产切换、标注、真值探针、等候室收回 | `task_api`、`truth_api`、`annotation_api`、`waiting_room_api` | 会话 | 中 | 不适用 | 管理端 |

`bot.conf.override.toml` 的合并、路径、备份隐藏规则保持现状。同意记录不得写进这个文件，也不得改变「覆盖层叠在主配置之上」的语义。

模型自调配置不走上面这张管理端表，也不并进 QQ 动作同意表。窄域白名单、`#同意配置` 和「只 patch 覆盖文件」见 [`docs/self-config.md`](self-config.md)。`#同意` 仍然只签发跨群发言、好友私聊和外呼，确认之后不写配置。管理端改 `world_sensors.sensors` / `tools.mcp_servers` 继续用 120 秒 nonce。

MCP：`tools.mcp_servers` 里 `allowed_tools` 点名的远程工具可以有任意副作用。`read_only` 服务器会丢掉未明确只读的工具；名字像 `send` / `delete` / `approve` 的会被 `tool_name_looks_destructive` 当成破坏性。它们不是 QQ 动作，第一期不折进动作类。若以后要闸，默认高档单次，不能因为远程描述写得温和就降档。

### 3.4 仓库里没有的动作（禁止虚报）

全库检索没有下列 OneBot 写 API 的调用，也没有出站 `poke` / `file` 段。模型、命令、调度器、管理端今天都到不了。建议档一律 **禁止**：将来若要做，先改本表并单独立项，默认不向 LLM 开放。

| 常被想成「机器人能做」的事 | 仓库事实 | 建议档 |
| --- | --- | --- |
| 戳一戳别人 | `poke.rs` 只解析**打进来**的通知（`parse_poke_notice` / `handle_notice`），唤醒策略是回复或不回复，不回戳 | 禁止 |
| QQ 禁言、全员禁言 | 无 `set_group_ban` / `set_group_whole_ban`。现有「禁言」见 3.2 | 禁止 |
| 踢人、退群、设群管理员 | 无 `set_group_kick` / `set_group_leave` / `set_group_admin` | 禁止 |
| 改群名片、头衔、群名、群头像 | 无 `set_group_card` / `set_group_special_title` / `set_group_name`。群名片只在 `group.members.search` 里被**读取** | 禁止 |
| 同意/拒绝加好友、入群 | 无 `set_friend_add_request` / `set_group_add_request`。`#授权好友` 只改插件白名单 | 禁止 |
| 设精选 / 取消精选 | 无 `set_essence_msg` / `delete_essence_msg` | 禁止 |
| 传文件 | 无 `upload_group_file` / `upload_private_file`，出站不组装 `file` 段。入站 `file` 段只变成占位文本 | 禁止 |
| 点赞、删除 QQ 好友、改资料 | 无 `send_like` / `delete_friend` / `set_qq_profile` | 禁止 |
| @全体 | 入站会把 `qq=all` 当成「在点她」。出站 `@` 只接受候选表里的数字 QQ，最多 8 人 | 禁止 |
| 键鼠控制 | 无对应入口 | 禁止，且明确不做 |

---

## 4. 四档怎么用

| 档 | 含义 | 默认 TTL 形态 |
| --- | --- | --- |
| 低 | 当前会话里对方已经在等的可见回复，或纯装饰。不询问 | 无记录 |
| 中 | 只动本会话或她自己刚发的内容，可逆或窗口极短。主人（或有权下这条命令的管理员）**当轮说出的明确指令**就是同意 | 多数不落库。若落库：单次、分钟级、绑定目标 |
| 高 | 以她的身份对「当前说话的人以外」产生效果，或改变谁能进入机器人。每次单独同意 | 单次确认窗。过期或用过都作废，不能变成「接下来 N 分钟随便做」 |
| 禁止 | 不执行，也不提供模型工具。主人在 QQ 里说「同意」也不够 | 无 |

两个容易混的边界：

- **命令即同意**适用第 3.2、3.3 节里已经由人敲下来的 `#` 命令和管理端按钮。再套一层 QQ 同意，管理员会失去现在就能用的控制面。
- **模型工具即待确认**适用第 3.1 节里档位为高、且触达列含「模型工具」的行：`group.message.send`、`private.message.send`、`call.start`。`#打给我` 不在此列。

中档里建议真正落库的只有：模型在没有当轮明确指令时自行提出的撤回、以及（若评审认为命令还不够）模型调用的 `group.pause`。默认倾向是连这两条也先用「当轮指令」，因为撤回窗口只有 110 秒，多一轮询问常常直接过期。

---

## 5. 同意记录（形状，未建表）

放在宿主（`plugins/model` 的存储），不进 `yunxi-core` 的状态、效果范围或规划器。下面是评审用的字段，不是要在本 PR 建的表。

| 字段 | 含义 |
| --- | --- |
| `id` | 记录 id |
| `grantor_qq` | 同意时的主人 QQ。使用时必须仍是当前主人 |
| `grantor_person_id` | 若配置了 `[identity].owner_person_id`，记那个人。未配置则为空，退回 Kovi 主管理员 |
| `action_class` | 稳定 id，与第 3 节行对应，例如 `qq.group.message.send`、`qq.private.message.send`、`qq.call.dial`、`qq.message.recall` |
| `mode` | `single_use` 或 `class_window`。高档只用 `single_use` |
| `scope_kind` + `scope_id` | `group` / `user` / `call` / `conversation`，加目标号 |
| `payload_fingerprint` | 高档必填。对目标 id 与规范化正文（或拨号对象）做哈希。换一句正文就是另一次同意 |
| `expires_at` | 绝对时间 |
| `consumed_at` | `single_use` 执行成功（或已提交且结果不确定）时写上 |
| `created_at` | 同意时间 |

谁能写入：只有主人。副管理员可以下 `#授权群`，但不能签发这份记录。

过期与作废：

- `now >= expires_at`：视为不存在。动作不执行，不自动续期，不降级成照样发送。
- `single_use` 已有 `consumed_at`：同样视为不存在。
- 发送结果不确定（`MessageTransport` 已有的 indeterminate）：记为已消费，避免超时后重试再发一条。这与现有「不确定就不要重发」一致。
- `[identity].owner_person_id` 改绑、或规范主人不再对应唯一 QQ：该主人名下全部记录失效（失败即关闭）。
- 群被移出白名单、好友被删出名单、通话授权被取消：**不必**扫这张表。现有 `authorize_group_send`、`friend_by_user_id`、`caller_is_allowed` 仍在执行前生效。两道门都过才执行。
- 删除数据继续用两步短语。若要补 TTL，只建议给「确认」这句话本身加短窗口（例如 10 分钟内必须发来第二句），**不**授权一段时间任意删除。这是现码缺口的修法提议，本 PR 不改命令。

过期之后调用方看到的行为（将来实现时）：工具返回失败说明，写明需要主人重新同意；不重试；不把失败说成已经发出。文案与对话流不在本草案里设计。

---

## 6. 与 access_list、主人身份的关系

主人决议与 Kovi 主管理员的关系已经在 `plugins/model/src/model/utils.rs`：

- `is_main_admin` / `canonical_owner_matches`：配置了规范主人则只认主人 QQ；没配置才退回 `RuntimeBot::get_main_admin`。
- `authorize_main_admin_commit`：副作用边界上再查一次，规范主人路由会钉住到提交完成。
- `owner_user_id`：通知发给谁。规范主人没有唯一 QQ 时失败即关闭，不偷偷改发给别的管理员。
- `is_bot_admin`：主人或 Kovi 管理员列表。副管理员能禁言、授权群、授权通话，不能授权好友、不能授权管理员、不能跨群发言。

白名单在 `plugins/model/src/group_access.rs`，Postgres 为源，再写回 Kovi：

| 表 | 作用 | 谁能改 |
| --- | --- | --- |
| `kovi_bot_authorized_groups` | 哪些群的事件进插件、哪些群可以发言 | 管理员 |
| `kovi_bot_authorized_friends` | 谁的私聊事件进插件 | 主人 |
| `kovi_bot_authorized_admins` | 副管理员 | 主人 |
| `kovi_bot_authorized_callers` | 谁能打进来、谁能被 `dial_peer` 拨到 | 管理员 |

同意记录回答的是「这一次效果现在能不能发生」。白名单回答的是「这个场合允不允许机器人出现」。互不替代。

例子：主人同意向群 123 发一句指定正文，10 分钟内有效；若这 10 分钟里群 123 被移出白名单，`authorize_group_send` 仍然拒绝。反过来，群在白名单里也不等于模型可以随时往里发言。

---

## 7. 将来闸放哪（本 PR 不放）

第一期已经按下面三个调用点落地，见文末「已实现范围」。设计当时没有放闸。

不要放进 `MessageTransport::send` 或 `dial_peer` 内部。那两个是所有文字回复和 `#打给我` 的汇合点，放进去会把低档回复和「命令即同意」一起闸住。

将来只在分类好的调用点、排在现有 `revalidate_tool_effect` / `authorize_main_admin_commit` **之后**、平台调用之前：

- `execute_builtin` 的 `GroupMessageSend`、`PrivateMessageSend`、`CallStart`
- 若中档撤回也要闸：`recall_bot_messages` 的循环内、`delete_msg` 之前
- 若模型路径的 `group.pause` 要闸：`execute_builtin` 的 `GroupPause` / `GroupResume`

`#` 命令分支（`model/group.rs`、`model/private.rs`）不经过这些点。

`yunxi-core` 继续只声明效果范围（读 / 自己的状态 / 对外）。「主人同意了没有」是宿主事实。

---

## 8. 明确不在范围

以下是设计草案当时的非目标。同意闸的第一期已经落地，见文末；这一节其余各项仍然不做。

- 三个模型工具以外的同意存储、查询和确认对话。第一期只覆盖文末那三行。
- 改 `MessageTransport::send`、撤回、`dial_peer`、白名单或管理端写配置的行为。`#打给我` 仍直接外呼。
- 改 `bot.conf.override.toml` 的语义、路径或备份规则。
- 改 `crates/yunxi-core`。
- 键鼠同意。
- `PARTNER.md` 与 git 工作流、`pet_quiet`、fork session。
- 第 3.4 节那些不存在的群管 API。本草案不设计它们的参数。
- 把 MCP、世界传感器命令、主动开口、提醒投递并进第一期同意闸。
- 部署。

---

## 9. 评审时请拍板的点

1. 高档是否同意「单次 + 正文指纹 + 10 分钟（外呼 5 分钟）」，拒绝「一段时间内该类动作随便做」。
2. 撤回要不要闸。倾向：当轮指令即同意，不落库，避免 110 秒窗口被确认往返吃掉。
3. `#删除…确认` 要不要另加 10 分钟确认窗。本草案只指出今天没有过期。
4. 副管理员维持现状（能改群白名单和通话名单，不能签发同意记录）。
5. 主动开口、提醒投递、跨群汇报、监测通知第一期不询问。反对的话需要单独说它们停在哪一步，否则功能会断。

---

## 已实现范围

第一期只给三个**模型工具**加了单次同意闸。闸在 `plugins/model/src/model/tool_access.rs` 的 `execute_builtin`，排在 `revalidate_tool_effect` 之后、平台调用之前：

| 工具 | 挂载点 | 动作类 | 默认 TTL |
| --- | --- | --- | --- |
| `group.message.send` | `BuiltinTool::GroupMessageSend`：复核之后，`send_tracked_plain_text` 或 `agent_runtime::execute_action` 之前 | `qq.group.message.send` | 600 秒 |
| `private.message.send` | `BuiltinTool::PrivateMessageSend`：好友校验与复核之后，`send_tracked_plain_text` 之前 | `qq.private.message.send` | 600 秒 |
| `call.start` | `start_call`（只由 `BuiltinTool::CallStart` 调用）：复核之后，`qq_call::dial_peer` 之前 | `qq.call.dial` | 300 秒 |

没有放进 `MessageTransport::send` 或 `dial_peer`。`#打给我`、`#群问答`、`#禁言`、管理端写配置都不经过这道闸。

可选配置（缺省即上表，不写进 `bot.conf.override.toml` 也不会改变覆盖层语义）：

```toml
[consent]
group_message_ttl_secs = 600
private_message_ttl_secs = 600
call_ttl_secs = 300
```

三个键都要在 30 到 3600 秒之间。写成 0 不会把闸关掉。

**签发。** 只有主人。模型调用被拒绝时，工具结果里带一个 8 位确认码，绑着动作类、目标、正文指纹（外呼没有正文，指纹是通话对端；跨群还会带上是否收集回复）。确认码的有效期和动作窗口一样，重复同一次请求不会把确认码往后延。主人在私聊发送 `#同意 <确认码>`。副管理员和非主人发了也不签发，确认码仍然留给主人。过期的码不会补签，也不会把旧记录的 `expires_at` 往后推。签发成功后，从确认时刻起再开一段同样长度的单次窗口。

**消费。** 工具在调用 `send_tracked_plain_text`、`execute_action` 或 `dial_peer` 之前把记录标成已消费。对得上的同意用过一次就不能再用。过期、指纹不符、已消费、主人 QQ 或 `owner_person_id` 对不上：不执行、不续期、不改发。发送结果不确定时也已经消费，避免超时后重试再发一条。模型看到的是明确的失败或待确认说明，不是静默成功。

记录在宿主进程内存里（`plugins/model/src/model/consent.rs`），字段包括谁同意、动作类、目标、正文指纹、`expires_at`、是否已消费。重启即失效。不进 `yunxi-core`。
