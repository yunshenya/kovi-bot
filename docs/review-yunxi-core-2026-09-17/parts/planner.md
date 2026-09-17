# 分片：planner

**覆盖**：`crates/yunxi-core/src/planner.rs` **全文 3375 行**，逐行读过，分段如下：

| 行段 | 内容 | 读法 |
|---|---|---|
| 1–215 | 常量表（`MAX_PLANNER_*` / `MAX_PLAN_*`）、`AffectState`、`RelationState`、`InteractionCues` | 逐行 |
| 216–308 | `evolve_interaction_state(_inner)`、`apply_interaction_cues` | 逐行 |
| 309–426 | `AffectTuning`、`drift_affect_state(_with)`、`MINIMUM_DRIFT` | 逐行 |
| 428–714 | `AffectInfluence`、`PredictionMissTuning`、`AffectTransition`（evolve/apply/apply_cues/apply_message） | 逐行 |
| 716–779 | `StructuralMessageSignals`、`structural_message_signals` | 逐行 |
| 781–896 | `relation_half_lives`、`drift_relation_state`、`RelationPull` | 逐行 |
| 898–1114 | `RelationConfidence(_Tuning)`、`relation_evidence_nudge`、`apply_relation_nudge(_damped)`、`adjust_relation_tension` | 逐行 |
| 1116–1144 | `blend_bounded`、`exponential_retention`、`decay_toward` | 逐行 |
| 1146–1615 | `PlannerStateSnapshot`、`PersonStateRead`、`PlannerInput` 全字段 + 构造器 + `validate` + `supports`/`declares_tool` | 逐行 |
| 1617–1703 | `DecisionDisposition`、`is_ambient_group_message`、`baseline_disposition` | 逐行 |
| 1705–2066 | `ConversationTurnDirective`、`StateUpdateProposal`、`DecisionPlan`/`PlanGoal`/`PlanExpectation` + 校验 | 逐行 |
| 2068–2280 | `ModelBackend`/`ModelBackendFuture`/`ModelBackendError`、`Planner`、`PlannerError`、两个校验错误枚举、`validate_topic` | 逐行 |
| 2281–3375 | `mod tests`（14 个 `#[test]` / 2 个 `#[tokio::test]`） | 逐条读过，只审"是否钉住契约 / 是否空洞" |

**基线**：d130798（工作区干净，只读，未改动 `crates/` 任何文件）

**一句话**：本片未发现 critical/high；1 条 medium（关系"底子打折"在生产 SQL 路径上没生效，属提交信息里已记账的延后项，迄今未落地）+ 5 条 low（序列化默认值、`expression` 的"硬保证"与实现相反、上下文字段无界、goal 上限只截断不校验、散落魔数）。

---

## 1. findings

### [medium] `RelationConfidence` 的"底子打折"在生产路径上从未生效：契约要求 SQL 适配器绑 `push`，而 `pull_sql` 只乘 `rate` —— （重报，已验证；`ec58cd9` 提交信息已把它记成延后项）
- **位置**：契约 `crates/yunxi-core/src/planner.rs:1058-1073`（`apply_relation_nudge` / `apply_relation_nudge_damped` 的文档）；打折实现 `crates/yunxi-core/src/planner.rs:887-895`；违反点 `plugins/model/src/yunxi/relation_store.rs:43-49`（`pull_sql`）、`:192-206`（13 个绑定里没有 push）、`:220` 起（`impl RelationStore` 只有 `get`/`set`，`nudge` 是 `:145` 的宿主自有方法）
- **证据**（原文引用）：
  ```rust
  // planner.rs:1064-1066 —— 内存路径**是**打折的
  pub fn apply_relation_nudge(state: RelationState, nudge: RelationNudge) -> RelationState {
      apply_relation_nudge_damped(state, nudge, RelationConfidenceTuning::default()).0
  }
  // planner.rs:1071-1073 —— 契约明写适配器必须绑同一个 push
  /// `RelationConfidence::of` 算出的 `push` 绑进语句（`familiarity` 已在行里，
  /// 不需要迁移）。
  ```
  ```rust
  // relation_store.rs:45-47 —— SQL 里只有 rate，没有 push
  "LEAST(1.0, GREATEST(-1.0, ({decayed}) + \
   (COALESCE({target_param}::float8, ({decayed})) - ({decayed})) \
   * COALESCE({rate_param}::float8, 0.0)))"
  ```
  ```rust
  // relation_store.rs:196-206 —— 绑定清单：person_id + 6 个 pull 参数 + 5 个半衰期 + 死区，没有 push
  let (affinity_target, affinity_rate) = pull_params(nudge.affinity);
  ...
  .bind(MINIMUM_DRIFT.as_secs_f64())
  ```
