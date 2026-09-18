# 分片：state-memory

**覆盖**（生产代码逐行读过；测试段只做交叉核对 —— 与上一轮 `parts/state.md` 同一口径）：

| 文件 | 生产代码（逐行读过） | 测试段 |
|---|---|---|
| `crates/yunxi-core/src/state/mod.rs` | 1–27（全文） | 无 |
| `crates/yunxi-core/src/state/affect.rs` | 1–559（全文） | 无 |
| `crates/yunxi-core/src/state/relation.rs` | 1–378（全文） | 无 |
| `crates/yunxi-core/src/state/working.rs` | 1–714 | 716–1222 只按需核对（`975`/`1186`/`1203` 等） |
| `crates/yunxi-core/src/state/working_memory.rs` | 1–538 | 540–826 只按需核对（`657`/`705`/`815`/`824`） |
| `crates/yunxi-core/src/state/tick.rs` | 1–550 | 552–737 未逐行 |
| `crates/yunxi-core/src/state/cognitive.rs` | 1–1052 | 1054–2002 只按需核对（`1157`/`1458`/`1464`/`1900` 附近） |
| `crates/yunxi-core/src/state/transition.rs` | 1–692 | 694–1378 只按需核对（`913`/`1140`/`1204`/`1287`） |
| `crates/yunxi-core/src/memory/mod.rs` | 1–1252 | 1254–2082 只按需核对（`1362`/`1492`/`1624`/`1797`） |
| `crates/yunxi-core/src/memory/encoding.rs` | 1–88（全文） | 无 |
| `crates/yunxi-core/src/memory/decay.rs` | 1–67（全文） | 无 |
| `crates/yunxi-core/src/memory/promotion.rs` | 1–341 | 343–709 只按需核对（`675`/`705`） |
| `crates/yunxi-core/src/memory/consolidation.rs` | 1–1226（全文，**本文件无 `#[cfg(test)]`**） | 无 |

跨片取证（只读，为把因果链走通）：`runtime/mod.rs`（`988`/`1484-1497`/`1531-1569`/`1664-1685`/`2171`/`4230-4295`/`6570-6585`）、
`plugins/model/src/yunxi/bridge.rs:3742-3750`、`plugins/model/src/yunxi/core_model.rs:8612-8637`、
`plugins/model/src/yunxi/mind_runtime.rs:646-648`、`plugins/model/src/yunxi/memory_store.rs:208-254`/`455-478`、
`plugins/model/src/config/cognition.rs:94-135`、`plugins/model/src/config/expression.rs:44-64`、
`apps/yunxi-cli/src/lib.rs:175`。

**基线**：536ee99349241e82de7a445534c7710df07f92b3

---

## 1. findings

### [high] 批次中途端口失败 ⇒ 前几条已落库、且这些已落盘的迁移**不进 `transition_log`**（新发现）

- **位置**：`crates/yunxi-core/src/state/transition.rs:341-346`（逐条 `?`）、`:350-363`（压力那一步在循环之后）；
  调用方 `crates/yunxi-core/src/runtime/mod.rs:4279-4293`
- **原文**：
  ```rust
  // transition.rs:341-346
  let mut applied_updates = 0;
  for update in updates {
      if self.apply(update, turn, applied_updates).await? == ApplyOutcome::Written {
          applied_updates += 1;
      }
  }
  ```
  ```rust
  // runtime/mod.rs:4279-4293（逐字；`?` 之后 `into_changes()` 与 note_state_transition 都不再执行）
  let applied = reducer
      .apply_all(&plan.state_updates, &turn)
      .await
      .map_err(|failure| {
          state_update_error(
              failure.kind,
              failure.message,
              failure.applied_before_failure,
          )
      })?;
  (applied, reducer.into_changes())
  };
  // …
  self.note_state_transition(&changes);
  ```
- **因果链**：模型/宿主给出一条多元素批次（今天的生产批次就是 `[Affect, Relation, SetTopic, ConversationDirective, DeferOpenLoop]` 的子集，见 `core_model.rs:8612-8637`）→
  `apply_all` 逐条执行：`Affect` 的 `services.affect.set` 成功、`Relation` 的 `services.relations.set` 成功 →
  第三条 `DeferOpenLoop` 的 `services.open_loops.defer` 返回 `Err`（连接池超时 / 该行被并发的一轮了结掉）→
  `?` 直接返回 `Err`，**已经在库里生效的情绪与关系不会回滚**；同时 runtime 的 `?` 让 `reducer.into_changes()`（`:4289`）与
  `self.note_state_transition(&changes)`（`:4293`）都不执行，于是这批里**真正落库的那几条状态迁移在诊断面上一条都没有**。
  下一次 `hydrate_*` 读回来的是"改了一半"的状态（新情绪 + 旧关系）。
- **为什么算问题**：`transition.rs:230-231` 的文档自己承认这是 fail-fast（"不假装这一批是原子的"），但 fail-fast 的代价落在两处**没有任何补偿路径**的地方：
  ① 端口之间的持久化状态被撕裂；② `transition_log` 对已落盘的那部分静默丢失——而 P1/P6 那两轮改动的全部意义正是"提案触发的迁移也要进 transition_log"。
  **补充（重要，避免误判）**：`StateWriteScope` 的**越界违例不是部分落盘**——runtime 在 `:4251-4255` 对整批做了预校验，任何一条越界都会在第一次写端口之前整批拒绝。所以本条的触发条件只有"批次中途端口调用失败"，不是"提案越界"。
- **建议**：错误路径上也要把已经产生的差分交出去（例如 `apply_all` 返回 `(applied, changes, Option<Failure>)`，或在 runtime 的 `map_err` 之前先取一次 `into_changes()` 并记账）；
  能接受事务语义时给 `CoreServices` 的端口组一个同批次事务句柄。

---

### [medium] `StateUpdateProposal::{StartGoal, CancelGoal, CreateOpenLoop}` 在生产里**没有生产者**：`goal → open_loop` 那条动机链整条不可达（新发现）

