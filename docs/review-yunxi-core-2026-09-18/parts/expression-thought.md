# 分片：expression-thought

**覆盖**（逐个文件读全文）：

| 文件 | 读了什么 |
|---|---|
| `crates/yunxi-core/src/expression.rs`（1303） | **1–1303 逐行**（含测试段：它是本片"发言单进提示词"那个修复的判据所在） |
| `crates/yunxi-core/src/expression_drive.rs`（1261） | **1–1261 逐行** |
| `crates/yunxi-core/src/thought.rs`（1210） | **1–1210 逐行** |
| `crates/yunxi-core/src/impulse.rs`（193） | **1–193 逐行** |
| `crates/yunxi-core/src/proactive.rs`（1211） | **1–1211 逐行** |

为走通因果链另读（**只作证据**）：`executive/decision.rs` 1–566；`executive/mod.rs` 580–660；
`executive/policy.rs` 1–140；`runtime/mod.rs` 1895–2200、2320–2450、3240–3260、3320–3360、
3488–3512、4480–4560、4630–4660、4920–4975；`perception/event.rs` 950–990、2250–2300；
`motivation/open_loop.rs` 300–400、480–540、700–720、780–850、995–1060；
`crates/yunxi-core/src/model/intrinsic/mod.rs` 150–230；宿主侧 `plugins/model/src/yunxi/proactive.rs`（全文件）、
`proactive_chat/mod.rs` 561–600 / 740–835 / 1160–1250、`proactive_chat/observation.rs` 80–140、
`yunxi/autonomous.rs` 80–120、`yunxi/core_model.rs` 717–940 / 1640–1690 / 6820–6880 / 10030–10080、
`config/{executive.rs, expression.rs, proactive.rs}`（相关段）；`scripts/ci-check-wired.sh` 1–140 与
`scripts/wired-baseline.txt`。全部 grep 见各条 finding 的"查了什么"。

**基线**：536ee99349241e82de7a445534c7710df07f92b3

> 说明：本片 5 个文件在昨天那轮之后被整段重写过（`6d65e32` 发言单进提示词、`1d081a1` CheckIn 接读数、
> `5047257`/`3ebda56`/`6a02ab1`/`8e30950` 主动开口并进回合并删掉第二套词汇、`015a7db`/`4117735`/`141cc97`
> 拆成 expression_drive → impulse → executive::decision）。下面所有行号都是当前 HEAD 的。

## 1. findings

### [high] `ProactiveMotive::FollowUp` 在生产仍然没有任何生产者：跟进这一条动机永不成立（重报，已验证）

- **位置**：`crates/yunxi-core/src/proactive.rs:671-680`（唯一产生点）、`:295`（`prospective: None` 写死）、
  `:311-315`（唯一的 setter）、`:421`（唯一的非测试调用者：本文件的 `Deserialize`）；
  宿主投影 `plugins/model/src/yunxi/proactive.rs:186-199`、`:242-258`
- **原文**：
  ```rust
  // proactive.rs:671-679
  if let Some(prospective) = candidate.prospective
      && (prospective.due || prospective.salience >= tuning.follow_up.salience)
  {
      let score =
          tuning.follow_up_base + u16::from(prospective.salience) / tuning.follow_up.divisor;
      return Some((
          ProactiveMotive::FollowUp,
  ```
  ```rust
  // proactive.rs:293-296（唯一的构造器）
  wellbeing_salience: 0,
  idle_hours,
  prospective: None,
  delivery_available: true,
  ```
- **查了什么**（全是全仓 grep，含 `plugins/`、`apps/`、`src/`）：
  `with_prospective_signal` → 只有 `proactive.rs:312`（定义）、`proactive.rs:421`（本文件 `Deserialize`）、
  `proactive.rs:1142/1147`（测试）、`runtime/mod.rs:14401/14511/14660`（**这 3 处都在 `#[cfg(test)] mod tests` 内**，
  `runtime/mod.rs:5429` 是 `mod tests`）；`ProspectiveSignal::new` → 同样只有
  `runtime/mod.rs:14402/14512/14661`（测试）。宿主两个投影函数
  （`project_private_reach_out` / `project_group_reach_out`）都不调它。
- **因果链**：宿主每次只送 1 个候选（`proactive_chat/mod.rs:757`、`:1180`）→ 候选由上面两个投影函数构造，
  `prospective` 恒为 `None` → `grounding_of` 的第 671 行 `if let Some(prospective) = …` 恒不成立 →
  `ProactiveMotive::FollowUp`（`:677`）在生产不可达。
- **为什么算问题**：`FollowUp` 是"到点的跟进"这条入口，它现在是**结构性静默失效**：默认判据表里
  `follow_up = MotiveCriterion::new(80, 10)` 与 `follow_up_base = 35`（`:566-567`）连同宿主配置
  `follow_up_salience/follow_up_base/follow_up_divisor`（`config/proactive.rs:16-21`）全是死旋钮；
  `proactive_speak_follow_up`、`proactive_blocked_follow_up_cooldown`、`proactive_blocked_follow_up_daily_limit`
  三个指标键（`proactive_chat/observation.rs:91`、`:106-111`）永远为 0；`call_motives` 白名单里写
  `follow_up` 也不会有任何行为差别。注意 `grounding_of` 是**按优先级返回第一个成立的动机**
  （FollowUp > CheckIn > React > Share > Curiosity），所以这一支缺失同时意味着生产里"先看跟进"这条排序从不生效。
  昨天的 #9 只修了 `CheckIn` 那一半（`1d081a1`，见 §3），`FollowUp` 这半原样留着。
