# 分片：executive

**覆盖**（本片文件全部逐行读完，行数为当前 HEAD 的实际行数）：

| 文件 | 行段 | 读法 |
|---|---|---|
| `crates/yunxi-core/src/executive/arbiter.rs` | 1–3289（生产 1–1730，测试 1731–3289） | 全文逐行 |
| `crates/yunxi-core/src/executive/plan.rs` | 1–2355（生产 1–1257，测试 1258–2355） | 全文逐行 |
| `crates/yunxi-core/src/executive/mod.rs` | 1–1355（生产 1–871，测试 872–1355） | 全文逐行 |
| `crates/yunxi-core/src/executive/decision.rs` | 1–566 | 全文 |
| `crates/yunxi-core/src/executive/decision_record.rs` | 1–274 | 全文 |
| `crates/yunxi-core/src/executive/persistence.rs` | 1–143 | 全文 |
| `crates/yunxi-core/src/executive/policy.rs` | 1–190 | 全文 |
| `crates/yunxi-core/src/executive/outgoing.rs` | 1–29 | 全文 |
| `crates/yunxi-core/src/executive/snapshot.rs` | 1–51 | 全文 |

**为走通因果链另读的（不算本片覆盖，仅取证）**：`world_model/expectation.rs:100–164、340–459`；
`runtime/mod.rs:127、2010–2060、2585–2630、2640–2730、3235–3272、3575–3680、3758–3800、3820–3890、
4900–4960、5048–5145、5150–5305、9655–9700、1120–1130、4040–4185`；`calibration.rs:142–152`；
`act/action.rs:100–215、780–819`；`perception/event.rs:1452–1472`；`adapter/channel.rs:55–144`；
`adapter/driver.rs:1045–1074`；`plugins/model/src/config/executive.rs:1–87`；
`plugins/model/src/yunxi/mod.rs:740–800`；`plugins/model/src/yunxi/bridge.rs:1145–1160`；
`plugins/model/src/yunxi/executive_store.rs:1003、1162、1298、1939–2320`；
`plugins/model/src/model/interrupt.rs:383、1854`。

**基线**：536ee99349241e82de7a445534c7710df07f92b3

**一句话**：本片 3 条新发现（1 high / 1 medium / 1 low＋1 low）；昨日那条 high（多工具计划预期对不上批次事件）
**已修**，但修法只按工具名对账、**忽略了批次里的 `status`**，于是把"所有工具都落空"翻转成了"所有工具都算命中"——
同一个错账换了个方向，是同一条链上的新缺口。此外确认：授权/限频/日限/冷却/陈旧世代六个策略位在两台宿主里
全是默认值且 `CoreHost` 无配置入口（重报）。

---

## 1. findings

### [high] 批次信封只按 `operation` 名对账、忽略逐条 `status` ⇒ 一批里**失败**的工具被记成一次"命中"（新发现）
- **位置**：`crates/yunxi-core/src/world_model/expectation.rs:146-164`（匹配）、`:103-108`（调用点）、
  `:374-401`（把错行为钉死的用例）；生产者 `crates/yunxi-core/src/runtime/mod.rs:5249-5260`（写 `"status":"failed"`）、
  `:5203-5207`（信封仍是 `ToolCompleted`）、`:9678-9691`（用例自证"失败批次必须用 completed 信封"）；
  登记侧 `crates/yunxi-core/src/runtime/mod.rs:2661-2663`
- **原文**：
  ```rust
  // world_model/expectation.rs:146 —— 已经解开了载荷，却只读 operation，status 一个字节都不看
  fn tool_batch_covers(result_operation: &str, output: &str, expected: &str) -> bool {
      if result_operation == expected { return true; }
      if result_operation != TOOL_BATCH_OPERATION { return false; }
      let Ok(payload) = serde_json::from_str::<serde_json::Value>(output) else { return false; };
      payload.get("results").and_then(serde_json::Value::as_array).is_some_and(|results| {
          results.iter().any(|entry| {
              entry.get("operation").and_then(serde_json::Value::as_str) == Some(expected)
          })
      })
  }
  ```
  ```rust
  // runtime/mod.rs:5252 —— 批次里失败的条目带的是 status=failed（同一个 operation 名）
  WorldEventKind::ToolFailed(tool) => {
      result.insert("operation".to_owned(), …bounded_tool_batch_text(&tool.operation, operation_limit)…);
      result.insert("status".to_owned(), serde_json::Value::String("failed".to_owned()));
  ```
  ```rust
  // world_model/expectation.rs:390 —— 用例把"失败也算命中"写成了预期
  let envelope = batch(
      r#"{"results":[{"operation":"web.search","status":"completed"},{"operation":"calculator","status":"failed"}]}"#,
  );
  for covered in ["web.search", "calculator"] {
      assert!(ExpectedEventPattern::ToolCompleted { operation: covered.to_owned() }.matches(&envelope),
          "{covered} 明明在这批里，必须算命中");
  }
  ```
- **因果链**（逐行走通）：
  1. 一个计划里有 ≥2 条 Act intent，且 `ToolNotificationPolicy` 是默认的 `Final`
     （`intent.rs` 的 `#[default]`，宿主解析默认同）⇒ 逐条结果只进 `final_tool_follow_ups`，
     唯一入队的是那条聚合事件（`runtime/mod.rs:3837-3868`）；
  2. 只要有一条工具**失败**（端口报错、被拒、Deferred、Indeterminate 都经
     `tool_failure_follow_up_event` 归一成 `ToolFailed`，`runtime/mod.rs:5048-5100`），
     `serialize_tool_batch` 就为它写一条 `{"operation":"<真名>","status":"failed"}`（`:5249-5260`），
     而信封本身是 `ToolCompleted{operation:"core.tool_batch"}`（`:5203-5207`）；
  3. `register_plan_expectations` 为每条工具登记的**只有** `ToolCompleted{operation:<真名>}`
     （`runtime/mod.rs:2661-2663`，没有 `ToolFailed` 那一支）；
  4. 批次事件在下一轮经 `process_event` → `observe_expectations_resolved`
     （`runtime/mod.rs:3260-3263`）→ `tool_batch_covers` 命中（`status` 不参与判定）⇒ `Satisfied`；
  5. `record_expectation_results` → `PredictionError::from_resolved`（`Confirmed`，magnitude =
     `confirmation_floor × (1 - confidence)` > 0）→ `CalibrationOutcome::from_status(Satisfied)`
     = `Confirmed`（`calibration.rs:142-152`）→ `self.calibration.observe(CalibrationScope::tool(<失败的工具>), Confirmed)`
     （`runtime/mod.rs` 的 `note_prediction_calibration`）。
- **后果**：**失败的工具在工具校准账本上记一次"命中"**，置信度被推高，并额外产生一条正向的
  confirmation 预测误差（情绪上奖励一次失败的调用）。对照单工具路径：一条工具失败 →
  `bounded_single_tool_follow_up_event` 保留 `ToolFailed` 种类（`runtime/mod.rs:5305-5340`）→
  `ExpectedEventPattern::ToolCompleted` 匹配不上（`expectation.rs:103-108`）→ 到期/结算成
  `Violated`/`Expired` → 记 `Missed`。**同一个事实在多工具批次里记"准"，在单工具轮里记"不准"。**
  昨日那条 high 的修法把"永远 Missed"翻成了"永远 Confirmed"——两个方向都不是逐条对账。
