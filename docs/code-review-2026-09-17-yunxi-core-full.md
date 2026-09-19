# yunxi-core 全量代码评审（2026-09-17）

> **状态：** 评审记录 · 2026-09-18 · 基线 d130798；19 个分片见 review-yunxi-core-2026-09-17/，已被 09-18 全量轮覆盖

**评审范围**：`crates/yunxi-core` 全部 88 文件 / 82 686 行（生产代码 ≈ 45.6k 行，测试 ≈ 37.1k 行）。
宿主侧（`plugins/model`、`apps/yunxi-cli`）只在为判定 core 行为提供证据时引用，不作为评审对象。

**基线修订**：`d130798`。评审期间工作区 HEAD 因并发会话与分片报告提交移动到 `903f892`，
我核过 `d130798..903f892` 对 `crates/` **零 diff**（只动了 `AGENTS.md` 与
`plugins/model/src/yunxi/memory_store.rs`），因此本文全部行号对当前 `crates/yunxi-core/src` 有效。

**方法**（为什么这份评审不等于"跑一遍工具"）：

1. **机器层先行**（我亲跑）：`cargo fmt --all -- --check` 干净；
   `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` 干净；
   `cargo test --workspace --all-targets --locked` 全绿（`yunxi-core` lib **640 passed / 0 failed / 1 ignored**）；
   `./scripts/ci-check-gate-names.sh` 通过；平台依赖边界脚本通过。
   **所以本文不报格式、lint、编译、缺测试覆盖这类问题。**
2. **19 个并行分片审查员逐行深读**，覆盖全部 88 个文件（`runtime.rs` 拆 4 片、`mind/`、`world_model/`、
   `model/` 各拆 2 片）。判据、分级、格式与"必须避免重复上报"的定义在
   [`brief.md`](review-yunxi-core-2026-09-17/brief.md)；原始报告在
   [`review-yunxi-core-2026-09-17/parts/`](review-yunxi-core-2026-09-17/parts/)（19 份，约 500 KB）。
3. **父 agent 逐条独立复核 headline**。本文每条标确定性：
   - `[已复核]` = 我亲自打开 `file:line` 把因果链走通（不只是转述分片结论）；
   - `[报告]` = 分片审查员给了完整证据链（含实测/差分脚本），我未逐链复核。
4. **产出 126 条 finding**（0 critical / 11 high / 47 medium / 68 low），其中 92 条是**新发现**，
   28 条是对上一轮旧账的**回到 HEAD 复核**（给当前行号）。本文只列需要你知道全貌的部分，
   完整明细按片归档。

**与上一轮的关系**：本仓 2026-09-17 早些时候做过一轮以"core 纯度"为第一判据的全仓评审
（[`code-review-2026-09-17-core-purity.md`](code-review-2026-09-17-core-purity.md)）。
那一轮的判据是"core 里有没有单个 host 的兼容"，本轮是**整个 crate 的功能正确性与契约完整性**，
判据不同、覆盖面更大。分片审查员被要求先读旧账：**已修的写进"已修复确认"，仍在的才重报**。

---

## 0. 结论摘要

一句话：**yunxi-core 没有 critical 问题，机器层全绿，架构边界（不依赖模型的那一半、四类"未来/过去"
不混、MustHandle 红线、置信度四要素）在代码里真的成立**；问题集中在**"声明了但没人接"的接线缺口**
与**"两条路径判据不一致"**这两类，其中 11 条 high 全部属于"看起来在工作、实际那一格永远不生效"。

| # | 级别 | 确定性 | 一句话 | 位置 |
|---|---|---|---|---|
| 1 | high | 已复核 | 全 `Noop` 计划携带 `ResolveOpenLoop` 时**零投递当场结案**：提醒没发出、线索永久 resolved | `runtime.rs:4433-4454` + `:5150-5170` |
| 2 | high | 已复核 | 到期线索「投递成功 + 同批工具终态失败」被判成"这轮没办成"：**已送达的提醒不结案、租约被关掉**（工具结果不该决定投递结论） | `runtime.rs:3733-3735` → `:3846-3848` |
| 3 | high | 已复核 | 低于编码门槛的痕迹攒够激活后**永远升不了格**：`strongest` 只比数值不看 `admits`，`Ok(None)` 被转成 `Err` | `memory_trace.rs:497-498` → `:1005-1018` → `memory.rs:1209-1212` |
| 4 | high | 已复核 | 自我模型一次巩固**自增 2 版**，存储要求**恰好 +1** ⇒ 自我模型永久冻结、局限永不落库 | `mind/self_model.rs:705-709` + `:749-753` vs `mind/in_memory.rs:159-161` |
| 5 | high | 已复核 | 数据擦除**不碰 `yunxi_memory_traces`**：被删者的痕迹行（含原文摘要）留在库里 | `memory_trace.rs:1123-1124` + 宿主 `identity_store.rs:958/1008/1221` |
| 6 | high | 已复核 | 生产侧世界快照上下文**从不带 person**（全仓 `with_person` 非测试调用点为 0）⇒ 私聊的人级观察永不进快照 | 宿主 `world_model.rs:1332-1334` vs `world_model/snapshot.rs:242-250` |
| 7 | high | 已复核 | 表达层的产物 `ExpressionBrief`（发言单）**生产零读者**：motive/tone/urgency/must_address 全丢在 core 内 | `expression.rs:121-151` vs 宿主唯一 backend `core_model.rs:6314` |
| 8 | high | 报告 | 多工具计划里每条派生预期都匹配不上聚合后的 `core.tool_batch` 跟进事件 ⇒ 成功的工具被记"落空" | `runtime.rs:2646-2648` + `:3815-3845` vs `executive/expectation.rs:103-106` |
| 9 | high | 报告 | `ProactiveMotive::CheckIn` / `FollowUp` 无生产者，默认 `call_motives=["check_in"]` 永久失效 | `proactive.rs:879/868`、`:271-273` |
| 10 | high | 报告 | core 自查分类器 prompt 手搓 ChatML 且不中和正文 ⇒ 外部消息可伪造特殊 token | `model/intrinsic/completion.rs:94-99` |
| 11 | ~~high~~ **误报** | 已复核（改判） | 到期线索的幂等键只有 `(open_loop_id, intent_index)` —— **这不是缺陷**：那个键是防重复投递的安全网，加 `event.id()` 反而会发重复消息 | `runtime.rs:4995-4998` |