- **位置**：`crates/yunxi-core/src/state/transition.rs:139-171`（三条越界判据）、`:585-628`（CreateOpenLoop / StartGoal）、`:629-665`（CancelGoal）、`:251` + `:408-438`（`TRACKING_LOOP_SCAN` / `cancel_goal_tracking_loop`）
- **原文**：
  ```rust
  // transition.rs:610-611（这段注释描述的那条路今天走不到）
  // v2 的动机层是 `goal → open_loop`：目标一立，就有一条跟踪它的交代。
  // 未结之事那侧的去重键是 `goal:<id>`，所以同一个目标反复派生只会得到一条。
  ```
  ```rust
  // runtime/mod.rs:6580（runtime 自己的测试注释已经承认了这件事）
  /// 通道是存在的（`StateUpdateProposal::StartGoal`），只是没有任何东西构造它；
  ```
- **因果链（逐个 grep 走完）**：全仓（`crates/` + `plugins/` + `apps/`）`StateUpdateProposal::` 的**构造点**只有：
  runtime `:4794`（ResolveOpenLoop）、`:7278`（SetTopic）、`:7530/7553/7577/7602/7628/7676/7706`（ResolveOpenLoop）、`:8648-8650`（Affect/Relation/SetTopic）、`:8679-8680`、`:11950-11951`、`:12103-12104`；
  宿主 `core_model.rs:3097`（DeferOpenLoop）、`:6289`、`:8523`（ConversationDirective）、`:8567`（SetTopic）；`apps/yunxi-cli/src/lib.rs:175`（CreateOpenLoop，离线 CLI）。
  **`StartGoal` 与 `CancelGoal` 全仓零构造**；`CreateOpenLoop` 只有离线 CLI 构造。
  再查终点：`services.goals.create` 的生产调用点**只有** `transition.rs:607`（即那条不可达的 StartGoal 支），其余命中都在 `identity_store.rs` 的 `mod tests`（该文件 `mod tests` 起于 `:2948`）与测试夹具里。
- **后果**：① durable `Goal` 在生产里**永远不会被创建**，于是 `PlannerInput.goals`、Mind 的 `AgendaSubject::Goal`（`mind_runtime.rs:1560-1568`）、`goal_summaries`（`:2244-2250`）恒为空——`Goal`（长期方向）这一维在运行时是死的；② 与之配套的越界判据、reducer 分支、跟踪条取消逻辑（含 `TRACKING_LOOP_SCAN` 常数）全是死代码；③ 注释描述的 "目标一立就有一条跟踪交代" 不成立（今天唯一的 open-loop 生产写入是 runtime `:2150-2173` 的"表达等待"那条路）。
- **为什么算问题**：简报 §3 点名的那一类——机制、文档、测试（`transition.rs:1140/1184/1204` 都测了）齐全，生产里没有生产者；且它不是无害的死代码：`lib.rs:35-38` 的四类对照表把 `Goal` 列为"未来（长期方向）"那一维，今天这一维在生产里没有写入者。
- **建议**：要么把 `StartGoal`/`CancelGoal` 接到一条真实的生产路径（planner 或 Mind 的 agenda），要么在 `StateUpdateProposal` 上写明"这两支今天没有生产者"，并把对应 reducer/判据标成待接线——不要留一条看起来可用的通道。

---

### [medium] `ConsolidationConfig.confidence` 被校验、被宿主配置，却在 belief / preference 两条路径上被硬编码的 `ConfidenceTuning::default()` 顶掉（新发现）

- **位置**：`crates/yunxi-core/src/memory/consolidation.rs:996-1003`（preference）、`:1199-1203`（belief）、对照 `:802-808`（interest 用了配置）
- **原文**：
  ```rust
  // consolidation.rs:1199-1203 —— belief 的证据推力
  crate::confidence::step_push(
      &evidence,
      prior_evidence.try_into().unwrap_or(u32::MAX),
      crate::ConfidenceTuning::default(),      // ← 不是 self.config.confidence
  )
  ```
  ```rust
  // consolidation.rs:802-808 —— interest 这条路是对的
  net_evidence_push(
      &proposal.evidence_refs,
      interest_evidence_source(proposal.source),
      interest_prior_inertia(existing),
      self.config.confidence,                  // ← 用配置
      now,
  )
  ```
- **因果链**：管理端在 `bot.conf.toml` 的 `cognition.evidence.*` 改一个权重（`plugins/model/src/config/cognition.rs:94-135` 的 `EvidenceConfig` → `to_core()`）→
  宿主 `mind_runtime.rs:646-648` 把它放进 `ConsolidationConfig { confidence: crate::config::get().cognition().confidence_tuning(), .. }`（注释写着"幅度缩放用的证据判据表来自配置"）→
  `Consolidation::new` 校验它（`:292-324`）并通过 → 但 `prepare_belief` → `stance_deltas`（`:1128-1156`）→ `evidence_discount`（`:1161-1172`）→ `evidence_push_of`（`:1179-1204`）用的是 `default()`；
  `prepare_preference` → `preference_push_of`（`:984-1004`）同样用 `default()`。只有 interest 那条路读配置。
- **后果**：同一个配置项对"看法/偏好的修订幅度"完全无效、对"兴趣的激活幅度"有效——**半生效的参数**，且没有任何日志或测试会报出来（`ConsolidationConfig::validate` 校验的是一个随后被忽略的值）。这属于简报 §2 契约 6 的落地缺陷（数字不在唯一的参数表上生效）。
- **建议**：把 `evidence_push_of` / `preference_push_of` 改成方法（或在调用处把 `self.config.confidence` 传进去），让三条路共用同一份判据表。

---

### [medium] 节拍的时间预算恒不生效：`stop_for_budget("time")` 是死分支，`elapsed` 判据永远读 0（重报，已验证）

