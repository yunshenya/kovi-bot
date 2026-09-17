# 分片：runtime-1

**覆盖**：`crates/yunxi-core/src/runtime.rs` 生产代码 **1–2909**（`#[cfg(test)] mod tests` 现起于
**5808**，故 1–2909 全为生产代码，逐行读完）。逐段：

| 行段 | 内容 |
|---|---|
| 1–150 | 模块文档头、常量表（队列/预算/擦除/期望/节拍上限）、`action_dispatch_timeout_for_elapsed` |
| 151–300 | `SelfEfficacyEvidence`、`RuntimeConfig`、`TaskBudget`、`RuntimeConfigError`、`RuntimeHandle` 前半 |
| 300–560 | `submit` / `begin|end_data_erasure` / 会话级擦除 / `decide_initiative`、`bounded_conversation_ids`、`RuntimeCommand`、`DataErasureError`、`Admission`、`SubmitError` |
| 560–940 | `RuntimeObservation` / `ProcessingOutcome` / `PlannedProcessingOutcome` / `Waited`、`CognitiveRuntime` 结构体字段、`InstalledCalibrationSource` / `InstalledMindProvider` / `DataErasureState`（含 `erasure_scopes`） |
| 940–1300 | `new` / `new_with_services` / `with_planner` / `with_executive` / `install_calibration_source` / `restore_calibration` / `install_services` / mind provider 与 influence mode |
| 1300–1860 | `record_expectation_results`、`note_prediction_error`、`note_prediction_calibration`、`observe_tool_outcome`、`remember_expectation_subject`、`record_task_thoughts`、`activity_state` / `next_tick_at` / `tick_log`、`run_due_ticks` 与四拍 |
| 1860–2440 | `think_offline`、`unfinished_open_loops`、`flush_prediction_affect`、`appraise_expression`、`encoding_evidence`、`note_expression_wait`、`absorb_memory_trace`、`attention_with_unfinished_business`、表达判定三层链 |
| 2440–2909 | `push_expectation_note` / `expectation_notes_for`、`register_expectation*`、`note_task_self_efficacy`、`register_plan_expectations`、`withdraw_plan_expectations`、`tool_action_budget`、`claim_task_round`、`effective_tool_actions_used`、`enqueue_tool_follow_up`、`release_tool_budget_root_if_terminal`、`touch_tool_budget_root` 开头 |

**基线**：d130798（工作区干净；`docs/review-yunxi-core-2026-09-17/` 为本次评审新增，未改动 `crates/`）

**越界取证说明**：为把因果链走通，只读看了片外若干行（`event.rs`、`cognitive_tick.rs`、
`executive/`、`plugins/model/`）。凡片外结论都在条目里写明出处，并标注归属哪一片。

---

## 1. findings

### [medium] 节拍的时间预算读的是一个恒为 0 的字段，`stop_for_budget("time")` 生产不可达；`TickReport` 的 `elapsed` 也恒为 0（新发现）
- **位置**：`crates/yunxi-core/src/runtime.rs:1646`、`:1664-1669`（判据 `crates/yunxi-core/src/cognitive_tick.rs:449-459`、`:466-469`、`:476-480`）
- **证据**（原文引用）：
  ```rust
  // runtime.rs:1646
  let mut report = crate::TickReport::new(kind, activity, now);
  // runtime.rs:1664-1669
  if budget.expired(report.spend().elapsed) {
      report.stop_for_budget("time");
  }
  self.ticks.mark_ran(kind, now);
  report.charge(spend);
  report.finish(now);
  ```
  ```rust
  // cognitive_tick.rs:451-455 —— started_at 就是调用方给的那个 now，spend 是 default（elapsed=0）
          Self {
              kind,
              activity,
              started_at: now,
              finished_at: now,
  ```
  ```rust
  // cognitive_tick.rs:466-469
  pub fn finish(&mut self, now: DateTime<Utc>) {
      self.finished_at = now;
      self.spend.elapsed = now.signed_duration_since(self.started_at);
  }
  // cognitive_tick.rs:476-480 —— charge 只并 memories/thoughts/tool_calls，不碰 elapsed
  pub fn charge(&mut self, spend: TickSpend) {
      self.spend.memories = self.spend.memories.saturating_add(spend.memories);
      self.spend.thoughts = self.spend.thoughts.saturating_add(spend.thoughts);
      self.spend.tool_calls = self.spend.tool_calls.saturating_add(spend.tool_calls);
  }
  ```