- **建议**：runtime 手里就有 `activate_open_loops` 的结果与 `OpenLoopActivation::due/until`，
  给候选接一个 `ProspectiveSignal`（`salience` 取 `activation * 100`、`due` 取到期位）成本很低；
  或在补上之前把 `follow_up_*` 三个配置键与两个指标键一起撤掉，别让它们看起来在生效。
- **确定性**：`已复核`（生产侧逐个符号 grep；宿主两个投影函数全文读过，没有任何一处碰 `prospective`）

### [medium] `AwaitingOtherPerson` 的等待仍然是一件**没有时点、也不会被它等的那件事叫醒**的未结之事（重报，已验证）

- **位置**：`crates/yunxi-core/src/executive/decision.rs:377-384`（`until: None`）、
  `crates/yunxi-core/src/runtime/mod.rs:2117-2120`（`due_at` 折成 `None`）、
  `:2148-2171`（落库）、`motivation/open_loop.rs:715-716`（过期判据）、`:308`/`:361-370`（两个 setter）
- **原文**：
  ```rust
  // decision.rs:376-383
  return Some(ExpressionWait {
      reason: ExpressionWaitReason::AwaitingOtherPerson,
      until: None,
      summary,
      urgency: impulse.urgency(),
      created_at: input.now,
      source_event_id: input.source.event().map(WorldEvent::id),
      open_loop_id: None,
      expectation_id: input.pending_expectation_ids.first().copied(),
  });
  ```
  ```rust
  // runtime/mod.rs:2117-2120
  let now = Utc::now();
  let due_at = wait
      .until()
      .map(|until| until.min(now + chrono::Duration::seconds(MAX_EXPRESSION_WAIT_SECS)));
  ```
- **因果链**（逐条走通）：
  1. `until: None` ⇒ `due_at = None`（`:2118-2120`）。
  2. `defer` 那一支进不去（`open_loop_id` 是 `None`，`:2133-2137`）⇒ 走新建：draft 只有
     `.with_due_at(None).with_source_message_id(..)`（`:2164-2170`），`expires_at` **从未设过**
     ——`OpenLoopDraft::new` 默认 `None`（`open_loop.rs:308`），全仓 `with_expires_at` 的生产调用点里
     没有这一条（只有 `open_loop.rs:488/1097` 内部与 `plugins/model/src/yunxi/mod.rs:543` 那条提醒），
     而 `is_expired_at` 对 `None` 恒假（`open_loop.rs:715-716`）。
  3. 那个"按预期 id 去重"的键是**只写不读**：`expression-wait` 全仓只出现在 `runtime/mod.rs:2149-2150`
     的构造点与 `:2158` 的**创建时**重复检查；预期结算路径（`observe_expectations_resolved` 那条）
     从不按它反查未结之事。
  4. 它的激活于是只剩"放久了"一条：`salience = (40.0 + urgency*50.0)`（`runtime/mod.rs:2163`），
     这一支 `urgency = impulse.urgency()`，安静场合下为 0 ⇒ salience 40 ⇒ base = 0.45×0.40 = 0.18，
     `aged` 封顶 `age_gain = 0.35`（`open_loop.rs:807-810`）⇒ 12 小时后**恒定 0.53**。
  5. 0.53 会一直留在 `activations` 里抬高 relevance/`unresolved`，并经 `brief_of`
     （`expression.rs:420-431`）进入前 3 条 `must_address`——而这个 summary 是当时那条**旁听消息的正文**
     （`decision.rs:428-445` 的 `wait_summary`）。
- **为什么算问题**：契约上 `ExpressionWait` 承诺"答得出什么时候重新考虑、在等谁/等什么"（`decision.rs:33-40`），
  这一支答不出第一条：注释里写的"预期了结之后被叫回来重新判一次"（`runtime/mod.rs:2131-2135`）
  至今没有实现路径。后果是每个未结算预期最多留一件永不结案、永不唤醒、正文是别人闲聊的"未结之事"。
- **建议**：给这一支一个真时点（绑那条预期的窗口），或在预期结算时按 `dedupe_key` 收掉对应的未结之事。
- **确定性**：`已复核`（core 链路逐行走通；`with_expires_at` 的生产调用点逐个列过）

### [medium] 主动开口的社交电量硬闸门 `30` 仍是写死常量，只是从 `proactive.rs` 搬到了 `runtime`（重报，已验证）

- **位置**：`crates/yunxi-core/src/runtime/mod.rs:4525`（常量）、`:4514-4516`（唯一读者）
- **原文**：
  ```rust
  // runtime/mod.rs:4514-4516
  if context.social_energy() < MIN_INITIATIVE_SOCIAL_ENERGY {
      return Some(ExpressionSilenceReason::LowSocialEnergy);
  }
  ...
  // runtime/mod.rs:4525
  const MIN_INITIATIVE_SOCIAL_ENERGY: u8 = 30;
  ```
- **因果链**：宿主把 `social_energy = (energy_level + social_confidence) * 5`（`0..=100`）送进
  `ProactiveContext`（`plugins/model/src/yunxi/proactive.rs:256-257`）→ 判定之前（`runtime/mod.rs:4507` `prejudged_initiative_silence`）
  拿它跟 30 比 → 低于就整轮没有评估、直接沉默。
- **为什么算问题**：契约 §2.6：决定"她今天该不该开口"的数字要进参数表。这个 30 既不在
  `CognitiveParameters`，也不在 `ProactiveTuning`，也不在宿主配置里（`config/proactive.rs:15-42` 的
  `MotiveScoringConfig` 没有对应键），运维面无法调。**昨天那条的另一半（`system_load >= 90`）已经修好**：
  现在负载走 `ExpressionPolicy::busy_load`（`executive/policy.rs:83-121`），只有一个来源，见 §3。
- **建议**：并进 `ProactiveTuning`（"配置 → Core 的唯一入口"，与它的同类阈值放在一起）或
  `CognitiveParameters`，别让唯一能调的主动入口留一个改不动的数。
