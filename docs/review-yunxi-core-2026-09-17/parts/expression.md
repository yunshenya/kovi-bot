# 分片：expression

**覆盖**：
- `crates/yunxi-core/src/expression.rs` **1–2268 逐行**（生产代码；`#[cfg(test)]` 起于 2269，测试段按需检索：通读 2640–2799、用例清单 2345–3036，其余用于验证具体分支）。
- `crates/yunxi-core/src/proactive.rs` **1–1025 逐行**（生产代码；tests 1026–1408，通读 1209–1408）。
- 为走通因果链另读（证据用，不评）：`runtime.rs` 1092–1180 / 1280–1360 / 1995–2194 / 2300–2430 / 3310–3364 / 4703–4742 / 4820–4860 / 15200–15245；`executive/mod.rs` 125–200、595–650；`executive/policy.rs` 30–130；`attention.rs` 1–190；`event.rs` 1200–1209；`open_loop.rs` 520–600、700–720、790–830、970–1060；宿主侧 `plugins/model/src/yunxi/proactive.rs`（全文件）、`config/executive.rs`、`config/expression.rs`、`config/proactive.rs`（检索）、`proactive_chat/mod.rs` 300–420 / 490–570 / 1040–1090 / 1120–1200、`proactive_chat/observation.rs` 1–40、`yunxi/core_model.rs`（检索 + 430–460 / 5960–5990 / 6314–6400）。

**基线**：d130798

> 说明：本轮两个文件在上一轮评审之后被重写过（`bbc93dd` 表达决策链立成四段、`12ce087` 删掉第二套政策路径、`0e14c74` 主动判定搬回 runtime、`a8db391`/`86908a2`/`d13d53e`）。下面所有行号都是当前 HEAD 的。

## 1. findings

### [high] 表达层的产物 `ExpressionBrief`（"发言单"）在生产里**没有任何读者**：motive / tone / urgency / must_address 全部丢在 core 内部（新发现）

- **位置**：`crates/yunxi-core/src/expression.rs:121-151`（契约声明）、`crates/yunxi-core/src/runtime.rs:3336-3339`（唯一装配点）、宿主唯一后端 `plugins/model/src/yunxi/core_model.rs:6314`
- **证据**（原文引用）：
  ```rust
  /// Core 交给模型的那张"发言单"。
  ///
  /// **它是约束，不是建议。** Core 已经决定了她要开口、对谁说、因为什么、
  /// 必须提到什么；模型只负责把这些变成她真正会说的那句话。
  ```
  ```rust
  // runtime.rs:3337-3339
  input = input
      .with_encoding(pass.encoding)
      .with_expression(pass.assessment.brief().clone());
  ```
  零消费者（全仓 grep，`plugins/` 与 `apps/` 下 0 命中）：类型名 `ExpressionBrief`、字段访问 `input.expression`、以及全部取值器 `must_address()` / `tone()` / `motive()` / `target()` / `urgency()`。宿主唯一的 `impl ModelBackend`（`plugins/model/src/yunxi/core_model.rs:6314`）所在文件里 **"expression" 这个词 0 命中**；core 的 `Planner::plan`（`planner.rs:2152-2163`）只校验后把 `input` 原样交给后端。core 内部唯一的生产读取是"它在不在"：
  ```rust
  // runtime.rs:4842-4844
  if input.expression.is_some()
      && !plan.intents.iter().any(|intent| matches!(intent, crate::CognitiveIntent::Speak { .. }))
  { record.reason_tags.push(crate::ExecutiveReasonTag::ExpressionDropped); }
  ```