- **触发条件**：生产里任何一条相处证据 —— `plugins/model/src/yunxi/events.rs:279`（道谢）与 `plugins/model/src/relation_evidence.rs:330`（敌意/暖意判定）都是 `.nudge(person_id, yunxi_core::relation_evidence_nudge(strength))`，`relation_evidence_nudge` 返回的 `rate` 是**未打折**的原始 rate；随后走 `PostgresRelationStore::nudge` 的 UPDATE。
- **后果**（因果链已走通）：
  1. 库里 tension/affinity/trust 的实际步长 = `rate`，而设计值 = `rate × push`，`push = 1 - 0.6×clamp(familiarity,0,1)`（`planner.rs:932-938`）。`familiarity = 1.0` 的老关系，库里的推动力是设计值的 **2.5 倍**；文档标定的"约 31 条高置信敌意越过 0.6 静默阈值"（`planner.rs:996`、`relation_evidence.rs:427`）只对陌生关系成立，对处久了的人约 76 条的预期在线上不会发生。
  2. `RelationConfidence` / `RelationConfidenceTuning::max_damping` / `apply_relation_nudge_damped` 的返回值 **全仓没有任何生产调用方**：`apply_relation_nudge` 只出现在测试里（`plugins/model/src/relation_evidence.rs:436/447/462/476` 均在 `mod tests` 内），`adjust_relation_tension`（`crates/yunxi-core/src/cognitive_state.rs:790`）也一样只在 core 内部测试路径上被断言。也就是说 `ec58cd9` 想立的"她不是水泥，但老关系推不动"这条产品行为，目前只活在单测里。
  3. `ec58cd9` 提交信息自己写了"宿主那条 SQL 路径因此需要把 `push` 绑进语句……**这一条留在报告里，Core 这一侧先成立**"；`git log ec58cd9..HEAD -- plugins/model/src/yunxi/relation_store.rs` 为空，`grep -n push` 在该文件零命中 → 延后项至今没做。
- **建议修法**：`relation_store.rs` 的 UPDATE 里把速率因子绑成参数 `1 - 0.6 * GREATEST(0.0, LEAST(1.0, target.familiarity))`（`max_damping` 从 `RelationConfidenceTuning::default()` 读，别抄第二份数字），或让调用方先走 `apply_relation_nudge_damped` 取 `push` 再乘进 `RelationNudge.rate`。**需要产品口径**：老关系该有多"推不动"是取舍，但"文档/单测写在 core、线上走另一套"本身不是取舍。
- **确定性**：`已复核`（core 侧打折链、13 个 SQL 绑定点、两处生产调用方、提交历史均逐条核过；唯一未做的是连库实跑 UPDATE）

### [low] `relation_read` / `affect_read` 的 `#[serde(default)]` 默认仍是 `Ok`，把这两个字段存在的唯一理由（fail-closed）又打开了 —— （重报，已验证）
- **位置**：`crates/yunxi-core/src/planner.rs:1193-1203`（`#[default] Ok`）、`:1244-1245`、`:1249-1250`；消费点 `crates/yunxi-core/src/runtime.rs:4341`、`:4387`、`plugins/model/src/yunxi/core_model.rs:6324`
- **证据**（原文引用）：
  ```rust
  /// Storage failed. Core must not persist anything derived from this
  /// snapshot — least of all a fresh default over a real row.
  #[default]
  Ok,
  ```
  ```rust
  #[serde(default)]
  pub relation_read: PersonStateRead,
  ```