- **触发条件**：任何一次 `run_due_ticks`（`wait_for_work` 每次叫醒她、`process_next` 收到 `IdleTick`/`MaintenanceTick` 都会走）。不需要任何异常输入。
- **后果**：`report.spend().elapsed` 在 `:1664` 处必然是 `Duration::ZERO`（`charge` 不写 elapsed，`finish` 又在检查之后），所以 `budget.expired(...)` 对四档预算（2s/10s/30s/15s）恒为 false —— `stop_for_budget("time")` 在**生产路径上永远不执行**，`:1632-1634` 文档承诺的"时间 / 调用 / 记忆 / 念头四类硬上限"里时间那一类实际不存在。同一根因还让 `finish(now)` 之后的 `elapsed` 恒为 0（`started_at` 与 `finish` 收到的是同一个逻辑 `now`），于是 `TickReport::describe()` 的 `elapsed={}ms`（`cognitive_tick.rs:514-531`）永远打 0ms——宿主正把这一行写进日志（`plugins/model/src/yunxi/bridge.rs:3635` `kovi::log::debug!("Yunxi cognitive tick: {}", report.describe())`），诊断面因此长期显示"她每一拍花了 0 毫秒"。
- **建议修法**：core 内部不许读系统时钟这条契约不排斥 `std::time::Instant`（同一文件 `:3570` 已经这么用了），所以用 `Instant` 记这一拍的真实起点、在 `finish` 里写进 `spend.elapsed`，再在 `charge` 之后做 `budget.expired` 判定；或者如实删掉 `TickBudget.time` 与 `stop_for_budget("time")` 这条从不成立的判据。
- **确定性**：`已复核`（读三处定义 + 唯一调用点即走通；类型是 `Copy`，`report.spend()` 返回副本，不存在别名写入）

### [medium] `expectation_subject_order` 只增不减：表本身的上限（512）几乎永不触达，队列随注册次数无界增长（新发现）
- **位置**：`crates/yunxi-core/src/runtime.rs:1534-1553`（关键 `:1541-1552`）、删除点 `:1323`、上限 `:84`
- **证据**（原文引用）：
  ```rust
  // runtime.rs:1541-1543、:1550-1552
  if !self.expectation_subjects.contains_key(&id) {
      // 淘汰按**表里的活条目**数，而不是队列长度：已经结算掉的 id 会留在
      // 队列里当墓碑，按队列长度淘汰会把还活着的条目挤掉，而表其实没满。
      while self.expectation_subjects.len() >= MAX_EXPECTATION_SUBJECTS {
          let Some(expired) = self.expectation_subject_order.pop_front() else {
              break;
          };
          self.expectation_subjects.remove(&expired);
      }
      self.expectation_subject_order.push_back(id);
  }
  self.expectation_subjects.insert(id, person_id);
  ```
  ```rust
  // runtime.rs:1323 —— 结算时只删表、不删队列
  self.expectation_subjects.remove(&resolved.expectation.id);
  ```
- **触发条件**：任意一条带"关于谁"的预期被登记（`register_expectation` / `register_conversation_expectation` / `register_plan_expectations` 都经 `remember_expectation_subject`），随后它被结算（`record_expectation_results`，即正常的如期/落空/过期/撤回，全部走 `:1323`）。也就是说：**每一轮带工具调用或声明预期的对话回合各贡献一条**。
- **后果**：`expectation_subject_order` 的唯一排空者是 `:1544` 那个 `while`，而它只在**活表**达到 `MAX_EXPECTATION_SUBJECTS = 512` 时才跑。活表装不满：Executive 的待结算预期有全局配额 `MAX_EXPECTATIONS = 64`（`crates/yunxi-core/src/executive/expectation.rs:19`，判定在 `executive/mod.rs:363` `if state.expectations.len() >= expectation::MAX_EXPECTATIONS`），所以活表长期只有几十格，`:1544` 的循环实际上不可达。于是队列按"历史注册总数"单调增长，每条 `ExpectationId` 是一个 `uuid::Uuid`（`executive/mod.rs:70` `executive_id!(ExpectationId)`，内部 `Uuid`）+ `VecDeque` 槽位，约 16–24 B。按每天 1e4 条入站事件、每轮至少一次登记估，约 200 KB/天、几十 MB/年，**随进程寿命无界**（不落库、不影响功能，但把 `:84` 注释里那句"有界"作废了）。这与 `:2851-2856` 注释里记的"2026-09-15 评审"修掉的工具预算孤儿泄漏是同一类缺陷，只是换了一本账。
- **建议修法**：在 `:1323` 处同步 `expectation_subject_order.retain(|known| *known != id)`，或把队列也改成"按活条目淘汰"（例如只在 `insert` 返回 `None` 时入队、并在表里记录位置）；至少补一条"注册并结算 N 条后队列长度不增长"的测试。
- **确定性**：`已复核`（`grep expectation_subject_order|expectation_subjects` 只有 `:742`/`:1000`/`:1323`/`:1541-1552` 五个写入/删除点，无第三处排空；配额 64 < 512 已在 executive 侧确认）