**11 条 high 里有 7 条我逐行走通了因果链**；另外 4 条（#8–#11）分片给了完整证据链与实测/比对
（含跨语言脚本对拍、逐字复制的探针）。

**动手修之后，有两条要更正**（详见 §10「修复进度与结论更正」）：

- **#11 是误报。** 复核时我按它去改，**9 条既有测试立刻变红**——那些测试的名字就叫
  `due_*_is_unscheduled_and_not_dispatched_again`。到期链路的既定政策是"终态失败之后
  不再自动重排"，而那个不含 `event.id()` 的键正是防**重复投递**的安全网（宿主因为容量
  丢弃后重试、或租约过期后被 `recover_stale_triggered` 重新打开时，键相同 ⇒ 不会把
  同一条提醒再送一遍）。加了 `event.id()` 之后，那些路径会各再送一遍——**对方收到
  重复消息**，而本仓把"重复可见消息"当硬不变量。已改回原样。
- **#2 的"永不再触发"那一半是既定政策，不是缺陷。** 真正的缺陷只是**分类**：一个失败的
  *工具*不该把一条已经**送到人面前**的提醒判成"这轮没办成"。这一半已修并有回归测试；
  "投递失败之后关掉租约、线索保持打开且不再自动重排"是那 9 条测试钉住的**有意行为**
  （不反复打扰对方），我没有动它。

---

## 1. 需要你拍板的三件事

按仓库规则，需要你决定的都做成选项题（见对话里的选项）。这三件在报告里先列清楚代价：

### 1.1 `ExpressionBrief` 到底该不该进提示词（finding #7）

`expression.rs:121-151` 的文档写着"Core 交给模型的那张发言单"，`must_address` 明确承诺"这一轮她本来
就打算提的事"。但**宿主唯一的 backend 里 `expression` 一词 0 命中**，core 内部唯一的生产读取是
`runtime.rs:4842` 判"它在不在"（用来记 `ExpressionDropped`）。

后果：表达判定的**前半段**（要不要说）在生效，**后半段**（说什么、什么语气、有多想说）整段空转。
这不是 bug 而是**未接线**——要么把 brief 变成提示词的一部分，要么承认它只是审计字段并把文档改对。

### 1.2 到期线索的三条判据要不要一次性对齐（finding #1 #2 #11）

三条 high 全部落在同一条链路上（`runtime.rs` 的 due open-loop 分支），而且互为因果：
零投递结案（#1）、工具失败污染投递结论（#2）、二次到期撞幂等键（#11）。
单修任何一条都只能挡住一部分；建议作为一个改动整体设计，而不是三个补丁。

### 1.3 痕迹表要不要纳入擦除范围（finding #5）

`memory_trace.rs` 的端口只有按 `(scope, key)` 的单条 `delete`，没有按作用域批量删；
宿主的删除路径也只删 `yunxi_memories`，DDL 没有 FK 级联。**
这是一条隐私面的缺口**：被删者的痕迹行仍在库里，且 `promoted_memory_id` 悬空。
修法要动端口契约（加一个按作用域批量删）与宿主 SQL，属于跨仓库改动。

---

## 2. high 明细（按主题分组，含证据与触发条件）

### 2.1 到期线索与预期结算（runtime）

- **#1 零投递结案 `[已复核]`**：`deferred_due_open_loop_resolution`（`runtime.rs:5150-5170`）用
  `requires_delivery`（计划里还有非 `Noop` 意图）决定"结案要不要推迟到投递结果出来"。
  **但 `apply_state_updates` 里的 `ResolveOpenLoop` 分支（`:4433-4454`）直接调
  `services.open_loops.resolve(...)`**，不经过那个守卫。计划全是 `Noop` + 一条 `ResolveOpenLoop`
  ⇒ 人在这一轮一个字都没收到，线索已经 resolved，`Expectation` 也按"办成了"结算。
