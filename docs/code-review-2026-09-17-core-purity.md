# 全仓代码评审（2026-09-17）：core 纯度是第一判据

> **状态：** 评审记录 · 2026-09-17 · 基线 664bcdb；§5.1 是滚动进度表

**基线修订**：`664bcdb`（评审期间未修改任何仓库源码；工作区在评审开始时干净）
**评审范围**：`crates/yunxi-core`（85 文件 / 60259 行）、`plugins/model`（150286 行）、
`apps/yunxi-cli`（3935 行）、`scripts/`、`tools/`、`.github/workflows/`、`Cargo.toml` / `deny.toml` / `bot.conf*.toml`

**用户给的第一判据（原话）**：*"core 是通用的，里面不能包含单个 host 的兼容。"*

---

## 0. 方法与机器层事实

1. **机器层先行**（父 agent 亲跑）：`cargo fmt --all -- --check` 干净；
   `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` 干净；
   `cargo test --workspace --all-targets --locked` → **1715 passed / 0 failed / 77 ignored**；
   `./scripts/ci-check-gate-names.sh` 50 条门禁全部存在；`AGENTS.md` 第 1 条的平台依赖边界脚本通过。
   **所以本文不报格式、lint、缺测试这类问题。**
2. **13 个并行审查员分片深读**（core 3 片、第二宿主 1 片、宿主 8 片、非 Rust 1 片），每片要求逐行读、
   给 `file:line`、说明触发条件，并先查既有 review 与 known-issues 避免重复上报。原始报告全文收在
   `docs/review-2026-09-17/`（含共享简报 `kovi-review-brief.md`，判据与格式定义在那里）。
3. **父 agent 逐条独立复核**。本文每条都标了确定性：
   - `[已复核]` = 我亲自把 `file:line` 读通、因果链走通；
   - `[报告]` = 分片审查员给了完整证据链（含实测复现），我未逐链复核；动手修之前请按行号再看一遍。
4. **分片产出合计 181 条 finding**（P1 6 / P2 30 / P3 14 / CLI 9 / H1 8 / H2 11+2 / H3 16 / H4 9 /
   H5 42 / H6 3 / H7 11 / H8 13 / NONRUST 7）。本文只列**需要你现在做决定的**与**判据一类的**，
   其余按片汇总在 §4、§5，明细在分片报告。

---

## 1. 结论摘要

### 1.1 第一判据的裁决：**core 里确实有单个 host 的兼容，而且有三处，其中一处是主路径**

| # | 判定 | 一句话 | 位置 |
|---|---|---|---|
| **P-A** | **泄漏（主路径）** | `MessageContent` 上的 `voice`/`sing`/`sticker` 三个字段是 QQ 宿主的媒介分类被硬编码进 core 的对外领域类型 | `event.rs:19-20,263-294,341-411,594-617`、`lib.rs:65` |
| **P-B** | **抽象被绕过** | core 已有泛化的宿主声明媒介（`SpeakMedium::HostDeclared`/`HostMedium`，生产上真在跑 `qq.call`），这三个字段完全绕开它；`speech_only` 这条通用规则被迫直接读硬编码字段 | `action.rs:245-311,573-575` vs `proactive.rs:783-795` |
| **P-C** | **宿主行为进 core** | core 自己硬编码了 QQ 宿主的命令前缀 `#`，而 `planner.rs` 上一行刚声明"命令前缀归宿主" | `mind/decision.rs:85-88`、`model/intrinsic/mod.rs:100` vs `planner.rs:1056-1057` |
| **P-D** | **同类第三处** | `turn_gate` 的特征向量里单独有一位 `HAS_STICKER`，而 core 的 `AttachmentKind{Image,Audio,Video,File}` 里没有 sticker | `model/turn_gate.rs:203,260,401` |
| **P-E** | **为单个宿主降级** | `arbiter` 按"宿主有没有 Tokio reactor"决定要不要执行超时，注释直接点名 CLI 宿主 | `arbiter.rs:1422-1427` |
| **P-F** | **没有实证** | core 许诺的宿主接缝 `CoreHost` 全仓 **0 个构造点**；`ChannelAdapter` 只有 QQ 一个实现；`apps/yunxi-cli` 绕开两者直连 `drain`。本仓架构文档自己写明"yunxi-cli 是 Fake Host，**不算**真实第二宿主验收" | `channel.rs:28,45`、`delivery.rs:1517`、`apps/yunxi-cli/src/lib.rs:719`、`docs/yunxi-core-architecture.md:3990-3994` |