### [medium] 数据擦除不清 `expectation_notes`：被删者原话派生的文本继续进提示词 —— 重报，已验证
- **位置**：`crates/yunxi-core/src/runtime.rs:2422-2445`、`:2449-2455`（读路径 `:3948`）；擦除入口 `:809-857`（复核点）
- **证据**（原文引用）：
  ```rust
  // runtime.rs:2427-2431 —— 唯一的写入点
  let notes = self.expectation_notes.entry(scope.clone()).or_default();
  if notes.len() >= MAX_EXPECTATION_NOTES_PER_SCOPE {
      notes.pop_front();
  }
  notes.push_back(observation);
  ```
  ```rust
  // runtime.rs:848-855 —— `begin` 清了预测误差与工作状态，没有一行碰 expectation_notes
  predictions.forget_scopes(&erasure_scopes(
      Some(person_id),
      conversation_ids.iter().copied(),
  ));
  self.blocked_conversations
      .extend(conversation_ids.iter().copied());
  self.conversations_by_person
      .insert(person_id, conversation_ids);
  ```
  ```rust
  // runtime.rs:3948 —— note 的去处就是规划输入（进而进提示词）
  .with_expectation_notes(self.expectation_notes_for(&event_for_notes))
  ```
- **触发条件**：某人（或某会话）发起数据擦除时，`expectation_notes` 里还留着该作用域下的条目。note 的来源是 `describe_expectation(&resolved.expectation.expected_event)`（`:1329`），对 `ExpectedEventPattern::MessageContains("<正文>")` 这类模式就是**被删者的原话**。
- **后果**：擦除 ack 之后，同一个会话下一轮装 `PlannerInput` 时（`:3948`）仍会把这些文本带进提示词并发给外部模型——与擦除回执所说的"已删除"不符。上一轮（full-tree H1 / P2 medium）已定性为 medium 并给了修法，本轮回到 HEAD 复核：**行为与行号形态都在，只是行号第三次平移**。
- **建议修法**：在 `DataErasureState::begin` / `begin_conversations` 里按同一套 `erasure_scopes(...)` 同时删 `expectation_notes` 与 `expectation_note_order`（顺带清 `expectation_subjects` 里属于该人的条目——它同样是"关于谁"的进程内路由信息）。
- **确定性**：`已复核`（写入点、读路径、擦除入口三处都读了；`:809-857` 与 `:869-900` 全函数无 `expectation_notes`）

### [low] `settle_memory_traces` 的文档承诺"每拍最多 `budget.memories` 条"，实现既不收 budget 也不用 `RECALL_LIMIT` 以外的闸门（新发现）
- **位置**：`crates/yunxi-core/src/runtime.rs:1819-1822`（文档）、`:1823-1846`（实现）；对照 `crates/yunxi-core/src/cognitive_tick.rs:246-253`
- **证据**（原文引用）：
  ```rust
  // runtime.rs:1819-1823
  /// 把按时间沉下去的激活度写回痕迹（每拍最多 `budget.memories` 条）。
  async fn settle_memory_traces(&mut self, now: DateTime<Utc>) -> usize {
  ```
  ```rust
  // runtime.rs:1830-1836 —— 固定按 RECALL_LIMIT(=32) 读，没有任何 budget 入参
  let Ok(traces) = services
      .memory_traces
      .list(&[scope], now - chrono::Duration::days(3650), RECALL_LIMIT)
      .await
  // （后续为 `else { return 0; };`，与预算无关）
  ```
  ```rust
  // cognitive_tick.rs:246-249 —— Maintenance 这一档的 memories 是 8
  TickKind::Maintenance => Self {
      time: Duration::seconds(15),
      tool_calls: 0,
      memories: 8,
  ```