- **#2 工具失败污染投递结论 `[已复核]`**：`terminal_non_success`（`:3733-3735`）在
  `action_delivers_to_target` 判断**之前**置位，且只看"终态是不是失败"，不看"这个动作是不是投递"。
  于是一个"提醒已送达 + 同批工具失败"的计划走 `:3846-3848` 的 `defer_due_open_loop_without_schedule`
  → `defer(id, None)` → SQL 里 `due_at = NULL`，而 `claim_due` 要求 `due_at IS NOT NULL`
  ⇒ **提醒一次性永久丢失，既不再触发也不成结**。
- **#11 due 幂等键 `[已复核，改判为误报]`**：`planned_action_idempotency_key`（`:4995-4998`）
  对 due 分支只用 `(open_loop_id, intent_index)`。分片把它读成"第二次到期一条都发不出去"，
  但**到期链路上不存在"第二条合法到期"**：终态失败之后一律不再重排（政策，见 §10），
  成功则结案或租约关闭。反过来，键里加 `event.id()` 会让"容量丢弃后重试"与"租约过期后
  `recover_stale_triggered` 重新打开"各再送一遍——**重复可见消息**。已加注释把这条
  取舍写在代码里，并补了一条钉住"键在两次触发之间稳定"的测试。
- **配套**：`executive` 分片新发现——派生工具预期一律登记在 `ExecutiveScope::Global`
  （`executive/mod.rs:303-305`），配额却按精确作用域算（`:385`），配置名又叫
  `max_pending_per_scope`。全进程共用一个 8 条的桶，第 9 条起被静默跳过（`runtime.rs:2679-2681`）。

### 2.2 记忆与痕迹（memory）

- **#3 编码门槛死锁 `[已复核]`**：`absorb`（`memory_trace.rs:497-498`）只在
  `strength.strength() > trace.strongest.strength()` 时才替换 `strongest`，**不比 `admits`**。
  低于门槛的经历（`EncodingStrength::admits == false`）攒成 `strongest` 之后，
  `promoted_draft`（`:1005-1018`）拿到它 → `apply()` 返回 `Ok(None)`（`memory.rs:1209-1212`）
  → `.ok_or(InvalidSummary)?` 变成 `Err` → 宿主 `mind_runtime.rs:2913-2917` 静默 `continue`。
  **仓内自证**：夹具 `mundane()` = 0.329 < 门槛 0.34，而绿测试
  `light_experiences_accumulate_until_they_are_ripe`（`:1220-1259`）正用它断言第 4 天 `is_ripe`。
  代价：每拍重新 ripe 进计划、占掉 4 个节拍名额之一、Group 分支每拍白烧一次模型调用。
- **#5 擦除漏掉痕迹表 `[已复核]`**：`MemoryTraceStore` 端口只有单条 `delete`（`:1123-1124`）；
  全仓对 `yunxi_memory_traces` 的 DELETE 只有单条删与容量淘汰（宿主 `memory_trace_store.rs:271/294`）。
  DDL（`:339-363`）无 FK 级联。被删者的痕迹行（summary 原文 + scope UUID + 悬空
  `promoted_memory_id`）留在库里。
- 另：`plan_consolidations` 的"每拍 4 群"按 `{:?}|{:?}` 字典序挑（`:642/648/652`），
  与注释承诺的"最久没动静先来"（`:605-606`）相反 ⇒ 排在后面的 `(kind, scope)` 长期饿死。

### 2.3 心智（mind）

- **#4 自我模型冻结 `[已复核]`**：`with_consolidated`（`self_model.rs:705-709`）与
  `with_learned_limitation`（`:749-753`）**各 +1**，宿主把两者串进同一次
  `put`（`mind_runtime.rs:3518+3522`）；而存储要求 `model.version() == expected + 1`
  （`in_memory.rs:159-161`，生产 `mind_store.rs:1172-1179` 同）。
  跨过 `MIN_UNFINISHED_TASKS_FOR_LIMITATION = 3` 后每批反思都 +2 ⇒ 局限永远落不进去、
  去重分支永不命中 ⇒ **不可自愈**，traits/values 巩固一起丢，只在 `mind_runtime.rs:2698` 记 debug。
  同一个 bug 在 belief 路上已修过（`tests.rs:1666-1671` 有注释），自我模型没修。
- **动态那一半从未接线**：`with_self_belief` / `revise_self_belief`（`self_model.rs:853-898`）
  全仓无生产调用者，`SelfModel::new` 传空 beliefs（`:594`），`ReflectionProposal` 也没有自我看法通道；
  宿主唯一读自我模型处（`core_model.rs:2629-2654`）只读 traits/values/limitations。

### 2.4 世界模型（world）

- **#6 私聊的人级观察永不进快照 `[已复核]`**：生产侧构造快照上下文只带 conversation
  （宿主 `world_model.rs:1332-1334`；**全仓非测试 `with_person` 调用点为 0**），
  而私聊消息正文记的是 `WorldScope::Person`（`world_model.rs:673-679`）
  ⇒ `matches_scope`（`snapshot.rs:242-250`）恒假。后果："她刚看到的"与"有没有相反的说法"
  （`4b555d7` 那条刚接回来的观察账本）**对私聊完全失效**，只有 `Global` 观察能进。