- **触发条件**：任何不带这两个字段的 `PlannerInput` 载荷被读入（注释自称 V1 载荷就是这样，`:1242-1243`），或宿主手搓 `PlannerInput::new()` 后忘记标 unavailable，且该轮存储读失败。
- **后果**：`relation_read == Ok` 且 `relation == None` → `runtime.rs:4387` 的守门放行 → 整行回写把库里真实的关系/情绪行覆盖成默认值——正是 `:1196-1201` 与 `runtime.rs:4341` 的注释要防的那件事。**当前仓内不可达**（`from_value::<PlannerInput>` 只出现在 `planner.rs:3232/3272/3354/3366` 的测试里），是潜伏契约缺陷。
- **建议修法**：把 `#[default]` 移到 `Unavailable`，或给 `PlannerInput` 写自定义 `Deserialize` 让字段缺失取 `Unavailable`。
- **确定性**：`已复核`（旧 P3 编号在该报告里是 `planner.rs:774`/`:779`、默认值定义 `:726-736`，本次逐条回到 HEAD 复核，形态未变、只换了行号）

### [low] `PlannerInput.expression` 文档写的"缺席 ⇔ 模型不会被调用"是一条与实现相反的硬保证 —— （新发现）
- **位置**：`crates/yunxi-core/src/planner.rs:1281-1292`（字段与文档）；实现 `crates/yunxi-core/src/runtime.rs:2004-2012`（`appraise_expression` 对非 `MessageReceived` 直接返回 `None`）、`:3339-3352`（`pass` 为 `None` 时**跳过**闸门、照常调模型）
- **证据**（原文引用）：
  ```rust
  /// **绑定是单向的**：这个字段缺席等价于"模型不会被调用"，是硬保证；而它
  /// 出现**不**要求模型必须产出表达——模型返回空计划是允许的，只是会被记成
  ```
  ```rust
  // runtime.rs:2010-2012 —— MessageReceived 以外的事件根本不做表达判定
  if !matches!(event.kind(), WorldEventKind::MessageReceived(_)) {
      return None;
  }
  ```
  ```rust
  // runtime.rs:3339-3343 —— pass 为 None 时这个 if 整体不成立，闸门形同不存在
  if let Some(pass) = pass.as_ref()
      && !self.expression_lets_the_model_through(&planner_event, observation.attention, pass).await
  ```
- **触发条件**：任何非 `MessageReceived` 的事件走完整规划路 —— `ProspectiveMemoryDue`（提醒到期）、`ToolCompleted`/`ToolFailed`（工具跟进轮）、`AutonomousConversationTick`（自主开口）、`HostDeclared`；此时 `input.expression == None`，而 `planner.plan(&input)` 在 `runtime.rs:3351`/`:3528` 照常被调用。
- **后果**：今天没有代码按这条文档做闸门（全仓只有 `runtime.rs:4842` 用 `input.expression.is_some()` 补 `ExpressionDropped` 标签），所以线上无损；但它是 core 对外契约里唯一一处写着"硬保证"的字段，第二个宿主照文档实现（"没有 brief 就别调模型"）会让**提醒到期、工具跟进、自主开口三条链路整条静默**——而且不会有任何报错，因为 `None` 本来就是一个合法值。
- **建议修法**：把这句话改成事实描述（"缺席表示这一轮 Core 没有做表达判定，是否调模型由调用方决定"），或把 `appraise_expression` 扩到非消息事件、让文档成真。属文档/契约口径，建议先定口径再改。
- **确定性**：`已复核`（两条 runtime 路径的 `pass == None` 分支、`input.expression` 的全部消费点都逐个看过）

### [low] `MAX_PLAN_GOAL_CHARS` 不是"接受上限"：构造器**静默截断**，校验路径只查字节 —— （新发现）
- **位置**：`crates/yunxi-core/src/planner.rs:1832-1835`（两个常量）、`:1837-1844`（`PlanGoal::new`）、`:1858-1876`（`validate_goal`）、`:1878-1887`（`bounded_goal`）、`:2049-2051`（`DecisionPlan::validate` 走的是 `validate_goal`）
- **证据**（原文引用）：
  ```rust
  pub fn new(summary: impl Into<String>) -> Result<Self, PlannerOutputValidationError> {
      let summary = summary.into();
      validate_goal(&summary)?;      // 只查空/NUL/字节数，不查字符数
      Ok(Self { summary: bounded_goal(&summary) })   // 静默截到 512 字符
  }
  ```
  ```rust
  if goal.len() > MAX_PLAN_GOAL_BYTES {   // validate_goal 里唯一的上限，是字节
  ```