- **触发条件**：任何一次 `Speak`（或被 `Protected` 放行）的轮次。
- **后果**：模型看不到 motive（她为什么开口）、`tone.restraint`（把社交风险如实折算出的克制程度）、`urgency`、以及 `must_address`（她本来就打算提的未结之事 / 预测误差）。于是"Core 决定是否表达、模型只决定如何说"这条边界的**输出半边在生产上是空的**：模型只知道"轮到我说了"。注意 `runtime.rs:15219-15239`（断言 `must_address` 带着"辞职"）只断到 `PlannerInput`，没有第二跳，所以测试是绿的。tone 这一项宿主另有近似物（`core_model.rs:2620` 的 `affect_tone_guidance` 从 affect/关系渲染语气），**motive 与 must_address 没有任何替代**。
- **建议修法**：把发言单渲染成宿主提示词的一段（一处），或让 core 提供 `ExpressionBrief` 的规范化段落供宿主引用。需要产品决策：motive/tone 是进提示词，还是只作为投递后审计字段（若选后者，应把 121–142 的契约文档改成"内部审计产物"）。
- **确定性**：`已复核`（"零消费者"是逐个符号 grep 出来的；宿主只有一个 backend 实现，`Planner::plan` 不渲染任何提示词）

### [medium] `AwaitingOtherPerson` 的等待落成一件**没有时点、也不会被它等的那件事叫醒**的未结之事（新发现）

- **位置**：`crates/yunxi-core/src/expression.rs:2071-2083`、`crates/yunxi-core/src/runtime.rs:2122-2124`、`:2133-2135`、`:2152-2155`
- **证据**（原文引用）：
  ```rust
  // expression.rs:2074-2083
  return Some(ExpressionWait {
      reason: ExpressionWaitReason::AwaitingOtherPerson,
      until: None,
      summary,
      urgency: impulse.urgency,
      created_at: input.now,
      source_event_id: input.source.event().map(WorldEvent::id),
      open_loop_id: None,
      expectation_id: input.pending_expectation_ids.first().copied(),
  });
  ```
  ```rust
  // runtime.rs:2122-2124
  let due_at = wait
      .until()
      .map(|until| until.min(now + chrono::Duration::seconds(MAX_EXPRESSION_WAIT_SECS)));
  ```
  ```rust
  // runtime.rs:2133-2135（注释，就是本条要核的承诺）
  // - `AwaitingOtherPerson`：等的是**某一条预期**。它自己的结算由预期账本管，
  //   这里只留一件指向那条预期的未结之事（去重键按预期 id，跨事件稳定），好让她
  //   在那条预期了结之后被叫回来重新判一次。
  ```
- **证据链（逐条走通）**：
  1. 这一支 `until: None` ⇒ `due_at = None`（runtime.rs:2122-2124）。
  2. 落库的 draft 只有 `with_due_at(None).with_source_message_id(..)`（runtime.rs:2172-2175），`expires_at` **从未设过**：`OpenLoopDraft::new` 把它默认成 `None`（`open_loop.rs:307`，唯一 setter 是 `:366-367`），而 `is_expired_at` 对 `None` 恒假（`open_loop.rs:714-716`）⇒ 这件未结之事永不"到点"、永不"过期"。
  3. 那个"预期 id 去重键"是**只写不读**：全仓 `expression-wait` 只出现在 `runtime.rs:2153-2154` 这两个**构造**点；预期结算路径（`runtime.rs:1309-1347`）只写预测误差/校准/任务观察，**从不碰未结之事**（也没有按 `dedupe_key` 反查未结之事的地方）。
  4. 它的激活因此只剩"放久了"一条（`open_loop.rs:1024-1058`）：`age_floor=30min` → `age_full_scale=12h`、`age_gain=0.35`、`salience_weight=0.45`（`open_loop.rs:806-809`），而这件 draft 的 salience 固定 = `40 + urgency(0)*50 = 40`（runtime.rs:2167）⇒ 12 小时后**恒定 0.53**。
  5. 0.53 会一直留在 `activations` 里抬高 relevance/`unresolved`，并经 `brief_of`（`expression.rs:2165-2176`）进入前 3 条 `must_address`；而这件"未结之事"的 summary 是当时那条**旁听消息的正文**（`wait_summary`，`expression.rs:2126-2143`）。