- **确定性**：`已复核`（生产读者唯一；宿主配置面逐字段看过）

### [low] `proactive.rs` 三处老账：`GROUNDING_BASE` / `idle ÷ 72` 未进判据表，以及一处恒定撒谎的错误 payload（重报，已验证）

- **位置**：`crates/yunxi-core/src/proactive.rs:659`、`:766`、`:778-781`
- **原文**：
  ```rust
  // :659
  const GROUNDING_BASE: u16 = 20;
  // :766
  (f32::from(candidate.idle_hours) / 72.0).clamp(0.0, 1.0),
  // :778-781
  .map_err(|_| ProactiveValidationError::ScoreOutOfRange {
      field: "grounding",
      value: 0,
  })
  ```
- **因果链 / 为什么算问题**：`GROUNDING_BASE` 直接进 relevance（"有据可依"值 20 分，
  `:678`/`:685`/`:692`/`:699`/`:712`），`idle/72` 直接决定社交需求里那一截（`expression_drive.rs:1025-1030`
  按 `initiative_idle_weight = 0.3` 折进去），两者都不在 `ProactiveTuning` 里——而本模块文档写着
  "阈值只有一个答案（配置）"（`:546-549`）；第三处的 `map_err` 把**任何**失败都报成 `grounding = 0`，
  真出错的日志会指向一个不存在的原因（当前不可达：六个入参在 `InitiativeSignals::new` 里已各自校验，
  `:812-823`）。
- **建议**：前两个搬进 `ProactiveTuning`（或写明为什么不必可配）；`initiative_signals` 直接 `?` 传播原错误。
- **确定性**：`已复核`

### [low] `ThoughtSet` 的两个不变量仍在：`insert` 替换分支不重排、`strongest(now, tuning)` 把两个参数全部忽略且整仓零调用者（重报，已验证）

- **位置**：`crates/yunxi-core/src/thought.rs:346`（不变量声明）、`:362-383`（`insert`）、`:404-409`（`strongest`）
- **原文**：
  ```rust
  // :346
  /// 她此刻脑子里的一批念头（有界、去重、按压力排序）。
  // :368-372（替换后直接 return，不重排）
          if thought.pressure_at(now, tuning) <= existing.pressure_at(now, tuning) {
              return;
          }
          *existing = thought;
          return;
  // :406-408
      pub fn strongest(&self, now: DateTime<Utc>, tuning: ThoughtTuning) -> Option<&Thought> {
          let _ = (now, tuning);
          self.thoughts.first()
  ```
- **因果链**：同一主题（`normalized` 后的 key）第二次被想起且这次更抓人 → 就地替换、不重排 ⇒
  集合内顺序不再等于压力顺序。这条顺序的唯一生产消费者是 `runtime/mod.rs:4169-4173`
  （`offline_thoughts.iter()` → `PlannerInput.with_thoughts`）→ 宿主 `core_model.rs:1656-1679`
  按序打印"此刻抓人度"的清单，所以清单不再由强到弱（集合封顶 `MAX_THOUGHTS = 8`，
  条目不会丢，只是顺序）。`strongest` 单看更糟：`pressure_at` 的 `retention` 依赖 `now - created_at`，
  不同念头的相对次序本来就会随时间变化，所以它对任何晚于插入时刻的 `now` 都可能是错的答案。
- **查了什么**：`grep -rn "strongest" --include=*.rs .` 的全部命中里，除本行外只有
  `memory_trace.rs`（`MemoryTrace::strongest`，另一个类型）与 `plugins/model/src/yunxi/memory_trace_store.rs:195`。
  **`ThoughtSet::strongest` 是零调用者**（连测试都没有）。
- **建议**：替换分支改成"删旧的 + push + 重排 + 截断"；`strongest` 要么改成
  `self.thoughts.iter().max_by(...)`，要么删掉——这个签名等于承诺了一件它不做的事。
- **确定性**：`已复核`

### [low] `ThoughtTuning` 自称"每一个数都有名字与理由，全部可注入"，`think` 里却有 6 个内联字面量在决定行为（新发现）

- **位置**：`crates/yunxi-core/src/thought.rs:101-102`（声明）vs `:486`、`:527`、`:554`、`:567`、`:586`、`:684`
- **原文**：
  ```rust
  // :101-102
  /// 念头怎么生、怎么淡、能推动多少——每一个数都有名字与理由，全部可注入。
  pub struct ThoughtTuning {
  ```
  ```rust
  // :485-493
          // 到点的那件更抓人：它已经该被提了。
          let urgency = if activation.due() { 1.0 } else { 0.8 };
  // :526 / :554 / :567 —— 目标的显著度、情绪与好奇那条的相关性
              0.6,
              0.7,
              0.7,
  // :684
          salience: base.salience.max(70),
  ```
- **因果链（拿 `0.8` 走一遍，可算）**：`ThinkInput.open_loops` → `Thought::new(OpenLoop, …, activation*urgency, 1.0, …)`
  → `pressure = source.weight × salience × relevance × retention`（`:319-332`，`open_loop_weight = 0.85`）
  → `ThoughtSet::pressure` → `escalate_attention_from_thoughts` 拿它跟 `attention_pressure = 0.45` 比（`:678`）。
  设某件未结之事的 `activation = 0.60`、retention 满：**到点** = 0.85 × 0.60 × 1.0 = **0.51 ≥ 0.45**（抬档），
  **没到点** = 0.85 × 0.60 × 0.8 = **0.41 < 0.45**（不抬档）。也就是说"到点/没到点"这个 1.0/0.8 直接决定
  知觉抬不抬一档、以及宿主提示词里那个"此刻抓人度"的读数，而它在 `ThoughtTuning` 里没有名字、改不了。
  同类还有 `:684` 的 `max(70)`（把抬档后的 attention salience 钉死在 70）。
