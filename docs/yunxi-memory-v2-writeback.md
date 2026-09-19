# Core 回合的记忆写入（Memory v2 双写的下半截）

> **状态：** 在办方案 · 2026-09-18 · Core 回合记忆写入的下半截；含实测证据

## 问题

`docs/yunxi-core-v1.md` §63 写的双写策略是「写 new memory + 保留 legacy write」。落地时只做了
**一半**：Core→legacy 的兼容投影有了（`memory_store.rs::remember`），但聊天记忆的**写入仍全在
V1**（`model/utils.rs` 的 `MEMORY_REPOSITORY`，写 `kovi_bot_memories`）。Core 接管回复之后：

| 事实 | 数据 |
|---|---|
| Core 是线上回复主力 | 今天群聊发出 80 条，V1 只处理 4 个回合（Core 决策 88 次） |
| Core 读 legacy 是**前缀**匹配 | 群只读 `group_chat%`、私聊只读 `private_chat%`（`memory/mod.rs:1618`） |
| 读不到的有 | `group_observation` 656、旧格式 `private` 32、`proactive_group_chat` 5——比读得到的（`group_chat` 574 + `private_chat` 99 = 673）还多 |
| `group_chat` 只有 V1 回合会写 | 主群最近 3 天只新增 9 条；最近 32 条跨 8/29–9/13 |
| Core 不写任何长期记忆 | `yunxi_memories` 至今 1 条（global 世界事实），conversation/person 作用域 0 行 |
| 短期兜底很薄 | Core 提示词只带最近 8 条群消息（`MAX_CORE_RECENT_GROUP_MESSAGES`）≈ 1 小时 28 分 |

后果：**1.5 小时以前、且不是 V1 回过的对话，对 Core 等于没发生过**；新对话不进长期记忆
（只有 Mind 情节进，423 条且是活的）。记忆页那 1367 条里她能读到的只有 673 条
（`group_chat` + `private_chat`），而且这部分还在停止增长。

## 目标 / 非目标

**目标**：Core 回合重新产出长期记忆，且新旧两表同时增长——召回立刻生效，记忆页/人物页不再是
"只有旧数据"。

**非目标**（本轮不做，避免把一次修复变成一次重构）：

- 不改召回策略：前缀匹配保持原样（放宽到作用域会把 1222 条短噪音灌进上下文）；
- 不做历史迁移：那是 `yunxi-memory-migrate`（离线、按批次、可回滚）；
- 不让模型自己决定"记什么"：那要给 Core 加 `StateUpdateProposal::Memory`，见「分步」第 3 步。

## 设计

### 1. 写什么：一轮 = 两条，且只有真的回了才写

与 V1 的 `group_chat` 语料同形，保持语料同质：

```text
[HH:MM:SS] 称呼: 对方正文     ← 收到的
芸汐: 她说出去的话            ← 发出的
```

- **只有投递成功（`ActionPortOutcome::Delivered`）才写**。Core 决定沉默的回合什么都不写——
  保持"她参与过的对话"这个语义，与旧 `group_chat` 完全一致。
- **不写未回复的观察流**：`group_observation` 继续由 Host 那条分支写（今天的量：主群 579 条）。
  它们读不到不是本轮要解决的问题，硬塞进召回只会让上下文变吵（文档自己写着"她的记忆语料
  大多是短群聊噪音"）。**2026-09-14 晚修订**：Core 路自己判沉默的回合补写一条低重要度的
  入站行——它不是这条观察流，理由与取值见文末「第 4 步」。
- **主动消息（autonomous tick）本轮不写**：它没有"入站行"，语义上不是"她回的"。
  （2026-09-18 复核：这一条仍然成立——主动发送走 `主动关心:` 那条独立路径，
  与投递路径的暂存无关；当天 `主动关心:` 记忆 0 条，说明那条路自己也有静默失败，
  已按同一口径补了日志待观察。）
  V1 时代它写的是 `proactive_group_chat` / `proactive_private_*` 语料（全库目前只有 5 条），
  量极小；补它要额外解析私聊会话 → person，留作下一步。

### 2. 作用域与兼容投影

写入走 `PostgresMemoryStore::remember`，适配器会自动生成 legacy 投影（这是现成的那半截）：

| 会话 | v2 作用域 | legacy 投影（自动） | Core 召回 |
|---|---|---|---|
| 群聊 | `Conversation(conversation_id)` | `context='group_chat'`, `subject=群号` | ✅ 前缀 `group_chat` |
| 私聊 | `Person(person_id)` | `context='private_chat'`, `subject=QQ` | ✅ 前缀 `private_chat`；人物页也能数到 |

私聊选 **Person** 而不是 Conversation：与旧语料同形（V1 的私聊记忆就是 subject=QQ）、人物页
计数口径不用改。适配器在"这个人的 QQ 身份不唯一"时会自己退化成只写 v2（`UnsupportedScope`
分支），不需要我们加判断。