- **位置**：`crates/yunxi-core/src/state/tick.rs:466-469`（唯一写 `elapsed` 的地方）、`:476-480`（`charge` 有意不写 `elapsed`）；
  判据在 `crates/yunxi-core/src/runtime/mod.rs:1554-1561`
- **原文**：
  ```rust
  // runtime/mod.rs:1554-1561（判据在 finish 之前，而 elapsed 此刻仍是 0）
  if budget.expired(report.spend().elapsed) {
      report.stop_for_budget("time");
  }
  self.ticks.mark_ran(kind, now);
  report.charge(spend);
  report.finish(now);
  ```
- **因果链**：`TickReport::new`（`tick.rs:448-459`）把 `spend` 置成 `TickSpend::default()`（`elapsed = 0`）→ 整个 tick 执行期间没有任何代码写 `elapsed`（`charge` 只累加 memories/thoughts/tool_calls，`:476-480`）→ `:1556` 读到的恒为 0 → `TickBudget::expired`（`:282-284`）是 `0 >= time`，而 `TickTuning::validate` 保证 `time > 0` → 恒假。
- **后果**：`stopped_by_budget("time")` 永不出现；`TickReport::describe()`（`:515-529`）的 `elapsed` 恒为 `0ms`；模块文档 `:18-19` 承诺的四类封顶里"时间"这一类不存在（`tick_reflection` 落库 + 逐 owner `open_loops.list` 会跑完）。
- **建议**：先 `report.finish(finished_at)` 再判 `expired`，或让 tick 实现把流逝时间写进 `spend.elapsed`（并给 `charge` 补上该项）。

---

### [medium] LRU 淘汰掉的会话状态只有一条 `debug!` 可观察，`evicted_conversation` 没有生产消费者（重报，已验证）

- **位置**：`crates/yunxi-core/src/state/working.rs:292`（字段）、`:374-383`、`:446`（写入）；消费者 `plugins/model/src/yunxi/bridge.rs:3742-3750`
- **原文**：
  ```rust
  // working.rs:378-384（`conversations.len() >= max_conversations` 时淘汰最久没动的那个）
  if !self.conversations.contains_key(&conversation_id)
      && self.conversations.len() >= self.config.max_conversations
      && let Some(evicted) = self.conversation_order.pop_front()
  {
      self.conversations.remove(&evicted);
      evicted_conversation = Some(evicted);
  }
  ```
- **因果链**：第 257 个不同会话的首条事件（`max_conversations` 默认 256，宿主未覆盖）→ 淘汰掉一个会话的 `recent_events`/`current_topic`/`active_people`/`open_loops` 引用 →
  这件事只出现在 `StateUpdate.evicted_conversation` 里 → 全仓对它的读取只有 `bridge.rs:3742-3750` 的 `kovi::log::debug!("… state={:?}", observation.state)`，其余命中是写入点与 `working.rs:975` 的测试断言。
- **后果**：宿主收不到可用信号，被淘汰会话的历史与"宿主声明过的事"一起静默变空（`core_model.rs` 直读同一份快照），没有任何补偿路径。
- **建议**：二选一（产品口径）——淘汰前把该会话仍挂着的 open-loop 引用交回宿主；或在 `evicted_conversation` 的文档里写死"淘汰即丢、宿主无法补"，并让宿主至少在 `debug` 之外记一条可观测的日志。

---

### [medium] 会话被淘汰后重建，版本号回到 1，`is_snapshot_stale` 把上一世的快照判成"当前"（重报，已验证）

- **位置**：`crates/yunxi-core/src/state/working.rs:353-364`（`observe` 的 `map_or(Ok(1), …)`）、`:462-470`（`set_current_topic` 同款）、`:666-670`（判据）
- **原文**：
  ```rust
  // working.rs:666-670
  pub fn is_snapshot_stale(&self, snapshot: &ConversationSnapshot) -> bool {
      self.conversations
          .get(&snapshot.conversation_id)
          .is_none_or(|state| state.version != snapshot.version)
  }
  ```
- **因果链**：会话 A 被 LRU 淘汰（上一条）→ 下一次 A 的事件进来，`conversations` 里没有它 → `map_or(Ok(1), …)` 让新一世的版本从 1 开始 → 宿主持有的"上一世 v1"快照在 `is_snapshot_stale` 下**不 stale**（`version` 相等）。
- **后果**：宿主可能把上一世的对话快照当成当前状态使用（版本号是唯一的世代凭据）。上一轮列为 medium，现状未变。
- **建议**：引入 `generation`/`epoch`（淘汰时递增，与 version 组合成判据），或让版本号全局单调、不随会话重建回退。

---

### [medium] `PlannerWorkingMemory.thoughts` 有生产者、没有生产读者；`is_empty()` 也不把它算进去（重报，已验证）

- **位置**：`crates/yunxi-core/src/state/working_memory.rs:283-284`（字段）、`:334-337`（`is_empty`）、`:435-446`（写入/读取入口）
- **原文**：
  ```rust
  // working_memory.rs:334-337
  #[must_use]
  pub fn is_empty(&self) -> bool {
      self.entries.is_empty() && self.goal.is_none()
  }
  ```
- **因果链**：任何一轮有念头但没跑工具、没定目标的回合 → `runtime/mod.rs:1484-1497` 的 `record_task_thoughts` → `CognitiveState::update_task(TaskUpdate::Thoughts)`（`cognitive.rs:505-510`）→ 念头进 `tasks[root].thoughts`。
  读者侧：`.thoughts()` 的调用点只有 `runtime/mod.rs:16222/16228/16232`（测试，runtime 的 `mod tests` 起于 `:5428`）与 `working_memory.rs:815/824`（测试）——**生产零读者**；而 `working.is_empty()` 正是 `planner.rs` 序列化时的 `skip_serializing_if`（既往报告已定位），runtime 自己的测试 `:16235` 还断言"只有念头时 `is_empty()` 为真"。
