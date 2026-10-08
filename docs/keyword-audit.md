# 关键词 / 词面检测审计

> **状态：** 现状 · 2026-10-07 · 全库词面检测站点台账；命令解析保留，其余改由模型或已有学习头判断。PR1（#39 工具闸门）已合入 `main`。PR2（通话 / 出站元叙述 / Core 词面 / FutureEvent）在本分支。Quiet-commitment 已由 #38 换成模型判断。

**契约是代码。** 这份台账列出 `crates/` 与 `plugins/` 里每一处从硬编码词表、`.contains("…")`、中文短语正则或词面打分表**推断含义**的站点。它不是待办散文：每一行都有保留/替换判定，替换落点写在「拟替换」列。

## 0. 口径

| 判定 | 含义 |
|---|---|
| **command（keep）** | 指令：显式 bot 命令、`#` / `/` 前缀、管理员命令。保留。 |
| **replace** | 从自然语言推断意图、情绪、称呼、关系、话题、安全或其它含义。必须改成模型或已有学习头。 |
| **structural（keep）** | 结构信号，不是词面检测：`@`、reply-to、长度、时序、有没有 URL / 图片、协议标记。 |
| **memory-index（keep, flagged）** | 记忆召回用的 STRPOS / trigram / 词袋索引。不是意图检测。本轮保留，除非已有 embedding 召回可无痛替换。 |
| **handled-separately** | 另一条分支在改，本仓库只记账、不动代码。 |
| **protocol（keep）** | 模型/传输协议标记（`[[REPLY_ACTION]]`、`[[挂断]]`），不是用户自然语言。 |

硬规则（本轮遵守）：

- 不写固定模板回复。
- 不碰 `INIT_LOCK`。
- schema 只加字段，不改名、不删列。
- 同步判定走模型网关、短超时、失败落**中性**（不开工具、不强制创建、不当作不友好），**禁止**回退到关键词。
- 能并进已有 `semantic_understanding` 或 `relation_evidence` 的结构化输出，就不为每个站点新开一次调用。

## 1. 计数（写入时）

| 类别 | 站点 |
|---:|---:|
| replace | 43 |
| command（keep） | 14 |
| structural / protocol（keep） | 24 |
| memory-index（keep, flagged） | 11 |
| handled-separately | 0（quiet-commitment 已由 #38 落地） |
| **合计** | **93** |

「本批」列：PR1 = 工具闸门簇（#39，已合入）；PR2 = 其余 replace（25 行）。Quiet-commitment 由 #38 替换，不在 PR2 里改。

## 2. 全表

### 2.1 工具闸门与强制创建（PR1）