- **为什么算问题**：契约 §2.6 + 模块自己那句声明。它是"设计缺陷、影响有限"那一档：不改行为不会错，
  改不动。
- **建议**：给这几个数在 `ThoughtTuning` 里起名（`due_urgency` / `goal_salience` / `borrowed_relevance` /
  `lifted_salience`），或把声明改成"哪些数可注入"。
- **确定性**：`已复核`（`:486` 的取值走通了"改不了 → 抬档与否"这条链；其余五处是字面量清点）

### [low] 私聊回话的动机被标成 `CheckIn`（"关心一下对方"），`Reply` 在私聊里不可达——而这个标签现在真的进提示词（新发现）

- **位置**：`crates/yunxi-core/src/expression.rs:476-485`（判据）、`:100`（文案）、
  `expression_drive.rs:35-48`（变体口径）；读者 `plugins/model/src/yunxi/core_model.rs:865-880`
- **原文**：
  ```rust
  // expression.rs:476-485
      if input
          .source
          .event()
          .and_then(received)
          .is_some_and(|message| message.conversation_kind == crate::ConversationKind::Direct)
      {
          ExpressionMotive::CheckIn
      } else {
          ExpressionMotive::Reply
      }
  ```
  ```rust
  // expression.rs:97-104
              Self::Reply => "回应她刚看到的这条消息",
              Self::FollowUp => "接上一件没说完的事",
              Self::CheckIn => "关心一下对方",
  ```
- **因果链**：任何一条私聊入站消息（`is_addressed_to_her` 对 Direct 恒真，`expression_drive.rs:102-108`）
  → 走到 `:476` → motive = `CheckIn` → `brief_of` 把它写进发言单（`:436-451`）→
  `render_lines` 第一行就是 `动机：关心一下对方`（`:227`）→ 宿主把它作为 system 指令念给模型
  （`core_model.rs:6859-6866` + `:10044` 的回归用例）。于是**她每次回私聊，模型读到的自我描述都是"关心对方"**，
  而 `Reply`（"回应当前这条消息"）在私聊里永远拿不到。
- **为什么算问题**：`ExpressionMotive::CheckIn` 自己的文档是"主动关心"（`expression_drive.rs:40`）、
  `ExpressionMotive::proactive_motive` 还把它折成 `ProactiveMotive::CheckIn`（`expression.rs:83-84`），
  也就是说这个标签在词汇表里属于**主动接触**那一族，却用来标注"被动回话"。发言单进提示词之前这只影响日志，
  现在是模型每轮读到的约束行。
- **建议**：私聊那条改成 `Reply`（CheckIn 留给主动开口那条路），或至少把 `CheckIn` 的文案与文档
  改成能覆盖"私聊回话"的口径。
- **确定性**：`已复核`（判据、文案、渲染、宿主读取四处都读过；`:736` 的测试正是在钉这个行为）

### [low] `must_address` 的文档承诺它含"刚被打中的预测误差"，代码只放未结之事（新发现）

- **位置**：`crates/yunxi-core/src/expression.rs:188-192`（文档）vs `:420-434`（实现）
- **原文**：
  ```rust
  // :188-190
      /// 这一轮她本来就打算提的事（未结之事 / 刚被打中的预测误差），有界。
      #[must_use]
      pub fn must_address(&self) -> &[String] {
  ```
  ```rust
  // :420-434（只有 activations；预测误差只进 reasons，不进 must_address）
      let mut must_address = Vec::new();
      let mut activated = input.activations.to_vec();
      activated.sort_by(|left, right| right.activation().total_cmp(&left.activation()));
      for activation in activated.iter().take(MAX_BRIEF_MUST_ADDRESS) {
          ...
      }
      if input.prediction_pressure > 0.0 {
          push_reason(reasons, ExpressionReasonTag::PredictionError);
      }
  ```
- **因果链**：`prediction_pressure > 0` → 只 `push_reason`（那是**去重后的诊断标签**，且 `reasons` 在生产零读者）
  → `must_address` 里没有它 → `render_lines` 的"本来就想提："那几行永远只来自未结之事。
- **为什么算问题**：文档与行为不符，而且这个字段现在是**给模型的约束**（`render_lines:239-244`）：
  她被预测误差打中时，模型看不到"她本来想提这件事"这条约束，只看得到那条未结之事。
- **建议**：要么把预测误差的 `outcome_label` 也并进 `must_address`（同一个 3 条上限），要么把 `:188` 的文档改掉。
- **确定性**：`已复核`

### [low] `CheckInTuning` 的三个数没有配置入口：宿主写死 `CheckInTuning::default()`，绕开了"配置 → Core 的唯一入口"（新发现）

- **位置**：`crates/yunxi-core/src/proactive.rs:485-498`（默认值）、
  `plugins/model/src/yunxi/proactive.rs:239-241`（生产唯一使用点）、
  `plugins/model/src/config/proactive.rs:15-42`（`MotiveScoringConfig`，没有对应字段）
- **原文**：
  ```rust
  // plugins/model/src/yunxi/proactive.rs:239-241
      // 规则（熟悉度 × 多久没私下说话）在 Core 的 `CheckInTuning` 里，这里只给读数。
      let familiarity = peer.relationship_level.min(10) * 10;
      let wellbeing_salience = yunxi_core::CheckInTuning::default().salience(familiarity, idle_hours);
  ```
  ```rust
  // crates/yunxi-core/src/proactive.rs:491-497
      fn default() -> Self {
          Self {
              familiarity_floor: 30,
              idle_floor_hours: 48,
              idle_span_hours: 168,
          }
      }
  ```