- **触发条件**：(a) 走 `PlanGoal::new`（宿主 `core_model.rs:3467`、core `runtime.rs:6909`）传 513–2048 字节的目标文本；(b) 反序列化一个 `DecisionPlan`（`PlanGoal` 有 `Serialize/Deserialize` 派生、字段私有，构造只有 `new` 与 serde 两条路）得到 512–682 字符（2048 字节以内的 CJK）的目标。
- **后果**：(a) 模型给出的"这件事是为了什么"被无声切掉尾巴，无省略号、无日志、无 `Err`，而 `runtime.rs:2688` 会把它当作**每个后续回合都在场**的任务目的注入模型上下文；(b) 那条路上的目标可以超出文件自己声明的 `MAX_PLAN_GOAL_CHARS`（"Longest goal statement accepted"）——即"声明了上限但某条路径不校验"。同期同类字段 `SetTopic.topic` 走的是**拒绝**（`:2265-2277` 同时查字节与字符），两处口径不一致。
- **建议修法**：`validate_goal` 补 `goal.chars().count() > MAX_PLAN_GOAL_CHARS`（拒绝而不是截断），或在 `bounded_goal` 截断时留下标记/日志。
- **确定性**：`已复核`

### [low] 文档自称"有界"的两个上下文字段在 `PlannerInput::validate` 里没有任何上限；另有 4 个同性质的注入向量也不校验 —— （新发现）
- **位置**：校验函数 `crates/yunxi-core/src/planner.rs:1537-1588`；无上限的字段 `:1299-1305`（`activated_open_loops`，"按激活度降序、**有界**"）、`:1313-1319`（`tool_reliability`，"最不可靠的在前、**有界**"）、`:1232-1240`（`person_profile`）、`:1320-1325`（`world_confidence`）、`:1326-1331`（`prediction_errors`）、`:1251`（`capabilities`）
- **证据**（原文引用）：
  ```rust
  /// 这一轮被当前这句话重新激活的未结之事，按激活度降序、有界。
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub activated_open_loops: Vec<crate::OpenLoopActivation>,
  ```
  ```rust
  // validate() 里只兜住 5 个向量：memories / thoughts / open_loops / goals / participants
  if self.memories.len() > MAX_PLANNER_MEMORIES { ... }
  ```
- **触发条件**：任何宿主（含第二个宿主、离线回放、测试替身）往这 6 个字段里塞超量项；`validate()` 全部放行。
- **后果**：这些字段的消费者是**模型上下文组装**（宿主的 prompt 构建），于是"有界"实际由宿主自律保证而不是由 core 保证；同一文件里另外 5 个向量都有常量兜底，唯独这 6 个没有——按本仓"构造器严/反序列化松"的既有毛病，宿主导出的 `PlannerInput` 走一轮 serde 往返就能绕过任何宿主侧自律。仓内当前宿主确实自己收窄了（`runtime.rs:3985-3989`、`:4153`、`:4049` 的 `MemoryQuery::profile(..., MAX_PERSON_PROFILE_FACTS)`），所以**是契约漏洞而不是现网缺陷**。
- **建议修法**：给这 6 个字段各补一个 `MAX_PLANNER_*` 与对应错误变体（或至少在文档里删掉"有界"的承诺、写明"由调用方保证"）。
- **确定性**：`已复核`（6 个字段在 `validate` 里逐个确认没有出现；仓内生产调用点的收窄也逐个看过）

### [low] 情绪三条通道的速率是 20+ 个无名内联字面量，与同文件证据通道的做法相反 —— （新发现）
- **位置**：`crates/yunxi-core/src/planner.rs:266-277`（familiarity 的 0.012/0.005/0.004/0.002/0.002）、`:281-298`（comfort 的 -0.3/0.22/0.12/0.05/0.08/0.025）、`:662-686`（cues 的 0.04/0.075/0.03/0.25/0.12）、`:696-711`（message 的 0.025/0.12/0.04/0.08）、`:747-771`（结构信号的 0.18/0.12/0.65/长度分档/0.88/0.05/0.5/0.08/0.24/0.16/0.25/0.95）；对照 `:998-1015` 的 `HOSTILE_TENSION_TARGET` 等**全部有名字 + 标定文档**
- **证据**（原文引用）：
  ```rust
  let base_familiarity = match message.conversation_kind {
      ConversationKind::Direct => 0.012,
      ConversationKind::Group => 0.005,
      ConversationKind::System => 0.0,
  };
  ```
  ```rust
  // 同一文件里证据通道的写法：
  const HOSTILE_TENSION_TARGET: f32 = 1.0;
  const HOSTILE_TENSION_RATE: f32 = 0.2;
  ```