- **触发条件**：每一次 Maintenance 拍（默认 12 小时一次）跑到 `tick_maintenance` 的 ②（`:1798` `let settled = self.settle_memory_traces(now).await;`）。
- **后果**：文档与行为不符：该函数最多读 32 条、最多写 32 次 `upsert`，与 `TickBudget::memories = 8` 无关；`tick_maintenance` 也根本没接收 `budget`（`:1773` 的签名只有 `now`），所以"维护拍的记忆读取受预算管着"这句话在任何一档上都不成立。实际影响只是"每 12 小时多写几条痕迹"，但注释会让下一个读者以为这里有闸门。
- **建议修法**：把 `budget` 传进 `tick_maintenance`/`settle_memory_traces` 并真的按 `budget.memories` 截断，或把文档改成"按 `RECALL_LIMIT` 截断，不受节拍预算约束"。
- **确定性**：`已复核`

### [low] `restore_calibration` 在加载**失败之前**就置位"已装过"：一次瞬时故障之后重试只会拿到 `Ok(0)`（新发现）
- **位置**：`crates/yunxi-core/src/runtime.rs:1193-1205`（关键 `:1194-1201`）
- **证据**（原文引用）：
  ```rust
  pub async fn restore_calibration(&mut self) -> Result<usize, crate::CalibrationStoreError> {
      if self.calibration_restored {
          return Ok(0);
      }
      self.calibration_restored = true;
      let Some(services) = self.services.clone() else {
          return Ok(0);
      };
      let records = services.calibration.load().await?;
  ```
- **触发条件**：`services.calibration.load()` 首次返回 `Err`（DB 抖动 / 连接池超时），之后任何一次重试。
- **后果**：`?` 把错误抛出去的同时闸门已经关上，第二次调用走 `:1194-1196` 返回 `Ok(0)`——与"已经装好、库里没有新东西"**完全不可区分**。宿主若把 `Ok(0)` 当成功（文档 `:1191-1192` 明写"宿主可能在自己的启动序列里也调一遍"），就会以为账本已加载，而实际上这个进程再也装不回来：每个工具的置信度整段生命周期停在初始值。仓内今天的调用点只调一次（`crates/yunxi-core/src/driver.rs:367-371` 的 `restore_durable_state`，失败只记 `note_startup_failure`），所以**在现有宿主上表现为"这次启动不装"而不是"永远不装"**——但这是公开 API 的语义缺陷，且现成测试（`runtime.rs:14679` 断言第二次返回 0）只钉了成功路径。
- **建议修法**：把 `self.calibration_restored = true;` 移到 `load()` 成功之后（失败时保持 false，允许重试）；`Ok(0)` 与"加载失败"本就该由 `Result` 区分。
- **确定性**：`已复核`

### [low] `install_services` 会静默重建 planner 并把 mind provider 的三个配置重置成默认；`set_mind_snapshot_limits` 在没有 provider 时返回 `Ok(())` 丢弃配置（新发现）
- **位置**：`crates/yunxi-core/src/runtime.rs:1232-1241`、`:1251-1258`、`:1276-1285`
- **证据**（原文引用）：
  ```rust
  pub fn install_services(&mut self, services: CoreServices) {
      let mind_snapshot_provider = services.mind_snapshot_provider.clone();
      let planner =
          Planner::new(services.model.clone()).with_max_trace_depth(self.max_trace_depth);
      self.planner = Some(planner);
      self.services = Some(Arc::new(services));
      if let Some(provider) = mind_snapshot_provider {
          self.install_mind_snapshot_provider(provider);
      }
  }
  ```
  ```rust
  // runtime.rs:1251-1257 —— 安装器把三样都写死成默认
  pub fn install_mind_snapshot_provider(&mut self, provider: Arc<dyn MindSnapshotProvider>) {
      self.mind = Some(InstalledMindProvider {
          provider,
          limits: MindSnapshotLimits::default(),
          influence_mode: MindInfluenceMode::Shadow,
          timeout: DEFAULT_MIND_SNAPSHOT_TIMEOUT,
  ```
  ```rust
  // runtime.rs:1280-1284 —— provider 缺席时 Result 报成功，配置被丢弃
  limits.validate()?;
  if let Some(mind) = self.mind.as_mut() {
      mind.limits = limits;
  }
  Ok(())
  ```