**判据 P-A / P-B 的完整证据链**（`[已复核]`）：

1. 字段语义就是宿主的：`event.rs:283-293` `/// Delivery hint: attach a sticker from the host's own asset library,
   identified by its label (e.g. 无语又想笑)`、`/// A host without a sticker library ignores the hint`；
   `sing`（`:276-282`）要"宿主声明过的旋律模板"；`MAX_STICKER_LABEL_CHARS`（`:20`）经 `lib.rs:65` 进 core 公共 API，
   `validate_sticker_label`（`:602-617`）校验的是"**宿主素材库的键**的形状"。
2. **core 生产代码从不构造它们**：全仓只有 `proactive.rs:789-790`（`sticker_label().is_some() || is_sing()`）
   与 `history_text()`（`:392-411`）在读。这与台账 §1.2.2 把 `Call` 移出 `SpeakMedium` 时用的判据
   （"Core 生产代码从不构造它 / Core 对它的全部认知只是两条规则"）一模一样——**同一判据，两处结论相反**。
3. **泛化路径真的存在且在用**：`plugins/model/src/yunxi/host_mediums.rs:25-44` 只用一个常量声明 `qq.call`，
   生产调用点 `plugins/model/src/proactive_chat/mod.rs:561`，投递按名字分派 `delivery.rs:1601`。
4. **换一个宿主就说不通**：`apps/yunxi-cli` 全仓 0 次读取这三个提示（只用 `as_text()`，`lib.rs:996`）。
   微信/桌面更直接：微信贴纸按 pack+index/emoji code 发，没有"以中文标签为键的素材库"；语音是录音消息，
   没有"旋律模板 + 歌词"这条路；桌面通知宿主连"说"这个动作都没有。
5. **第二个宿主上会真的坏**（不是"字段闲置"）：`is_empty()`（`event.rs:428-430`）把 `sticker: Some(label)`
   算成非空 → `action.rs:1057` 的 `EmptyMessage` 放行 → 该动作合法；宿主侧 `as_text()` 返回 `""` →
   `apps/yunxi-cli/src/lib.rs:996` → `:903` → `:908-911` `HostResponse::Delivered{message:""}` →
   `main.rs:118` 打印空行。**core 认定"她发了一条非空可见回复"，宿主渲染出空串。**
6. **宿主词汇进了 core 的跨宿主记忆**：`history_text()` 产出 `[唱歌]/[语音]/[表情包] {label}` →
   `working_state.rs:129-137`（进提示词）/ `driver.rs:150-157` → `plugins/model/src/yunxi/bridge.rs:3740-3743`
   → `memory_writeback.rs:145-166` 的 `write_memory(..., MemoryKind::Conversation, ...)` **落进长期记忆**。
7. **注释与代码相反**：`action.rs:247-251` 写"它们以宿主已解析的 marker 协议搭车……再编码一份会让两份有机会不一致"，
   但那个 marker 协议**只定义在宿主**（`plugins/model/src/yunxi/core_model.rs:142-146`，唯一解析器 `:1687-1724`），
   core 里的唯一出现就是这句注释本身。代码走的恰恰是注释声明要避免的"第二处再编码"。
8. **本项目的自检抓不到这一类**：`docs/yunxi-core-architecture.md:3996-4000`（§140.7）的自检第 1 条是
   "`grep` 平台名（`telegram`…）应当只命中测试夹具"——**按名字查**，所以按**能力**泄漏的
   `sticker`/`sing`/`voice` 一个也筛不出来。同文档 §140.5（`:3974-3988`）把这些字段正当化为"提示，不是要求"。
9. **本项目自己的成功度量已被证伪**：`docs/core-abstractions-ledger.md` §8 的定义是
   "加一个新的对外能力（"视频通话""发朋友圈""**发语音条**"）：**Core 改动处数 = 0**"。
   `发语音条` 恰恰改了三处 core（`event.rs`）、还带上了 `history_text` 与 `proactive.rs`。
   `git log -S` 三次提交：`3f1ef49`（voice）、`930ad0e`（sing）、`85967e4`（sticker，提交信息自称
   "载荷向后兼容……旧 JSON 照旧读得进来"，而 `event.rs:2065-2066` 同一文件明确写"宿主与 Core 同仓同发，
   所以没有'老载荷'这回事"）。
10. **时间线说明这是"没做完"，不是"没想过"**：三个字段在 2026-09-14 落地，媒介轴泛化解耦在 2026-09-16
    （台账 §1.2.2），解耦时这三个字段留在原地没搬。**媒介轴的收口做了一半。**