| 文件:行（函数） | 它在判什么 | 判定 | 拟替换 | 本批 |
|---|---|---|---|---|
| `plugins/model/src/model/utils.rs:1513` `likely_requires_tool_protocol` | 本轮要不要打开受控工具通道（查询/提醒/目标/电话/撤回…） | replace | 并进 `semantic_understanding.tool_request` 及分项布尔；失败中性 = 不开工具 | PR1 |
| `plugins/model/src/model/utils.rs:1317` `requests_a_standing_requirement` | 「以后叫我 X / 别在群里叫真名」是否长期要求 | replace | `standing_requirement` | PR1 |
| `plugins/model/src/model/utils.rs:1384` `requests_a_durable_goal` | 建立/取消 durable goal | replace | `durable_goal` | PR1 |
| `plugins/model/src/model/utils.rs:1446` `requests_call_to_speaker` | 「打给我」是否现在外呼 | replace | `call_to_speaker` | PR1 |
| `plugins/model/src/model/utils.rs:1202` `reply_action_tool_requested` | 撤回 / @ / 引用是动作请求还是讨论 | replace | `reply_action_request`（无 `#` 前缀，属自然语言） | PR1 |
| `plugins/model/src/model/utils.rs:1860` `negates_tool_action_with_short_bridge` | 否定词紧贴动作则关掉工具 | replace | 同上，由模型判否定 | PR1 |
| `plugins/model/src/model/utils.rs:1909` `has_explicit_tool_action_before` | 「查一下为什么…」是否仍是查询 | replace | 同上 | PR1 |
| `plugins/model/src/reminders.rs:1065` `looks_like_reminder_request` | 强制本轮走 `reminder.create` | replace | 已有 `MessageUnderstanding.reminder_request`；去掉词表并集 | PR1 |
| `plugins/model/src/agent_runs.rs:1344` `looks_like_agent_run_request` | 强制本轮走 `agent.run.create` | replace | 已有 `agent_run_request` | PR1 |
| `plugins/model/src/yunxi/core_model.rs:777` `required_creation_for_text` | Core 强制创建闸门，转调上面两张表 | replace | `required_creation_from_understanding` | PR1 |
| `plugins/model/src/yunxi/core_model.rs:6780` `likely_requires_controlled_tool` | Core `tool_intent`：对正文跑 `likely_requires_tool_protocol` | replace | 读理解层布尔；跟进轮 / 自主通话仍是结构规则 | PR1 |
| `plugins/model/src/model/memory_query.rs:166` | Host 工具轮：对最新用户句再跑词表 | replace | `ToolExecutionContext.tool_request` | PR1 |

### 2.2 已是模型判断（keep，作对照）

| 文件:行 | 它在判什么 | 判定 | 拟替换 |
|---|---|---|---|
| `plugins/model/src/model/semantic.rs:286` `understand` | 情绪、言语行为、停、跨群、提醒、插话、感谢… | 已是模型 | 本批往这份 JSON **加字段**，不加新调用 |
| `plugins/model/src/relation_evidence.rs` | 指向她的语气 / 静默请求 | 已是模型 | `UNFRIENDLY_MARKERS` 已删；本批不改 |
| `crates/yunxi-core/src/model/turn_gate.rs:286` | 字 n-gram → 开口/合批 logits | **learned（keep）** | 训练头，不是手写词表。保留。 |

### 2.3 quiet-commitment（#38，已合入 main）

| 文件:行（函数） | 它在判什么 | 判定 | 拟替换 |
|---|---|---|---|
| `plugins/model/src/quiet_commitment.rs` `lexical_quiet_hint` | 个人/群「别回我」词表 | replace（#38） | `quiet_judge` 短超时 JSON；失败中性 = `none`，不回退词表 |

承诺抽取：不碰新的 promise 抽取代码。`speech_act = promise` 已是语义层字段，本批只消费、不改抽取。

### 2.4 命令 / 指令（keep）

| 文件:行（函数） | 它在判什么 | 判定 | 拟替换 |
|---|---|---|---|
| `plugins/model/src/model/utils.rs:225` 一带 | `#帮助` `#禁言` `#群问答` `#教芸汐` 等 | command | 保留 |
| `plugins/model/src/group_access.rs:343` `parse_command` | `#授权群` `#通话名单` | command | 保留 |
| `plugins/model/src/model/gag_commands.rs:18` `parse_gag_command` | `#记下` `#还账` `#清账本` | command | 保留 |
| `plugins/model/src/model/world_commands.rs:12` | `#情境` `#world-status` | command | 保留 |
| `plugins/model/src/vision.rs:374` `is_vision_command` | `#看图` `#识图` | command | 保留 |
| `plugins/model/src/sticker_library.rs:46` `parse_command` | `#发表情` `#表情列表` | command | 保留 |
| `plugins/model/src/sticker_memory.rs:686` `teaching_label` | `#教芸汐 这个表情是…` | command | 保留 |
| `plugins/model/src/model/chinese_time.rs:119` | 提醒时间的中文时间词法 | command | 保留（`reminder.create` 的时间解析，不是意图） |
| `plugins/model/src/yunxi/core_model.rs:463` `requested_message_count` | 「发 N 条 / 连发三条」 | command | 保留为显式投递指令解析 |
| `plugins/model/src/yunxi/core_model.rs:531` `is_direct_message_request_prefix` | 条数解析的转述/例子排除 | command | 随条数解析保留 |
| `crates/yunxi-core/src/model/intrinsic/grammar.rs:38` | 受约束决策语法 `说/等/沉默` | command | 保留 |