- **查了什么**：全仓 grep `CheckInTuning` → 定义处 + `lib.rs:277` 的 re-export + 上面这一处生产调用；
  `config/proactive.rs` 的 `MotiveScoringConfig` 12 个字段里没有 `familiarity_floor` /
  `idle_floor_hours` / `idle_span_hours`，`ProactiveTuning::new`（`proactive.rs:578-594`）也没有这三项；
  `configured_tuning()`（`plugins/model/src/yunxi/proactive.rs:95-97`）是唯一的配置折入点，不含它。
- **因果链**：宿主每次主动判定都用 `.default()` 算 `wellbeing_salience` → `grounding_of:681` 拿它跟
  `tuning.check_in.salience`（可配，默认 60）比 → 这三个数决定"多熟 + 多久没聊才够一次关心"，
  但运维面没有任何键能改它们（改配置只能改门槛 60，改不动"48 小时起算、168 小时满格"）。
- **为什么算问题**：契约 §2.6 与 `CheckInTuning` 自己的定位（"产品口径、不该埋在代码常量里"，
  `proactive.rs:464-468`）冲突：这一支是三个候选入口里**唯一不请自来**的那条，最该可调。它的规则很好、
  只是没有出口。
- **建议**：把三项并进 `MotiveScoringConfig` 与 `ProactiveTuning`（或在 `configured_tuning` 旁加
  `check_in_tuning()`），让"配置 → Core"这条入口对它是完整的。
- **确定性**：`已复核`

### [low] `ExpressionSilenceReason::NotTheRightMoment` 零生产者，而它的文档指向一个已经被删掉的函数（新发现）

- **位置**：`crates/yunxi-core/src/executive/decision.rs:210-216`（变体与文档）、
  `crates/yunxi-core/src/runtime/mod.rs:4556-4557`（唯一的消费者）
- **原文**：
  ```rust
  // decision.rs:210-216
      /// 时机不对：她本来想说，但不是现在。
      ///
      /// **它只服务于那条还没并进回合的旧判定**（`ProactiveSystem::decide_with_state`
      /// 把"沉默 / 等待 / 开口"三种决定压成"沉默 / 开口"两种，于是 `Wait` 只能落成
      /// 一个沉默理由）。并进回合的那条路不需要它——`ExpressionDecision::Wait` 就是
      /// 那个答案，落成一件未结之事，账本里记 `ExpressionDeferred`。
      NotTheRightMoment,
  ```
- **查了什么**：`grep -rn "NotTheRightMoment" --include=*.rs .` 全仓只有 4 处：定义（`decision.rs:216`）、
  文档里的优先级表（`:172`）、上面这段说明、以及 `runtime/mod.rs:4557` 的 `reason_tag_of` 映射分支。
  `decide_with_state` / `ProactiveSystem` / `ProactiveSilenceReason` 在本仓**已不存在**
  （grep 只命中注释与文档：`runtime/mod.rs:4523`、`:14570`、`decision.rs:158`、`open_loop.rs:1018`、
  `plugins/model/src/yunxi/proactive.rs:4`）。
- **因果链**：没有任何一行生产代码构造这个变体 ⇒ `reason_tag_of` 的那条分支永远不执行；
  而任何读者顺着文档去找 `ProactiveSystem::decide_with_state` 都会扑空。
- **为什么算问题**：正是本轮要重点找的那一类"注释/文档指向已删路径"+ 死变体（§3 的 low 判据）。
  它同时是公开契约面（`lib.rs` re-export）比现实宽的一处。
- **建议**：删掉这个变体与 `runtime/mod.rs:4556-4557` 的分支；同时清掉 `plugins/model/src/yunxi/proactive.rs:4`、
  `open_loop.rs:1018` 与 `runtime/mod.rs:4523/14570` 那几处对已删符号的注释引用。
- **确定性**：`已复核`

### [low] 死投影面：一批生产零读者的公开项，且刚装上的 `ci-check-wired.sh` 结构上看不见它们（新发现）

- **位置**：`crates/yunxi-core/src/thought.rs:404-409`（`ThoughtSet::strongest`）、`:713-719`（`expression_pressure`）；
  `expression.rs:188-208`（`must_address`/`conversation_id`/`person_id`/`target` 等取值器）、`:280-289`（`disposition`）、
  `:298-305`（`reasons`/`into_decision`）；`expression.rs:80-89`（`proactive_motive`）；
  `impulse.rs:104-106`（`weights`）、`:190-192`（`ImpulseDisposition::has_impulse`）、`:147-149`（`is_suppressed`）；
  `executive/decision.rs:105-107`（`ExpressionWait::has_deadline`）
- **原文**（三处代表）：
  ```rust
  // thought.rs:713-719（`expression_pressure_of` 的集合版；后者才是生产用的那个）
  pub fn expression_pressure(
      thoughts: &ThoughtSet, now: DateTime<Utc>, tuning: ThoughtTuning,
  ) -> f32 { expression_pressure_of(&thoughts.thoughts, now, tuning) }
  // expression.rs:80-89（`ExpressionMotive` → `ProactiveMotive` 的桥）
  pub const fn proactive_motive(self) -> Option<crate::ProactiveMotive> {
  // impulse.rs:104-106
  pub const fn weights(&self) -> ExpressionWeights {
  ```