- **后果**：念头写进认知状态后不会影响任何东西（模型看到的是另一条路 `PlannerInput.thoughts`），而"只有念头"的工作记忆连序列化都会被整份跳过。
- **建议**：给它一个读者（诊断面或下一轮上下文），或者删掉字段与写入点；若保留，`is_empty()` 必须把 `thoughts` 算进去。

---

### [medium] `PurgeOutcome` 的会话计数会把重复 id 计两次（`purge_conversation_domains` 不去重）（重报，已验证）

- **位置**：`crates/yunxi-core/src/state/working.rs:627-631`、`:646`（计数）；对照兄弟函数 `:555-563`
- **原文**：
  ```rust
  // working.rs:627-631
  let removed: Vec<_> = conversation_ids
      .iter()
      .copied()
      .filter(|conversation_id| self.conversations.contains_key(conversation_id))
      .collect();
  ```
  ```rust
  // working.rs:561-563 —— 兄弟函数同一件事做了去重
  if !removed_conversations.contains(&conversation_id) {
      removed_conversations.push(conversation_id);
  }
  ```
- **因果链**：`RuntimeHandle::begin_conversation_data_erasures` 收到含重复 `ConversationId` 的列表 → `purge_conversations`（`cognitive.rs:585-598`）→ `Ok(removed.len())` 把重复计入 → `PurgeOutcome::conversations_removed()` 与擦除回执报出比实际大的数（`[X, X]` 报 2、实际移除 1）。数据本身没有残留（`remove` 幂等），错的是回执。
- **建议**：与 `purge_person_domain` 对齐去重（`sort_unstable + dedup` 后过滤）。

---

### [medium] 两条"长期要求"的旧账仍然成立：并发写互相作废、旧条只在 12 条窗口内才会被作废（重报，已验证）

- **位置**：`crates/yunxi-core/src/memory/mod.rs:878-889`（先写新的、再召回旧的、逐条 `forget`）
- **原文**：
  ```rust
  // memory/mod.rs:878-889
  let written = store.remember(&draft).await?;
  let subject = written.subject().unwrap_or_default().to_owned();
  if let Ok(existing) = store
      .recall(&MemoryQuery::profile(scope, MAX_PERSON_PROFILE_FACTS))   // ← 只有 12 条
      .await
  {
      for memory in existing {
          if memory.id() != written.id() && memory.subject() == Some(subject.as_str()) {
              let _ = store.forget(scope, memory.id()).await;
          }
      }
  }
  ```
- **因果链**：两次同 subject 的 `remember_standing_requirement` 并发（两个会话都在教称呼）→ 各自 `remember` 成功 → 各自召回 → 各自把对方那条 `forget` 掉 → 两条都没了（无事务、无 `expected_version`）。
  另一条：旧条若已滑出 `MAX_PERSON_PROFILE_FACTS = 12`（`memory/mod.rs:65`、`:881`）的召回窗口，就永远不会被作废，"同一个 subject 只留最新一条"不成立（此时档案块里同名 subject 会有多条）。
- **建议**：把"同 subject 只留最新一条"下沉成 store 的原子操作（唯一索引 / 单条 UPDATE + delete），或至少在 `recall` 结果不足上限时不要把它当成"已覆盖全部旧条"。

---

### [low] 情绪演化的参数在生产里被 `::default()` 绕过：`CognitiveParameters.affect` 只被 `validate` 读过（新发现；含旧 finding 的现状）

- **位置**：`crates/yunxi-core/src/expression_drive.rs:413-417`（字段与它的承诺）、`:522-524`（唯一的读点）；生产写死处 `crates/yunxi-core/src/runtime/mod.rs:988`、`crates/yunxi-core/src/state/transition.rs:357/394/537/574`、`runtime/mod.rs:1677`
- **原文**：
  ```rust
  // expression_drive.rs:413-417
  /// 情绪的时间常数。它**不在判定里用**，放在这里是为了让"她的状态怎么演化"
  /// 只有一个入口——宿主拿到一份 [`CognitiveParameters`] 就够了，不必再去
  /// 别处找那几个半衰期。
  pub affect: AffectTuning,
  ```
  ```rust
  // runtime/mod.rs:988
  affect_transition: crate::AffectTransition::default(),
  ```
- **因果链**：宿主侧 `ExpressionConfig::apply`（`plugins/model/src/config/expression.rs:44-56`）只覆盖 6 个表达字段、其余字段保持 `CognitiveParameters::default()`；`affect` 这一项在 `plugins/` 与 `apps/` 里零命中（`grep -rn AffectTuning plugins/ apps/` = 0）。
  运行时侧：`CognitiveRuntime.affect_transition` 恒为 `AffectTransition::default()`；状态迁移每一次都显式传 `AffectTuning::default()`。
  于是"唯一入口"这句注释与该字段在类型上的存在都没有落点：改 `CognitiveParameters.affect` 不会改变任何行为（今天它与 `AffectTuning::default()` 数值一致，所以也不会有可见的行为差异）。
- **顺带（旧 finding 现状，仍在）**：`AffectInfluence::Cues` / `Message` 两条通道的速率根本没有参数表——`affect.rs:493-520`（0.04/0.075/0.03/0.25/0.12）与 `:522-545`（0.025/0.12/0.04/0.08）全是函数体内联字面量，`AffectTuning` 里没有它们（上一轮 `parts/planner.md` 的同一条 finding，当时的行号是 `planner.rs:662-686/696-711`）。
- **建议**：把 `AffectTuning`/`AffectTransition` 真正接上配置链（宿主的 `cognition` 配置 → runtime 字段 → 每一次 `apply`），或删掉 `CognitiveParameters.affect` 并把注释改成"情绪常数在 `AffectTuning::default()`"；两条通道的速率一并并进同一张表。

---

### [low] 本片一整片 pub 面在生产里没有读者或没有强制力（新发现）