- **触发条件**：一条没点她名、优先级 High（知觉 Attend）的群消息；该会话里有未结算预期，且她手上有未结之事/念头把 `unresolved` 抬过 `expectation_pressure_gain`（否则更早的旁听闸门就拦下了）。
- **后果**：每个未结算预期最多留一件永不结案、永不唤醒、正文是别人闲聊的"未结之事"（上限 = 每作用域 `expectation_limit` 8，`plugins/model/src/config/executive.rs:40`）；半小时后开始、12 小时后固定在 0.53 参与判定与发言单。`5ef418f` 修的是"重复堆积"，但"被叫回来重新判一次"这半句至今没有实现路径。
- **建议修法**：给这一支一个真时点（例如绑定那条预期的窗口 `due_at`，让它走既有 `ProspectiveMemoryDue` 唤醒），或在预期结算时按 `dedupe_key` 收掉对应的未结之事。只做前者即可让 `open_loop_id` 的 `defer` 路径接管。
- **确定性**：`已复核`（core 链路逐行走通；宿主 store 原样绑定 draft 的 `expires_at`，`open_loop_store.rs:438-452`，没有兜底 TTL）

### [medium] `ExpressionSilenceReason` 8 个变体里 **4 个**在生产没有生产者；"她刚说过就不再主动"这道硬闸从未生效（新发现）

- **位置**：`crates/yunxi-core/src/expression.rs:1148-1167`（变体）、`:1652-1663`（`silence_reason_for`）、`:2707-2721`（唯一让它成立的东西：测试手搓的请求形状）
- **证据**（原文引用）：
  ```rust
  // executive/mod.rs:147-154 —— 唯一的入站请求构造器
  pub const fn inbound(deliverable: bool) -> Self {
      Self { addressed: true, urgency: 0.0, deliverable, system_load: None }
  }
  ```
  ```rust
  // executive/mod.rs:612-620 —— 冷却只在"不是冲她来的"时参与
  if !request.addressed && !urgent {
      ... && !cooldown_elapsed(*last, now, policy.cooldown)
      { return ExpressionVerdict::Veto(ExpressionVetoReason::CooldownActive); }
  }
  ```
  ```rust
  // expression.rs:2709-2716（测试）—— 生产调用点永远不会传的形状
  &crate::ExpressionRequest { addressed: false, urgency: 0.0, deliverable: true, system_load: None },
  ```
  逐变体可达性（**当前 HEAD**）：

  | 变体 | 唯一的产生路径 | 现状 |
  |---|---|---|
  | `AlreadyExpressed`(1155) | `silence_reason_for(CooldownActive)`(1658) | **无生产者**：`CooldownActive` 要求 `!addressed`(612)，唯一生产调用点 `runtime.rs:2021-2025` 传的是 `inbound(..)`（`addressed: true`）；主动那条路走无状态的 `policy.evaluate`(`proactive.rs:629-634`)，不产生冷却/配额否决 |
  | `DailyLimitReached`(1163) | `policy.daily_limit = Some`(executive/mod.rs:621-631) | **无生产者**：宿主把它写死成 `ExpressionPolicy::standard()`（`plugins/model/src/config/executive.rs:79-84`，`daily_limit: None`） |
  | `SystemBusy`(1165) | `policy.evaluate` 的 `system_load >= busy_load`(policy.rs:113-121) | **无生产者**：入站 `system_load: None`(152) 恒不成立；主动那条路上 `proactive.rs:591-594` 已用**同一个 90** 先返回 `HighSystemLoad`（`busy_load` 默认也是 90，policy.rs:80） |
  | `NoDeliverableTarget`(1161) | `target_of(...) == None`(1610) 或 `TargetUnavailable`(1659) | **无生产者**：入站 `deliverable = target_of_event(event).is_some()`（`runtime.rs:2023`、`:4981-4983`），而 `MessageReceived` 的作用域恒为 Conversation（`event.rs:1200-1209`）；主动侧 `deliverable = candidate.delivery_available` 恒 true（`proactive.rs:274` 写死；`with_availability`(294) 生产零调用，只有 `:366` 的 Deserialize 与 `:1289` 测试用它） |