- **查了什么**（逐个符号 grep，排除定义文件）：
  `strongest` → 只有 `MemoryTrace::strongest`（另一个类型）；`expression_pressure(` → 只有本文件测试
  `thought.rs:1037/1045`；`proactive_motive` / `has_deadline` / `weights(` / `has_impulse` → 0 命中；
  `.reasons()` → 只有本文件测试（`expression.rs:593/596/649/677`）与 `plugins/model/src/yunxi/mod.rs:1133`
  那个**同名的** `CognitiveRuntime::reasons()`；`disposition(` → 只有 `mind/tests.rs` 里
  `DecisionProjection::disposition`；`ExpressionBrief` 的 `tone()` / `conversation_id()` / `person_id()` /
  `urgency()` 是**全仓 0 命中**，`motive()` / `target()` / `must_address()` 只在 `runtime/mod.rs` 的
  **测试段**（`mod tests` 起于 `:5429`）被读。生产里这张单子只有 `render_lines` 一个读者（`core_model.rs:868`）。
- **为什么算问题**：契约要求公开面等于现实。更要紧的是**新装的门禁抓不到它们**——这正是它自称要抓的那一类：
  `scripts/ci-check-wired.sh:44-69` 的判据是"名字在整个仓库（**含 re-export**、含测试）里的引用数是否为 0"，
  于是 (a) `lib.rs:290-291` 的 `pub use` 自己就算一次"引用"（`expression_pressure`/`thoughts_pressure` 因此免检），
  (b) `defining` 用 `setdefault(name)` 按**裸名字**记账，`strongest` 被 `MemoryTrace` 抢先登记，
  `ThoughtSet::strongest` 靠另一个类型的同名方法把计数刷成正数（`disposition`、`reasons` 同理）。
  `scripts/wired-baseline.txt` 里只有 `fn into_decision`（:36）与 `fn is_suppressed`（:43）两条属于本片，
  其余 7 条在门禁视野之外。
- **建议**：这批要么接线（`reason_tags` 折进决策账本是一条现成的去处），要么撤成私有；
  门禁的判据可以便宜地收紧一点：**跳过 `pub use` 行再计数**，并把 `defining` 的键从裸名字换成"类型.方法"。
- **确定性**：`已复核`（逐符号 grep + 读了门禁脚本的计数实现与基线文件）

## 2. 旧 finding 复核表

| 旧 finding（一句话） | 来源文件 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| 发言单 `ExpressionBrief` 生产零读者，motive/tone/urgency/must_address 全丢在 core 内 | `parts/expression.md` #1（high） | **已修**（见 §3） | — |
| `AwaitingOtherPerson` 落成没有时点、也不会被唤醒的未结之事 | `parts/expression.md` #2（medium） | **仍在**（重报） | `decision.rs:377`、`runtime/mod.rs:2118`、`:2148-2171` |
| `ProactiveMotive::CheckIn` 无生产者，默认 `call_motives=["check_in"]` 失效 | `parts/expression.md` #4（high） | **已修**（`1d081a1`） | 生产读数 `plugins/model/src/yunxi/proactive.rs:241` |
| `ProactiveMotive::FollowUp` 无生产者 | 同上一行（同一条 finding 的后半） | **仍在**（重报） | `proactive.rs:671-680`、`:295` |
| `ExpressionSilenceReason` 8 变体里 4 个无生产者（`AlreadyExpressed` / `DailyLimitReached` / `SystemBusy` / `NoDeliverableTarget`） | `parts/expression.md` #3（medium） | **3 个已修、1 个仍在** | 见下表和 §3 |
| `proactive.rs` 里两个写死阈值 `< 30` / `>= 90` 不可配且口径打架 | `parts/expression.md` #5（medium） | **一半已修**：`>= 90` 已收进 `ExpressionPolicy::busy_load`；`< 30` 仍在（搬到 runtime） | `runtime/mod.rs:4525`（新）、`executive/policy.rs:83-121`（已修） |
| `expectation_pressure_gain` 一数两用：配成 0 会关掉旁听闸门 | `parts/expression.md` #6（low） | **仍在**，但已变成**文档化的设计**：`expectation_pressure_gain` 与 `thought_pressure_ceiling` 的口径互相引用（`expression_drive.rs:394-399`），不再是"只说一半" | `expression_drive.rs:393`、`executive/decision.rs:499-502` |
| 死投影面：`ImpulseDisposition` / `reasons` / 一批 getter 零消费者 | `parts/expression.md` #7（low） | **仍在**（重报，并补上"门禁为什么看不见"） | 见上一条 finding |
| `GROUNDING_BASE` / `idle÷72` 未进判据表 + 恒定撒谎的 payload | `parts/expression.md` #8（low） | **仍在**（重报） | `proactive.rs:659`、`:766`、`:778-781` |
| 主动判定在 core 内部读系统时钟，同一次判定两个 `now` | `parts/expression.md` #9（low） | **判定层已修**：`proactive.rs` 生产代码已无 `Utc::now()`（只剩测试段）；同一回合仍有第二个钟，见 §5 未决线索 | `runtime/mod.rs:1900` vs `:2117` |
| `ThoughtSet::insert` 替换分支不重排 + `strongest(now,tuning)` 忽略两个参数 | `parts/cognition.md`（low） | **仍在**（重报） | `thought.rs:368-372`、`:406-408` |
| `ProactiveCandidate::Deserialize` 生产零使用 | `parts/expression.md` 未决线索 4 | **形态变了**：它现在是 `AutonomousConversationTickEvent.candidate` 的 wire 路径（`perception/event.rs:963-968` 带向后兼容契约与往返用例），不再是纯测试夹具 | `proactive.rs:382-426` |

**`ExpressionSilenceReason` 逐变体生产者表（本轮的核心产出，变体定义在 `executive/decision.rs:175-217`）**：