### 2.5 结构 / 协议（keep）

| 文件:行（函数） | 它在判什么 | 判定 | 拟替换 |
|---|---|---|---|
| `plugins/model/src/model/group.rs:3186` `text_mentions_bot` | 正文是否出现她的名字 | structural | 保留（点名；补结构化 `@`） |
| `plugins/model/src/yunxi/bridge.rs:5913` `text_mentions_agent` | 同上，Core 入站 | structural | 保留 |
| `plugins/model/src/agent_tasks.rs:1384` `text_mentions_bot` | 任务事件是否点名 | structural | 保留 |
| `plugins/model/src/model/semantic.rs:27` `REPLY_OR_TOOL_PROTOCOL_MARKERS` | 分类器回包是否漏了传输协议 | protocol | 保留 |
| `plugins/model/src/yunxi/leak_scan.rs:41` `INTERNAL_MARKERS` | 可见回复是否漏内部标记 | protocol | 保留 |
| `plugins/model/src/qq_call/session.rs:2080` | 模型回包 `[[挂断]]` / `[[继续]]` | protocol | 保留 |
| `plugins/model/src/model/coalesce.rs:471` `looks_incomplete` | 合批：句末逗号 / 过短 | structural | 保留 |
| `plugins/model/src/model/thinking.rs:92` | 是否发「正在想」：长度/图片数 | structural | 保留 |
| `plugins/model/src/yunxi/core_model.rs:612` `delegation_targets_other` | 「让 X 发」的祈使句法 | structural | 保留 |
| `plugins/model/src/yunxi/core_model.rs:6489` `reply_asks_something` | 她自己的回复是否像问句（标点） | structural | 保留形状；粒子表见 2.6 |
| `plugins/model/src/yunxi/core_model.rs:6531` `reply_looks_complete` | 回复是否被截断 | structural | 保留 |
| `plugins/model/src/yunxi/core_model.rs:1238` `intrinsic_output_is_unsafe` | 本体输出是否含协议泄漏 | protocol | 保留 |
| `plugins/model/src/yunxi/core_model.rs:1503` `is_stage_direction_only` | 是否整段括号舞台指示 | structural | 保留 |
| `crates/yunxi-core/src/mind/common.rs` `contains_structural_account_id` | 连续 11 位数字，或 17 位数字 + `X`（手机号 / 证件形态） | structural | **硬安全过滤，不是意图检测。** PR2 把「政治 / 你」等含义推断改成策略分类器，号码形态仍走这条正则。 |
| `plugins/model/src/yunxi/core_model.rs:4134` `is_conflicting_core_protocol` | 用户是否在复述系统提示前缀 | protocol | 保留 |
| `plugins/model/src/sticker_library.rs:28` | 文件扩展名 | structural | 保留 |
| `plugins/model/src/admin/config_api.rs` `SECRET_KEY_HINTS` | 配置键名是否像密钥 | structural | 保留（键名，不是用户话） |
| `crates/yunxi-core/src/executive/plan.rs:73` `structural_message_signals` | 长度、`?!`、附件、宿主旗标 | structural | 保留 |
| `crates/yunxi-core/src/pre_decision.rs:219` | `?` / `？` | structural | 保留标点；粒子表 replace |
| `crates/yunxi-core/src/model/intrinsic/mod.rs:374` `is_silent_marker` | 输出是否静默协议 | protocol | 保留 |
| `crates/yunxi-core/src/world_model/expectation.rs:93` | 用户/规划器写入的 needle | keep（显式模式） | 保留；不是 Core 自造 NLU |
| `crates/yunxi-core/src/memory_trace.rs:846` | 巩固记忆是否被证据 token 接地 | structural | 保留 |
| `plugins/model/src/model/group.rs:3001` `has_interjection_candidate` | 插话最短长度、非 `#` | structural | 保留 |
| `plugins/model/src/yunxi/proactive.rs:301` `is_grounded_memory` | 记忆锚点长度/前缀 | structural | 保留 |
| `plugins/model/src/sticker_memory.rs:1099` | 标签含「无法判断」则丢 | structural | 保留（输出校验） |