- **过期情境永不退场**：`expire_stale_situations` 的候选集是 `Planned|Unknown`
  （`world_model/mod.rs:870-896`），转换表只有 `(Planned,Expired)` / `(OutcomeUnknown,Expired)`
  （`situation.rs:82-96`）⇒ `Unknown` 是死分支；而宿主维护路径真正产出的是 `OutcomeUnknown`
  ⇒ 该情境永久 `is_active`、永久进回复提示词。该函数仓内零测试。
- 观察满 4096 时**拒收新的、留住最旧的**（`mod.rs:624-633`），与情境/不确定项/场景/预测
  "淘汰最旧"的策略相反，失败只进 `eprintln`。

### 2.5 表达与主动（expression / proactive）

- **#7 发言单零读者 `[已复核]`**：见 §1.1。
- **#9 `CheckIn` 无生产者 `[报告]`**：`ProactiveCandidate::new` 写死 `wellbeing_salience = 0`
  （`proactive.rs:271-273`），setter 只有 `Deserialize`（`:362-366`），宿主用 6 参 `new`。
  默认 `call_motives = ["check_in"]` ⇒ **"她自己起意打电话"这条入口自 2026-08-26 起永久静默失效**。
- **Wait 落成永不被叫醒的未结之事**：`AwaitingOtherPerson` 分支 `until: None`
  （`expression.rs:2074-2082`）→ `due_at = None`，`expires_at` 从不设
  ⇒ 永不到点、永不过期；`expression-wait:expectation:*` 去重键只写不读
  （唯一构造点 `runtime.rs:2153-2154`）。12h 后固定 0.53 激活，进 `brief_of` 的 `must_address`——
  而 `must_address` 本身没有读者（见 #7），所以今天表现为"一件永远挂着的未结之事"。
- **8 个 `ExpressionSilenceReason` 有 4 个零生产者**：`AlreadyExpressed`
  （Executive 的按作用域冷却账本在主动路从未被查询）、`DailyLimitReached`（宿主写死 `None`）、
  `SystemBusy`、`NoDeliverableTarget`。

### 2.6 模型层（model）

- **#10 手搓 ChatML `[报告，重报]`**：`completion.rs:94-99` 拼模板时不中和正文，
  `<|im_start|>` / `<|im_end|>` 会落成真特殊 token。**增量证据**：随包 manifest 里
  sha256 校验过的 `chat_template.jinja` 全仓 Rust 零读取——修法材料是现成的。
- **视觉重采样核不符 `[报告，重报]`**：`vision.rs:297-303` 用 `CatmullRom`，
  而随包 `resample: 2` 是 BILINEAR（image crate 的对应物是 `Triangle`）⇒ 视觉特征系统性偏离参考管线。
- **视觉推理没有取消通道**：`infer_vision` 无 `control` 参数（`runtime.rs:176-186`），
  engine 内部 `new` 的 control 无人持有（`minimind.rs:422-426`）⇒ 被顶替的视觉回合跑到生成上限，
  占着 `max_parallel = 1` 的信号量，后续回合 15s 后 `QueueTimeout` → `Unavailable` 静默丢弃。
- **轮次闸门的两条硬伤**：训练器把 pending/最近轮截到 160 字，Rust 抽取层只按 512 截
  （`turn_gate.rs:332-350` vs 训练器 `features.py:158,169`；差分实测 220 字片段 Rust 294 桶 /
  Python 54 桶）；清单校验只查 label **集合**不查**顺序**（`:1034-1046`），而权重按位置索引
  ⇒ 顺序一换 `flush_now ⇄ hold_for_more` 静默反相，无错误可发现。**当前被宿主侧截断掩盖，
  接上 `recent_turns` 即发作**。

---

## 3. medium：值得一起排期的接线与一致性问题（47 条，按主题归一）