**诚实的边界**：单看 `voice: bool`，"这条内容应当说出来而不是打出来"是内容侧模态、任何有 TTS 的宿主都成立，
**我不判它泄漏**；`sing`（旋律模板名）与 `sticker`（素材库标签）是明确的宿主词汇。三者共用同一个字段组、
同一个出口、同一份校验，所以建议一起收口，但性质不同要分清。

**判据 P-C 的证据链**（`[已复核]`）：

- 声明方：`planner.rs:1056-1057` `**平台自己的闸门仍然归宿主**：命令前缀（#）……由宿主在提交事件或做计划时收窄`；
  宿主确实自己做：`plugins/model/src/yunxi/bridge.rs:37-41` `is_host_command_text`、`core_model.rs:2960-2965`。
- 违反方：`mind/decision.rs:85-88` `message.content.as_text().trim_start().starts_with('#')` →
  `DecisionDisposition::Silent` 直接 return；`model/intrinsic/mod.rs:100` `text.starts_with('#')` → 直接拒答。
- 反例宿主：`apps/yunxi-cli` 全仓 `starts_with('#')` 零命中；`#` 不在 core 任何协议里（core 的标记是 `[[…]]`）。
- 后果：`## 计划`、`#general`、hashtag 这类正常消息在 core 里被静默降级（Mind 投影置 Silent 会让
  `changes_baseline()` 为真 → `mind_outgoing_fence_required` 为真），宿主没有开关能关掉它。

**判据 P-E 的证据链**（`[已复核]`）：

- `arbiter.rs:1422-1427`：`let execution_deadline = execution_timeout.filter(|_| tokio::runtime::Handle::try_current().is_ok())...`，
  理由注释直接点名 `The standalone CLI intentionally uses a tiny non-Tokio executor. Keep that host compatible`。
- 被跳过的承诺：`dispatch_with_timeout` 的文档（`:1384-1387`）与超时/`Indeterminate` 分支（`:1505-1528`）在该宿主上**不可达**；
  `runtime.rs:1829-1832` 无条件依赖它。挂死的 adapter 会永久阻塞该轮，幂等预约停在非终态。
- core 的执行预算随宿主的运行时拓扑静默变化——**这正是"为单个宿主降级"的形态。**

**P-A/P-B 的建议修法（需要你拍板，见 §8）**：把三个内容形态并回 `HostMedium` 那条宿主声明轴
（或给"内容形态"一条同样形状的声明通道），并把 `proactive.rs:789-790` 的判据换成按声明属性；
`MAX_STICKER_LABEL_CHARS` / `validate_sticker_label` / `history_text()` 里的三种前缀从 core 移出。
现有可复用的不透明载体是 `Attachment`（`event.rs:143-155` 的文档明说 `A host may use a URL,
content-addressed key, or another adapter-owned locator`）。

### 1.2 上一轮评审（`docs/code-review-2026-09-16-full-tree.md`）的 critical 一条都没修

这是本次评审最重要的**过程**发现。上一轮 2026-09-16 落地了评审文档（`3c70ef6`），此后 71 个提交
全部走在台账的抽象收口线上，**没有一条用在评审的 critical 上**。我按当前 HEAD 逐条复核：

| 上一轮编号 | 位置 | 现在 | 依据 |
|---|---|---|---|
| C1 世界模型重启装载失败 → 整表重写清空 | `world_model/situation.rs` | **未修** | `[已复核]` + P3 只读探针实测 |
| C2 Intrinsic 提示词未中和 ChatML | `core_model.rs:852-858` | **未修** | `[已复核]` + H2 用随包 tokenizer 实测 special token id 1/2 |
| C3 终态 Agent Run 通知闸门失败 → 热循环 | `agent_runs.rs` | **未修** | `[已复核]`，四处环节行号只位移 1 行 |
| C4 `chinese_time` chrono 越界 panic | `chinese_time.rs:278` | **未修** | `[已复核]` + H4/H6 各自独立复现 panic |
| C5 群级擦除恒 no-op 且重建刚删的会话行 | `yunxi/mod.rs:1608-1632` | **未修** | `[已复核]` |
| 世界模型擦除对影子 id 无效 | `identity_store.rs:1044-1045` | **未修** | `[已复核]` |
| `relation_store::nudge` 无行锁丢更新 | `relation_store.rs:161-183` | **未修** | `[已复核]`（结构）+ H5 在 PG 18.6 实测 |