- **触发条件**：默认策略即可（`Final` 是 `ToolNotificationPolicy` 的 `#[default]`），
  一次响应给两个以上工具调用就命中（宿主把一次响应里的**全部**工具调用转成 intent，
  上限 `MAX_CORE_TOOL_CALLS = MAX_PLANNER_INTENTS = 32`，`plugins/model/src/yunxi/core_model.rs:76`）。
- **为什么算问题**：违反"校准账本＝她叫得动它的唯一来源"这条账本不变量；`ToolCompleted` 这个模式名
  本身承诺的是"完成了"，而信封里那份 `status` 正是 Core 自己写的、有权威的答案。
- **为什么现有测试没抓到**：`expectation.rs:374-419` 是这次修复新增的用例，它**把错的行为写成了断言**
  （`"calculator","status":"failed"` 也要求"必须算命中"）——把实现改对（加 status 判定）这条用例反而会红。
- **建议修法**：`tool_batch_covers` 对 `Self::ToolCompleted` 只认 `status == "completed"` 的条目
  （`status` 缺失时保守判为**不**覆盖，与"解不出载荷就不兑现"同一口径），并把失败条目交给
  `ExpectedEventPattern::ToolFailed`；或者由 `register_plan_expectations` 同时登记
  "完成或失败"这条更宽的模式，让两条路都能兑现。**改判定必须同时改那条用例的断言。**
- **确定性**：`已复核`（登记侧、聚合侧、匹配侧、结算侧四条链逐行走通；`status` 的全部读写点已 grep）
- **位置说明**：这条的落点在 `world_model/expectation.rs`（不属本片文件清单），但它是本片
  "计划器派生预期与工具批次事件的对账"这一问的直接答案，且判定所依赖的生产者全在本片交叉读的
  `runtime/mod.rs` 里，故由本片报出，请父 agent 归片时注意。

### [medium] 执行层快照的"待结算预期"：写侧丢**最新**的、读侧又把**每作用域**配额用在**全局**列表上 ⇒ 重启静默丢预期（新发现）
- **位置**：写侧 `crates/yunxi-core/src/executive/mod.rs:250-255`（`truncate(MAX_SNAPSHOT_ITEMS)`）；
  读侧 `crates/yunxi-core/src/executive/mod.rs:704-712`（`expectations.len() >= self.policy.expectation_limit`）；
  落盘/回读 `plugins/model/src/yunxi/mod.rs:754`（`controller.snapshot()` → `store.save_runtime_snapshot`）、
  `plugins/model/src/yunxi/bridge.rs:1155`（`executive.restore_snapshot(persisted)`）；
  两个上限 `snapshot.rs:8`（`MAX_SNAPSHOT_ITEMS = 8`）与 `mod.rs:387`（`expectation_limit`，宿主默认 8、范围 1..=64）
- **原文**：
  ```rust
  // mod.rs:250-255 —— 同两行里，预期保留最旧、决策保留最新
  let mut expectations = state.expectations.iter().cloned().collect::<Vec<_>>();
  expectations.truncate(MAX_SNAPSHOT_ITEMS);
  let mut decisions = state.decisions.recent();
  if decisions.len() > MAX_SNAPSHOT_ITEMS {
      decisions = decisions.split_off(decisions.len() - MAX_SNAPSHOT_ITEMS);
  }
  ```
  ```rust
  // mod.rs:704-712 —— 恢复把"每作用域"的配额当成"全局列表"的上限
  if expectations.iter().any(|existing: &Expectation| existing.id == expectation.id)
      || expectations.len() >= self.policy.expectation_limit
  {
      continue;
  }
  expectations.push_back(expectation);
  ```
- **因果链**：
  1. `expectation_limit` 是**每作用域**配额（`mod.rs:377-389` 按 `scope` 计数），所以全局列表可以合法地
     超过 8 条：宿主的 `max_pending_per_scope` 默认 8，两个会话各挂 5 条就是 10 条，全部合规；
  2. `snapshot()` 把这份全局列表 `truncate(8)` ⇒ **保留最旧的 8 条、丢掉最新的 N-8 条**，而最新登记的
     恰恰是当前任务刚许下的愿（`runtime/mod.rs:2686-2701`，窗口 60s）；
  3. 宿主每轮把 `snapshot()` 落盘、启动时 `restore_snapshot` 回读 ⇒ 被丢掉的那些预期**从来没有被写出去过**，
     重启后永久消失：既不会 Satisfied 也不会 Expired，`CalibrationOutcome` 拿不到读数，
     `expectation_notes` 里也不会出现"我没等到它"；
  4. 更糟的一支：若宿主把 `max_pending_per_scope` 配到小于 8（合法区间 1..=64），恢复侧会拿这个
     **每作用域**的数去卡**全局**列表——`max_pending_per_scope = 2` 时，快照里 8 条（来自 4 个作用域、
     每个作用域都远未超配额）只留下 2 条，另外 6 条在重启时被静默丢掉；反之配到 64 时，
     快照仍被写侧的 8 卡住，多出来的根本不落盘。
- **触发条件**：进程内（跨作用域合计）待结算预期 > 8 条时发生一次落盘；重启后丢的就是最新那批。
- **为什么算问题**：简报 §3 的 high 判据含"静默丢数据"，这是有界的静默丢数据（≤ 全局挂起数 − 8，且只在重启时）；
  定 medium 是因为口径可辩（"最旧的更该活"需要产品口径），但**读写两侧用两个不同语义的上限去卡同一个列表**
  是客观缺陷——写侧按"全局 8 条"，读侧按"每作用域 N 条"。
- **建议修法**：写侧改成与读侧同源的判据（快照装"每个作用域各前 N 条"或直接装全量，由存储的
  `MAX_SNAPSHOT_BYTES` 兜底），并让 `truncate`/`split_off` 的方向一致——若要丢，丢**最接近到期**的那批。
- **确定性**：`已复核`（宿主落盘与回读两处均已核；昨日把它列为"未决线索 1"，本轮补齐了"谁在写这份快照"的证据）

### [medium] 幂等记忆在容量满时淘汰"已经成功"的条目 ⇒ 同一幂等键可被再次受理并二次投递（重报，已验证）
- **位置**：`crates/yunxi-core/src/executive/arbiter.rs:1379-1391`（选淘汰对象）、`:1644-1648`
  （`Succeeded` 也是终态）、`:2103-2142`（钉住该行为的用例）
- **原文**：
  ```rust
  if state.admitted_keys.len() >= MAX_TRACKED_ACTION_KEYS {
      let Some(terminal_index) = state.admitted_key_order.iter().position(|candidate| {
          state.admitted_keys.get(candidate)
              .is_some_and(|admitted| admitted.terminal.is_some())
      }) else { return Err(ActionRejection::IdempotencyStateFull { action_id }); };
      if let Some(oldest_terminal) = state.admitted_key_order.remove(terminal_index) {
          state.admitted_keys.remove(&oldest_terminal);
      }
  }
  ```
  ```rust
  // arbiter.rs:2131 —— 用例明确要求"最旧的键被淘汰后可以重新受理"
  let replacement = arbiter.admit_at(&send_with_key(conversation, "bounded-0", now), now)
      .expect("the oldest idempotency key should have been evicted");
  ```