- **触发条件**：不需要触发——这四条在生产里恒不出现。
- **后果**：诊断面永远答不出"她这一轮是被冷却/日限/负载/没有落点挡下的"；更实质的是，Executive 按作用域的冷却账本（`ExpressionPolicy.cooldown` 15 分钟 + `record_expression` 记录的 marks）**在主动那条路上从未被查询**，"她刚说过话就不再主动"这件事事实上只由软性的 `repetition_pressure`（`expression.rs:2018-2038`，进社交风险，不否决）与宿主自己的调度闸门表达。上一轮的 medium 结论（"限频规则实际活在 core 之外"）方向仍然成立，而当时只点到了 silence reason，没点到"冷却账本无人读"。
- **建议修法**（二选一）：让主动那条路也过 `ExecutiveController::evaluate_expression`，把冷却/配额真的接回 core；或删掉这 4 个变体与 `silence_reason_for` 里对应的映射，别让公开契约比现实宽。同时把 `expression.rs:2702-2737` 那条测试改成"用生产的请求构造器"，否则它会继续替死分支背书。
- **确定性**：`已复核`

### [high] `ProactiveMotive::CheckIn` 与 `ProactiveMotive::FollowUp` 仍然没有任何生产者（**重报，已验证**）

- **位置**：`crates/yunxi-core/src/proactive.rs:868-886`（两支的唯一产生点）、`:271-273`（`new` 写死 0/None）、`:279-291`（两个 setter）、`:362-366`（唯一的调用者：`Deserialize`）
- **证据**（原文引用）：
  ```rust
  // proactive.rs:868-871
  if let Some(prospective) = candidate.prospective
      && (prospective.due || prospective.salience >= tuning.follow_up.salience)
  { ... ProactiveMotive::FollowUp ... }
  ...
  // proactive.rs:879
  if candidate.wellbeing_salience >= tuning.check_in.salience {
  ```
  ```rust
  // proactive.rs:271-274（唯一的构造器）
  wellbeing_salience: 0,
  idle_hours,
  prospective: None,
  delivery_available: true,
  ```
  宿主唯一构造点 `plugins/model/src/yunxi/proactive.rs:157-164` 只用 6 参 `ProactiveCandidate::new`；`with_wellbeing_salience` / `with_prospective_signal` 的调用点全仓只有 `proactive.rs:362-366`（本文件的 `Deserialize`）与测试（`:1177`、`:1273`、`:1360`、`:1379`），而 `ProactiveCandidate` 在生产里没有任何反序列化入口（`InitiativeRequest` 没有 serde 派生，是进程内传的）。
- **触发条件**：任何一次主动开口判定（宿主每次只送 1 个候选）。
- **后果**：`0 >= 60` / `None` 恒假 ⇒ `CheckIn`（默认白名单 `call_motives = vec!["check_in"]`，`plugins/model/src/config/proactive.rs:438`）与 `FollowUp` 两支永不匹配。"她自己起意打电话"永久静默失效（旧 high #2 的结论未变），"到点的跟进"也一样；`proactive_speak_follow_up` 一类的指标键是死键。生产可达的动机只剩 `React` / `Share` / `Curiosity`。
- **建议修法**：同上一轮——给 `CheckIn` 接一个**结构化** wellbeing 信号、给 `FollowUp` 接 `ProspectiveSignal`（runtime 手里就有 `activate_open_loops` 的结果，成本很低），或在补上之前把默认 `call_motives` 改成生产可达的动机并同步文档；否则就删掉这两个变体与两支判据。
- **确定性**：`已复核`

### [medium] `proactive.rs` 里两个写死的判定阈值（`< 30` / `>= 90`）不可配，且与 core 自己的同名参数口径打架（新发现）

- **位置**：`crates/yunxi-core/src/proactive.rs:586-595`
- **证据**（原文引用）：
  ```rust
  if context.social_energy < 30 {
      return Ok(ProactiveDecision::Silent(ProactiveSilenceReason::LowSocialEnergy));
  }
  if context.system_load >= 90 {
      return Ok(ProactiveDecision::Silent(ProactiveSilenceReason::HighSystemLoad));
  }
  ```