核对方法（可复跑）：`git log --oneline 476f9c8..HEAD` 看不到任何指向这些位置的提交；
`git log --oneline -6 -- <文件>` 显示这些文件自上一轮基线起**没被这些位置触碰过**。

**这意味着 §3 的 critical 不是"新发现的困难"，而是"已经写下来、验证过、排了序，但没做"的债。**

---

## 2. 分级总表（critical / high）

### 2.1 critical

| # | 确定性 | 一句话 | 位置 |
|---|---|---|---|
| K1 | 已复核 | `Situation::restore` 拒绝一切终态 → `load_world` 整份失败 → 重启后下一次七表 DELETE + 全量重写**清空持久化世界**（不可逆） | `world_model/situation.rs:149,152,159-193,236-240` + `world_model_store.rs:216-228,448-474` + `yunxi/world_model.rs:116` |
| K2 | 已复核 | 世界模型**擦除**按规范化 Person/Conversation id 删，写入按可由 QQ 号重算的 UUIDv5 影子 id 存 → 两条擦除路径一条都删不到，回执照报成功 | `identity_store.rs:1044-1045,1192-1202` vs `model/private.rs:113-124`、`world_model.rs:425-432` |
| K3 | 已复核 | 群级擦除先删群会话行、再经 `resolve_conversation` 解析（缺映射即 INSERT 新行）→ 把刚删掉的会话**重建**，相处结论恒删 0 行 | `yunxi/mod.rs:1613-1621`、`identity_store.rs:2049-2057,2167+` |
| K4 | 已复核 | Intrinsic 提示词手搓 ChatML 且不中和 `<\|im_start\|>`/`<\|im_end\|>`，外部消息可伪造 system 轮（存储型，命中私事与人设） | `plugins/model/src/yunxi/core_model.rs:852-858,882,886` |
| K5 | 已复核 | 终态 Agent Run 的通知闸门失败 → `next_wake_at` 写回过去 + `claim_due` 恒可真 + `max(0)` 睡眠 → **0ms 热循环**，且每轮一条持久记忆行；该路径**从不**比较 `max_consecutive_failures` | `agent_runs.rs:690,499-504,860-865,1047-1068` |
| K6 | 已复核 | 超大数量词让 `chinese_time::resolve` 在 chrono 加法上 panic（`"99999999天后"`），全仓无 `catch_unwind`，代价是运行时死亡 + 长时间静默丢消息 | `model/chinese_time.rs:278`，入口 `reminders.rs:842`、`tool_access.rs:2903` |
| K7 | 已复核（结构） | `relation_store::nudge` 的 CTE 读-改-写没有行锁：并发静默丢更新，并把 `set` 刚写入的 familiarity/comfort 覆盖回旧值 | `relation_store.rs:161-183` |
| K8 | 已复核 | core 侧同形的 ChatML 注入面：`completion_prompt` 手搓 ChatML 且原样插值用户正文（爆炸半径限于 turn-gate 分类，不含 persona/记忆） | `model/intrinsic/completion.rs:94-99` |

> K1/K3/K5 三条上一轮已编号为 C1/C5/C3；K4/K6 为 C2/C4；K2/K7 上一轮也已记录。**全是重报。**

### 2.2 high（只列需要知道结论的，明细见分片报告）

**core（P2/P3 片）**
- 预期登记按 `action_id` 去重、调用方按 `action+pattern` 判断 → 一个计划只登记第一条预期 `[已复核位置]`。
- Executive 恢复被"配置下调"整份拒绝 → 版本卡在 1 → 落盘永久 Conflict、每秒重试。
- **新**：Executive 快照往返把每条 expectation/conflict/plan 的 scope 硬写成 `Global`（快照根本没存 per-item scope）
  → 重启后跨会话兑现 + 按作用域擦除失效。
- **新**：派发成功之后 `resolve_due_open_loop(...)?` 抛 Err → 已投递的消息连同 actions/feedback 全丢，宿主只收到 planner error。
- **新**：全 Noop 计划携带 `ResolveOpenLoop` 时零投递当场结案 → **提醒到期而模型这一轮不说话，线索被永久标记已处理，人从未收到提醒**
  （宿主 `core_model.rs:8351-8356` + `:8559-8568` 可达）。