- **因果链**：某个幂等键走到 `Succeeded`（`:1644-1648` 的 `Delivered`/`ToolCompleted` 分支）→ 全宿主再发生
  `MAX_TRACKED_ACTION_KEYS = 4096` 次受理（表**按全进程共享，不按 scope 分桶**）→ 该键被选中淘汰 →
  同一条动作重放时 `admitted_keys.get(key)` 落空 → 走完整条派发链，端口再执行一次。
- **触发条件**：键按根消息稳定（`runtime/invariants.rs:41-66` 的
  `message:{message_id}:intent:{intent_index}`），所以宿主重投同一条消息（NapCat 重投、投递台账重试、
  规划报错后重来）拿到的正是同一个键；需要 4096 次成功受理这个**量**条件。
- **为什么算问题**：去重记忆的存在意义就是让重投不产生第二个可见副作用；`runtime/mod.rs:3768` 的
  `duplicate_action_already_succeeded` 也依赖 `terminal_outcome`，键被遗忘后它同样失去依据。
- **建议修法**：终态条目给一个最小保留期（窗口内不可淘汰），或淘汰时优先取 `Failed`/`Indeterminate`、
  `Succeeded` 最后取；更彻底的是把幂等键拆成独立的有界 TTL 集合。
- **确定性**：`已复核`（淘汰分支、`mark_terminal` 的三个终态、`release_reservation`、用例断言逐条读过）
- **定级说明**：昨日定 medium（触发需要 4096 次成功受理这个量条件，单条消息触发不了）。我同意，维持 medium。
- **附带证据（不升级）**：`ArbiterState` 只在内存里（`arbiter.rs:1122-1126`，`Mutex<ArbiterState>`，没有任何落盘点），
  所以**进程重启会把整张幂等表清空**，重投的同一条消息会二次投递。这一支比"淘汰"面更大，但需要"宿主在重启后
  会用同一个键重投"的证据，见 §5 未决线索。

### [medium] 授权位、限频、日限、冷却、陈旧世代在两台宿主里全部是默认值，`CoreHost` 也没有配置入口（重报，已验证）
- **位置**：默认值 `crates/yunxi-core/src/executive/arbiter.rs:630-650`；策略判据 `:504-561`（授权）、
  `:1178-1215`（陈旧）、`:1306-1330`（冷却）、`:1332-1366`（限频）、`:1368-1377`（日限）；
  宿主接缝 `crates/yunxi-core/src/adapter/channel.rs:68-71`、`plugins/model/src/yunxi/bridge.rs:1187-1190`
- **原文**：
  ```rust
  // adapter/channel.rs:68 —— 唯一被支持的宿主入口只暴露 capabilities 与 execution_timer
  let arbiter = ActionArbiter::new(
      ActionArbiterConfig::default()
          .with_capabilities(adapter.capabilities())
          .with_execution_timer(adapter.execution_timer()),
  )
  ```
  ```rust
  // arbiter.rs:641-648 —— 策略位全是"不设限"
  effect_ceiling: EffectScope::outward(),
  authorization: AuthorizationPolicy::allow_all(),
  cooldown: Duration::ZERO,
  daily_limit: None,
  rate_limit: None,
  generation: 0,
  max_action_age: None,
  ```
- **触发条件**：无（配置层事实）。全仓 grep（本轮重跑）：`AuthorizationPolicy` 在 `arbiter.rs` 之外**只剩**
  `lib.rs:122` 的 re-export（零个构造点）；`with_authorization` / `with_rate_limit` / `with_daily_limit` /
  `with_cooldown`（arbiter 那个）/ `with_generation` / `with_max_action_age` 在 `arbiter.rs` 之外**零命中**
  （`mind/agenda.rs:290` 的同名 `with_cooldown` 是另一个类型）。
- **后果**：`permits` 的 `allowed_actors` / `owner` 判据、两个授权位（`:523`/`:544`）、冷却、限频、日限
  在生产里**永远走"允许 / 不拦"分支**；`StaleReason::TooOld`（需 `max_action_age`）与
  `StaleReason::GenerationMismatch`（需动作侧 `generation != config.generation`）也不可达
  （`ActionMetadata::with_idempotency_key` 把 `generation` 写死 0，`action.rs:162-169`），
  生产里能真正触发的陈旧判据只剩 `FutureIssued`（30s 时钟偏斜）。读代码的人会以为
  "Core 会拒绝未授权的动作"，但没有任何宿主能打开它。
- **fail-open / fail-closed 的实际分布**（本片问题的直接答案）：**fail-closed 的只有两个**——
  `capabilities: EnvironmentCapabilities::empty()`（`:635`，没声明就没有能力）与
  `execution_timer: ExecutionTimer::Undeclared`（`:640`，要预算而没声明就 `ExecutionTimerUnavailable`，
  且在任何 `await` 之前返回，`:1509-1516`）。**其余全部 fail-open**：授权 `allow_all()`、
  档位 `outward()`（"permit everything"）、冷却 0、三个上限 `None`、`generation = 0` 与动作侧一致。
- **为什么算问题**：`AuthorizationPolicy` 是公开、有文档、有用例的策略类型，却没有任何接线；
  把它们当安全性质来读会误判现状。
- **建议修法**：给 `CoreHost` 加 `with_arbiter_config`（或把策略挂到 `RuntimeConfig` 上），
  否则在 `AuthorizationPolicy` 与 `ActionArbiterConfig` 的文档里明写"当前无宿主接线"。
- **确定性**：`已复核`（两处宿主构造点、上述全部 grep、每个 `Option`/布尔守卫所在判据均已读）

### [medium] 派生工具预期一律登记在 `Global` ⇒ 全进程共用一个 8 条的桶，第 9 条起静默丢弃（重报，已验证）
- **位置**：`crates/yunxi-core/src/executive/mod.rs:305-307`（写死 Global）、`:377-389`（按**精确作用域**数配额）；
  调用方 `crates/yunxi-core/src/runtime/mod.rs:2694-2697`
- **原文**：
  ```rust
  // mod.rs:305 —— 派生预期只能走这一条，作用域写死 Global
  pub fn register_expectation(&self, expectation: Expectation) -> Result<bool, &'static str> {
      self.register_expectation_for_scope(ExecutiveScope::Global, expectation)
  }
  ```
  ```rust
  // mod.rs:377 —— 配额按精确作用域数，Global 桶是所有人共用的那一个
  let pending_in_scope = state.expectations.iter().filter(|existing| {
      state.expectation_scopes.get(&existing.id)
          .is_some_and(|existing_scope| existing_scope == &scope)
  }).count();
  if pending_in_scope >= self.policy.expectation_limit { return Ok(false); }
  ```
- **因果链**：进程内同时挂着的派生工具预期达到 `policy.expectation_limit`（宿主把它接成
  `executive.expectation.max_pending_per_scope`，默认 8、范围 1..=64，`plugins/model/src/config/executive.rs:54`）
  → 第 9 条起 `register_expectation_for_scope` 返回 `Ok(false)` → 调用方
  `let registered_ok = self.executive.register_expectation(expectation).unwrap_or(false);` 静默跳过
  → 那条工具调用没有预期，失败不进校准/误差账本、也不进工作记忆。窗口 60s
  （`runtime/mod.rs:127`），所以 60 秒内两个会话各一次 5 工具计划就够。
- **额外后果（本轮新查）**：`pending_expectation_count_for`（`:315-328`）把 `owner == Global` 算进
  **每一个**作用域，于是 A 会话的工具预期会抬高 B 会话表达判定里的 `pending_expectations`
  （`runtime/mod.rs:1934`）——跨会话串味，与"两个人的预期不该被对方的流量兑现"是同一类问题的另一半。