### 3. 落点：ingress 暂存 + 投递成功落库

两个位置各写一半，各自都有完整信息，不需要跨层传参：

1. **入站暂存** —— `bridge.rs::resolve_and_submit_inner`（那里已有 `InboundMessage`：正文、
   称呼、`person_id`、`conversation_id`）。事件是宿主自己构造的（`WorldEvent::message_received`），
   所以 `event.id()` 已知；把渲染好的入站行按 **`EventId`** 放进一个有界的进程内暂存
   （`Arc<StdMutex<...>>`，沿用 `FamiliarityCache` 那种做法，容量 256，LRU 淘汰）。
2. **落库** —— `bridge.rs::run_runtime` 的 `Planned` 分支：现有代码已经在
   `CognitiveIntent::SendMessage` 对应 `ActionResult::Executed { outcome: Delivered }` 时做
   conversation continuation 登记，在同一处取出暂存行 + `intent.content`（正文在意图里，
   `ActionPortOutcome` 不带正文），调写入模块。`RuntimeObservation.event_id` 就是暂存的键。

暂存天然做了"所有权"过滤：只有交给 Core 的事件才会进暂存，Host 回合不受影响。

**为什么不用 Core 的 `StateUpdateProposal`**：那要给 Core 契约加 `Memory` 提案——planner schema、
校验、快照、序列化兼容、一大批测试全要动。宿主侧写入能以最小改动先恢复数据流；让模型自己
决定记什么是第 3 步的事。

### 4. 重要度与保留

- v2 `importance = 40`（legacy 投影 = 4，与历史 `group_chat` 平均 5.5 同量级）。
- 低于保护阈值 70 → 30 天后随 `memory.retention_days` 自然老去；`max_entries = 50000` 只是
  失控保护，不是管理手段。
- 体量：按今天的量（群 76 条回复 + 私聊 19 条）× 2 ≈ **190 行/天**，30 天约 5700 行。

### 5. 幂等

- 进程内按 `EventId` 去重：一条入站只写一次，写成功即从暂存移除。
- legacy 侧本来就有（subject + context + 归一化正文）去重，重放只会合并。
- **跨重启可能重复一条 v2 行**——接受，并记进已知取舍：v2 是 append-only 的事实来源，重复
  一条的代价远小于"漏记一轮"；真要收口得给 `MemoryStore::remember` 加外部 id，那是契约变更。

### 6. 失败处理

- 写记忆失败**绝不阻塞回复**：`kovi::log::warn!` + 丢弃这一条（与 Core 其它 fail-soft 一致）。
- 暂存有界；进程重启丢暂存 = 那一轮不记（可接受，不补写）。

### 7. 开关与回滚

- 新配置 `memory.core_writeback_enabled`（`MemoryConfig` 加字段 + 默认值 +
  `bot.conf.example.toml` 补一行 + 跑 `tools/admin-docs/extract_config_docs.py` 重生成
  `config_docs.json`）。
- **回滚 = 关开关**：立刻停写；已经写入的行可按 scope/时间删（不碰旧表，也不影响召回正确性）。

## 测试

- 单元测试（`memory_writeback.rs::tests`）：两种正文渲染与旧语料同形、超长正文按字符截断
  （含"全是待转义字符"的最坏情况仍落在记忆限额内）、空回复不写、暂存有界且淘汰最旧。
- 落库那半截（`remember` → v2 + legacy 投影）由 `memory_store` 既有测试覆盖；本层没有再加
  DB 集成测试——CI 的 `#[ignore]` 清单要手工登记，同样的证据用发布后的线上验证更直接。
- 线上验证口径：发布后打一场对话，`yunxi_memories` 应出现对应作用域的新行，
  `kovi_bot_memories` 应出现同正文的 `group_chat` / `private_chat` 行；记忆页与人物页的数字
  跟着动；召回日志里的记忆条数不再是 0。

## 分步

1. **本次**：宿主侧写入 + 开关 + 测试（就是上面这套）。已完成并上线（`9a2fcfd`、`2458214`）。
2. **第 3 步：让模型自己决定记什么**——已完成，走的是内置工具而不是 Core 契约（见下）。
3. **之后**：观察一周召回质量；再决定观察流要不要也进 v2、要不要给 `remember` 加外部幂等 id。

## 第 3 步的实施：`memory.remember` 内置工具（而非 Core `StateUpdateProposal::Memory`）

原计划是给 Core 加 `StateUpdateProposal::Memory`，动手前对比两条路后改了主意：