- **触发条件**：任何"先配置、后安装服务"的装配顺序，例如 `with_mind_influence_mode(Active)`
  （或 `set_mind_snapshot_limits`/`set_mind_snapshot_timeout`）之后才调 `install_services`：
  `install_services` → `install_mind_snapshot_provider` 把 `influence_mode` 退回 `Shadow`、limits 退回默认、timeout 退回 75 ms，**无日志无错误**。同理，先 `with_planner(自定义)` 再 `install_services` 会用 `Planner::new(model)` 顶掉它。反向顺序（先安装再设置）是对的：`set_*` 只在 `Some(mind)` 上生效，而 provider 缺席时它**静默成功**，所以调用方拿不到"设置被丢了"的任何信号。
- **后果**：Mind 影响模式静默退回 shadow（"她按自模型调整措辞"这条能力实际不生效），诊断面看到的是配置值与生效值不一致。**仓内两个宿主目前都躲过了**：`plugins/model/src/yunxi/bridge.rs:1165-1172` 先 `install_mind_snapshot_provider` 再 `set_mind_influence_mode`/`set_mind_snapshot_limits`/`set_mind_snapshot_timeout`，`apps/yunxi-cli/src/lib.rs:622` 只调 `install_services` 且从不设影响模式——所以这是**对第三个宿主的装配陷阱**，不是今天的现场故障。
- **建议修法**：`install_services` 只在 `self.planner.is_none()`（或根本没有 planner）时建 planner，安装 mind provider 时保留已有 `limits/influence_mode/timeout`（只填 `None` 的部分）；`set_mind_snapshot_limits` 在 provider 缺席时返回一个 typed error（或 `bool`）而不是 `Ok(())`。
- **确定性**：`已复核`（三个函数的读/写都在本片内；两处宿主调用顺序已逐行看过）

---

## 2. 旧 finding 复核表（与本片相关）

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| full-tree H1 / P2 medium | 数据擦除不清 `expectation_notes`，被删者原话继续进提示词 | **仍在**（已写进 findings，`重报，已验证`） | `runtime.rs:2422-2445`、`:2449-2455`、`:3948`；擦除入口 `:809-857` |
| P2 low | `executive.plan.max_revisions` 允许 1..=16，实现被 `MAX_PLAN_REVISIONS = 3` 硬夹 | **已修**：整条 plan 投影连同配置段一起删除（`43898a0` "删掉 PlanStore 端口与 plan.rs"）。`crates/yunxi-core/src/executive/plan.rs` 已不存在，全仓无 `MAX_PLAN_REVISIONS`；只剩 `plugins/model/src/config/mod.rs:1122-1149` 一条**兼容性**测试 TOML（`[executive.plan] max_revisions = 3`，钉"旧键必须被容忍"）与 `yunxi/executive_store.rs:106` 的 `revision_count SMALLINT CHECK (… BETWEEN 0 AND 3)` 遗留列 | 无（模块已删） |
| P2 low | 注意力预算零生产调用；`CognitiveBudget::try_consume(0,false)` 把零成本请求判成拒绝 | **已修**：`executive/attention_budget.rs` 模块已删除（配置段 `[executive.attention_budget]` 同时进了"旧键容忍"测试） | 无（模块已删） |
| P2 high | 预期登记去重键与调用方判据不一致 → 一个计划只有第一条预期被登记 | **已修**：每个 Act 意图各持一个 `ActionId::new()`，每条声明预期也各给一个 | `runtime.rs:2649-2659`（工具）、`:2705-2729`（声明） |
| P2 medium | 每任务工具预算的配置值在预留阶段被硬编码上限 32 截断 | **仍在**（配置放行到 128，预留按 `MAX_TOOL_ACTIONS_PER_TRACE = 32` 判） | `runtime.rs:2953-2986`（关键 `:2963`、`:2968`、`:2975-2977`）。**位置在 2900 之后一行起，属 runtime-2 片的范围**，本片只作复核、不重复立条 |
| P2 medium | 到期线索结案失败丢 actions/feedback（`resolve_due_open_loop` 上的 `?`） | **仍在** | `runtime.rs:3853-3854`（片外，runtime-2） |
| P2 low | 派发结果分支体只剩注释（空 `if` + 说它还在的注释） | **形态已改**：注释被重写成"duplicate 必须留手"，但条件与空块仍在（条件本身不产生任何行为） | `runtime.rs:3663-3681`（片外，runtime-2） |
| P2 low | `run`（常驻循环）在 1e6 回合处静默返回 | 未复核（`driver.rs`，不属本片） | — |