### 2.6 其余 replace（PR2）

| 文件:行（函数） | 它在判什么 | 判定 | 拟替换 | 本批 |
|---|---|---|---|---|
| `plugins/model/src/config/qq_call.rs` `is_hangup_request` | 通话中「挂断/不聊了」 | replace | 2s `call_utterance` JSON；配置键 `hangup_keywords` 已删（配了也不再生效） | PR2 |
| `plugins/model/src/qq_call/session.rs` `wants_monologue` | 「不要停/一直说」 | replace | 同上 `monologue`；`[[继续]]` 仍是协议 | PR2 |
| `plugins/model/src/qq_call/session.rs` `COMMITMENT_MARKERS` / `COMPLETION_MARKERS` | 口头声称已发送/已查询 | replace | 只信工具账本；`claimed_action` 等恒 `None` | PR2 |
| `plugins/model/src/yunxi/world_model.rs` `derive_future_event_situation` | 「面试+明天」→ FutureEvent | replace | 并进 `semantic_understanding.future_event` + `future_event_label`；失败中性 = 不建情境 | PR2 |
| `plugins/model/src/yunxi/mind_runtime.rs` `global_state_text_rejection` | 立场文本是否涉 PII/政治等 | replace | 号码形态走 `contains_structural_account_id`；含义走 `global_state_policy`（2s）。超时中性 = 放行 | PR2 |
| `plugins/model/src/yunxi/mind_runtime.rs` `safe_scoped_question_text` | 主动提问是否安全 | replace | 写入路径走同一策略分类器；选择已有提问仍只拦号码形态 | PR2 |
| `plugins/model/src/yunxi/mind_runtime.rs` `looks_like_question` | 文本是否问句 | replace | 只留 `?` / `？` | PR2 |
| `plugins/model/src/yunxi/core_model.rs` `looks_like_question` | 出站是否 AskQuestion | replace | 只留 `?` / `？` | PR2 |
| `plugins/model/src/yunxi/core_model.rs` `reply_text_leaks_internal_reasoning` | 出站是否在叙述内部决策 | replace | 同步只认整段括号舞台指示；`plan()` 走 `outbound_meta`（2s）。超时中性 = 当普通回复发 | PR2 |
| `plugins/model/src/yunxi/core_model.rs` `reply_text_is_turn_abstention` | 「留空/不接话」元回复 | replace | 话术表删除；并进出站分类器 | PR2 |
| `plugins/model/src/yunxi/core_model.rs` `first_person_turn_avoidance` | 「我就不接了」 | replace | 同上 | PR2 |
| `plugins/model/src/model/gag_commands.rs` `infer_kind` | `#记下` 正文是承诺/记仇/梗 | replace | 只认命令里显式前缀 `承诺` / `记仇` / `梗`，否则 `Gag`；`#记下` 本身 keep | PR2 |
| `crates/yunxi-core/src/mind/relevance.rs` `explicit_stance` | 命题正/负立场词表 | replace | 删除词表；Core 失败中性 = 无立场 | PR2 |
| `crates/yunxi-core/src/mind/relevance.rs` `explicitly_opposes` | 两句是否相反 | replace | 恒 `false`（Core 不能调模型） | PR2 |
| `crates/yunxi-core/src/mind/common.rs` `looks_sensitive` | 敏感人属性 | replace | 只转发结构号码检查；含义在宿主策略分类器 | PR2 |
| `crates/yunxi-core/src/mind/decision.rs` | 入站是否与信念冲突 | replace | 走 `explicitly_opposes` → 失败中性无冲突 | PR2 |
| `crates/yunxi-core/src/pre_decision.rs` 粒子表 | 「吗/什么/是不是」当问句 | replace | Core 只留标点；宿主 `understand.has_question` 无标点问句（不回写 pre_decision，失败中性 = 非问句） | PR2 |
| `crates/yunxi-core/src/pre_decision.rs` `text_calls_bot` | 名字回退 | replace | 只信 `addressed_to_agent` | PR2 |
| `crates/yunxi-core/src/motivation/open_loop.rs` | 入站是否在谈某条 open loop | replace | topical 恒 0；过期环仍可抬升 | PR2 |
| `crates/yunxi-core/src/thought.rs` | 念头联想 | replace | 不从词面造 Association；`think_deeper` 空 | PR2 |
| `crates/yunxi-core/src/memory_trace.rs` 叙事词 | 巩固记忆是否第一人称叙事 | replace | 只留代词「我」（结构）；叙述口吻词交给巩固模型 | PR2 |
| `crates/yunxi-core/src/memory_trace.rs` 相对时间词 | 相对时间词 | replace | 词表删除；失败中性 = 不因词面拒收 | PR2 |
| `crates/yunxi-core/src/world_model/observation.rs` | 观察支持/反对命题 | replace | 反对走 `explicitly_opposes` → 不再从「可靠/不可靠」猜 | PR2 |
| `crates/yunxi-core/src/model/intrinsic/completion.rs` `lexical_completion` | 合批完成度的问候/问句词表 | replace | 只留括号/句末标点；其余走已有 MiniMind。超时 Incomplete | PR2 |
| `crates/yunxi-core/src/model/intrinsic/generation.rs` | stub「吗/?」分支 | replace | 固定「我收到啦。」；无词面分支 | PR2 |