- **新**：`remember_standing_requirement` 无事务 + recall 共享锁 → 同 subject 两条长期要求并发写入互相作废，两条都被删掉。
- **新**：`proactive.rs:267` `with_wellbeing_salience` 全仓只有 core 的反序列化路径会调（`:358`），
  宿主从来只走 `ProactiveCandidate::new`（`plugins/model/src/yunxi/proactive.rs:132`，`proactive.rs:252` 把该位写死 0）
  → `:702` 的 `CheckIn` 分支不可达（默认门槛 `check_in_salience=60`），而宿主默认白名单是 `call_motives=["check_in"]`
  →「她自己起意打电话」永久且静默失效 `[已复核]`。
- 自我模型一次更新 +2 版本、存储要求 +1 → 学到的局限永不落库、巩固永久静默冻结 `[已复核位置]`。

**宿主（H1–H8 片）**
- 提醒/任务投递/系统告知这类"必须执行的出站"在会话忙时发不出去（prepare 要求会话空闲 + 换代作废 ticket 且提交必得 `Stale`）→ 首次即终态 failed。
- 宿主直发重试把"投递不确定"当"没发出去" → 重复可见消息。
- 对话压缩先 `messages.drain(1..end)` 再落库摘要，失败只 `eprintln!` → **静默永久丢上下文** `[已复核]`。
- 世界模型擦除 fail-open 且失败后不重载内存 → 下个持久化周期把刚删的观察整表写回。
- `redis_store` readiness 重试窗口把自己挡住：**首次连接失败 → `check_readiness()` 必然 Err → `panic!`**，bot 起不来；
  同一窗口群禁言恢复被静默跳过 `[已复核]`。
- 记忆召回：嵌入服务不可用时 `recall` 返回 `Err`（"退回词面"在结构上不存在）；一行 Core 不合法行让整个作用域召回永久失败。
- `/api/model/test` 是**已鉴权**的 SSRF + 凭据外泄：URL 来自请求体、无任何地址校验，且会带上**配置里的真实 API key** 发出去 `[已复核]`。
- `history_text` 的三种前缀与"没有该通道的宿主按文本发"这条文档化降级路径矛盾（与 P-A 同根）。
- qq_call 三个可复现缺陷：陈旧 `dialReachedAt` 让第二次起外呼一律谎报 Dialed；长通话转写一次性超 4096 字符限额 → 电话记忆整条不写；
  收尾超时只 detach 不 abort → 挂断后仍执行有副作用的工具。
- `[[INTERACTION_CUES]]` → `mind_candidates` 通道**在它被教的那条路上必然解析不到** `[已复核]`：
  指令在 `core_model.rs:6568`（普通可见回合）下发，而普通回合走 `parse_plain_core_response`（`:7622`），
  它把 `mind_candidates` 写死 default（`:1485`）；模型照做时正文里的标记还会被判成协议残留 → 整轮不可见 + 多付一次强模型调用。
- `sticker`/`[[SING 名字]]` 等畸形投递标记原样发给用户（两个 strip 循环遇畸形就 `break`，注释却写"绝不能展示给用户"）。

---

## 3. 分片汇总（medium / low）

| 片 | 覆盖 | 条数 | 最高级 | 汇总要点 |
|---|---|---|---|---|
| P1 | core 接口面 | 6 | high | P-A/P-B 的主证据；`event.rs` 三字段的"旧宿主兼容"措辞与同文件 `:2065-2066` 自相矛盾 |
| P2 | core 认知循环 | 30 | high | 预期/预算生命周期；P-C（`#`）；`run` 在 1e6 回合静默返回；`event_is_private_to` 不认 Direct 自主 tick |
| P3 | core mind/world_model/model | 14 | critical | K1、K8；intrinsic 预算按 4 字节/token 折算（中文实测 3.07–3.73） |
| CLI | 第二宿主验证 | 9 | high | P-F；缺 directive 被实现成 `Continue`（违反 core 契约的 `Wait`）；无 `DeliveryResolver` 时 person 目标 Speak fail-open |
| H1 | core↔宿主适配层 | 8 | critical | K3；人级擦除不清进程内 familiarity 缓存；`autonomous` 持锁读配置 → 毒化后 12 处静默 no-op |
| H2 | 模型/提示词路径 | 13 | critical | K4；`[[INTERACTION_CUES]]` 空转；群回复名额归还是死代码；要 9~16 条消息必然一条不发 |
| H3 | 收发会话路径 | 16 | high | must-execute 出站被挡住/作废；群回复名额被无关消息确认；入站流量闸门双记 |
| H4 | 工具通道/解析/安全 | 9 | critical | K6；压缩先 drain 后落库；`execute_mcp_for_vision` 缺 4 项校验；**SSRF 逐项核过无绕过** |
| H5 | 持久化层 | 42 | critical | K1、K2、K7；语义命中被外层 LIMIT 截掉；goal 一行坏数据整批失败被 Core 静默吞；delivery ledger 无代际 fencing |
| H6 | 后台调度 | 3 | critical | K5；持久世界事实写在不可逆通知**之前**；跨群问答租约 30s 短于发送路径 |
| H7 | 平台专属能力 | 11 | high | P-A 的 sticker/sing 证据（含 `xiaoxingxing` 属宿主 TTS 服务）；qq_call 三条；情绪两套互不可见的实现 |
| H8 | 管理后台/配置/mind 桥 | 13 | critical | K1/K2 的宿主侧；自我模型版本；相处结论在 `drop(barrier)` 后写库；`/api/model/test` SSRF；`session_ttl_secs` 无上界 panic |
| NONRUST | 脚本/CI/依赖/配置 | 7 | medium | SSRF 门禁是 ci.yml 里唯一没被 `ci-assert-tests-ran.sh` 包住的 `--exact` 门禁；`deploy-local.sh` 用 HEAD sha 当产物身份却不校验二进制；部署通道不检查未知配置键 |