- **位置与原文**：
  ```rust
  // affect.rs:313-343 —— 全仓（含测试）零调用
  pub fn validate(self) -> Result<(), AffectTuningError> { … }
  ```
  ```rust
  // cognitive.rs:56-60 vs :853-857 —— 常量只在 debug_assert 里出现
  pub const MAX_STATE_CHANGES: usize = 8;
  …
  debug_assert!(changes.len() <= MAX_STATE_CHANGES, "一次迁移最多动四项：{}", changes.len());
  ```
  逐个 grep 的结论（`crates/` + `plugins/` + `apps/`，排除定义处）：
  | 项 | 当前行号 | 生产读者 |
  |---|---|---|
  | `AffectTransition::validate` | `affect.rs:313-343` | **0（连测试也没有）** |
  | `CognitiveLoad::transitions/last_transition_at/last_cause/elapsed_millis` | `cognitive.rs:165/171/177/183` | 0（只有测试读；`load()` 只在 runtime 测试里被调） |
  | `AttentionState::attended_total` | `cognitive.rs:135-137` | 0（只有测试）；仍在每次事件上累加 |
  | `CognitiveState::tasks()` | `cognitive.rs:474-477` | 0（只有 `runtime/mod.rs:5508` 的测试） |
  | `CognitiveState::last_attention()` | `cognitive.rs:533-536` | 0（只有测试） |
  | `TaskChangeKind::as_str` | `cognitive.rs:296-305` | 0（`describe_changes` 用的是 `{kind:?}`） |
  | `RelationPull::apply` | `relation.rs:136-139` | 0（生产只走 `apply_damped`） |
  | `RelationConfidence::describe` | `relation.rs:202-208` | 0 |
  | `episodes_since` | `promotion.rs:334-341` | 0（只有自身的测试；两处 `pub use` 转口不算读者） |
  | `MAX_STATE_CHANGES` | `cognitive.rs:60` / `:853-857` | 只在 `debug_assert!`（release 下被编译掉）；没有任何截断或拒绝 |
- **因果链**：这些都是 lib crate 的 `pub` 项，`dead_code` lint 看不见它们，所以 CI 的 `clippy -D warnings` 全绿；而它们要么每次状态迁移/事件都在写（`attended_total`、`CognitiveLoad` 四个读数），要么读起来像一条保证（`MAX_STATE_CHANGES`），实际没有任何消费者或强制力。
- **后果**：读者会以为"她被真正注意到多少条""这台状态机跑了多久""一次迁移最多 8 条变更"是可观测或有保证的；实际前者无人读、后者在 release 下不存在（今天每支最多 3 条，所以没有活的越界）。
- **建议**：给 `CognitiveLoad`/`attended_total` 一个诊断出口（或删掉），`MAX_STATE_CHANGES` 改成真正的截断或把注释写成"debug 期不变量"，其余零调用项直接删或接线。

---

### [low] `MINIMUM_DRIFT` 的"死区"语义在 core 自己的漂移函数里没有实现（新发现）

- **位置**：`crates/yunxi-core/src/state/affect.rs:166-175`（常量与它的承诺）、`:152-164`（`drift_affect_state_with`）、`:455-491`（`apply_elapsed`）
- **原文**：
  ```rust
  // affect.rs:166-167
  /// 漂移的**死区**：流逝时间短于它的，一律当作没有流逝。
  pub const MINIMUM_DRIFT: Duration = Duration::from_secs(60);
  ```
  ```rust
  // affect.rs:154-164 —— 逐字，没有任何死区判断，elapsed 直接进 decay_toward
  pub fn drift_affect_state_with(
      state: AffectState,
      elapsed: Duration,
      tuning: AffectTuning,
  ) -> AffectState {
      AffectTransition {
          equilibrium: tuning,
          ..AffectTransition::default()
      }
      .evolve(state, &[AffectInfluence::Elapsed(elapsed)])
  }
  ```
- **因果链**：`drift_affect_state(state, Duration::from_secs(30))` → `apply_elapsed` → `decay_toward`（`:548-559`）→ `exponential_retention(30s, half_life)`（`executive/plan.rs:149-154`）= `exp(-ln2·30/43200) ≈ 0.99952`，于是 `valence = 0.5` 变成 `0.49976`——**漂移确实发生了**，与模块 doc `:8` 与常量 doc 的承诺不符。死区今天只由宿主适配器实现（`plugins/model/src/yunxi/affect_store.rs:171`、`relation_store.rs:325` 的 `if elapsed < MINIMUM_DRIFT`）。
- **后果**：core 导出的 `drift_affect_state` 对第二个宿主是一个"看起来带死区、实际没有"的 API；当前仓内唯一的核心侧生产者（维护节拍，`runtime/mod.rs:1669-1678`）传的是 12 小时间隔，所以碰不到这条，属潜伏的口径漂移而不是现网缺陷。
- **建议**：把死区放进 `drift_affect_state_with`（同时给 `drift_relation_state` 一份），或把 doc 改成"死区由调用方/适配器负责，Core 只导出这个数"。

---

### [low] `PlannerWorkingMemory` 的反序列化过宽：未知键静默丢弃、缺 `next_sequence` 会把最新一条排到最前并第一个被淘汰（重报，已验证）

- **位置**：`crates/yunxi-core/src/state/working_memory.rs:266-287`（无 `deny_unknown_fields`，四个字段全 `#[serde(default)]`）、`:459-467`
- **原文**：
  ```rust
  // working_memory.rs:459-466
  fn push(&mut self, payload: WorkingEntryPayload) {
      let sequence = self.next_sequence;
      self.next_sequence = self.next_sequence.saturating_add(1);
      self.entries.push(WorkingEntry { sequence, payload });
      self.entries.sort_by_key(|entry| entry.sequence);
      while self.entries.len() > MAX_WORKING_ENTRIES { self.entries.remove(0); }
  }
  ```