| | **工具**（已采用） | Core 提案 |
|---|---|---|
| 改动面 | 一个 `BuiltinTool` 变体 + 执行分支 + 参数解析（约 150 行） | planner 契约：枚举、校验、序列化兼容、快照、一批测试，宿主提示词也要教模型输出新字段 |
| 模型反馈 | 有回执（"已记住…"），发错了当场知道 | 无，盲发 |
| 权限闸门 | 白拿现成的三道：工具结果跟进轮按**副作用波及范围**收窄（只放行只读与只影响本人的写，`memory.remember` 属于后者）、scheduled 名单、群禁言时只放行 `group.resume` | 要在 runtime 里重新实现作用域校验，否则模型能往任意会话写记忆 |
| 生效范围 | Core 与 V1 两条链路都能用 | 只有 Core |
| 代价 | 工具 schema 占几十个 token 的提示词 | 契约的长期维护成本 |

实施要点：

- **作用域只能由宿主推**：`ToolExecutionContext.destination`（私聊 QQ / 群号）→ 身份映射 → `MemoryScope::Person` / `Conversation`，模型无法指定写给谁。
- **参数一律不可信**：正文必填并收口到 1000 字；`kind` 只认 `fact` / `preference` / `event`，不认识就报错（不猜）；`importance` 缺省 50、越界夹到 0..=100。
- **写入口只有一处**：`execute_builtin` 只搬运参数，写入、作用域解析、回执文案都在 `yunxi/memory_writeback.rs`，与机械留档共用同一个 `write_memory`。
- **可审计**：每次自记都打一条 `[INFO] 模型自记记忆 scope=… kind=… importance=…: 正文`，她能自己记什么在 journal 里看得见。
- **开关**：`memory.model_memory_enabled`（默认开）。关掉=不提供工具，机械留档不受影响。
- **两点克制**：`importance ≥ 70` 的记忆不会被保留期清理，工具描述里明说"只在永远不该忘时才用"；定时任务不给这个工具（该记的时机是创建那一轮）。

## 已定的取值（2026-09-13 确认）

1. **私聊写 `Person` 作用域**（而非 `Conversation`）：与旧语料同形、人物页可数。
2. **重要度固定 40**（而非跟随 V1 的长度规则 2~5）：召回排序上与新语料同量级，且规则简单可解释。
3. **开关默认 `true`**，随下次发布生效：写入是纯增量、可随时关、可按时间删；先观察再开会让
   "数据继续丢"多持续一轮发布。

## 第 4 步：沉默回合也算"她读过"（2026-09-14 晚）

**触发**。按"她没回就不写"上线后回查：一条未点名消息被抽样进 Core、模型判完
`baseline=Silent reasons=[LowSocialValue]`，读也读了、判也判了，长期记忆里却什么都没有；
而同一时间**没被抽样**的噪声，Host 那条观察流反倒留了档。方向是反的：花了模型成本的那批
消失，没花成本的留着。

**边界（先纠正一个更早的说法）**。短期她并不瞎：Core 的群聊上下文来自运行时
`conversation.recent_events`（含所有 `MessageReceived`，TTL 1 小时）。断的是**长期**——
一小时后那些消息对她等于没发生过。

**取值**（三个都是 `[memory]` 下的开关）：

| 键 | 默认 | 理由 |
|---|---|---|
| `silent_turn_writeback_enabled` | `true` | 这是记忆完整性问题，不改任何行为判定；关掉即回到"只写投递成功的回合" |
| `silent_turn_importance` | `15` | legacy 投影 = 2，明显低于对话行的 4；召回是查询驱动的，低重要度让它们只在命中时浮上来，不与真实对话抢 `contextual_memory_limit` 的位置 |
| `silent_turn_hourly_limit` | `20` | 护栏针对"接续窗口内确定性放行"：热闹的群能在一小时里让大量未点名消息进入语义评估。超限只打日志、不落档 |

**实现**。落点仍是 `memory_writeback`：入站行在 ingress 暂存，回合收尾时取用——
投递成功走 `record_delivered_turn`（写「对方说的 + 她回的」），什么都没发出去则走
`record_silent_turn`（只写入站行，带 `silent_turn` 标签）。两条路径互斥地取用暂存，
同一轮不会被写两遍；主动消息没有暂存行，天然不受影响。

**2026-09-18 修正：投递路径不再"取走即销毁"。** 原文这里写的是"两条路径互斥地
`take_pending`"——那个写法对**多轮回合**是错的：一个回合会跑多轮（工具轮 + 跟进轮，
共用同一个 `event_id`），工具轮先把暂存消费掉、只写下入站行，跟进轮真正发出可见回复时
`take_pending` 已返回 `None`，于是**她那句话整条丢掉**（且是静默丢弃，没有日志）。
线上表现：她 15:39:43 发的照片不在历史里，下一轮便把自己发的照片说成"你发的"
（15:40:32「啊，看到你发的照片啦」）。当天量化：她实际发出约 20 条，历史里只有 10 条；
7 个回合调过工具。