| 变体 | 唯一生产点 | 生产可达吗 | 依据 |
|---|---|---|---|
| `NoImpulse` | `decision.rs:525`（冲动 < `expression_threshold`）、`:560`（主动那条没过 `minimum_salience`） | **有** | 两条路都走 `decide` |
| `Suppressed` | `decision.rs:535`（风险 ≥ 冲动 + `silence_risk_margin`） | **有** | 入站/主动共用 |
| `AlreadyExpressed` | `decision.rs:328` ← `Veto(CooldownActive)` ← `executive/mod.rs:614-620` | **有（昨天没有）** | 主动那条现在传 `addressed: false, urgency: 0.0`（`runtime/mod.rs:2023-2034`）；账记在投递成真上（`runtime/mod.rs:3246-3257` ← `ActionSucceeded` ← `ExpressionOutcome::Delivered`，`runtime/mod.rs:4949-4953`） |
| `NotForHer` | `decision.rs:504`（旁听闸门） | **有** | — |
| `ReplyNotAllowed` | `decision.rs:337-345`（`stop_requested` / `!visible_reply_allowed`，变体在 `:342`） | **有** | 入站消息 |
| `NoDeliverableTarget` | `decision.rs:548`（`target_of` 为 `None`）、`:330` ← `Veto(TargetUnavailable)`、`runtime/mod.rs:4511-4513`（`!delivery_available`） | **无**（重报） | `delivery_available` 在生产恒 `true`（`proactive.rs:296`；`with_availability` 的非测试调用点为 0，只有 `:422` 的 `Deserialize` 与 `runtime/mod.rs:14699` 的测试）；而能走到 `assess` 的两种事件（tick / `MessageReceived`）`target_of` 恒 `Some`（`decision.rs:458-475`），主动那侧的 `target` 在 `runtime/mod.rs:1985-1991` 已被提前筛成 Conversation/Person |
| `DailyLimitReached` | `decision.rs:325` ← `Veto(DailyLimitReached)` ← `runtime/mod.rs:2035-2039`（宿主全局账）或 `executive/mod.rs:621-632`（Executive 账） | **有**（走宿主全局账那一条） | `proactive_chat/mod.rs:584-599` 真在算 `daily_count_for(today) >= daily_limit`（默认 4）；Executive 那本仍是 `ExpressionPolicy::standard()` 的 `daily_limit: None`（`config/executive.rs:76-84`），所以只有前者可达 |
| `SystemBusy` | `decision.rs:327` ← `Veto(SystemBusy)` ← `policy.rs:113-121`（`system_load >= busy_load`） | **有** | 主动那条送 `system_load: Some(context.system_load())`（`runtime/mod.rs:2023-2034`），宿主给的是 `model_load_percent()`（0..=100，可到 90+） |
| `LowSocialEnergy` | `runtime/mod.rs:4514-4516`（判定之前） | **有** | 宿主 `social_energy = (energy_level + social_confidence) × 5`，可低于 30 |
| `NoGroundedSignal` | `runtime/mod.rs:2008-2012`（五条动机全不成立） | **有** | — |
| `NotTheRightMoment` | **无任何生产点** | **无**（新报，见 finding） | 全仓 4 处命中，全是定义/文档/映射；它服务的 `decide_with_state` 已删 |

`ExpressionWaitReason` 三个变体全部有生产者，且都在 `decision.rs:358-425` 的 `wait_of` 里，
按 (a) 旁听且有待结算预期且不紧急、(b) 未结之事自带未来时点、(c) 电量低且不紧急的顺序各一支：
`AwaitingOtherPerson:377`、`DeferredToDeadline:396`、`LowEnergyMoment:413`。

昨天"主动那条路上'电量低'永远是沉默、永远不会是等待"的**口径冲突已不存在**：那个冲突的前提是
判定层的 `affect.social_energy` 由 `ProactiveContext.social_energy/100` 折出来，
现在主动那条用的是核心自己的 `input.affect`（`runtime/mod.rs:2045`），与宿主那道 u8 闸门是两个独立读数。

## 3. 已修复确认

- **`ExpressionBrief` 生产零读者（昨天 #1 high）——已修**。core 侧新增 `render_lines`（`expression.rs:210-246`，
  3 条固定行 + 有界的 `must_address`），宿主侧新增 `expression_brief_messages`（`core_model.rs:867-880`）
  并在两个装配点把这一对消息插进 `messages`（`core_model.rs:6859-6866`）。发言单的挂载点是
  `runtime/mod.rs:3347-3350` 与 `:3501-3504`（两条规划路径都挂，`Protected` 放行那条也挂），
  回归用例 `the_expression_brief_reaches_the_prompt_as_constraints`（`core_model.rs:10044`）。
  还剩一个**未复核**的细节写在 §5。
- **`AlreadyExpressed` 那道"她刚说过就不再主动"的硬闸——已生效**：主动那条现在过
  `ExecutiveController::evaluate_expression`（`runtime/mod.rs:2023-2034`，`addressed: false`），
  冷却标记记在投递成真上（`runtime/mod.rs:3246-3257`）。昨天"冷却账本在主动那条路上从未被查询"的结论不再成立。
- **`ProactiveMotive::CheckIn` 有生产者了**（`1d081a1`）：宿主按 `CheckInTuning::salience(familiarity, idle_hours)`
  算读数（`plugins/model/src/yunxi/proactive.rs:239-250`），规则在 core（`proactive.rs:475-543`）。
  残留的"不可配"问题单列为 finding。
- **`ProactiveSilenceReason` 那套 9 变体的第二套词汇已删**（`3ebda56`），沉默理由现在只有一个来源
  （`executive/decision.rs:155-172` 的对照表）。
- **主动判定不再在 core 内部读钟**：`proactive.rs` 的生产代码没有 `Utc::now()`（本片 5 个文件的生产区都没有，
  命中全在 `#[cfg(test)]` 段），时钟由 `appraise_expression` 取一次传下去（`runtime/mod.rs:1900`）。
- **`system_load >= 90` 与 `ExpressionPolicy::busy_load` 的两份副本已合成一份**（`executive/policy.rs:83-121`）。