- **因果链**：一份 `entries` 非空、但缺 `next_sequence` 的外来载荷（手写的 V1/V2 `PlannerInput`，或任何旧形状）→ 该字段缺省成 0 → 下一次 `push` 拿到 `sequence = 0`，是全场最小值 → `sort_by_key` 把它排到**最前**（doc `:448-458` 说最新最重要）→ 紧接着 `remove(0)` 淘汰的就是这条**最新**记录。旧键（`attempts` 时代）则被静默丢弃、反序列化照样成功。
- **建议**：`push` 里取 `sequence = max(self.next_sequence, entries.last().map(|e| e.sequence + 1))`，并给载荷加 `deny_unknown_fields` 或一致性校验。

---

### [low] `MemoryQuery` / `MemoryDraft` 的 `Serialize` 与手写 `Deserialize` 不对称：自己序列化的产物读不回来（重报，已验证）

- **位置**：`crates/yunxi-core/src/memory/mod.rs:468-478`（`MemoryQuery` 的 Serialize）vs `:626-631`（`Wire`，`deny_unknown_fields`）；`:250-261`（`MemoryDraft` 的 Serialize，`subject` 在 `:259`）vs `:648-657`（`Wire`，没有 `subject`）
- **原文**：
  ```rust
  // memory/mod.rs:624-631
  #[derive(Deserialize)]
  #[serde(deny_unknown_fields)]
  struct Wire {
      scope: MemoryScope,
      text: String,
      min_importance: Option<u8>,
      limit: usize,
  }
  ```
- **因果链**：`serde_json::from_value(to_value(&query))` 必然输出 `kinds`/`require_subject`（`MemoryDraft` 则是 `subject`），三者都不在 `Wire` 里 → `deny_unknown_fields` 报 unknown field → 往返 100% 失败。当前无生产消费者（所以维持 low），但第二个宿主要落盘查询/草稿时会被静默绊倒。
- **建议**：`Wire` 补上 `kinds`/`require_subject`（`#[serde(default)]`）与 `subject`，或删掉用不到的 `Serialize`。

---

### [low] `EncodingTuning` 的两处注释仍与算式不符（重报，已验证）

- **位置**：`crates/yunxi-core/src/memory/mod.rs:1034-1037`（门槛旁的举例）、`:1054-1055`（`min_importance` 的措辞）；算式 `:1152-1166`，默认权重 `:1064-1075`
- **原文**：
  ```rust
  // memory/mod.rs:1036-1037
  /// - 同一句话来自一个**她熟悉的人**时，`relationship_weight` 一项就把它
  ///   抬到 0.5 以上，稳稳通过。
  ```
- **因果链**：`relationship_weight` 的权重是 `0.1`（`:1070`），该项即使取 1.0 也只能贡献 `0.1`；要跨过 0.34 的门槛需要其余项已有 0.24 以上。而 `min_importance`（默认 20）只在 `strength = 0` 时取到，那种情况下 `admits` 恒假、"落库重要度"没有意义（`:1216-1222` 自己也这么说）。
- **建议**：改注释（0.5 → 实际区间；`min_importance` 描述改成"`strength = 0` 时的下界"）。

---

### [low] profile 正文写入上限 1000 字符、注入上限 200 字符，超出静默丢弃且无标记（重报，已验证）

- **位置**：`crates/yunxi-core/src/memory/mod.rs:827-833`（写入侧 `take(MAX_MEMORY_REQUEST_CONTENT_CHARS)`，常量 `:61`）、`:898-911`（注入侧 `.take(MAX_PERSON_PROFILE_LINE_CHARS)`，常量 `:55`）
- **原文**：
  ```rust
  // memory/mod.rs:903-908
  .map(|memory| {
      memory
          .content()
          .replace(['\n', '\r'], " ")
          .chars()
          .take(MAX_PERSON_PROFILE_LINE_CHARS)   // 200，无省略号
          .collect()
  })
  ```
- **因果链**：模型经 `memory.remember` 传一条 800 字符的长期要求 → `bounded_request_text` 允许到 1000 → 落库 → 每轮经 `profile_lines` 注入时被截到 200 字符且不加省略号 → 提示词里出现一句被从中间切断的"必须遵守的要求"，而没有任何地方说它被截了。
- **建议**：写入侧就收到注入侧的上限（或明确加省略号/标记），否则"她答应了"与"模型看到的要求"不是同一句。

---

## 2. 旧 finding 复核表