现在的分工：投递路径用 `claim_pending`——第一次拿 `Fresh`（入站行），同一 `event_id` 的
后续轮拿 `FollowUp`（只补她那句），条目留到被容量淘汰；沉默路径仍用 `take_pending`
（它写完整条就结束，不会再有多轮），互斥性由 `inbound_written` 标记保证。取不到暂存时，
**手上明明有话**却说不出去了会记一行 warn（以前静默 `return`，所以这个缺口在日志里
完全看不见）；主动消息仍然没有入站行，保持安静。

**实测增量**（发布前 24 小时，5 个群）：群消息 899 → 走 Host 744 / 走 Core 155，其中没有投递的
75 条（按回合合并约 **70 条/天**）。作为对照，同期落库 `group_observation` 392 条/天、
`group_chat` 57 条/天。

**验证口径**：发布后 `journalctl -u kovi-bot | grep "silent turn memory"` 应能看到
`recorded`（含 `importance=15`）与超限时的 `skipped ... reason=hourly_limit`；
`kovi_bot_memories` 里应出现 `context='group_chat'`、`importance=2` 的新行。


## 第 5 步：稳定事实不再靠检索（2026-09-17）

**触发**。用户实测："那个人叫她以后叫他 xxx，现在又忘记了。"这一类不是"没写进去"，
而是**写了也留不住、在场也留不住**：

- 召回是**按这一轮这句话去找**（词面命中，或语义相似度过 0.45 阈值），再加一路
  "候选不足 32 条时用**最近的**记忆补满"（`backfill_recall_pool`，设计意图是背景管够）。
  所以一条稳定事实只在**它还新**的时候靠补满侥幸在场；对话一继续、它滑出最近窗口，就再也
  进不了上下文。重要度再高也没用——`importance` 只决定"留不留在库里"，不决定"进不进这一轮"。
- 低于保护阈值（70）的还会被 `memory.retention_days`（默认 30 天）清掉。普通回合的机械
  留档是 40，模型自记缺省 50，都在阈值下。

**做法**：把"必须一直遵守"的稳定事实单独作为一类——`MemoryKind::Profile`——走**另一条取数
路径**，而不是调召回参数：

| | 普通回忆 | 档案（profile） |
|---|---|---|
| 取数依据 | 文本相似度 + 最近窗口补满 | **作用域 + 类别**（`MemoryQuery::profile`），不看文本 |
| 每轮是否在场 | 只有被搜到/被补满时 | **每轮无条件**（有界：`MAX_PERSON_PROFILE_FACTS` = 12） |
| 提示词形态 | `Core memory context:` 里的一行背景 | 独立一段 + "**必须一直遵守**"的说明 |
| 重要度 | 40 / 50，随保留期老去 | **抬到保护阈值**（≥70），不会被保留期清掉 |
| 覆盖 | 只追加 | 同 `subject` 只留最新一条（他改主意时旧条目作废） |

**写入仍走 `memory.remember` 工具**（不新增 Core 契约，理由见上文那张对比表）：给它加了
`kind=profile` 与可选 `subject`。工具描述里写明"这类每轮都会摆在你面前，只在真的必须一直
遵守时才用"，并给回执"已记住长期要求（称呼，重要度 70）"。

**策略不在宿主，在 Core**（2026-09-17 补，台账 §19）：`kind=profile` 一进来就交给
`yunxi_core::remember_standing_requirement` —— 作用域（**人**）、类别、重要度（保护阈值）、
同 `subject` 覆盖、`subject` 收口全在 Core；档案块的形状由 `yunxi_core::profile_lines` 定。
宿主只负责回答"**是谁说的**"（`ToolExecutionContext.speaker_person_id`，来自 Core 事件的发言人）。
这么分是因为策略散在宿主会真的出错：早先作用域按**投递目标**取（群 → 会话），而档案只读**人**
作用域，于是群里说的"以后叫我小明"永远进不了档案——Core 的规则，就不能让每个宿主自己记得。

**刻意不做的事**：

- **不把普通记忆（含 `preference`/`fact`）一律注入**。那等于把 32 条背景搬成常驻，上下文成本
  每轮都付；档案只装"必须一直遵守"的那几条。
- **不靠调低语义阈值**。阈值是必须的（BGE 分数压缩，无关≈0.36、相关≈0.52），调低只会让无关
  记忆插到词面命中前面。
- **不在群聊里注入别人的档案**。作用域仍按**发言人**取（与 2026-09-16 那条口径一致）：群里
  只带提问者自己的档案，别人的一条也进不来。

**仍未覆盖的**（记在台账 §18.4）：她**完全没跑模型**的那一轮（模型前就判定的沉默、或非
Core 接管的入口）不会产生 `memory.remember` 调用，所以"以后叫我 X"这类要求仍依赖她真的走了
一次带工具权限的回合。