- **触发条件**：任何一次主动判定；以及"管理员想调这两道闸门"时。
- **后果**（两处具体口径冲突，均已复核）：
  1. **同一件事在两个刻度上打架**：宿主的 `social_energy` 是 0..=100，`context.social_energy < 30` 先返回，于是走到判定层时 `affect.social_energy = social_energy/100 >= 0.30`；而 `ExpressionWaitReason::LowEnergyMoment`（`expression.rs:2106`）要求 `affect.social_energy < params.low_energy_floor`（默认 0.25，`expression.rs:513`）。也就是说**主动那条路上"电量低"永远是沉默，永远不会是等待**——除非把 `low_energy_floor` 调到 > 0.30（宿主确实暴露了这个字段，`plugins/model/src/config/expression.rs:27`）。
  2. `system_load >= 90` 与 `ExpressionPolicy::busy_load`（默认 90，`executive/policy.rs:80`）是同一条规则的两份副本，前者赢，于是 `ExpressionVetoReason::SystemBusy` 那一支永远轮不到（见上一条）。
  3. §2.6：这两个数字既不在 `CognitiveParameters`，也不在 `ProactiveTuning`（宿主配置里没有对应的键），属于"决定她多容易开口"却不可注入的常量。
- **建议修法**：把两条闸门并进 `ProactiveTuning`（配置 → core 的唯一入口）或 `CognitiveParameters`，并让 `low_energy` 那道闸门与 `low_energy_floor` 共用同一个数。
- **确定性**：`已复核`

### [low] `expectation_pressure_gain` 一数两用：把它配成 `0` 会顺手关掉"这话不是冲她来的"整道闸门（新发现）

- **位置**：`crates/yunxi-core/src/expression.rs:1562-1566`（闸门的第二个条件）、`:1889-1891`（同一字段的"增益"用法）
- **证据**（原文引用）：
  ```rust
  // 1. 旁听，而且没有与她有关的未结之事：这条不是在跟她说话。
  if !addressed
      && impulse.drive.unresolved < params.expectation_pressure_gain
      && impulse.strength < params.ambient_impulse_ceiling
  ```
- **触发条件**：宿主/配置面板把 `[expression] expectation_pressure_gain` 配成 `0.0`（合法：`validate` 只查 `0.0..=1.0`，`expression.rs:594`；字段确实暴露，`plugins/model/src/config/expression.rs:23`）。语义上"预期不给她压力"是完全合理的调法。
- **后果**：`unresolved < 0.0` 恒假 ⇒ 旁听闸门整段失效，一条没点她名的群消息可以直接走到 `Speak`（冲动只需 ≥ `expression_threshold`）；而 `ambient_impulse_ceiling` 的文档（`expression.rs:432-434`）只说了"冲动低于它就归 NotForHer"，没提这个闸门还有第二个条件（这条口径只写在 `thought_pressure_ceiling` 的文档里，`:477-482`）。同一字段同时充当"每条预期的增益"和"旁听闸门的未闭合上限"，调一个动两个。
- **建议修法**：拆成两个字段（例如 `ambient_unresolved_ceiling`），或在 `validate` 里拒绝 `expectation_pressure_gain == 0`（如果 0 就是"关掉闸门"的意思，也该在配置面板上说清）。
- **确定性**：`已复核`（配置 → validate 通过 → 条件恒假的链条很短，已逐行走过）

### [low] 死投影面：`ImpulseDisposition` 与"她这次为什么想说"的理由投影零消费者（新发现）

- **位置**：`crates/yunxi-core/src/expression.rs:809-817`、`:826-840`、`:997-1022`；以及 `:88-97`、`:952-966`、`:1096-1100`
- **证据**（原文引用）：
  ```rust
  /// 六个因子给出"她有多想说"的**量**，这一份给出**为什么**：是有人点了她的名、
  /// 还是有一件未结之事在拽她、还是情绪上来了。没有它，"冲动 0.42"是一个没有
  /// 出处的数字——而这条链最常被问的恰恰是"她这次为什么想说/为什么没说"。
  reasons: Vec<ExpressionReasonTag>,
  ```
  全仓 grep（排除本文件）：`ImpulseDisposition` **1 命中**（`lib.rs:195` 的 re-export，且没有任何 `ImpulseDisposition::*` 用法）；`reasons()` **1 命中**（`plugins/model/src/yunxi/mod.rs:1123`，那是 `CognitiveRuntime::reasons()`，另一个方法）；`ExpressionReasonTag` 也只有 `lib.rs:193` 的 re-export。同类零消费者的还有 `is_suppressed`(976)、`ExpressionSilence::had_impulse`(1143)、`ImpulseDisposition::has_impulse`(1019)、`into_decision`(854)、`attention_escalation`(958)、`personality_influence`(964)、`ExpressionWait::has_deadline`(1098)、`ExpressionMotive::proactive_motive`(88)。