- **建议修法**：按登记时事件的作用域归属（`ExecutiveScope::for_event(event)`），或给 Global 桶单独一个上限
  并在拒绝时留痕（返回值调用方已经在看，至少该记一条 transition）。
- **确定性**：`已复核`

### [low] `MAX_RATE_LIMIT_WINDOW_ENTRIES` 会静默把配置的 `max_actions` 压到 4096，并给出 `retry_at = now`（重报，已验证）
- **位置**：`crates/yunxi-core/src/executive/arbiter.rs:1360-1365`（配合 `:1332-1359`）
- **原文**：
  ```rust
  if state.rate_events.len() >= MAX_RATE_LIMIT_WINDOW_ENTRIES {
      return Err(ActionRejection::RateLimitExceeded { action_id, retry_at: now });
  }
  ```
- **因果链**：宿主配置 `RateLimit::new(max_actions, window)` 且 `max_actions > 4096`（`RateLimit::new`
  不校验上限，`:576-584`），窗口内受理数到 4096 → 走上面这一支。有效上限被静默改成 4096
  （比配置更严，fail-closed，不会漏放），但拒绝形状是"限频到 `now` 为止"——`driver.rs:641-651`
  把 `RateLimitExceeded` 当可重试，重试仍会被拒，直到条目按窗口老化；**没有任何提示**说明
  "你配的上限超过了 core 的容量"。今天无宿主配置 rate limit（见上一条），所以只是配置面的坑。
- **建议修法**：把容量上限并进配置校验（`max_actions > MAX_RATE_LIMIT_WINDOW_ENTRIES` 时拒绝配置），
  或让 `retry_at` 取最老条目的 `+window` 而不是 `now`。
- **确定性**：`已复核`

### [low] `allowed_conversations` / `allowed_people` 对 `Act` 不生效（重报，已验证）
- **位置**：`crates/yunxi-core/src/executive/arbiter.rs:519-557`
- **原文**：
  ```rust
  ProposedAction::Act(action) => {
      if !self.allow_act { return Err(AuthorizationFailure::ActionNotAllowed); }
      if let ActionScope::Person(person_id) = action.scope
          && action.actor() != Some(person_id)
  ```
  `Speak` 分支才查 `allowed_conversations`（`:527-533`）与 `allowed_people`（`:534-540`）；`Act` 分支两条都不查。
- **因果链**：宿主配置 `with_allowed_conversations([C1])` + `allow_act(true)`，一个
  `ActionScope::Conversation(C2)` 的工具动作（C2 ∉ 白名单）被产出 → `permits` 在 `Act` 分支直接 `Ok(())`
  → 动作在 C2 上执行宿主工具。"声明了但没检查"的那一半正是策略位应当挡住的面。
- **今天的影响**：0（见"授权位全默认"那条，两台宿主都没配置该策略），是潜在面。
- **建议修法**：把这两个白名单改成按 `action.scope()` 统一判，而不是只在 `Speak` 分支里判。
- **确定性**：`已复核`

### [low] 两个"安全开关"的默认方向与文档声明相反（重报，已验证）
- **位置**：`crates/yunxi-core/src/executive/arbiter.rs:102`（serde 默认）vs `:240`、`:255`（两个构造器）；
  `crates/yunxi-core/src/executive/plan.rs:208-213` + `:254-260`（`PersonStateRead` 的默认）
- **原文**：
  ```rust
  // arbiter.rs:106-107 —— 文档承诺 fail-closed
  #[serde(default = "default_may_carry_foreign_text")]
  pub may_carry_foreign_text: bool,
  // arbiter.rs:101 —— "it defaults to true, so a forgotten declaration cannot quietly earn a wider ceiling"
  ```
  ```rust
  // arbiter.rs:240 —— 而两个构造器给的是 false（= 更宽的天花板）
  capability, allowed_scopes: None, tool: None,
  effect: EffectScope::outward(), may_carry_foreign_text: false, domain: None,
  ```
  ```rust
  // plan.rs:208-212 —— 注释自称 fail-closed，#[default] 却是 Ok
  /// Storage failed. Core must not persist anything derived from this snapshot …
  #[default]
  Ok,
  ```
- **因果链**：宿主用结构体更新语法声明工具（字段全部 `pub`）而不是 `ActionDescriptor::tool(...)` →
  `may_carry_foreign_text == false` → `runtime/mod.rs:2595-2603` 的
  `…may_carry_foreign_text(operation).unwrap_or(true)` 拿到 `false` → 该任务不记进 `foreign_text_roots`
  → `effect_ceiling_for`（`:2612-2629`）仍返回 `outward()` → 后续轮次可以**在读过外部文本的情况下
  以她的名义向外说**，正是这个字段存在的目的被静默绕过（方向是 fail-open）。
  同理，`PlannerInput` 走 serde 往返且缺 `relation_read`/`affect_read` 时得到 `Ok`（可写），
  与这两个字段存在的目的（"存储读失败时 Core 不得回写任何由这份快照派生的东西"，`plan.rs:196-213`）
  以及消费点 `runtime/mod.rs` 的 `relation_read.is_writable()` 守门相反。
- **今天的影响**：仓内两台宿主都走 `ActionDescriptor::tool(name, effect, foreign)`
  （`plugins/model/src/yunxi/delivery.rs`、`apps/yunxi-cli/src/lib.rs`），`from_value::<PlannerInput>`
  只出现在测试里 ⇒ 都是潜在契约缺陷。
- **建议修法**：两个构造器改成 `true`（或把字段设为私有，只允许 `tool()` 设置）；
  `PersonStateRead` 的 `#[default]` 移到 `Unavailable`，或给 `PlannerInput` 写自定义 `Deserialize`。
- **确定性**：`已复核`

### [low] `ExecutiveController` 内部直接读挂钟（5 处），与"时间由调用方传入"的确定性契约相悖（重报，已验证）
- **位置**：`crates/yunxi-core/src/executive/mod.rs:430`、`:486`、`:523`、`:673`、`:690`
- **原文**：
  ```rust
  // mod.rs:429-430  observe_expectations_resolved
  let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
  let now = Utc::now();
  // mod.rs:521-523  expire_expectations
  pub fn expire_expectations(&self) -> Vec<ResolvedExpectation> {
      let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
      let now = Utc::now();
  ```
- **因果链**：任何一次预期结算/过期/决策登记/快照恢复。同一 impl 的 `evaluate_expression`（`:600-605`）
  与 `record_expression`（`:643`）**是收 `now` 参数的**，于是同一个回合里"许不许开口"用一个钟、
  "预期到没到点"用另一个钟；预期结算不可重放、不可注入假钟，跨进程行为不可比。
- **诚实标注**：`Utc::now()` 在 core 是全 crate 惯例（`runtime/` 与 `arbiter.rs` 的便利入口
  `dispatch`/`dispatch_with_timeout` 同样如此），不是本模块独有；本片按简报 §2.7 报出，是否升格成
  跨片口径由父 agent 定。`arbiter.rs` 提供了确定性对应物（`dispatch_at`/`admit_at`/`validate_at`），
  executive 这 5 处没有。
- **建议修法**：这 5 处改成参数（runtime 侧本来就有 `now` 在手）。
- **确定性**：`已复核`