### 2.7 记忆索引（keep, flagged）

| 文件:行 | 它在做什么 | 判定 | 拟替换 |
|---|---|---|---|
| `plugins/model/src/yunxi/memory_store.rs` STRPOS/trigram | 记忆召回 | memory-index | **phase 4**：默认排名改为 embedding cosine + IDF n-gram + MMR（`semantic-mmr@2026-10.5`）。STRPOS 只在 kill switch 上保留；语义路径的覆盖度支用 `discovery_terms`（整段 CJK，不含「差一点」→「一点」）。见 [`memory-retrieval-quality.md`](memory-retrieval-quality.md) |
| `plugins/model/src/yunxi/mind_store.rs` strpos | agenda 去重键搜索 | memory-index | 保留 |
| `plugins/model/src/model/relevance.rs:27` CJK bigram | 群抽样主题重叠 | memory-index | 不是 `interjection_worthy` 的替身 |
| `plugins/model/src/sticker_library.rs:643` | 表情名子串查找 | memory-index | 资产索引，保留 |
| `plugins/model/src/yunxi/mind_runtime.rs:4849` `answer_matches_question` | QA 词重叠 | memory-index | 优先 embedding；本轮保留 |
| `crates/yunxi-core/src/mind/relevance.rs:5-106` stop words / `lexical_relevance` | 召回词袋 | memory-index | Mind 相关召回仍用；长/低信息量查询在 snapshot 层跳过，不用词表 |
| `crates/yunxi-core/src/mind/in_memory.rs:252` 等 | 相关信念预过滤 | memory-index | 短查询不再走这条词面预过滤 |

## 3. PR1 做法（本批）

生产默认私聊/点名群聊走 Core。Core 入站已经会为可见回合后台跑一次 `semantic_understanding`（`observe_core_owned_message`），但以前**不参与**工具闸门。