---

## 4. 已确认不是问题（有价值的否定结论，省下一轮重复劳动）

这些是审查员与我都专门查过、**判定没有问题的**（含实现正确、边界守住、或"看起来像但方向是收进 core"）：

1. **`deploy.yml` 的发布守卫完好且当前路径无法绕过**：只有 `workflow_dispatch`、只有一个 job、
   守卫第一个 step 无条件 `exit 1`（在 checkout 与任何 secret 之前）、全文无 `continue-on-error`。
   残留风险只有"改文件本身"与"对守卫之前的历史 run 点 Re-run"（GitHub 用该 run 原始 commit 的定义）。
2. **SSRF 边界无绕过**（H4 逐项实测 + 我确认 `image_security.rs` 的双层防线）：十进制/八进制/十六进制/短写 IPv4、
   IPv6-mapped、userinfo 混淆、反斜杠、DNS 重绑定、重定向、`file://`、端口、元数据域名、Content-Type 说谎全部挡住。
   唯一残余是无总时限的滴流（已单列 medium）。
3. **`yunxi-core` 与 `apps/yunxi-cli` 的平台/存储依赖边界干净**（`AGENTS.md` 第 1 条脚本通过）。
4. **仓库里跟踪的两份配置没有未知键**：`repository_configs_have_no_unknown_keys` 实测通过。
   会 400 的是**存量部署**里被继承的 legacy 段（见 NONRUST 报告）。
5. **`ci-check-gate-names.sh` 实跑通过**（50/50 存在）；`ci-assert-tests-ran.sh` 的两层判据是对的。
6. **`ports.rs` 的 8 个 Store trait 没有一个签名逼宿主暴露平台概念**；`delivery.rs` / `channel.rs` /
   `intent.rs` / `identity.rs` / `conversation.rs` 干净（`Group+person_id` 被拒是投递语义规则，不是平台特判）。
7. **`arbiter.rs:522-531` 与 `:2626-2629` 的"以前只在 QQ 适配器里判"是收进 core，不是搬进来**：
   实现按 core 领域规则判，无平台分支，core 里没有 `tool_person_scope_actor_mismatch` 这个宿主符号。
8. **`mind/` 13 个文件零宿主词汇**（唯一例外就是 P-C 那条 `#`）。
9. **`world_model` 的 `HostId` 是不透明通用标识**；turn_gate 的默认阈值与训练器 `DEFAULT_THRESHOLDS` 逐项相等（非 QQ 魔数）。
10. **`#确认表情` 在私聊 `scope=None` 不是越权**（受限命令清单里被挡非管理员）；`export_person` 无静默截断。
11. **全片 SQL 注入面干净**（`format!` 只拼常量表名/列名，值全 `bind`）；锁序全片一致无死锁环。
12. **`tools/*.py` 无吞异常/裸 except/拼命令/泄密**；`scripts/*.sh` 无 `set -x`、不打印凭据、远端用 argv 传参。
13. **`deploy-local.sh` 的原子切换与回滚是真的**（失败会 `current.rollback` → `mv -Tf` → 重启 → exit 1）；
    配置继承确实在切 symlink **之前**读。