### [low] 同一个 impl 里两种锁毒化策略：4 处 `.expect` 会把"可恢复"变成"永久 panic"（重报，已验证）
- **位置**：`.expect("executive state lock")` 在 `crates/yunxi-core/src/executive/mod.rs:341`、`:615`、`:624`、`:644`；
  其余 **15** 处用 `unwrap_or_else(|lock| lock.into_inner())`（`:249`、`:268`、`:277`、`:297`、`:316`、`:364`、
  `:429`、`:479`、`:522`、`:563`、`:672`、`:716`、`:745`、`:768`，加测试里的 `:1137`）
- **原文**：
  ```rust
  // mod.rs:615 / :624  evaluate_expression 内部
  let state = self.state.lock().expect("executive state lock");
  // mod.rs:644  record_expression
  let mut state = self.state.lock().expect("executive state lock");
  ```
- **因果链**：任何一次持锁 panic（本 impl 内没有已知 panic 点，属加固面）→ 锁毒化 →
  走 `into_inner` 的 15 条路径照常工作，而 `pending_expectation_ids_for`、`evaluate_expression`、
  `record_expression` 这 3 个方法（共 4 处加锁）**每次都 panic**；driver 没有 `catch_unwind`，
  一次 panic 会带走常驻循环。
- **为什么现在更值得记**：**同一个 crate 的 `arbiter.rs:25-36` 已经把这件事统一了**，还写了理由注释
  （`lock_arbiter_state` 显式恢复毒化，理由是"一次毒化会让后续每一次受理都 panic"）；`executive/mod.rs`
  里两种策略并存且没有注释说明取舍，是同一判据在同一 crate 内的分裂。
- **建议修法**：统一成一种（建议全部 `into_inner`，与同文件多数派、`arbiter.rs` 和 runtime 侧一致），
  或写明为什么表达闸门要求 fail-fast。
- **确定性**：`已复核`（策略不一致是读代码即见；panic 触发面未证实）

### [low] 计划器上限家族：检查到的字段是**报错**，但 `MAX_PLAN_GOAL_CHARS` 从不校验、构造器静默截断（重报，已验证）
- **位置**：`crates/yunxi-core/src/executive/plan.rs:547-598`（`PlannerInput::validate` 的五个上限）、
  `:843`（`MAX_PLAN_GOAL_CHARS`）、`:848-853`（`PlanGoal::new`）、`:868-886`（`validate_goal`）、
  `:888-897`（`bounded_goal`）、`:1029-1062`（`DecisionPlan::validate` 只查字节）
- **原文**：
  ```rust
  // plan.rs:848-853 —— 只查空/NUL/字节数，然后静默截到 512 字符
  pub fn new(summary: impl Into<String>) -> Result<Self, PlannerOutputValidationError> {
      let summary = summary.into();
      validate_goal(&summary)?;
      Ok(Self { summary: bounded_goal(&summary) })
  }
  // plan.rs:879 —— validate_goal 里唯一的上限是字节，不是 MAX_PLAN_GOAL_CHARS
  if goal.len() > MAX_PLAN_GOAL_BYTES { … }
  ```
  ```rust
  // plan.rs:551-556 —— 被检查到的字段是**报错**，不是丢弃（本片问题的直接答案）
  if self.memories.len() > MAX_PLANNER_MEMORIES {
      return Err(PlannerInputValidationError::TooManyMemories { length, maximum });
  }
  ```
- **因果链**：(a) 走 `PlanGoal::new`（宿主 `plugins/model/src/yunxi/core_model.rs:3507`）传 513–2048 字节的目标文本
  → `validate_goal` 放行（只查字节）→ `bounded_goal` 静默切掉尾巴（无省略号、无日志、无 `Err`），
  而 `runtime/mod.rs:2707-2711` 会把它当作**每个后续回合都在场**的任务目的注入模型上下文；
  (b) 反序列化一个 `DecisionPlan`（`PlanGoal` 派生 `Deserialize`、字段私有）得到 512–682 字符
  （2048 字节以内的 CJK）的目标 → `DecisionPlan::validate` 走 `:1059-1061` 的 `validate_goal`，同样只查字节
  → 超出文件自己声明的 `MAX_PLAN_GOAL_CHARS`（"Longest goal statement accepted"）却能通过。
  同期同类字段 `SetTopic.topic` 走的是**拒绝**（`:1242-1254` 同时查字节与字符），两处口径不一致。
- **超界后果的实测（本片逐条核过生产供给）**：`PlannerInput` 的五个被检查字段在生产里**都不会被撑破**——
  memories ≤ 32+32+32（`runtime/mod.rs:89`、`:4073`、`:4137`，去重后更少）< 128；open_loops ≤ 64 < 128；
  goals 由 `hydrate_goal_owner` 按 `MAX_PLANNER_GOALS` 收口（`:4847`、`:4868`）；
  participants 直接按上限查（`:4052`）；thoughts = `MAX_THOUGHTS` 之二倍上限内。
  也就是说：这条族**报错而非丢弃**，而唯一一处"不报错也不丢弃、直接截断"的正是 `MAX_PLAN_GOAL_CHARS`。
- **建议修法**：`validate_goal` 补 `goal.chars().count() > MAX_PLAN_GOAL_CHARS` 并**拒绝**，
  或在 `bounded_goal` 截断时留下标记/日志。
- **确定性**：`已复核`

### [low] `PlannerInput::validate` 漏掉 6 个被文档称为"有界"的上下文字段（重报，已验证）
- **位置**：`crates/yunxi-core/src/executive/plan.rs:547-598`（校验函数）vs
  `:250`（`person_profile`）、`:261`（`capabilities`）、`:315`（`activated_open_loops`）、
  `:329`（`tool_reliability`）、`:335`（`world_confidence`）、`:341`（`prediction_errors`）
- **原文**：
  ```rust
  // plan.rs:309 + :314-315 —— 文档承诺"有界"，validate 里没有它
  /// 这一轮被当前这句话重新激活的未结之事，按激活度降序、有界。
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub activated_open_loops: Vec<crate::OpenLoopActivation>,
  ```
  ```rust
  // plan.rs:323 + :328-329 —— 同一句承诺
  /// 分域的可靠性读数，最不可靠的在前、有界。
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub tool_reliability: Vec<crate::ConfidenceRecord>,
  ```
- **因果链**：这 6 个字段的消费者是**模型上下文组装**（宿主的 prompt 构建），于是"有界"实际由宿主自律
  保证而不是由 core 保证；同一文件里另外 5 个向量都有常量兜底，唯独这 6 个没有——宿主导出的
  `PlannerInput` 走一轮 serde 往返就能绕过任何宿主侧自律。仓内当前宿主确实自己收窄了
  （`:4073`/`:4079` 的 `MemoryQuery::new_truncating(..., 32)`、`MAX_PERSON_PROFILE_FACTS`），
  所以**是契约漏洞而不是现网缺陷**。
- **建议修法**：给这 6 个字段各补一个 `MAX_PLANNER_*` 与对应错误变体（沿用五个已检查字段的"报错"口径），
  或至少在文档里删掉"有界"的承诺、写明"由调用方保证"。
- **确定性**：`已复核`（6 个字段在 `validate` 里逐个确认没有出现；仓内生产调用点的收窄也逐个看过）