- **触发条件**：不需要触发——这些投影没有任何读者。
- **后果**：判定层真的算了"哪几个信号响了"，但决策账本只拿到按 decision 变体折出来的一个标签（`runtime.rs:4713-4729` 的 `expression_reason_tags` 只读 `silence.reason()`），于是"她今天为什么这么安静"在运维面仍然只能看到 8 个变体里那 4 个可达的（见上），拿不到"点名 / 未结之事 / 目标 / 念头 / 预测误差"这一层归因。
- **建议修法**：把 `reasons` 折进 `DecisionRecord.reason_tags`（`ExecutiveReasonTag` 需要几个对应变体），或删掉这层投影与相关 getter，别让它们看起来像是被用着的。
- **确定性**：`已复核`（计数式 grep，逐一确认）

### [low] `proactive.rs` 两处未进判据表的打分常量 + 一处恒定撒谎的错误 payload（新发现）

- **位置**：`crates/yunxi-core/src/proactive.rs:856`、`:960`、`:968-974`
- **证据**（原文引用）：
  ```rust
  // :856（模块自己说"阈值只有一个答案（配置）"，:743-746）
  const GROUNDING_BASE: u16 = 20;
  ```
  ```rust
  // :960 —— 72 小时归一化写死在映射里
  (f32::from(candidate.idle_hours) / 72.0).clamp(0.0, 1.0),
  ```
  ```rust
  // :970-973 —— 任何失败都报成 grounding=0
  .map_err(|_| ProactiveValidationError::ScoreOutOfRange { field: "grounding", value: 0 })
  ```
- **触发条件**：调参时（前两处无法从配置改）；第三处要求 `InitiativeSignals::new` 失败，而 `grounding`/`unresolved`/`curiosity`/`familiarity`/`idle` 在 `initiative_signals` 里都已被夹到 `0..=1`，所以它当前不可达。
- **后果**：`GROUNDING_BASE` 直接进入 relevance（"有据可依"值 20 分），`idle/72` 直接决定社交需求里那一截，两者都在 `ProactiveTuning` 之外——模块文档承诺的"阈值只有一个答案（配置）"对它们不成立；第三处则是一个报了假数值的死分支（真出了错，日志会指向 `grounding=0` 这个不存在的原因）。
- **建议修法**：把两个常量搬进 `ProactiveTuning`（或至少在文档里点明它们为什么不必可配）；`initiative_signals` 直接 `?` 传播原错误。
- **确定性**：`已复核`

### [low] 主动判定在 core 内部读系统时钟：同一次判定里有两个不同的 `now`（新发现）

- **位置**：`crates/yunxi-core/src/proactive.rs:604`
- **证据**（原文引用）：
  ```rust
  let now = Utc::now();
  ...
  now,          // :653 → ExpressionInput.now
  ```