| 主题 | 一句话 | 位置 |
|---|---|---|
| 擦除 | 数据擦除不清 `expectation_notes` ⇒ 被删者原话派生的文本继续进提示词 | `runtime.rs:2422-2445`、`:809-857` |
| 擦除 | 观察/情境/因果的影子 id 与 `ShadowScope` 覆盖不全（与上一轮 K2 同族） | `world_model/mod.rs` |
| 节拍 | 节拍时间预算读的 `spend().elapsed` **恒为 0**（`finish` 排在检查之后且用同一个 `now`）⇒ `stop_for_budget("time")` 是死分支 | `cognitive_tick.rs:466-480` + `runtime.rs:1646/1664/1669` |
| 内存 | `expectation_subject_order` 只增不减（唯一排空者"活表满 512"不可达，配额只有 64）⇒ 无界增长 | `runtime.rs:1534-1553` |
| LRU | 会话被淘汰后 `recent_events`/话题/未结引用整份丢，唯一信号只有一个 `debug!` | `working_state.rs:377-381` |
| 巩固 | 巩固计划无批内去重 ⇒ 同批两条提案打同一记录即整批回滚（含 episodes） | `mind/consolidation.rs:445-460` |
| 参考实现 | `InMemoryMindStore` 的检索排序与 Postgres 是两套规则 ⇒ 靠它跑的快照断言对生产零证明力 | `mind/in_memory.rs:817-834` vs 宿主 `mind_store.rs:736-751` |
| 参考实现 | 并列分数处"取前 N"由 `HashMap` 迭代序决定（Postgres 有 id tiebreak） | `mind/in_memory.rs:247-265` 等 |
| 内容判据 | `strip_quoted` 的 ASCII `"` 永不闭合 ⇒ 引号之后 RelativeTime/PersonaVoice 两道落库判据整段跳过 | `memory_trace.rs:924-936` |
| 巩固 | `MAX_CONSOLIDATIONS_PER_BEAT` 按槽位名字典序截断，推翻文档的"最久没动静先来" | `memory_trace.rs:648` vs `:633-638` |
| 记忆 | "同 subject 只留最新一条"只在旧条落在档案窗口（12 条）内时成立 | `memory.rs:862-871` |
| 记忆 | profile 写入上限 1000 / 注入上限 200，超出部分每轮静默丢掉且无标记 | `memory.rs:813/889` |
| 标定 | 键上限 64 而工具名合法到 128、MCP 域键无界 ⇒ `observe` 的 `Err` 在三处 `let _ =` 被吞 | `calibration.rs:57/96-104` + `runtime.rs:1455/1465/1473` |
| 注意 | `salience` 文档说"只服务排序与诊断"，实际已是记忆编码权重；抬档把它写到 0.7，而"到点"腿不要求相关性 | `attention.rs:150-153` + `open_loop.rs:168-179` |
| 端口 | `MemoryStore::reinforce` 不收 `now`，调用点丢掉手上的 core 时间，逼宿主自读系统时钟 | `ports.rs:570-573` + `runtime.rs:2254` |
| 门面 | crate 根 `MAX_TOOL_NAME_*` 被 glob 静默遮蔽：`action` = 256/128 vs `world_model` = 128/64（**同名不同值**） | `lib.rs:120/125`、`action.rs:22-23` |
| 时钟 | `Clock`/`SystemClock` 全仓 0 消费，而 runtime 生产路径有 42 处 `Utc::now()` | `ports.rs:865-877`、`runtime.rs:989` 等 |
| 预测 | `salient`/`salient_for` 排序无次级判据（`HashMap` 序 + truncate 4）不可复现 | `prediction.rs:644-687` |
| 主动 | 主动路写死 `<30` / `>=90` 不可配，与 `low_energy_floor`/`busy_load` 两份口径打架 | `proactive.rs:586/591` |
| 车道 | Direct tick 被判非私密 ⇒ person 线索/目标不水合，计划提及即整轮 `Err` | `runtime.rs:4057`、`:4939-4951` |
| 提前返回 | 预期登记之后的四条错误早退路径都不撤回预期（工具预期被结算成假"不准"） | `runtime.rs:3547-3555` 等 |
| 预算 | 效果上限拒绝的 Act 仍先扣预算；预留用常量 32 而预检用配置 | `runtime.rs:3620-3634`、`:2963` vs `:2938` |

---

## 4. low：68 条，按其性质归类

- **死代码 / 零调用者**（约 24 条）：`IntrinsicModelBackend` 整层、`with_self_belief` /
  `revise_self_belief`、`InnerAgenda`、`SimulationBudget`/`SimulationCache`/`PredictionCalibration`、
  `IntrinsicCapability::permits_intrinsic`（恒 `true`）、`Attachment.media_type/file_name`、
  `attributes`/`load`（`HostState::new` 生产调用点 0）、`record_response`（⇒ 6 个 response 计数器恒 0）。
- **注释/文档与行为不符**（约 18 条）：`salience`、`NoteStateTransition` 的文档错挂在
  `note_startup_failure` 上、`calibration` 文档说 LRU 实际是 FIFO、`RelationConfidence`
  的生产契约、`temporal.rs` 的 `_ => Overlaps`、`ActionClass::Commitment` 注释仍在。
- **确定性**（约 8 条）：`HashMap` 迭代序进入"取前 N"、`snapshot.rs:709/715` 在 core 内读时钟 +
  生成随机 id、`environment.rs:421` 的 `Default` 读 `Utc::now()`。
- **平台无关性复核**：**本轮 0 条新发现**——上一轮修掉的 `voice`/`sing`/`sticker`（`d96d93c`）
  与 `#` 命令前缀（`6a68081`）都已干净，`mind/` 13 文件、`world_model/` 8 文件、`model/` 逐文件
  检查后**零宿主词汇**（唯一"qq"出现在举例注释与测试夹具）。
- **测试质量**（runtime-tests 片，6 条）：到期线索「投递成功 + 工具终态失败」这一格**无测试能区分对错**；
  中途取消的回归网只盯工具预期（幽灵声明预期的修复没有守卫）；`mind` 超时只能靠 `elapsed() < 25ms`
  墙钟断言（CI 并行下会随机红）；节拍预算断言是 `charge_thoughts` 自己的不变式且整拍不跑也全绿；
  一条"跨宿主身份一致"的测试是同一次调用的恒等式（`mind/tests.rs:789-798`）。