- **触发条件**：任何人想调"她多容易被一条消息熟悉起来 / 多容易被吓一跳"。
- **后果**：`AffectTransition`（`:501-518`）自称"情绪演化的唯一入口"，但它只把 `equilibrium` 与 `prediction_miss` 两支做成了可注入的参数表，`Message` 与 `Cues` 两支的速率**改不动**（`AffectTuning` 也只在 `drift_affect_state_with` 里生效）。结果是"调一个人的观感"要在 5 个函数体里翻字面量，而且 `:998-1015` 那种"锚点 + 口径"的说明在这三条通道上完全缺失。属于 brief §2.6 的参数集中问题，不是数值错误。
- **建议修法**：把这三条通道的速率并进 `AffectTransition`（或各自的 `*Tuning`），沿用证据通道的"常量 + 标定注释"写法；改数值等于改行为，需要单独一轮。
- **确定性**：`已复核`（字面量逐处数过；`AffectTuning` 全仓只以 `::default()` 出现，`grep -rn AffectTuning plugins/` 零命中）

---

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| core-purity §5.1 / P2 "core 硬编码 `#` 命令前缀" | `mind/decision.rs` 与 `model/intrinsic` 各写了一份 `starts_with('#')` | **已修**（`6a68081`）：core 全仓 `starts_with('#')` 零命中；`mind/decision.rs:81-88` 改成 `stop_requested \|\| !visible_reply_allowed` 并附解释注释 | `mind/decision.rs:81-88` |
| P2 medium「`continuation_to_agent` 在 core 内部三处判据不一致」 | 权威表认它，`mind/decision.rs` 与 `attention.rs` 都不认 | **仍在**（权威表现 `planner.rs:1638-1644` 含 `!continuation_to_agent`，且 `:1666` 用它；`mind/decision.rs:89-95` 的手写析取仍缺该字段；`attention.rs:66-89` 仍只读 Direct/stop/replies/addressed/explicit）。修点不在本片文件，故不重复开 finding，见 ⚠️ | `planner.rs:1638-1644`、`mind/decision.rs:89-95`、`attention.rs:69-89` |
| 特别注意项：宿主还有一份 `is_ambient_group_message` | `core_model.rs:5859` 的重复实现 | **仍在，但当前与 core 逐字一致**（含 `!continuation_to_agent`）；core 那份在 `planner.rs:1638-1644`。按指示不重复上报，只记状态 | `planner.rs:1638-1644` / `core_model.rs:5859-5865` |
| P3 medium「`relation_read`/`affect_read` 的 `#[serde(default)]` 默认 `Ok`」 | 潜伏的 fail-closed 失效 | **仍在** → 已列为本片 low finding | `planner.rs:1193-1203`、`:1244-1245`、`:1249-1250` |
| H7「宿主把 12 个心情名字泄漏进 core `AffectState`」 | 判定为**不是问题** | 复核确认：`planner.rs:45-51` 只有 4 个平台中立浮点，`AffectTuning`（`:326-344`）也只有数值与 `Duration` | `planner.rs:45-51` |
| P1「planner.rs:1821 是测试 fixture 里的 `qq.*`」 | 非生产代码，不计泄漏 | 复核确认：生产区 1–2280 内 `qq/onebot/kovi/napcat` 只出现在 `:1229`、`:1650` 的散文注释里（讲历史），无代码词汇 | `planner.rs:1229`、`:1650` |

⚠️ 上表第二行仍是一个**活的口径不一致**（同一条群消息：core 基线判 Reply、Mind 投影打 `LowSocialValue`、注意力阶梯可能整轮不叫 planner），且它的"权威定义"就在本片文件里；因为修复点在 `mind/decision.rs` + `attention.rs`（其它分片的文件），我只做复核不重复开条，请父 agent 决定归到哪一片。

---

## 3. 已确认不是问题（有价值的否定结论）