- **触发条件**：任何一次主动判定。
- **后果**：简报 §2.7 要求"时间由调用方传入"。这里 `InitiativeContext` 没有 `now` 字段，于是判定层自己取了一次钟；而同一次判定的另一半（`prediction_pressure`、`self_assessment`、`thought_pressure`）用的是 `runtime.rs:1094` 取的**另一个** `now`。直接后果是 `Wait` 的 `created_at`/`until`（`expression.rs:2079`、`:2112`）与 `repetition_pressure` 的时间基准不可注入：第二宿主、回放、以及对时间敏感的单测都无法控制它。注意这是**系统性**的（`runtime.rs` 里同类调用上百处），不是本文件独有；本条只登记本分片这一处。
- **建议修法**：给 `InitiativeContext` 加 `now`，由 `decide_initiative` 传它已经取好的那一个（顺带消掉同一次判定里的两个时钟读数）。
- **确定性**：`已复核`

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P2 high #2 / purity §2.2 | `wellbeing_salience` 无生产者 ⇒ `CheckIn` 分支不可达，默认 `call_motives=["check_in"]` 永久失效 | **仍在**（本轮重报） | `proactive.rs:879`（分支）、`:271`（写死 0）、`:284-291`（setter）；宿主 `plugins/model/src/yunxi/proactive.rs:157-164` |
| P2 medium（P4） | 四个可选输入零调用 ⇒ 1 动机 + 3 个 silence reason 不可达，限频活在 core 之外 | **部分已修 / 部分仍在**：`with_global_suppression` 已被宿主调用（`plugins/model/src/yunxi/proactive.rs:171`），`GlobalCooldown`/`GlobalDailyLimit` 现可达（被拦的观测路径 `proactive_chat/mod.rs:1062-1066`→`:534-547`）；`prospective`/`availability`/`wellbeing` 仍零调用，`NoEligibleCandidate` 仍不可达（生产恒 1 个候选且 `delivery_available` 恒 true，`runtime.rs:1168`、`proactive.rs:274`） | `proactive.rs:279`、`:294`、`:284`、`:698` |
| P2 low #1 / P1 P-B | `CallRequiresSpeech` 变体名与文案把"电话/表情包/唱歌"写进 core；`:789-790` 直接读 `sticker_label()`/`is_sing()` | **已修**：变体改名 `SpeechOnlyMediumRequiresSpeech`（`:990-991`），判据改成宿主声明的 `HostForm::speech_compatible`（`:1012-1013`），全文件无 `sticker_label`/`is_sing` | `proactive.rs:994-1017` |
| purity §2.2「proactive 四道门」 | `decide_with` 的四道门在候选打分之前；`eligible_count`/门槛分报不同 silence 原因 | 已改形态：入口改成 `decide_with_state`（`:550`），四道门仍在候选循环之前（`:576-595`），分报逻辑保留（`:694-710`） | `proactive.rs:576-595`、`:694-710` |
| P2「expression / 发言单」 | 未见旧 finding 记录 | — | — |

## 3. 已确认不是问题（有价值的否定结论）

- **沉默那一轮没有副作用泄漏（Q1 的核心答案）**：`expression_lets_the_model_through`（`runtime.rs:2354-2393`）在 `Ordinary` 分支返回 `false` 之前只做两件事——写一条有界的 `DecisionRecord`（`:2411-2419`，上限 `decision_record_limit: 32`，`plugins/model/src/config/executive.rs:46-49`）与（**仅 `Wait`**）落一件未结之事（`:2387-2389`）。`absorb_memory_trace`（`:3340`）、`claim_task_round`（`:3342`）、配额记账 `record_expression`（`:3247`）全在闸门之后 ⇒ 判 `Silence` 不写记忆、不占配额、不登记预期。唯一"多付的成本"是上下文装配，代码里有明说的取舍（`:3319-3324`）。`Prohibited` 分支连 `Wait` 都不落。
- **`ExpressionAuthority` 的红线没破（Q6）**：`MustHandle → Protected` 只由 `attention.disposition` 决定（`expression.rs:1259-1264`），而 `AttentionSystem::evaluate` 对 `MessageReceived` 只在 Direct / stop / reply / addressed / explicit（或 `priority == Critical`）时给 MustHandle（`attention.rs:59-90`）；未结之事/念头/预测误差那条抬头通道明确封顶在 `Attend`（`runtime.rs:2316-2338` 及其注释）。`Prohibited` 优先于 `Protected`（`expression.rs:1256-1258`），且 `stop_requested` 一定先被 `hard_silence_of`（`:1668-1673`）接住。
- **`is_addressed_to_her` 与 attention 的 MustHandle 谓词差两项，但两个差都不产生"该应的不应"**：`stop_requested` 只有 attention 有（被 `hard_silence_of` 接住）；`continuation_to_agent` 只有 `is_addressed_to_her` 有（单靠它时消息是 `ObserveOnly`，在 `runtime.rs:3311` 就被知觉闸门挡下，根本走不到表达判定）。伪造这五个布尔位需要宿主解析出错，core 侧无第二条路径。
- **NaN 进不来（Q4）**：所有 f32 入口都在类型边界上校验了有限性——`AffectState::validate`（`planner.rs:65-81`）、`RelationState::validate`（`:107-115`）、`OpenLoopActivation::new`（`open_loop.rs:882-883`）、`InitiativeSignals::new`（`expression.rs:1391-1401`）、`CognitiveParameters::validate`（`:560-597`）、`SelfModelSnapshot::from_model → model.validate()`（`mind/snapshot.rs:95-96`）。即便漏进来，`f32::max` 会忽略 NaN（`expression.rs:1794`、`:1914-1924`、`:2047`），而 `drive.validate()` 失败时兜底为全零 drive（`:1954-1963`）⇒ NaN 落到的是"冲动 0 → NoImpulse"这个**安全**分支，不会出现"比较全 false 于是放行"。唯一的抱怨是它静默：读数坏掉与"她没话说"在下游不可区分（未升级为 finding）。
- **`proactive` 的打分与选择是确定的**：候选按 `person_id` 定序（`proactive.rs:667-673`）、`activate_open_loops` 同分按 id 定序（`open_loop.rs:1013-1019`），没有 HashMap 迭代顺序依赖；除 `:604` 的时钟外无随机源。
- **`decide` 的分支顺序自洽**：`hard_silence` → 旁听闸门 → 裁决 → 无冲动 → 压制 → 等待 → 无落点 → `Speak`（`expression.rs:1549-1617`）；`had_impulse`(1143) 与 `:1587` 用同一个阈值和同一个比较方向，`is_suppressed`(977) 与 `:1596` 也一致，没有"两套判据各自演化"的残留。