14. **`memory_query` 与 core 未发现可证的"耐心"不一致**（属 `docs/yunxi-core-boundary.md` §5.3 明文承认的有意遗留）。
15. **两处纠正上一轮/子线的错误结论**：`ExecutiveScope::Goal` 孤儿行**不成立**（无生产写入者）；
    `mind_store.rs` 的 `LIMIT 1` 无 `ORDER BY` **不是缺陷**。

---

## 5. 分片报告索引

原始报告（逐条 `file:line` + 触发条件 + 后果 + 建议修法 + 该片的"已确认不是问题"）：
`docs/review-2026-09-17/review-{P1,P2,P3,CLI,H1,H2,H2-aux,H3,H4,H5,H6,H7,H8,NONRUST}.md`，
判据与格式定义在 `docs/review-2026-09-17/kovi-review-brief.md`。

每条标了 `重报（仍存在，已验证）` 的，都是分片审查员回到当前 HEAD 重新核过行号的，不是转抄。

---

## 5.1 修复进度（滚动更新）

用户 2026-09-17 拍板了四条工作线，落地进度：

| 项 | 状态 | commit | 验证 |
|---|---|---|---|
| P-A / P-B `voice`/`sing`/`sticker` 并回宿主声明轴 | **已修** | `d96d93c` | Core 新增 `HostForm`（宿主声明名字 + 属性，载荷不透明）；三个 QQ 形态移到 `host_mediums.rs`；新增"Core 只按声明属性判一个它从没听说过的形态"的泛化测试；QQ 行为逐字不变（6 条原有渲染/往返测试改写后仍钉住同样的输出） |
| K7 `relation_store::nudge` 丢更新 | **已修** | `051bcd4` | 真库并发回归 + 变异验证（旧代码得 0.6、修复得 0.95） |
| K1 `Situation::restore` 拒绝终态 | **已修** | `be887aa` | 三种终态往返 + 变异验证（改回走 `new` 立刻变红） |
| K1 残余 `load_world` 单行坏数据整份中止 | **已修** | `1204cd1` | 逐行 fail-soft + 计数 + 日志；`LoadedWorld.report` 把"装载不完整"报给调用方；真库坏行用例 |
| K2 影子 id 让世界模型擦除失效 | **已修** | `1204cd1` | 新增唯一派生入口 `ShadowScope`，写入侧与擦除侧都调它；canonical + 影子 id 一起进谓词；`total()` 计入 `world_model`；真库用例 + 变异验证 |
| K3 群擦除 no-op + 重建会话 | **已修** | `1204cd1` | 包装改收**删除前**取好的 id，删掉会创建行的 `resolve_conversation`；真库用例 |
| P-C core 硬编码 `#` 命令前缀 | **已修** | `6a68081` | core 侧新测试 + 变异验证；收窄改由宿主用 `visible_reply_allowed` 表达 |
| P-E arbiter 按宿主运行时决定超时 | **已修** | `7643dd0` + `c9ac331` | 先无条件上膛；随后按用户拍板换成**宿主显式声明**（`ExecutionTimer{Declared,Undeclared}`，默认 fail-closed）+ typed error `ActionRejection::ExecutionTimerUnavailable`，两个宿主各自声明、`CoreHost`/`bridge` 从适配器派生（声明只写一份）；3 组变异验证 |
| P-F `CoreHost`/`ChannelAdapter` 接进 yunxi-cli | **已修** | `7643dd0` | CLI 27→31 条测试；接缝证据是适配器上的**真计数**（capability_reads/expression_calls/resolution_calls） |
| 测试卫生：共享表 DB 用例并行竞态 | **已修** | `0549047` | 进程级 `db_test_serial()`；`world_model` 过滤词 6/6 绿（改前 8 次 5 次红） |
| 门禁：本轮新增的真库回归接进 CI | **已修** | `6df87ce` + `5610999` | 世界模型装载/擦除 6 条 + K7 并发 1 条；门禁名 50 → **57**，全部存在 |
| P-D `turn_gate` 的宿主媒介特征位 | **半个已做**（重命名 + 冻结键/下标；布局泛化待重训） | 见下 | 变异验证：去掉 `serde(rename)` 立刻变红 |

### 本轮同时发现的两件"过程"事实

1. **分片审查员报的"27/27 真库用例通过"是逐条 `--exact` 跑出来的**，按过滤词跑整批时
   8 次里 5 次红。CI 每个门禁恰好就是单独一次 `--exact` 调用，所以这个竞态在 CI 里看不见。
   已修（`0549047`）。