| 旧 finding（一句话） | 来源文件 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| 节拍时间预算恒不生效，`stop_for_budget("time")` 是死分支 | `parts/state.md` §1-1 | **仍在** | `state/tick.rs:466-469`、`:476-480`；`runtime/mod.rs:1556-1561` |
| LRU 淘汰只有一条 debug 日志可观察，`evicted_conversation` 无消费者 | `parts/state.md` §1-2 | **仍在** | `state/working.rs:292/374-383`；`plugins/model/src/yunxi/bridge.rs:3742-3750` |
| `PlannerWorkingMemory::thoughts` 只写、`is_empty()` 不看它 | `parts/state.md` §1-3 | **仍在**（写点已在 `runtime/mod.rs:1495`） | `state/working_memory.rs:283-284/334-337/444-446` |
| `next_sequence` 的 `#[serde(default)]` 让最新一条排最前、先被淘汰 | `parts/state.md` §1-4 | **仍在** | `state/working_memory.rs:285-286/459-466` |
| `purge_conversation_domains` 不去重，擦除回执报大 | `parts/state.md` §1-5 | **仍在** | `state/working.rs:627-631/646` |
| `MAX_STATE_CHANGES` 只在 `debug_assert!` 里出现 | `parts/state.md` §1-6 | **仍在** | `state/cognitive.rs:60/853-857` |
| 会话淘汰后版本回到 1，`is_snapshot_stale` 判旧快照为当前 | `parts/state.md` §P2 | **仍在** | `state/working.rs:353-364/462-470/666-670` |
| 旧版工作记忆载荷（`attempts`）反序列化后静默变空 | `parts/state.md` §P2 | **仍在** | `state/working_memory.rs:266-287`（无 `deny_unknown_fields`） |
| 情绪三条通道的速率是 20+ 个无名内联字面量 | `parts/planner.md` §1 | **仍在** | `state/affect.rs:493-520`、`:522-545` |
| `relation_read`/`affect_read` 的 `#[serde(default)]` 默认 `Ok` | `parts/planner.md` §P3 | **不在本片**（`executive/plan.rs`） | 本片无行号 |
| 同一 subject 的两条长期要求并发写入互相作废 | `parts/memory.md` P2 | **仍在** | `memory/mod.rs:878-889` |
| "同 subject 只留最新一条"只在 12 条窗口内成立 | `parts/memory.md` P2 | **仍在** | `memory/mod.rs:65/880-883` |
| profile 正文 1000 / 注入 200 静默截断 | `parts/memory.md` P2 | **仍在** | `memory/mod.rs:827-833/898-911` |
| `MemoryQuery`/`MemoryDraft` 的 Serialize 与手写 Deserialize 不对称 | `parts/memory.md` §1-5 | **仍在** | `memory/mod.rs:468-478/626-631`、`:250-261/648-657` |
| `EncodingTuning` 两处注释与算式不符 | `parts/memory.md` §1-6 | **仍在** | `memory/mod.rs:1034-1037/1054-1055` |
| `plan_consolidations` 按 Debug 字符串排序、成员被 `take(32)` 截断 | `parts/memory.md` §1-2/§1-3 | **不在本片**（`memory_trace.rs`） | 本片无行号 |
| 固化批内不去重 ⇒ 同批两条打同一记录整批回滚 | `parts/memory.md` P3 | **不在本片**（`mind/consolidation.rs`） | 本片无行号 |
| core 生产路径直接读系统时钟（42 处 `Utc::now()`） | `parts/identity-ports.md` §1 | **在本片仍成立**，见 §5 未决线索 1 | `state/transition.rs:356/393/431/536/558/573/654/659/679` |

## 3. 已修复确认

- **`promoted_draft` / `consolidated_draft` 把"不该记"的 `Ok(None)` 当成错误**（`parts/memory.md` §1-1，当时 high）：现在核心侧提供了 `EncodingStrength::apply_admitted`（`memory/mod.rs:1249-1251`，文档写明"与 `apply` 只差一件事：它不看 `admits`"），`memory_trace.rs:742` 与 `:1009` 两条升格路径都用它——"攒够了却写不出去"的那条死循环已消除。
- **person/conversation 擦除不碰 `yunxi_memory_traces`**（`parts/memory.md` §1-2，当时 high）：宿主擦除事务现在有 `delete_memory_traces_for`（`plugins/model/src/yunxi/identity_store.rs:146-176`），`memory_traces` 也进了擦除回执的计数（同文件 `:136`）；痕迹行与 `yunxi_memories` 同批删除。
- **`StateInput::Elapsed` 在生产里没有生产者**（`parts/state.md` §4-1 的前提之一，tick 相关）：现在维护节拍会真的产生它（`runtime/mod.rs:1664-1685`），情绪与关系漂移因此有生产调用（`state/cognitive.rs:654-684`）——本片"漂移是否被生产调用"的答案是**是**。

## 4. 已确认不是问题（有价值的否定结论）

1. **`StateWriteScope` 的越界是整批拒绝，不存在"违例导致的部分落盘"**：runtime 在 `apply_state_updates` 的第一句就对 `plan.state_updates` **全量**预校验（`runtime/mod.rs:4250-4255`，注释明确写"Validate every target before the first persistence call"），任何一条不过就在写端口之前返回；`apply_all` 本身不含违例路径。逐条核过 `StateWriteScope::validate` 的九个分支（`state/transition.rs:84-172`）都有配对的两半、没有 `_` 兜底，`Relation`/`SetTopic`/`ConversationDirective`/`ResolveOpenLoop`/`DeferOpenLoop` 的判据都打在这轮水合出来的东西上。
2. **`MAX_WORKING_ENTRIES` 的淘汰不会淘汰"正在用的"条目**：`remove(0)` 丢的是最旧的一条（`working_memory.rs:464-466`），而所有读者都从尾部取——`latest_attempt_failed`（`:369-383`）、`stuck_on`（`:392-414`）都是 `.iter().rev()`。一个回合的 attempt 数受 `MAX_TOOL_ACTIONS_PER_TRACE` 限制，淘汰前缀不会让 `stuck_on` 的判据失真（它只需要连续 3 条）。
3. **`tick.rs` 的生产代码不读系统时钟**：`awk 'NR<=550' | grep -n "Utc::now\|SystemTime\|Instant::now\|rand::"'` 零命中；每个入口一律收 `now: DateTime<Utc>`（`tick.rs:343/362/373/388/402/414/449/466/538`）。契约 7 在 tick 这一格是干净的（不干净的是 `state/transition.rs`，见 §5）。
4. **`affect.rs` / `relation.rs` 的数值边界稳**：`decay_toward`（`:548-559`）走 `f64` 中间量再夹回；`AffectTransition::evolve` 入口把非法状态折成 `default()`（`:347-357`），每一步都过 `blend_bounded` 的 `clamp`；`RelationPull::apply_damped`（`relation.rs:146-149`）与 `apply_relation_nudge_damped`（`:334-352`）在非法状态/非法 nudge 时返回归零行而不是半改状态；`Reinforcement` 一路 `saturating_add` + `min(MAX_MEMORY_IMPORTANCE)`（`decay.rs:63-67`）。
5. **保护线（`MEMORY_PROTECTED_IMPORTANCE`）在写入与衰减两条路上都生效**：`remember_standing_requirement` 直接取保护档（`memory/mod.rs:874`）；编码路径的上界是 `max_importance = 65 < 70`（`:1073`，文档写明"刻意低于"）；`decayed_strength` 对 `>= 70` 原样返回（`decay.rs:49-51`）→ `reinforced_strength` 只会抬不会降（`:63-67`）；宿主的保留期清理确实按 `importance < protected` 删（`plugins/model/src/yunxi/memory_store.rs:246-251`）。**没有一条路径会把 protected 条目降级或吞掉**——本片重点 4 的答案是"都生效"。
6. **`decayed_strength` / `reinforced_strength` 有真实生产读者**：宿主 `memory_store::reinforce` 用"读一行 → Core 算 → 写回"取代了 SQL 里的重复算式（`plugins/model/src/yunxi/memory_store.rs:455-478`，含实测开销表），`reinforcement_gain` 由 `memory_trace.rs:485` 消费。不是"机制在 core、宿主另写一份"。
7. **`GlobalWorkingState.recent_events` 不是无读者的死存储**：除 `latest_event()`（`working.rs:654-656`，供 `last_attention`）外，`purge_person_domain` 用 `retains_person` 全量读它来决定"要不要推进 global version"（`:579-582`），`scrub_person` 也遍历它（`:615`）。
8. **`memory/mod.rs` 的公开面基本都有生产接线**：`world_fact_draft`（`plugins/model/src/yunxi/mod.rs:525`）、`MemoryRequest::from_arguments`（`plugins/model/src/model/tool_access.rs:3179`）、`encoded_draft`（`memory_writeback.rs:656`）、`profile_lines`（`core_model.rs:6783`）、`requires_subject`/`kinds`（`memory_store.rs:708-712/903-908`，且注释要求的"每条取数分支都要应用"确实在两条分支上都有）——只有 `episodes_since` 是零调用（见 §1 的 low finding）。
9. **`promote_episodes` / `promote_episodes_into` 一类的升格不会动到 protected 条目**：它只做"写入前的查重召回 + `remember`"（`promotion.rs:293-327`），不删任何东西；`already_remembered` 的窗口只有 8 条，最多导致重复写一条新记忆，不会删除或降级旧条目。
10. **平台无关性**：13 个文件的生产区没有 QQ/Kovi/OneBot/NapCat 词汇、命令前缀或平台长度常量；状态一律用不透明 id（`PersonId`/`ConversationId`/`EventId`/`MessageId`/`OpenLoopId`）。`memory/mod.rs` 里唯一的平台词是散文注释。
11. **`working.rs` 的 `conversations` 与 `conversation_order` 不会失步**（复核上一轮的结论仍然成立）：插入点只有 `observe`（`:386-388`）与 `set_current_topic`（`:481-482`），两处都紧跟 `touch_lru`；删除点（`:601-605`、`:640-644`）同时 `remove` + `retain`。