**已修复确认（细节）**：`max_revisions` 那条最彻底的修法是"删掉没有生产端的抽象"（`43898a0`），
配置键、core 常量、`PlanStore` 端口一起消失，且**故意**在 `plugins/model/src/config/mod.rs:1110-1148`
留下一条测试钉住"线上 bot.conf.toml 里的 `[executive.plan]`/`[executive.conflict]`/
`[executive.attention_budget]`/`[executive.confidence]` 旧段必须照样加载成功"——即"配了不生效"
这一类问题在本片范围内**只剩工具预算那一条**（且它的配置项今天没有运维入口：
`plugins/model/src/yunxi/bridge.rs:1102-1108` 明写"The tool-action budget has no operator knob and
keeps Core's default"）。

---

## 3. 已确认不是问题（有价值的否定结论）

1. **`Admission` / `SubmitError` 每个变体都可达，core 内部没有静默丢弃。** `InvalidEvent` 来自
   `event.validate(self.max_trace_depth)`（`:295-297`）；`RuntimeClosed` 来自
   `send/try_send` 的闭合分支（`:304`、`:317-319`）；`DroppedAtCapacity` 只对
   `!priority.requires_backpressure()` 的事件成立，而该谓词是
   `matches!(self, Self::Critical | Self::High)`（`crates/yunxi-core/src/event.rs:43-45`），
   即 `Normal`/`Low` 才可能被丢，且**丢弃被如实回报**（`Ok(Admission::DroppedAtCapacity)`），
   宿主也确实在接（`plugins/model/src/yunxi/bridge.rs:2779-2781` 打 warn）。两处
   `unreachable!("submit only sends event commands")`（`:310`、`:326`）是正确的：`submit`
   只构造 `RuntimeCommand::Event`，其余变体只可能来自 `send` 被外部构造的场景，而 `sender`
   是私有的。
2. **擦除窗口内到达的事件不会泄漏进内存。** `wait_for_event` 对 `blocks()` 命中的事件
   **直接丢弃**（`:3146-3151`；`pending_tool_follow_ups` 那条同理 `:3113-3118` 并顺手归还
   工具预算），不会重新入队、不会留在 `probed_commands` 里过夜；`has_pending_event` 确实会把
   被屏障挡住的事件 park 进 `probed_commands`（`:3025-3052`，注释也这么写），但下一次
   `wait_for_event` 一定会先把它弹出来并按 `blocks()` 丢弃；驱动侧两个循环都把这一对成对调用
   （`driver.rs:299` 的 `while has_pending_event()` 体内就是 `step` → `wait_for_work`，
   `driver.rs:477` 的探测之后紧跟 `wait_for_work`），所以 park 进去的命令每轮都被排空、不会跨轮
   堆积（单次调用排空的量受通道容量 `event_queue_capacity ≤ 4096` 约束）。这与
   `begin_data_erasure` 文档里"later matching queued events will be discarded"（`:336-338`）
   一致。
3. **`DataErasureState` 的上限与计数自洽，end 不会漏解或误解。** `bounded_conversation_ids`
   先去重再判 `MAX_DATA_ERASURE_CONVERSATIONS`（`:480-497`）；`begin` 依次查
   "同一人重复"(AlreadyActive)、"人数满"、"任一会话已被别的擦除挡住"、"会话容量"（`:817-839`），
   所以 `blocked_conversations.len() + conversation_ids.len()` 这个上界算式成立；`end` 只解
   `conversations_by_person` 里属于本人的那一份（`:859-867`），`end_conversations` 只解
   `standalone_conversations` 里有的（`:902-911`）——被"人级擦除"占着的会话因此不会被会话级
   `end` 误放行，返回的 `resumed` 计数也与实际释放数一致。三件容量常量互相覆盖
   （256 人 × 256 会话 = 65536 > 4096），绑定约束是会话那一条，不会出现"人没满但会话溢出后
   计数漂移"。