### [low] `ActionArbiterConfig::effect_ceiling` 是一个死旋钮：文档说"宿主按轮设置"，但没有宿主能设置、也没有按轮设置的入口（新发现）
- **位置**：`crates/yunxi-core/src/executive/arbiter.rs:613-620`（字段与文档）、`:641`（默认 `outward()`）、
  `:1240-1256`（唯一的读者）；真正的按轮档位在 `crates/yunxi-core/src/runtime/mod.rs:3582` + `:3649-3671`；
  宿主构造点 `crates/yunxi-core/src/adapter/channel.rs:68-71`、`plugins/model/src/yunxi/bridge.rs:1187-1190`
- **原文**：
  ```rust
  // arbiter.rs:615-619
  /// Hosts that track that trust level set this per turn; the default permits
  /// everything, which is the behaviour every existing host already has.
  pub effect_ceiling: EffectScope,
  ```
  ```rust
  // runtime/mod.rs:3649-3651 —— 真正生效的那道档位在 runtime，不经过 arbiter 的这个字段
  if let crate::act::action::ActionClass::Act { tool_name } = proposed.classify()
      && let Some(effect) = arbiter.config().capabilities.effect_of(tool_name)
      && !effect.within(round_effect_ceiling)
  ```
- **因果链**：全仓 grep `effect_ceiling` —— 生产侧只有 `EffectScope::outward()` 这一个来源
  （`ActionArbiterConfig::default()`），非默认值只出现在 `arbiter.rs` 自己的单测里
  （`:1860`、`:2690`、`:2706`、`:2735`）；`ActionArbiter.config` 是私有字段且没有任何 setter，
  `new` 之后**改不了**，所以文档里的 "set this per turn" 在类型上就做不到（唯一"改得动"的方式是
  重建 arbiter，而 `CoreHost::set_capabilities` 只在 builder 阶段被调用）。
  于是 `validate_at` 里那段档位判据在生产里**永远通过**，"读过外人文字的任务不得对外写"
  这条性质实际由 runtime 的第二个实现兜着。
- **为什么算问题**：简报 §3 最高产的那一类——机制存在、文档齐、测试绿，但生产里没有生产者；
  而且文档把读者指向一个不存在的接线，下一个人很容易以为"档位已经在 arbiter 里管住了"。
- **建议修法**：二选一——① 把文档改成事实（"宿主可在构造时设定一个静态上限；按轮变化的档位由
  runtime 在派发前判，见 `effect_ceiling_for`"）；② 给 arbiter 增加按轮设置档位的入口并让 runtime 用它，
  然后把 runtime 里那份重复判据删掉。
- **确定性**：`已复核`（grep 命中点逐个看过；两个宿主的构造点、`set_capabilities` 的唯一调用方均已读）

### [low] `ExpressionPolicy::daily_limit` 的字段文档说"主动开口的上限"，实现把**答话**也计入并否决（新发现）
- **位置**：`crates/yunxi-core/src/executive/policy.rs:44`（字段文档）、`:63-67`（校验只拒 `Some(0)`，无上限）；
  实现 `crates/yunxi-core/src/executive/mod.rs:623-634`；记账侧 `:643-660`；
  容量 `:123`（`MAX_EXPRESSION_MARKS_PER_SCOPE = 64`）与 `:654-656`（满 64 就丢最旧）；
  宿主配置 `plugins/model/src/config/executive.rs:75-85`
- **原文**：
  ```rust
  // policy.rs:39-44 —— cooldown 明确"只压主动"，daily_limit 的文案是"主动开口的上限"
  /// 同一作用域里两次**主动**开口之间的最短间隔。
  pub cooldown: Duration,
  /// 24 小时之内主动开口的上限；`None` = 不限。
  pub daily_limit: Option<u32>,
  ```
  ```rust
  // mod.rs:614-634 —— cooldown 被 !addressed 挡住，daily_limit 没有这个门
  if !request.addressed && !urgent { … CooldownActive … }
  if let Some(limit) = policy.daily_limit {
      let used = state.expression_marks.get(scope).map_or(0, |marks| {
          marks.iter().filter(|mark| within_quota_window(**mark, now)).count()
      });
      if used >= limit as usize { return ExpressionVerdict::Veto(ExpressionVetoReason::DailyLimitReached); }
  }
  ```
- **因果链**：`record_expression` 在**每一条** `ActionSucceeded` 上记账（`runtime/mod.rs:3253-3258`，
  含回复），`evaluate_expression` 的配额分支又**不区分 `addressed`** ⇒ 宿主按字段文档
  "限制她主动开口的次数"配一个 `daily_limit`，实际效果是"她当天说满 N 句之后，**连别人问她话都不回了**"
  （`request.addressed == true` 也吃 `DailyLimitReached`；`mod.rs:929-934` 的用例把这个行为钉住了）。
  第二支：`MAX_EXPRESSION_MARKS_PER_SCOPE = 64` 且 `daily_limit` 没有上限校验 ⇒ 配 200 时有效上限是 64
  （方向 fail-closed，但配置被静默夹住，与 arbiter 那条 `MAX_RATE_LIMIT_WINDOW_ENTRIES` 同形）。
- **今天的影响**：0 —— 宿主配置里 `expression` **整个取默认值**（`plugins/model/src/config/executive.rs:79-84`
  明写"配置文件里还没有对应字段……要另开一轮"），而默认 `daily_limit = None`。这是"接配置那一轮"
  会踩到的口径分裂：字段文档与同一结构里 `cooldown` 的文档给出相反的模型。
- **为什么算问题**：同一结构里两个字段的文档一路之隔却互斥（一个说"只压主动"，另一个叫"主动开口的上限"
  却连答话一起压），而实现跟着谁走只能读代码才知道；`ExpressionPolicy::standard()` 的注释
  （`policy.rs:87`"不设日限是因为默认值不该悄悄限制她答话"）说明作者知道这件事，
  但**没有回到字段文档上改**——下一个配它的人不会去读 `standard()`。
- **建议修法**：把 `daily_limit` 的文档改成事实（"24 小时内**表达**（含答话）的上限"），
  或者把配额分支加上 `!request.addressed`、让答话只受"有没有落点"约束（需要产品口径，属于行为改动）；
  同时给 `daily_limit` 加上限校验或让 `MAX_EXPRESSION_MARKS_PER_SCOPE` 随配置走。
- **确定性**：`已复核`（记账侧的唯一调用点、判定侧的两个分支、两个上限均已读）

---

## 2. 旧 finding 复核表