1. **`planner.rs` 生产区没有时钟、没有随机数、没有顺序依赖的外部状态。** `awk 'NR<=2280' | grep -n "Utc::now\|rand\|SystemTime\|Instant::now"` 零命中；`DateTime<Utc>` 只作为 `StateUpdateProposal::DeferOpenLoop.due_at` 的**数据字段**出现（`:1745`），`Duration` 一律由调用方传入（`drift_affect_state_with`、`AffectInfluence::Elapsed`）。`drift_*` / `apply_*` / `evolve_*` / `structural_message_signals` / `exponential_retention` 全部是纯函数。
2. **`apply_interaction_cues` 是原子的。** `planner.rs:226` 的 `cues.validate()?` 在**任何**计算之前，函数不改入参、返回新的 `InteractionStateEvolution`，因此不存在"部分应用后失败留下半个状态"。唯一的隐性分支是非法/他人 relation 被折成 `RelationState::new(person_id)`（`:227-229`），见未决线索 (a)。
3. **五维/四维取值范围在 core 自己产出的所有路径上都有界。** `AffectState::validate`（`:65-82`）与 `RelationState::validate`（`:107-123`）都先判 `is_finite` 再判区间（NaN 两道都拦）；`AffectTransition::evolve`（`:542-552`）在入口把非法状态折成 `default()`，之后每一步都过 `blend_bounded` 的 `clamp`，`Deliberate` 还额外校验 `proposed`（`:563-567`）；`decay_toward` 走 `f64` 中间量再夹回。测试 `repeated_high_intensity_interactions_remain_bounded`（`:3186-3222`）10000 轮钉住这条不变量。
4. **`MAX_PLANNER_*` / `MAX_PLAN_*` 常量逐个核对过使用点**（brief 问题 1 的直接答案）：`MAX_PLANNER_INTENTS`→`:2020`；`MAX_PLAN_EXPECTATIONS`→`:2040`；`MAX_PLANNER_STATE_UPDATES`→`:2026`；`MAX_PLANNER_MEMORIES`→`:1541`；`MAX_PLANNER_THOUGHTS`→`:1547`；`MAX_PLANNER_OPEN_LOOPS`→`:1553`；`MAX_PLANNER_GOALS`→`:1559`；`MAX_PLANNER_PARTICIPANTS`→`:1565`；`MAX_PLANNER_TOPIC_CHARS`/`_BYTES`→`:2265`/`:2272`；`MAX_PLAN_EXPECTATION_WINDOW_SECS`/`MIN_`→`:1953`。**唯一没被校验用上的是 `MAX_PLAN_GOAL_CHARS`（见上面 `MAX_PLAN_GOAL_CHARS` 那条 finding）**。
5. **`ModelBackend` 的 `Send` 约束自洽。** `ModelBackend: Send + Sync`（`:2074`）、`ModelBackendFuture<'a> = Pin<Box<dyn Future<Output=…> + Send + 'a>>`（`:2068-2069`），`Planner::plan(&self, …)` 的 future 因此可跨线程 await；`plan` 与 `complete` 互为默认实现（`:2078-2084`），全仓调用点只有 `complete`（`planner.rs:2158`、`model/fallback.rs:173/183/211`），所以"只实现 `complete` 的后端"不会被 `plan` 的默认 `Unavailable` 吃掉。
6. **`ModelBackendError` 把两件事分开了**：`Unavailable`（没有模型）/ `InvalidPlan{reason}`（模型说了非法东西）/ `Failed{message, retryable}`（`:2087-2095`）；且 core 把"输出校验失败"另立成 `PlannerError::InvalidOutput`（`:2161`/`:2172-2173`），不与"模型不可用"混。宿主确实在用这个区分（`core_model.rs:6243`、`runtime.rs:8934/8944`、`model/intrinsic/mod.rs:199` 都构造 `InvalidPlan`）。
7. **超时不由 core 保证，也不该由 core 保证。** `Planner::plan` 直接 `.await` 后端 future（`:2156-2160`），core 的 runtime 也没用 `timeout(...)` 包它（`runtime.rs:3351`/`:3528` 裸 `?`；全仓 `timeout` 只包 Mind 快照 `:1159`/`:4198` 与动作派发 `:3661`）。这是"宿主后端自己保证"的口径——不是缺陷，但目前的 trait 文档（`:2071-2077`）没写这条要求，第二个宿主很容易漏。
8. **判定沉默的那一轮没有被 core 调模型的路径**（brief §2.2 的直接检查）：`planner.rs` 内只有 `Planner::plan` 一处调用点；runtime 的两条路都在表达闸门之后才调它（`runtime.rs:3343-3352`、`:3490-3528`），`expression_lets_the_model_through` 为假时直接 `observed_without_planning` 返回。本片内**没有**违反单向边界的地方。
9. **`DecisionPlan::validate` 不做作用域检查不是漏洞**：`SetTopic` / `ConversationDirective` / `Relation` 的跨作用域写入在 `runtime.rs:4246-4252` 与 `validate_intent_targets`（`:5081-5118`）里逐条挡掉。
10. **`PlannerInput::declares_tool`（`:1610-1614`）不按作用域过滤，与 `EnvironmentCapabilities::declares_tool`（`arbiter.rs:397`）一致**，不是本片引入的口径分裂；它唯一的仓内消费者是 `core_model.rs:669` 的"自主回合只带通话工具"。
11. **`structural_message_signals`（`:731-779`）的边界是安全的**：`as_text()`/`attachments()` 都是借用不复制正文（`event.rs:470-472`、`:512-514`）；只看前 1025 个字符（`:738`）并把 `character_count` 夹到 1024（`:745`），所以超长正文不放大开销；问号同时认 `'?'` 与 `'？'`（`:740`）、感叹号同理（`:741`），中文标点不会误判；空串 → `character_count = 0` → `length_load = 0.0`；纯表情/纯附件 → 按附件条数（`min(4)`）计负载（`:757`）；控制字符不影响任何判据。没有 panic 面。
12. **`relation_evidence_nudge` 的符号与无效输入处理正确**：`+` = 不友好（`:1020-1022` 注释与 `:1034-1055` 一致），`NaN`/`0.0` → `RelationNudge::default()`（`:1030-1032`），`RelationPull::validate` 同时查有限性与区间（`:874-880`）。