## 4. 未决线索（未升级为 finding）

1. **`energy_recovery_delay` 无上界**：`CognitiveParameters::validate`（`expression.rs:598-602`）只拒绝 0。`wait_of` 的 (c) 支用 `input.now + chrono::Duration::from_std(params.energy_recovery_delay).ok()?`（`:2112`）——`from_std` 失败（> i64::MAX 毫秒）会让 `wait_of` 返回 `None`，于是**"缓一缓"掉成"开口"**；更大的合法值（约 > 8.2e12 秒）则会让 `DateTime + Duration` 溢出 panic。判为未决而不是 finding：宿主配置面没有暴露这个字段（`plugins/model/src/config/expression.rs:17-28` 只暴露 5 个阈值），今天只有程序化构造 `CognitiveParameters` 的第二宿主可能触达。建议顺手给这个 Duration 加上界。
2. **`ExpressionBrief` 的 target 兜底是哨兵值**：`expression.rs:1523-1529` 在没有可投递落点时把 target 写成 `SpeakTarget::Conversation(ConversationId::default())`（nil id）。当前不可达（`appraise_expression` 只处理 `MessageReceived`，`runtime.rs:2010`），但"发言单上挂一个不存在的会话"这件事本身是隐患；等 finding 1（把发言单接进提示词）落地时要一起判。
3. **`expression_authority` 对非消息事件返回 `Ordinary`**：`is_addressed_to_her` 的 `_ => true`（`:1699`）与 `expression_authority` 只读 attention（`:1252-1265`）在"提醒/工具结果/心跳"这类事件上从未被真正调用过（`appraise_expression` 只放行 `MessageReceived`）。若今后有宿主让这些事件也过表达闸门，`ProspectiveMemoryDue` 这类"值得关注"的事件会拿到 `Attend`（`attention.rs:100-104`）⇒ `Ordinary`，与 `ToolCompleted`/`ReminderDue` 的 `MustHandle`（`attention.rs:96-99`）不一致。缺的证据：第二宿主是否真的把提醒送进 `process_event_with_planner`。
4. **`ProactiveCandidate` 的 `Deserialize`（`proactive.rs:335-370`）在生产零使用**：`InitiativeRequest` 没有 serde 派生、宿主是进程内构造（`plugins/model/src/yunxi/proactive.rs:172`）。它现在是那三个 setter 唯一的"非测试"调用者，也就是说这层反序列化一旦被删，`with_wellbeing_salience`/`with_prospective_signal` 就只剩测试。要不要留，取决于是否计划用它在宿主↔core 之间传候选（那时它需要与 `InitiativeRequest` 一起成为线上协议）。