| 旧 finding（一句话） | 来源文件 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| 多工具计划里每条派生预期都匹配不上聚合后的 `core.tool_batch` ⇒ 成功的工具被记"落空" | `review-…-09-17/parts/executive.md` high#1 | **已修**，但**修法有缺口**（忽略 `status`，翻成"失败也算命中"）→ 见本片 findings 第 1 条 | 匹配 `world_model/expectation.rs:146-164`；用例 `:374-419`；聚合 `runtime/mod.rs:5152-5216` |
| 派生工具预期一律登记在 `Global` ⇒ 全进程共用一个 8 条的桶 | 同上 medium | **仍在** → findings | `executive/mod.rs:305-307`、`:377-389`；调用方 `runtime/mod.rs:2694-2697` |
| `ExecutiveController` 内部直接读挂钟（5 处） | 同上 low | **仍在** → findings（行号位移 +2） | `mod.rs:430`、`:486`、`:523`、`:673`、`:690` |
| 同一个 impl 两种锁毒化策略（4 处 `.expect`） | 同上 low | **仍在** → findings（`arbiter.rs` 已统一，本文件没有） | `.expect` `mod.rs:341/615/624/644`；`into_inner` 15 处 |
| 幂等记忆在容量满时淘汰"已经成功"的条目 | `parts/arbiter.md` medium#1 | **仍在** → findings（行号未变、用例未变） | `arbiter.rs:1379-1391`；用例 `:2103-2142` |
| 授权位/限频/日限/冷却/陈旧世代全默认、宿主无配置入口 | 同上 medium#2 | **仍在** → findings（宿主接缝位移到 `adapter/channel.rs`） | `arbiter.rs:630-650`；`adapter/channel.rs:68-71`；`bridge.rs:1187-1190` |
| `allowed_conversations`/`allowed_people` 对 `Act` 不生效 | 同上 low | **仍在** → findings | `arbiter.rs:519-557` |
| `ActionDescriptor::new`/`for_scopes` 把 `may_carry_foreign_text` 设成 `false` | 同上 low | **仍在** → findings（与 `PersonStateRead` 合并） | `arbiter.rs:240`、`:255`（对照 `:102`、`:115-117`）；`plan.rs:208-213`、`:254-260` |
| `MAX_RATE_LIMIT_WINDOW_ENTRIES` 静默压 `max_actions`、`retry_at = now` | 同上 low | **仍在** → findings（行号未变） | `arbiter.rs:1360-1365` |
| 注释仍引用不存在的 `ActionClass::Commitment` | 同上 low | **仍在**（不再单开条：纯文案，`ActionClass` 只有 `Expression`/`Act`/`Silence`） | `arbiter.rs:1228` |
| Executive 快照往返丢掉逐条作用域归属 ⇒ 恢复后一律 `Global` | `parts/executive.md` P2 high#3 | **仍在**（本片未单开条：与本片第 2 条同源、同修点；恢复侧仍然无 per-item scope 字段） | `mod.rs:716-735`（关键 `:718-728`）；根因 `snapshot.rs:13-19` |
| Executive 恢复被"配置下调"整份拒绝 ⇒ 版本回落 | 同上 P2 high#2 | **形态仍在、无必然可达输入**（同昨日判定） | `mod.rs:689`（`snapshot.validate()?`）、`:737`（`version.max(1)`）；宿主 `bridge.rs:1155-1160` |
| 快照截断方向相反 | 同上 未决线索 1 | **升级为本片 findings 第 2 条**（补齐了"宿主持久化+回读"的证据） | `mod.rs:250-255` vs `:704-712` |
| `pending_expectation_count_for` 与 `…_ids_for` 对"无索引"条目给出相反答案 | 同上 未决线索 4 | **仍在**（不可达，同昨日判定） | `mod.rs:315-328`（`is_none_or`）vs `:336-355`（`is_some_and`） |
| `relation_read`/`affect_read` 的 `#[serde(default)]` 默认仍是 `Ok` | `parts/planner.md` low#1 | **仍在** → 并入 findings（与 `may_carry_foreign_text` 合并） | `plan.rs:208-213`、`:254-260` |
| `PlannerInput.expression` 的"硬保证"与实现相反 | 同上 low#2 | **仍在**（未单开条：纯文档口径、线上无损，消费者只有 `runtime/mod.rs:4842` 的标签） | `plan.rs:291-302` |
| `MAX_PLAN_GOAL_CHARS` 不是接受上限（静默截断） | 同上 low#3 | **仍在** → findings | `plan.rs:843`、`:848-853`、`:868-886`、`:1059-1061` |
| 6 个"有界"字段在 `validate` 里没有上限 | 同上 low#4 | **仍在** → findings（行号从旧 `planner.rs` 换到 `executive/plan.rs`） | `plan.rs:547-598` vs `:250/261/315/329/335/341` |
| 情绪三条通道是 20+ 个无名内联字面量、参数不集中 | 同上 low#5 | **仍在**（未单开条：属简报 §2.6 的参数集中，纯重构；数值未变） | `plan.rs:87-111`（结构信号）、`:91-101`（长度/附件负载） |
| `RelationConfidence` 的"底子打折"在生产 SQL 路径上从未生效 | 同上 medium | **core 侧仍在、宿主侧未落地**（不在本片文件内，只做复核） | core 打折 `plan.rs:19-20` re-export → `state/relation.rs`；宿主 `plugins/model/src/yunxi/relation_store.rs` |
| core 硬编码 `#` 命令前缀 / `HardPriority` 的 `Ord` / 注意力预算零调用 / 按作用域擦除漏 TTL / `max_revisions` 硬夹 | 各片旧账 | **已修或随机制删除**（见 §3） | — |

---

## 3. 已修复确认

1. **多工具计划派生预期匹配不上批次事件**（昨日 executive high#1）：`ExpectedEventPattern::ToolCompleted`
   的匹配现在走 `tool_batch_covers`（`world_model/expectation.rs:103-108`、`:146-164`），会解开
   `{"results":[{"operation":…}]}` 载荷按成员判定；`TOOL_BATCH_OPERATION` 从 core 导出
   （`executive/mod.rs:89`），生产者改用该常量（`runtime/mod.rs:5204`）。**本片对这一条的结论是：
   主缺口已修，"成功被记落空"不再发生**；剩下的缺口是逐条 `status` 未参与判定（见 findings 第 1 条）。
2. **`ExecutionTimer` 的 fail-closed 默认**：`Undeclared` 是 `#[default]`（`arbiter.rs:596-603`）、
   `ActionArbiterConfig::default` 也是它（`:640`）；要预算而宿主没声明时在**任何 `await` 之前**返回
   `ExecutionTimerUnavailable`（`:1509-1516`）。旧 P1 medium（"按宿主有没有 Tokio reactor 决定超时"）
   的三种形态里只留了正确的那一种，用例还写明了变异验证方式（`:2454-2502`）。
3. **`ActionClass::Commitment` 之外的旧引用、`HardPriority`、注意力预算、冲突线**：全仓 grep 0 命中；
   `policy.rs:1-14` 记录了删除理由。
4. **`WithdrawExpectations` 有生产调用方**：`mod.rs:559-588`；调用方 `runtime/mod.rs:3598`。
5. **driver 的 `run_bounded(Some(0))` / `Deferred` 无重试裁决 / 1e6 回合上限**：不在本片文件内，
   留给 runtime 片；本片不重复。

---

## 4. 已确认不是问题（有价值的否定结论）

1. **`record_expression` 的写入作用域与 `evaluate_expression` 的读取作用域是同一个。**（本片最想找的
   "账本写在一处、读在另一处"这一类，逐条核过：）
   回复路径：入站判定用 `ExecutiveScope::for_event(消息事件)`（`runtime/mod.rs:1907`、`:1914-1918`），
   记账用 `for_event(ActionSucceeded 事件)`（`:3253-3258`），而 `ActionSucceeded` 事件的作用域来自动作
   （`action_result_event` 的 `match tool.scope/action.scope()`，`:4905-4910`）——回复动作的 scope 就是
   那段会话 ⇒ 两侧都是 `Conversation{c}`。主动路径：`for_event(tick 事件)`（`:2022-2023`），而
   `AutonomousConversationTickEvent` 的作用域被 `perception/event.rs:1452-1471` 强制为
   "续聊 → Conversation、主动找人 → Person，且 `person_id` 必须与作用域同一个人" ⇒ 与主动动作
   （`SpeakTarget::Person(p)` → `ActionScope::Person(p)`）一致。**没有发现作用域错配。**