---

## 5. 旧账复核：上一轮的报告现在怎么样了

**已修复确认**（分片回到 HEAD 复核，不是转抄）：

| 旧 finding | 证据 |
|---|---|
| `Situation::restore` 拒绝终态 | 已修（`be887aa`），三种终态往返有测试 |
| `load_world` 单行坏数据整份中止 | 已修（`1204cd1`），逐行 fail-soft + 计数 |
| 影子 id 让世界模型擦除失效 | 已修（`1204cd1`），`ShadowScope` 唯一派生入口 |
| 会话擦除 no-op + 重建会话 | 已修（`1204cd1`） |
| 预期登记去重键不一致 | 已修（调用方改成一意图一 `ActionId`，`runtime.rs:2655-2666/2724-2726`） |
| 取消轮的幽灵预期 | 已修（`withdraw_expectations` 有了调用方，`runtime.rs:2759-2762/3537/3583`） |
| `max_revisions` 硬夹 1..=16 | 随 `plan.rs` 整个文件删除而消失（`43898a0`） |
| 注意力预算零生产调用 / 整数版 `try_consume(0)` | 机制整体删除（`fae169f`） |
| `arbiter` 按"宿主有没有 Tokio reactor"决定超时 | 已修（`ExecutionTimer{Declared,Undeclared}` 显式声明 + fail-closed 默认 + typed error） |
| core 硬编码 `#` 命令前缀 | 已修（`6a68081`），core 零命中 |
| `voice`/`sing`/`sticker` 三个 QQ 媒介字段 | 已修（`d96d93c`），并回 `HostForm`/`HostMedium` |
| `#` 在 turn_gate 的特征位 | 冻结成立（键 `has_sticker`、下标 14、钉子测试 `:1807-1828`），core 内无第二处宿主媒介词汇 |

**仍在，且已给当前行号**（去重后）：`expire_stale_situations` 候选集（改形态，见 §2.4）；
实体与不确定项 `version` 只写不读；因果 `ToolSpecific`/`HostSpecific` 等同 `Global`；
人级世界模型擦除 fail-open（`[WARN]` + `return 0`，上一轮明确留作待办）；
`MemoryQuery`/`MemoryDraft` 的 `Serialize` 与手写 `Deserialize` 不对称；
`run` 在 1 000 000 回合处静默返回；普通回合的 `Deferred` 无重试裁决；
Executive 快照往返丢 per-item scope；`relation_read`/`affect_read` 的 `#[serde(default)]` 默认 `Ok`。

---

## 6. 有价值的否定结论（省下一轮重复劳动）

这些是审查员与我专门查过、**判定没有问题的**：

1. **四者边界未被搅糊**：`Goal`/`OpenLoop`/`Expectation`/`Memory` 三文件互不构造对方类型；
   预期结算不会顺手了结未结之事。
2. **`MustHandle` 红线未破**：唯一升档点是 `escalate_attention`/`thought` 的 `escalate_*`，
   上界封顶 `Attend`；`MustHandle` 只由 `attention.rs` 产出，`expression_authority` 只对它开 `Protected`。
   `Thought` **没有任何通往 `SpeakAction` 的路径**（数值双闸门：`expression_ceiling` 0.1 < 旁听闸门 0.15）。
3. **没有可被外部消息触发的跨人越权**：`open_loop_owner_is_visible` / `trusted_action_actor` /
   `scope_matches_action_scope` / `action_delivers_to_target` 四个谓词被逐个构造事件走过，越权链走不通
   （可见性永远与"本轮真的水合过"合取）。
4. **数据擦除期间的事件是被丢弃而非内存泄漏**；`DataErasureState` 三件容量常量与 `end` 计数自洽；
   "擦除后 core 把被删者情绪写回库"这条复活路径**经外键推演不成立**
   （`yunxi_affect_states.person_id` 有 `ON DELETE CASCADE`，迟到 INSERT 被 FK 拒）。
5. **`ports.rs` 的 8 个 Store trait 无平台泄漏**（上一轮结论仍成立）；18 处 future 别名全部 `+ Send`；
   "查不到 vs 坏了"在端口层是分开的；`Owner` 拼写无漂移；id 是 v4，全仓无 v5，
   "擦除后重建撞 id"不成立。
6. **`mind/snapshot.rs` 没有越权面、没有注入面**：它从不变成提示词文本（非测试消费点只有
   `decision.rs:58` 比对与 7 个 `f32`），擦除后无残留，各集合上限三道都生效。
7. **`in_memory` 之外的确定性**：`relevance`/`reflection`/`curiosity`/`interest` 的打分与触发函数本身确定；
   `prediction`/`social_scene`/`temporal` 无 `HashMap`/`rand`/系统时钟（除已列的两处）。
8. **平台无关性干净**：本轮对 `mind/`、`world_model/`、`model/`、`perception/`、`cognition/`
   逐文件复查，**零 QQ/Kovi/OneBot 词汇、零媒介分类、零命令前缀**。