本批：

1. 在同一份 JSON 上增加 `tool_request` / `standing_requirement` / `durable_goal` / `call_to_speaker` / `reply_action_request`。`reminder_request` / `agent_run_request` / `cross_group_*` 已存在。
2. 删掉 `likely_requires_tool_protocol` 及其词表助手、以及 `looks_like_reminder_request` / `looks_like_agent_run_request`。
3. Host 旧链路：直接读本轮已经算好的 `MessageUnderstanding`。
4. Core：复用那次后台理解。规划器最多等 4 秒；没到就中性（不开工具、不强制创建）。**不**再为闸门加一次模型调用，也**不**回退词表。
5. 词表单测改成 `parse_understanding` + `llm_mock` 网关替身。

### 每条消息的模型调用与延迟

| 路径 | 调用次数变化 | 延迟 |
|---|---|---|
| Host 旧链路（已在回复前 `understand`） | **+0** | **+0**（字段并进同一次分类） |
| Core 可见回合（默认） | **+0** | 规划器最多多等 **4s** 等已在飞的那次分类；分类本身仍是原来那一次（预算仍是 `understanding.core_owned_timeout_secs`，默认 15s） |
| 分类超时/解析失败 | 0 次有效闸门 | 中性：不开工具、不强制 `reminder.create` |

关系证据判定仍是指向她时的独立 fire-and-forget（8s），本批不加。

## 4. PR2 做法

1. **通话**：每条对端话语一次 2s `call_utterance`（`hangup` / `monologue`）。超时全 false。口头「已发/已查」不再扫词，只看工具账本。
2. **出站元叙述**：`plan()` 对整条正文一次 2s `outbound_meta`。超时当普通回复发。同步 sanitize 只拦整段括号舞台指示（结构）与协议标记。
3. **全局状态 / 提问写入**：号码形态 `contains_structural_account_id`（硬过滤）。含义走 2s `global_state_policy`。超时放行，不回退「政治/你」词表。
4. **FutureEvent / 问句**：并进已有 `semantic_understanding`（`future_event`、`future_event_label`、`has_question`）。失败默认 false。通话独白走上面那次专用 `call_utterance`——电话路径不跑 `understand`。
5. **Core**：不能调网关。立场/对立/open-loop topical/联想一律失败中性。`lexical_completion` 只留标点与未闭合结构。
6. **gag kind**：`#记下 承诺 …` 这类显式前缀是指令；自然语言正文默认 `Gag`。

### 每条消息的模型调用与延迟（相对 PR1）

| 路径 | 调用次数变化 | 延迟 |
|---|---|---|
| 可见回合 `understand`（FutureEvent / 问句） | **+0** | **+0**（字段并进同一次分类） |
| 通话对端一句 | **+1** | 最多 **2s**（`call_utterance`） |
| Core `plan()` 有可见正文 | **+1** | 最多 **2s**（`outbound_meta`） |
| Mind 写入一条信念/偏好/兴趣/提问 | **+1** | 最多 **2s**（`global_state_policy`）；号码形态 0 次 |
| 分类超时/解析失败 | 0 次有效闸门 | 中性：不挂断、当普通回复发、不建 FutureEvent、不拦写入（号码除外） |

## 5. 不在范围内 / 仍未替换

- 记忆索引 STRPOS / trigram / 词袋（keep, flagged）。
- 测试里对日志/提示词的 `assert!(s.contains("…"))`。
- 配置键名、文件扩展名、协议信封。`qq_call.hangup_keywords` 已从配置里删掉。
- `INIT_LOCK`、数据库 schema 破坏性变更。
- 固定模板回复（本仓库禁止新增）。
- Core `pre_decision.has_question` 不回写宿主语义字段：理解在入站特征快照之后才完成；无标点问句失败中性 = 非问句。