2. **`cargo test --lib -- --ignored` 全量并行跑仍有 6 条红**，逐条单独跑全部通过，且都不是
   本轮改动引入：2 条需要真模型密钥（`live_model_*`）、1 条需要 `KOVI_DIAG_QUERIES`
   （手动诊断用例）、1 条需要已退役的 legacy 表 `kovi_bot_proactive_state`、2 条是
   `mind_store` / `erasure_tests` 的**模块外**并行竞态。CI 不按整批跑，所以不影响门禁；
   但本地"跑一遍 ignored"会看到红，值得单开一轮把 DB 用例的串行化补全。

### 待办（本轮明确留下的）

- **P-D**（见下）。
- **人级世界模型擦除 fail-open**（H5 的 #11）：目前失败只打 `[WARN]`、返回 0，且不重载内存。
  复核后判断**影响弱于报告描述**：删除失败时行仍在库里，内存里那份与库一致，下一次整表
  重写写回的是同样的行，不产生"擦除后复活"；真正的问题只是回执不体现失败。修法需要动
  `PersonDomainDeletion` 的返回结构（产品口径），建议与"擦除回执要说什么"一起定。
- **`-- --ignored` 整批的模块外并行竞态**（见上第 2 条）。
- **Kovi 生产点的计时器声明没有测试守着**（P-E 收尾留下的缺口）：把
  `QqActionAdapter::execution_timer` 改成 `Undeclared`，`cargo test -p model --lib`
  仍 1250 passed 一条不红——因为仓库里没有测试构造 `QqActionAdapter`（它要
  `RuntimeBot` + 真 `PostgresIdentityStore`）。当下的兜底是：声明只写一份
  （`bridge.rs` 从适配器派生，不重抄），且失败形态是**显式 typed error** 而不是静默，
  所以真配错时会在第一轮派发上响亮地报出来。要补的话需要给该适配器造 bot/真库夹具，
  或把 `start_inner` 里合成 arbiter 那段抽成可测的自由函数 + 假适配器用例。

### P-D：`turn_gate` 的宿主媒介特征位（已拍板：排期重训；本轮做零成本的那一半）

`crates/yunxi-core/src/model/turn_gate.rs` 的 `TurnGateInput.has_sticker` 与
`context_feature_index::HAS_STICKER = 14` 是 core 里第三处单宿主词汇。它与前两处不同：
它是**已训练模型的特征向量下标**，按位置进向量，改布局就等于让现有权重失效。

用户 2026-09-17 拍板"排期重训，把特征位泛化"。这件事拆成两半，只有前半能在不动权重的
前提下做：

**已做（本轮，零布局变化）**
- Rust 侧改名：字段 `has_sticker` → `has_host_media`，常量 `HAS_STICKER` → `HAS_HOST_MEDIA`
  （值仍是 14）。语义改成"宿主声明的自有媒介在不在"，**具体拿什么算归宿主**
  （`plugins/model/src/model/coalesce.rs` 用 `batch.sticker_reaction`）。
- **wire 键名与下标都冻结**，并且各有一条注释 + 一条测试钉住：
  - 键名 `has_sticker` 是跨语言契约（已采集数据集、`tools/turngate/`、后台标注导出的
    `FLAG_NAMES`，后者注释写明"顺序与 `review.py` 一致"），所以加了
    `#[serde(rename = "has_sticker")]`；改键要连数据集一起迁移。
  - 下标 14 与权重绑定；重命名不改布局，所以 `TURN_GATE_FEATURE_VERSION` **不动**。
  - 测试 `the_host_media_flag_keeps_its_frozen_wire_key_and_index` 同时钉这两条，
    变异验证：去掉 `serde(rename)` → 立刻变红。

**待排期（真的"重训"那一半）**
- 把"一个宿主媒介位"泛化成**按宿主声明的媒介种类**（多个位 / 一个声明集合），需要：
  重新采集训练数据（`tools/turngate/collector.py` 现在把 `has_sticker` 写成
  `has_face`，见 `:383`）→ 重训 → 重新标定阈值与 `abstain` 策略。
- 那是独立一轮的工作量，**不是重命名的收尾**。做完之前，index 14 的语义就是
  "宿主声明有自有媒介"，宿主换了要跟着换采集与训练。

---

---

## 6. 变更本文的规矩

本文是**一次评审的快照**，记录的是 `664bcdb` 上的事实。修掉某条之后，请在对应条目前加
`已修（<commit>）`，不要删除——上一轮评审的教训正是"写下来不等于会做"，删掉痕迹会让下一轮
重新发现同一个问题，并且无法回答"这条到底修了没有"。