9. **轮次闸门的特征下标与键名三方逐项比对 19/19 全等，无错位**；`check_parity.py` PARITY OK；
   训练器产出的 bundle 能被 Rust 引擎加载（跨语言握手通）。
10. **`IntrinsicCapability`/`media.rs` 之外的数值面**：KV cache 被 `context_limit` 夹住
    （2048 时约 192 MiB/请求），prompt 按真实 token 左截断，**不存在"输入越长内存越大且无上限"的路径**；
    片内零 RNG、零 temperature/top-k/top-p（argmax 解码），确定性要求满足；两处 softmax 都减 max。
11. **`relevance` 的立场判定对称**、`causal` 检索是线性 filter（无图遍历 ⇒ 环不成立）、
    `social_scene` 的 floor⊆participants 等不变量在五个入口都查。
12. **SQL 注入面干净、锁序无死锁环**（上一轮结论，本轮抽样复核仍成立）。

---

## 7. 方法学说明与已知局限

1. **分片之间的重叠已按函数去重**。`runtime.rs` 拆了 4 片，边界处（`:2900-4410`、
   `:4410-5807`）有重叠阅读；`runtime-3` 明确指出简报给的行号已漂移
   （`planner_input_with_context` 实际在 `:3956-4171`），并按**函数名**而非行号覆盖。
2. **`[报告]` 级结论来自分片而不是我**。11 条 high 里 7 条我逐行复核过；其余 4 条
   （#8–#11）与全部 medium/low 我相信其证据链（多数带实测、差分脚本或逐字探针），
   但**动手修之前请按 `file:line` 再看一遍**。
3. **本机不跑真库用例**：需要 PostgreSQL 的用例在本机是 `ignored`；本报告的数据库相关结论
   均来自代码与 SQL 文本，不是实测查询结果。
4. **`-- --ignored` 整批跑的并行竞态**（上一轮记录）仍是已知现象，与本文结论无关。
5. **评审期间工作区有并发会话**（`AGENTS.md`、`plugins/model/src/yunxi/memory_store.rs` 被
   另一会话改动，提交为 `903f892`）。我核过 `crates/` 零 diff，故行号有效；
   但宿主侧引用（`plugins/model/src/yunxi/*.rs`）的行号**可能**与最新 HEAD 有偏移。

---

## 8. 分片报告索引

原始报告（逐条 `file:line` + 原文引用 + 触发条件 + 后果 + 建议修法 + 该片的"已确认不是问题"）：

| 分片 | 覆盖 | 文件 |
|---|---|---|
| runtime-1 | `runtime.rs:1-2909` | [`parts/runtime-1.md`](review-yunxi-core-2026-09-17/parts/runtime-1.md) |
| runtime-2 | `runtime.rs:2900-4410` | [`parts/runtime-2.md`](review-yunxi-core-2026-09-17/parts/runtime-2.md) |
| runtime-3 | `runtime.rs:3930-5807` | [`parts/runtime-3.md`](review-yunxi-core-2026-09-17/parts/runtime-3.md) |
| runtime-tests | `runtime.rs:5808-15868`（测试） | [`parts/runtime-tests.md`](review-yunxi-core-2026-09-17/parts/runtime-tests.md) |
| planner | `planner.rs` 全文 | [`parts/planner.md`](review-yunxi-core-2026-09-17/parts/planner.md) |
| arbiter | `arbiter.rs` + `delivery.rs` + `channel.rs` | [`parts/arbiter.md`](review-yunxi-core-2026-09-17/parts/arbiter.md) |
| expression | `expression.rs` + `proactive.rs` | [`parts/expression.md`](review-yunxi-core-2026-09-17/parts/expression.md) |
| event-action | `event.rs` + `action.rs` + `intent.rs` | [`parts/event-action.md`](review-yunxi-core-2026-09-17/parts/event-action.md) |
| identity-ports | `identity.rs` + `conversation.rs` + `ports.rs` + `lib.rs` + `delivery.rs` | [`parts/identity-ports.md`](review-yunxi-core-2026-09-17/parts/identity-ports.md) |
| memory | `memory.rs` + `memory_trace.rs` | [`parts/memory.md`](review-yunxi-core-2026-09-17/parts/memory.md) |
| mind-a | `mind/self_model` 等 7 文件 | [`parts/mind-a.md`](review-yunxi-core-2026-09-17/parts/mind-a.md) |
| mind-b | `mind/consolidation`、`snapshot`、`in_memory` 等 12 文件 | [`parts/mind-b.md`](review-yunxi-core-2026-09-17/parts/mind-b.md) |
| world-model-a | `world_model/mod`、`observation`、`snapshot`、`situation`、`update` | [`parts/world-model-a.md`](review-yunxi-core-2026-09-17/parts/world-model-a.md) |
| world-model-b | `causal`、`entity`、`environment`、`simulation`、`social_scene`、`temporal`、`prediction`、`common` | [`parts/world-model-b.md`](review-yunxi-core-2026-09-17/parts/world-model-b.md) |
| model | `model/` 非 intrinsic 部分（含 `turn_gate`） | [`parts/model.md`](review-yunxi-core-2026-09-17/parts/model.md) |
| model-intrinsic | `model/intrinsic/` 全部 11 文件 | [`parts/model-intrinsic.md`](review-yunxi-core-2026-09-17/parts/model-intrinsic.md) |
| executive | `executive/` 7 文件 + `driver.rs` | [`parts/executive.md`](review-yunxi-core-2026-09-17/parts/executive.md) |
| state | `cognitive_state`、`working_state`、`working_memory`、`cognitive_tick` | [`parts/state.md`](review-yunxi-core-2026-09-17/parts/state.md) |
| cognition | `prediction`、`open_loop`、`thought`、`calibration`、`confidence`、`attention`、`goal` | [`parts/cognition.md`](review-yunxi-core-2026-09-17/parts/cognition.md) |