4. **"擦除后 Core 把被删者的情绪写回库里"这条复活路径不成立**（我专门推过一遍并否掉，供下一轮
   省事）：`pending_prediction_affect`（`:736`）确实**不**被 `begin_data_erasure` 清理，而
   `flush_prediction_affect` 会对队列里每个人无条件 `services.affect.set(person_id, next)`
   （`:1982`），Fast 拍也没有擦除闸门——看起来像"擦除后复活"。但落库表
   `yunxi_affect_states` 的 DDL 是
   `person_id UUID PRIMARY KEY REFERENCES yunxi_persons(id) ON DELETE CASCADE`
   （`plugins/model/src/yunxi/affect_store.rs:25-26`），而人级擦除在**同一个事务**里删
   `yunxi_persons`（`plugins/model/src/yunxi/identity_store.rs:997`，`commit()` 在 `:1056`）；
   事务提交之后那条迟到 INSERT 必被外键拒掉，而调用点是 `let _ = services.affect.set(...)`
   （`:1982`）——错误被吞，但**行不会重建**。唯一真实的副作用是"擦除后 Core 会为已不存在的
   人算一次默认情绪再写失败"，无数据后果。（`relations.set` 那一路更早就断了：关系被删后
   `relations.get` 返回 `None` → `hydrate_relation(None)` → `PredictionMiss` 分支里的
   `let Some(relation) = self.relation` 不成立，`next_relation` 仍是 `None`，`:1985-1989` 不写。）
5. **`SelfEfficacyEvidence` 的计数不会溢出**：两个计数器都用 `saturating_add`（`:2542-2546`），
   `is_notable` 只比 `unfinished_tasks`（`:164-166`），宿主另有自己的阈值判定
   （`plugins/model/src/yunxi/mind_runtime.rs:3535-3538`）。
6. **`RuntimeConfig` 的可校验字段确实被校验了**：`event_queue_capacity`（0 与 >4096，`:943-950`）、
   `task_budget`（0 与两个上限，`:225-245`）、`ticks`（正数 + 四档有序 + idle<offline，
   `cognitive_tick.rs:140-163`）、`working_state`（经 `WorkingState::new(...)?`，`:955`）。
   `cognitive` 的 `expect`（`:984`）在生产上不可达：宿主在配置加载阶段就调
   `CognitiveParameters::validate`（`plugins/model/src/config/expression.rs:57-65`，接入
   `config/mod.rs:178+` 的 `ModelConfig::validate`），失败即拒绝启动；`CognitiveRuntime::new`
   的 `expect` 只是第二道断言。

---

## 4. 未决线索（未升级为 finding）

1. **`RuntimeConfig.max_trace_depth` 完全没有校验**（`:181` 声明、`:942-951` 的 `new` 不碰它、
   `RuntimeConfigError` 里没有对应变体）。`0..=255` 全部放行：`0` 会让一切 `depth > 0` 的派生
   事件（含工具结果回灌）在 `submit`/`process_event` 处被判非法。缺的证据是"有没有宿主真的会
   把它设成 0 或很大"——仓内两个宿主都不设（默认 8），所以无法定性为缺陷，只能记为公开 API
   的校验缺口。同族：`action_dispatch_timeout_for_elapsed`（`:139-144`）里的
   `.min(DEFAULT_PLAN_ACTION_DISPATCH_TIMEOUT)` 在 `saturating_sub` 之后是恒等操作，属纯冗余。
2. **`decide_initiative` 在没有 store 时的情绪兜底是"上一轮那个人的工作副本"**
   （`:1099` `affect: self.cognitive.affect()`；注释 `:1118-1121` 只否掉了有 store 时的读法）。
   要定性得先确认"第二个宿主是否会不装 `CoreServices` 就跑主动开口"——仓内宿主都装了 store，
   所以推不出实际后果。
3. **`has_pending_event` 会为了回答一个问题把整条通道排空进 `probed_commands`**
   （`:3040-3051`，只在 `Empty`/`Disconnected` 停）。它被"常驻驱动 + 有界脚手架"两条路用，
   排除"饿死"还需要看 `driver.rs` 的调用频率与通道容量配置——本片读不到那一段的时序证据。
4. **`TickSpend::charge_memories` 的失败语义**：`think_offline` 里
   `spend.charge_memories(budget, memories.len() as u32).ok()?`（`:1879`）失败时提前返回 `None`，
   而 `charge_memories` 只在成功时才累加（`cognitive_tick.rs:308-314`），所以不存在"扣了钱没
   干活"；但"这一拍记忆额度不足 → 直接不思考"这条策略是否是有意的（而不是"少读几条"），
   注释里没写，也没测试钉住。