## 5. 未决线索（未升级为 finding）

1. **`state/transition.rs` 生产区有 9 处 `Utc::now()`**（`:356/393/431/536/558/573/654/659/679`，`mod tests` 起于 `:694`），直接违反契约 7（"时间由调用方传入，不在 core 内部读系统时钟"）。我没有把它升级成本片 finding：这是全 crate 的既有惯例（`parts/identity-ports.md` §1 已报 `runtime.rs` 42 处、`parts/executive.md` §1 也报了同一类），单独再报一条同因同源的条目价值低。**但它在本片是新的落点**：`StateReducer` 是"唯一的状态写入口"，它连 `now` 都不收——修这一格要动 `TurnWrites` 的签名（加 `now: DateTime<Utc>`），是接口级决定，建议归到父 agent 的"契约 7 收敛"那一批里统一处理。
2. **`consolidation.rs:1225-1226` 的 `_sources_are_intentionally_distinct`**：一个 `#[allow(dead_code)]` 的空函数，只为"让 `BeliefSource` 这个 import 看起来被用到"（该文件里 `BeliefSource` 的唯一出现就是它）。它像是某次重构的残留；我判断不了它是否还在挡一条真实的编译警告，所以不升级成 finding，只记录：**如果一个 import 需要靠空函数来消警告，那个 import 本身就该删**。
3. **`promote_episodes_into` 的跨批查重窗口只有 8 条**（`promotion.rs:319`，`MemoryQuery::new_truncating(scope, content, 8)`）：同一条情节若在 store 的召回排名里掉出前 8，就会被重新写成第二条记忆。宿主那条路是"反思节拍上按成熟度取"（`mind_runtime.rs:2820-2830`），重复写入的实际频率取决于 store 的排序实现（在本片之外），所以我没有定量化，也未升级。
4. **`world_fact_draft` 的唯一调用者被标了 `#[allow(dead_code)]`**：`plugins/model/src/yunxi/mod.rs:514-515` 的 `observe_world_fact` 带着 `#[allow(dead_code)]`（没有调用者），也就是说 Core 这条"教她世界事实"的公开入口在宿主侧今天没有活的调用点。它是宿主文件、且带 `allow` 说明作者知道，故只记录不升级。
5. **`TickReport::charge_tool` / `TickSpend::charge_tool` 无生产调用方、四个 kind 的 `tool_calls` 都是 0**：这是模块文档写明的"今天每一拍都不调模型"的一部分（`tick.rs:21-24`），沿用上一轮的判断，不算缺陷。
6. **`ActivityState::Idle` 的念头额度是硬上限 4 而不是文档说的"减半"**（`tick.rs:258-269`）：Fast 4→4、Normal 6→4、Reflection 8→4。行为上无后果（Idle 下 Fast 本来不跑），属措辞漂移，沿用上一轮的"未升级"判断。
7. **`apply_all` 的调用方只有 `runtime/mod.rs:4280` 一处**，而 `StateReducer::apply_all` 是 `pub`（`lib.rs:201-204`）：它**自己不调用 `StateWriteScope::validate`**，完全依赖调用方先判。仓内唯一调用方判了，所以我没升级；但对第二个宿主这是一条"用了公开 API 就绕过了越界防线"的路径，值得在文档里写死前提（现在只在 `:229` 有一句"判据先过，才轮到它"）。