---

## 4. 未决线索（未升级为 finding）

**(a) 非法关系读数会让 `RelationConfidence::of` 返回 NaN。** `apply_relation_nudge_damped` 在 `state.validate().is_err()` 时返回 `(RelationState::new(id), RelationConfidence::of(state, tuning))`（`:1080-1085`），注意第二个元素用的是**刚被判非法的那份 state**；`familiarity` 为 NaN 时 `NaN.clamp(0.0, 1.0) == NaN`（`:933`）→ `push = NaN`（`:937`）交给调用方，而 `:1071-1073` 的文档说这个 `push` 正是要绑进 SQL 的数。现有测试只把 NaN 放在 `trust` 上（`:2688-2696`），恰好绕开这条。**缺什么才能定性**：需要一个会把 `push` 写进 SQL 的适配器；当前仓内没有（生产路径根本不取 push，见 medium finding），所以无法给出触发链。

**(b) gratitude → social_energy 可能是无意的二次打折。** `:663-671` 先把目标写成增量 `social_energy + 0.04 * gratitude`，再用 `rate = 0.04` 去混合，净步长 = `0.0016 × gratitude`（满格善意只动 0.0016），比同一函数里 valence 通道的 `0.25 × 0.03 ≈ 0.0075`（`:673-676`）小一个量级；测试只断言 `grateful.affect.social_energy > affect.social_energy`（`:2743`）。**缺什么才能定性**：文档里没有这条通道的标定量级（对比 `:996` 对 tension 的"约 31 条"），无法判断 0.0016 是不是意图。

**(c) `evolve_interaction_state` / `apply_interaction_cues` 把"他人关系"与"非法读数"折成同一个结果**（`:261-263`、`:227-229`），调用方拿到的都是一个五维归零的 `RelationState`，无法区分"这个人没有行"和"这一行读到的是坏值"。仓内所有 store 的读路径都先 `validate`（`relation_store.rs:246-251`）所以当前不可达；一旦有第二个存储实现不校验，宿主 `core_model.rs:8572-8584` 会把归零行无条件写回。**缺什么**：第二个 Store 实现或一条能读到 NaN 行的路径。

**(d) `AffectInfluence::Cues` 是 public 枚举变体，直接用它调 `AffectTransition::evolve` 会绕过 `InteractionCues::validate`。** `apply_cues`（`:661`）自身不校验，校验只在 `apply_interaction_cues`（`:226`）里做一次。`NaN` 的 cues 会让 `blend_bounded` 产出 NaN affect 并原样返回（`f32::clamp` 传播 NaN）。仓内唯一的 `Cues` 构造点在 `:230`、已在校验之后，所以当前不可达；`planner.rs:2910-2913` 的测试还把"两条路逐位相同"钉成了契约，等于把"变体即已校验"写死。**缺什么**：第二个宿主的调用方式。