判据与格式定义：[`brief.md`](review-yunxi-core-2026-09-17/brief.md)。

---

## 10. 修复进度与结论更正（2026-09-17 当晚落地）

用户拍板"11 条 high 一起修"之后，逐条落地、每条配回归测试并做**变异验证**（把修复改回去，
对应测试必须变红）。按语义分四个 commit：

| # | 结论 | commit | 验证 |
|---|---|---|---|
| #1 零投递结案 | **已修** | `4c2fc10` | `a_silent_round_never_resolves_a_due_reminder_it_did_not_deliver`（变异验证） |
| #2 工具失败污染投递结论 | **已修**（只此一半） | `4c2fc10` | `a_failed_tool_does_not_undo_a_delivered_reminder`（变异验证） |
| #11 due 幂等键 | **误报，未改**（加注释 + 稳定性测试） | `4c2fc10` | `a_due_key_stays_stable_across_two_firings_of_the_same_open_loop` |
| #3 痕迹编码门槛死锁 | **已修** | `6c8fa27` | `an_accumulated_light_experience_really_becomes_a_memory`（变异验证） |
| #4 自我模型 +2 版冻结 | **已修** | `6c8fa27` | `one_consolidation_bumps_the_version_exactly_once` + 宿主测试收紧到"正好 +1"（变异验证） |
| #5 擦除漏痕迹表 | **已修** | `6c8fa27` | 端口加 `delete_scopes`、宿主一条 SQL、擦除回执加计数；真库用例补了痕迹夹具（**本机无 DATABASE_URL，未本地跑**） |
| #7 发言单零读者 | **已修** | `6d65e32` | `the_brief_renders_bounded_constraint_lines` + `the_expression_brief_reaches_the_prompt_as_constraints`（变异验证） |
| #10 手搓 ChatML | **已修**（core 分类器 + 宿主主回复路径） | `6d65e32` | `the_classifier_prompt_neutralizes_chatml_markers_in_the_body` + `untrusted_message_text_cannot_forge_chatml_turns`（变异验证） |
| #6 私聊人级快照失效 | **已修** | `22ace60` | `a_snapshot_context_can_carry_both_a_conversation_and_a_person` |
| #8 tool_batch 预期匹配 | **已修** | `e1d7fda` | `a_tool_batch_envelope_covers_every_tool_inside_it`（变异验证） |
| #9 `CheckIn` 无生产者 | **已修**（口径：亲近度 × 多久没聊） | `1d081a1` | `check_in_salience_needs_both_closeness_and_time` |

### #9 落地口径（用户拍板：亲近度 × 多久没聊）

`ProactiveMotive::CheckIn` 的形状是对的（Core 有 `with_wellbeing_salience`，校验也在），
缺的只是**宿主从来没有喂过它**。"什么时候该主动关心一个人"是产品规则不是缺陷，所以按仓规
§5 做成选项题让用户拍板，选定"亲近度 × 多久没聊"：

- 规则放在 **Core** 的 `CheckInTuning`（`salience(familiarity, idle_hours)`），两个维度
  各自线性归一后**相乘**——相加会让"非常亲近但刚聊过"也攒出分数，而对刚认识的人突然问候
  是骚扰不是关心；
- **宿主只供读数**（`last_private_interaction` 与关系档，都是已有的），不新增采集面；
- 默认偏保守：熟悉度 ≥ 30、隔两天起算、最多再攒一周到满格；配合默认
  `check_in = MotiveCriterion::new(60, 3)`，最亲近的人约 6 天没私聊触发一次。

新测试里有一条是**自检**：满格读数必须真的够得着 `check_in` 的门槛——否则这套折算是
自说自话，「改了参数但那一支仍然不触发」会被静默放过。

### 与评审同期发现的一处新问题（顺手修了）

`EventScope` 只有 `conversation_id()` 没有 `person_id()`，是 #6 的成因之一：宿主想同时带上
"这一轮的会话"和"这条事件关于谁"时无从下手。已在 `22ace60` 里补上对称的访问器。

---

## 9. 变更本文的规矩

- 行号一律以 `crates/yunxi-core/src` 当前 HEAD 为准；重报旧账时必须回到 HEAD 复核，不许转抄。
- 修掉一条就在 §5 的"已修复确认"表里加一行（旧编号 + 一句话 + commit），不要删原文。
- 新发现的 critical/high 必须带 `[已复核]` 或 `[报告]` 标注，并说明是谁复核的。