## 4. 已确认不是问题（有价值的否定结论）

- **本片 5 个文件的生产区零时钟、零随机源**：`grep -n "Utc::now\|Local::now\|SystemTime"` 在
  `expression.rs`/`expression_drive.rs`/`thought.rs`/`impulse.rs`/`proactive.rs` 上的全部命中都在测试段
  （`expression.rs:519/551/653/684/873/924/1017/1187/1205/1275`、`proactive.rs:1021/1039/1077`）。
  时间一律走 `ExpressionInput.now` / `ThinkInput.now` / `activation.until()`。
- **"沉默那一轮不花模型调用"这条边界仍然成立**：`expression_lets_the_model_through`（`runtime/mod.rs:2350-2393`）
  只在 `Ordinary` + `calls_the_model()` 为真时放行；`Prohibited` 直接 `false`；`Prejudged` 更早返回
  （`runtime/mod.rs:3336-3339`），连评估都不产生。`Wait` 那一支的副作用只有 `note_expression_wait`
  （落一件未结之事）与一条有界决策记录。
- **`Thought` 永远不直接变成消息**（结构性的，不是靠自觉）：`Thought` 类型没有任何通往 Action 的字段或方法，
  它影响决策的两条路都封了顶——`expression_pressure_of` 被 `expression_ceiling` 夹住
  （`thought.rs:704-705`，默认 0.1 < 旁听闸门 0.15），`escalate_attention_from_thoughts` 只抬到 `Attend`
  且只对 `Ignore`/`ObserveOnly` 生效（`thought.rs:672-686`）。闸门与上限的两个默认值互相对齐，
  且 `the_tuning_validates`（`thought.rs:1200-1203`）会在这两者失配时报警。
- **`grounding_of` 的五条动机优先级是可复现的**，没有哈希序依赖：判据写在检查顺序里
  （`proactive.rs:671-715`），跨候选的选择由调用方按同一冲动比（`decide` 最后一步 `decision.rs:556-564`）。
- **`ExpressionWait` 的三支现在各自带着"在等什么"**（`open_loop_id` / `expectation_id`），
  `DeferredToDeadline` 那一支真的走 `defer`（`runtime/mod.rs:2133-2137`）而不是复制一条新的未结之事——
  昨天"措辞一变就多一件未结之事、而原事件从没被往后排"的问题已修。
- **`InitiativeSignals` 的 NaN 面封住了**（`expression_drive.rs:812-823`），且它现在是 wire 类型
  （`AutonomousConversationTickEvent.candidate`），旧载荷缺字段有 `#[serde(default)]` 兜底。
- **`brief_of` 的 tone 兜底与上界**：`warmth` 取 `(affinity + comfort)/2`、`restraint` 取 `social_risk`、
  `energy` 取 `(arousal + social_energy)/2`，失败时折成全零（`expression.rs:441-449`），
  `render_lines` 再 `clamp(0.0,1.0)` 一次——不会把越界数字写进提示词。

## 5. 未决线索（未升级为 finding）

1. **同一个回合里仍有两个钟，但不在本片文件里**：`appraise_expression` 在 `runtime/mod.rs:1900` 取一次 `now`
   （判定、裁决、记录都用它），而落 `Wait` 时 `note_expression_wait` 在 `:2117` **又取一次**
   （用于 `defer(.., now)` 与 `MAX_EXPRESSION_WAIT_SECS` 的上限）。判定的确定性不受影响（`input.now` 是前者），
   受影响的是"未结之事的记录时刻"与那个 24 小时上限的基准不可注入。这条属于 runtime 分片的域，
   本片只登记现状：**昨天那条"同一次判定两个 now"在判定层已消除，在落库那一步还在**。
2. **发言单在上下文紧张时最先被丢**：`messages.insert(0, brief_pair)`（`core_model.rs:6859-6866`）之后，
   宿主的两条渲染路径都按**倒序**挑消息填预算（`core_model.rs:783-797` 的
   `messages.iter().rev()` + 超预算即 `break`），索引 0 的那一对因此是第一个被丢的。
   我没有读到"预算充足时它一定在"的反面证据，也没有读到任何测试把"预算紧张时它必须留下"钉住——
   `the_expression_brief_reaches_the_prompt_as_constraints`（`:10044`）走的是函数直调，不经过预算裁剪。
   要判成 finding，需要先确认线上 `max_context_tokens` 下这条路径的实际裁剪行为，本片没做。
3. **`ExpressionMotive::Reply` 在私聊不可达这件事，是否有产品口径支持**：我只在代码与文案层面确认了
   这处不一致（见 finding），没有找到"私聊一律算关心"的书面口径；若要改，需要先确认那是不是有意的。
4. **`energy_recovery_delay` 仍无上界**（昨天未决线索 1 原样）：`CognitiveParameters::validate`
   （`expression_drive.rs:515-519`）只拒绝 0；`wait_of` 的 (c) 支用
   `chrono::Duration::from_std(params.energy_recovery_delay).ok()?`（`decision.rs:414`），
   `from_std` 失败会让 `wait_of` 返回 `None` ⇒ "缓一缓"掉成"开口"。宿主配置面没有暴露这个字段，
   今天只有程序化构造 `CognitiveParameters` 的第二宿主可能触达。
5. **`ExpressionBrief` 的 target 兜底仍是哨兵值**：`expression.rs:383-390` 在没有可投递落点时退回
   `SpeakTarget::Conversation(ConversationId::default())`。当前不可达（能走到 `assess` 的两种事件恒有落点，
   与 `NoDeliverableTarget` 那条同源），但发言单现在会进提示词——`render_lines` 不渲染 target，
   所以今天没有可观察后果；等哪天要渲染"对谁说"时再判。