2. **同一个 `idempotency_key` 的并发提交不存在竞态。** `admit_at` 是同步函数，重复检查（`arbiter.rs:1299-1305`）
   与插入（`:1393-1400`）在同一把 `Mutex` 临界区里，中间没有 `await`；`dispatch_at_with_timeout` 里
   唯一的 `await`（投递解析，`:1538`/`:1553`）在 `admit_at` **之前**，且 `admit_at` 会重新跑一遍
   `validate_at`（`:1287`），所以那条 `await` 期间变陈旧也在受理时被拦。第二条同键调用稳定拿到
   `Duplicate { original_action_id }`，`terminal_outcome`（`:1444-1454`）能让调用方区分"原来那次成功/失败/未知"。
3. **`is_must_execute` 有真实读者**（不是死方法）：宿主 `plugins/model/src/model/interrupt.rs:383`
   （`filter(|pending| !pending.source.is_must_execute())`，决定哪条待发出站可被后来的入站顶替）与
   `:1854`；`outgoing.rs:24-28` 的三个变体在生产里都有构造点（`Reminder`/`System` 在
   `plugins/model/src/reminders.rs:353/477`，`Reply`/`Proactive` 在 `core_model.rs:6488/6515`）。
4. **`ExpectationStore` / `DecisionRecordPersistence` 两个窄端口"只有测试在调"是有意的备选接缝**：
   `persistence.rs:110-111` 明写 "Hosts may instead implement the narrower Plan/Expectation ports"，
   宿主 `PostgresExecutiveStore` 三个都实现（`executive_store.rs:1003/1162/1298`），
   生产路径只用 `ExecutiveStore`（load/save/erase），另两个的调用点全在 `mod tests`（`:1949-2320`）。
   属"留着的第二条接缝"，不是无读者的机制，故不报。
5. **限频/冷却/日限的时间源是传入的 `now`**（`arbiter.rs:1306-1377` 全程用 `now`）；`dispatch`/
   `dispatch_with_timeout` 两个便利入口读 `Utc::now()`（`:1457-1459`、`:1474-1482`），但同文件提供了
   确定性对应物 `dispatch_at`/`admit_at`/`validate_at`，与 runtime 侧惯例一致，不构成 §2.7 意义上的缺陷。
6. **`admit_at` 拒绝时不留下任何半预约**：重复/冷却/限频/日限/幂等满五条拒绝分支都在任何状态写入
   （`:1401-1407`）之前返回；唯一的提前写入是冷却表的过期回收（`:1322-1324`），那是清理不是预约。
7. **`ArbiterState` 的三个表都有界且不会互相顶替**：`admitted_keys ≤ 4096`、`rate_events ≤ max_actions(≤4096)`、
   `last_by_scope ≤ 4096` 且满时先回收过期条目（`:1319-1329`，有对应用例 `:2077-2100`）；
   `admitted_key_order` 与 `admitted_keys` 在插入/淘汰/释放三处同步维护（`:1388`、`:1400`、`:1437-1441`），
   不会只增不减。
8. **`EXPECTATIONS` 的四个终态都有生产结算路径**（`mod.rs:406-466`、`:475-506`、`:521-547`、`:559-588`），
   且结算与 `retain(Pending)` 在同一趟完成，终态不占配额；`withdraw_expectations` 专门区分"从没试过"
   （`Cancelled` → `CalibrationOutcome::None`，`calibration.rs:150`）。
9. **`clear_for_scope_data_erasure` 的三个容器都擦了**：预期、决策记录、限流标记
   （`mod.rs:763-821`，含 `expression_marks` 与 `expression_order`），`Global` 走整份擦除（`:764-767`）。
10. **本片平台无关性干净**：对 `executive/` 十个文件跑
    `grep -inE "qq|onebot|napcat|kovi|sticker|voice|call\."`，生产区命中只有散文注释——
    `arbiter.rs:317-319`（讲为什么"呼出"用工具声明而不是能力变体）、`arbiter.rs:547-551`
    （讲"人作用域必须由本人发起"这条规则以前只在 QQ 适配器里）、`plan.rs:239`、`plan.rs:660`、`plan.rs:664-665`；
    其余是子串假命中（`plan.rs:158` 的 "after a call"、`:617` 的 "place calls"、`arbiter.rs:1631` 的
    `port_call.await`）。测试区有 `plan.rs:1268` 与 `:1399` 的 `"qq.call.ended"` 夹具串，非生产代码。
11. **`effect_ceiling` 的读语义（读永不被挡）是有意的且有用例钉住**：`EffectScope::within`（`arbiter.rs:204-222`）
    与 `reading_tools_are_never_refused_by_a_ceiling`（`:2659-2716`）。
12. **`planner.plan()` 的两次校验不会互相打架**：`Planner::plan` 先 `input.validate(max_trace_depth)`
    再 `output.validate()`（`plan.rs:1129-1140`），`max_trace_depth` 由 runtime 传入
    （`runtime/mod.rs:1124`，`config.max_trace_depth` 默认 8），不是 `Planner::new` 的 `u8::MAX` 裸奔。

---

## 5. 未决线索（未升级为 finding）

1. **重启后整张幂等表消失 ⇒ 重投即二次投递**：`ArbiterState` 全在内存（`arbiter.rs:1122-1126`），
   宿主重启（或 `CoreHost::set_capabilities` 重建 arbiter，`adapter/channel.rs:131-138`）之后
   任何旧键都不再被认作重复。要升级需要"宿主会用**同一个** `message:{id}:intent:{i}` 键重投一条
   已经派发过的动作"的证据（`runtime/invariants.rs:41-66` 只保证键稳定，不保证重投）；
   `plugins/model` 侧有自己的投递台账，跨重启是否重投由它决定 —— 本片无权判定。
2. **恢复侧把 `expectation_scopes` 一律写成 `Global`**（`mod.rs:718-728`）之后，一个原本属于
   会话 A 的预期可以被会话 B 的事件兑现（`admits` 对 `Global` 恒真，`persistence.rs:60`）。
   当前唯一能把这类预期写回磁盘的路径是宿主的 `snapshot()/restore_snapshot`，而它一次只带 ≤8 条；
   要定级需要"重启后另一个会话先来一条同类事件"的复现，本片只记证据。
3. **`ExpectedEventPattern::Custom` 用 `format!("{:?}", event.kind().event_type())` 比对**
   （`world_model/expectation.rs:119-121`，现在多了 `eq_ignore_ascii_case`）：比的是 Rust `Debug` 名，
   而仓内唯一构造用的是 wire 拼写（`executive/mod.rs:1183` 的 `"idle_tick"`）——两者不相等。
   `Custom`/`MessageContains`/`ToolFailed`/`ActionSucceeded` 四种模式在生产里仍**零生产者**
   （只有测试与宿主测试夹具），所以当前不可达；要升级只需一个真实生产构造点。
4. **`plan.rs:297-302` 的"硬保证"措辞**（`expression` 缺席 ⇔ 模型不会被调用）在本片判定为文档问题
   （线上无损，消费者只有一个标签），但它是 core 对外契约里唯一写着"硬保证"的字段；
   第二个宿主照文档实现会让提醒到期、工具跟进、自主开口三条链路整条静默。建议父 agent 与
   `expression` 的属主决议一次口径，本片不重复开条。
