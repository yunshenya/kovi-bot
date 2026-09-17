# 分片：state

**覆盖**（生产代码逐行；测试段只做交叉核对，不逐行）：

| 文件 | 生产代码 | 测试段 |
|---|---|---|
| `crates/yunxi-core/src/cognitive_state.rs` | 1–1030 | 1031–1915 |
| `crates/yunxi-core/src/working_state.rs` | 1–713 | 714–1218 |
| `crates/yunxi-core/src/working_memory.rs` | 1–539 | 540–824 |
| `crates/yunxi-core/src/cognitive_tick.rs` | 1–551 | 552–737 |

跨片取证（只读，为把因果链走通）：`runtime.rs:1639-1673`（节拍循环）、`runtime.rs:1592-1605/3327/3477`（念头写入）、
`runtime.rs:385-412`（会话擦除入口）、`bridge.rs:3646-3659`（宿主对 `StateUpdate` 的唯一消费）、
`core_model.rs:1935/2381-2418/2541`（宿主读快照的唯一通道）、`planner.rs:1222/1263`、`thought.rs:302-323/596-643`。

**基线**：d130798

## 1. findings

### [medium] 节拍的时间预算恒不生效：`stop_for_budget("time")` 是一条死分支，`elapsed` 永远是 0 —— （新发现）
- **位置**：`crates/yunxi-core/src/cognitive_tick.rs:466-469`、`:476-480`（配套 `runtime.rs:1646`、`:1664`、`:1669`）
- **证据**（原文引用）：
  ```rust
  // cognitive_tick.rs:466-469 —— elapsed 的唯一写入者
  pub fn finish(&mut self, now: DateTime<Utc>) {
      self.finished_at = now;
      self.spend.elapsed = now.signed_duration_since(self.started_at);
  }
  ```
  ```rust
  // cognitive_tick.rs:476-480 —— charge 有意不碰 elapsed，所以没有第二个写入者
  pub fn charge(&mut self, spend: TickSpend) {
      self.spend.memories = self.spend.memories.saturating_add(spend.memories);
      self.spend.thoughts = self.spend.thoughts.saturating_add(spend.thoughts);
      self.spend.tool_calls = self.spend.tool_calls.saturating_add(spend.tool_calls);
  }
  ```
  ```rust
  // runtime.rs:1664-1669（报告由 :1646 的 `TickReport::new(kind, activity, now)` 建起）
  if budget.expired(report.spend().elapsed) {
      report.stop_for_budget("time");
  }
  self.ticks.mark_ran(kind, now);
  report.charge(spend);
  report.finish(now);
  ```
- **触发条件**：任何一拍的实际耗时超过 `TickBudget.time`（Fast 2s / Normal 10s / Reflection 30s / Maintenance 15s）。
  检查点 `:1664` 读的是 `report.spend().elapsed`，而此时它仍是 `TickReport::new` 里的 `TickSpend::default()` = 0
  （`finish` 在 `:1669` 才写，且用的是与 `started_at` 同一个 `now`）。`0 >= time` 恒假（`time` 由
  `TickTuning::validate` 保证 > 0，`cognitive_tick.rs:149-151`）。
- **后果**：`stopped_by_budget("time")` 永远不会出现；`TickReport::describe()`（`:519-529`）里 `elapsed` 恒为 `0ms`；
  模块文档第 18–19 行承诺的"时间、工具调用、读多少条记忆、想多少条念头"四类封顶里**时间这一类不存在**。
  `tick_reflection` 会落库（`flush_calibration`）并逐 owner 读 `open_loops.list`，这些 I/O 超时后照样跑完。
- **建议修法**：让 `finish` 早于判据——在 `run_due_ticks` 里读出真实完成时刻先 `report.finish(finished_at)`，
  再用 `budget.expired(report.spend().elapsed)` 判定；或让 tick 实现自己把流逝时间写进 `spend.elapsed`
  （并给 `TickReport::charge` 补上 elapsed 一项，否则它永远进不来）。**这需要宿主提供墙钟读数**，属产品决策。
- **确定性**：`已复核`（`:1664` 与 `:1669` 的先后、`charge` 不写 elapsed、`TickSpend::default()` 初值三处均已逐行确认）。

### [medium] LRU 淘汰掉的会话状态只有一条 debug 日志可观察，`evicted_conversation` 没有任何生产消费者 —— （新发现）
- **位置**：`crates/yunxi-core/src/working_state.rs:372-382`（淘汰）、`:285-291` + `:440-445`（上报），消费者在 `bridge.rs:3649-3658`
- **证据**（原文引用）：
  ```rust
  // working_state.rs:377-381（上面还有一层 `!self.conversations.contains_key(&conversation_id)` 守卫）
      && self.conversations.len() >= self.config.max_conversations
      && let Some(evicted) = self.conversation_order.pop_front()
  {
      self.conversations.remove(&evicted);
      evicted_conversation = Some(evicted);
  }
  ```
  ```rust
  // bridge.rs:3649-3658 —— 全仓唯一读 observation.state 的生产代码
  if let Some(observation) = report.observed.as_ref() {
      kovi::log::debug!(
          "Yunxi Core event observed: id={} type={:?} scope={:?} priority={:?} attention={:?} state={:?}",
          observation.event_id,
          observation.event_type,
          observation.scope,
          observation.priority,
          observation.attention,
          observation.state,
  ```
- **触发条件**：第 257 个不同会话的首条事件（`max_conversations` 取 `WorkingStateConfig::default()` = 256，
  宿主没有覆盖：`plugins/model/src/config/` 里没有 `working_state` 配置项，`runtime.rs:253` 用默认值）。
  被淘汰的是 `conversation_order` 的前端（最久没动的那个）。
- **后果**：那个会话的 `recent_events`（默认 32 条）、`current_topic`、`active_people`、`open_loops` 引用**整份丢掉**。
  宿主侧没有补偿路径：模型看到的"最近对话"块唯一来源就是这份快照
  （`core_model.rs:2401-2418` 直读 `conversation.recent_events`），`host_declared_history()` 也读同一条快照
  （`core_model.rs:1935`）。于是该会话下次说话时，历史块与"宿主声明过的事"块一起变空；此前挂上的
  `open_loops` 引用也再没人清（`resolve_open_loop_reference` 只会返回 `false`）。
  淘汰这件事本身**只出现在 `StateUpdate.evicted_conversation`**，而该字段的消费者就是上面那条 `debug!`：
  仓内其余引用只有它的写入点与一条测试断言（`:973`）。
- **建议修法**：二选一（产品决策）——(a) 把淘汰变成宿主能处理的信号（例如淘汰前把该会话仍挂着的
  open-loop 引用交回宿主，或允许宿主按需回灌历史）；(b) 承认不可恢复，并在 `evicted_conversation`
  的文档里写清"淘汰即丢，宿主收到后无法补"。
- **确定性**：`已复核`（淘汰条件、被淘汰对象、消费者全仓搜索三处均已确认）。

### [low] `PlannerWorkingMemory::thoughts` 是只写状态，且 `is_empty()` 不看它 —— （新发现）
- **位置**：`crates/yunxi-core/src/working_memory.rs:278-287`、`:335-337`、`:433-440`
- **证据**（原文引用）：
  ```rust
  // working_memory.rs:280-284
  /// 它进的是工作记忆，不是输出：模型能看到她在想什么，但"她在想"本身不是
  /// 一条要发出去的消息。与 `entries` 分开存，因为念头不是"这一趟任务做了什么"，
  /// 而是"她此刻的状态"——把它塞进步骤日志会让"她想过"和"她做过"混成一回事。
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  thoughts: Vec<crate::thought::Thought>,
  ```
  ```rust
  // working_memory.rs:334-337
  pub fn is_empty(&self) -> bool {
      self.entries.is_empty() && self.goal.is_none()
  }
  ```
- **触发条件**：任何一轮有念头、但没跑工具也没定目标的回合——`runtime.rs:3327`/`:3477` 会调
  `record_task_thoughts`，经 `cognitive_state.rs:498-503` 落进 `tasks[root].thoughts`。
- **后果**：这条路径在仓内**没有任何读取者**——`PlannerWorkingMemory::thoughts()` 的调用点只有
  `working_memory.rs:813/822` 与 `runtime.rs:15753/15759/15763`，全在测试里；宿主渲染念头读的是
  `PlannerInput.thoughts`（`planner.rs:1222`，由 `runtime.rs:4147` 单独装配），与工作记忆里这一份是两条路。
  另外 `is_empty()` 不计 `thoughts`，而 `planner.rs:1263` 用 `skip_serializing_if = "PlannerWorkingMemory::is_empty"`，
  所以"只有念头、没有步骤"的工作记忆连序列化都会整份跳过。注释里"模型能看到她在想什么"说的是另一个字段。
- **建议修法**：要么给它一个读者（诊断面/下一轮上下文），要么删掉 `thoughts` 字段与 `TaskUpdate::Thoughts`
  写入点；若确实要它跨线，`is_empty()` 必须把 `thoughts` 算进去。
- **确定性**：`已复核`（写点、读点全仓搜索、`is_empty` 语义三处均已确认）。

### [low] `next_sequence` 的 `#[serde(default)]` 会让"最新的一条"排到最前，并第一个被淘汰 —— （新发现）
- **位置**：`crates/yunxi-core/src/working_memory.rs:285-286`、`:459-466`
- **证据**（原文引用）：
  ```rust
  // working_memory.rs:285-286
  #[serde(default, skip_serializing_if = "is_zero")]
  next_sequence: u64,
  ```
  ```rust
  // working_memory.rs:459-463（淘汰在紧接着的 :464-466）
  fn push(&mut self, payload: WorkingEntryPayload) {
      let sequence = self.next_sequence;
      self.next_sequence = self.next_sequence.saturating_add(1);
      self.entries.push(WorkingEntry { sequence, payload });
      self.entries.sort_by_key(|entry| entry.sequence);
  ```
- **触发条件**：一份 `entries` 非空、但缺 `next_sequence` 的载荷（手写/宿主编排的 V1/V2 `PlannerInput`，
  或任何在 `d074199` 之前落下的形状）。此时 `next_sequence` 缺省成 0。
- **后果**：下一条 push 拿到 `sequence = 0`，是全场最小值 → `sort_by_key`（稳定排序，但键不同）把它排到**最前**，
  而不是按文档（`:448-458`"newest entries matter most"）排在最后；紧接着 `while len > 16 { remove(0) }` 淘汰的
  就是这条**最新**的记录。也就是说：最新的尝试先被展示、再第一个被丢掉，与 `MAX_WORKING_ENTRIES` 的设计意图相反。
  （仓内自带的序列化器不会漏写该字段：第一次 push 就把它置成 1，非空时必然带出。所以这只影响外来载荷。）
- **建议修法**：`push` 里取 `sequence = max(self.next_sequence, entries.last().map(|e| e.sequence + 1))`，
  或者干脆不持久化 `sequence`（`entries` 本身即有序），或对载荷做 `deny_unknown_fields` + 一致性校验。
- **确定性**：`已复核`（`sort_by_key` 是稳定排序、缺省值为 0、`remove(0)` 取前端，三处确定性行为）。

### [low] `purge_conversation_domains` 不过滤重复 id，擦除回执会把移除数报大 —— （重报，已验证；上一轮列为未决线索）
- **位置**：`crates/yunxi-core/src/working_state.rs:625-632`（对照兄弟函数 `:554-562`）
- **证据**（原文引用）：
  ```rust
  // working_state.rs:625-629
  let removed: Vec<_> = conversation_ids
      .iter()
      .copied()
      .filter(|conversation_id| self.conversations.contains_key(conversation_id))
      .collect();
  ```
  ```rust
  // working_state.rs:558-561 —— 兄弟函数同一件事做了去重
  if !removed_conversations.contains(&conversation_id) {
      removed_conversations.push(conversation_id);
  }
  ```
- **触发条件**：`RuntimeHandle::begin_conversation_data_erasures`（`runtime.rs:396-412`，`pub`）收到含重复
  `ConversationId` 的列表。同一入口更上面的 `begin`（`runtime.rs:825-839`）只查"是否已被 barrier 挡住"，
  对同一次调用里的重复 id 不拒绝。
- **后果**：`Ok(removed.len())` 把重复计入 → `PurgeOutcome::conversations_removed()`（`cognitive_state.rs:564-574`）
  与数据擦除回执报出比实际更大的数（`[X, X]` 报 2，实际只移除 1 个）。数据本身没有残留，错的只是回执数字。
  仓内当前唯一调用方对 `persistent_conversation_id` 那一次 push 做过 `contains` 检查（`bridge.rs:3234-3237`），
  所以现在打不出来；但 `purge_group_routes` 返回的那一批是否唯一取决于宿主存储，本片看不出来，且这是公开 API 的契约缺口。
- **建议修法**：与 `purge_person_domain` 一致去重（或直接 `sort_unstable + dedup` 后过滤）。
- **确定性**：`已复核`（计数来源与两个入口的重复 id 处理均已确认；当前调用方不会触发，已在上面写明）。

### [low] `MAX_STATE_CHANGES` 文档说它是上限，实际只在 `debug_assert!` 里出现 —— （新发现）
- **位置**：`crates/yunxi-core/src/cognitive_state.rs:56-60`、`:830-834`
- **证据**（原文引用）：
  ```rust
  // cognitive_state.rs:56-60
  /// 一次迁移最多产生多少条变更记录。
  pub const MAX_STATE_CHANGES: usize = 8;
  ```
  ```rust
  // cognitive_state.rs:830-834
  debug_assert!(
      changes.len() <= MAX_STATE_CHANGES,
      "一次迁移最多动四项：{}",
      changes.len()
  );
  ```
- **触发条件**：release 构建（`debug_assert!` 被编译掉）。全仓对它的引用只有 `lib.rs:144` 的导出与
  `cognitive_state.rs:1134` 的测试断言，没有任何地方截断或拒绝。
- **后果**：常量读起来像一条"变更记录有界"的保证，实际不存在；今天每个分支最多 3 条（`Elapsed` 那一支），
  所以没有活的越界。风险在下次给某一支加第 4+ 条变更时：debug 会红、release 静默放行。
- **建议修法**：要么把注释改成"debug 期不变量"，要么在 `step` 末尾做真正的截断（`changes.truncate(MAX_STATE_CHANGES)`）。
- **确定性**：`已复核`（引用点全仓搜索 + 各分支 push 上限逐条数过）。

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| 上轮 §P1 | 注意力预算零生产调用；整数版 `CognitiveBudget::try_consume(0,false)` 把零成本请求判成拒绝 | **不在本片**（`executive/policy.rs`，属 executive 片）；本片四个文件里没有任何 `CognitiveBudget`/`try_consume` 引用。附带观察：全仓已搜不到名为 `try_consume` 的定义，只剩 `policy.rs:6-7` 与 `plugins/model/src/config/mod.rs:1116-1117` 的注释提到 `try_consume_attention`（"唯一入口……从没有调用方"），疑已改形态 | 本片无行号 |
| 上轮 §P2 | 会话被 LRU 淘汰后重建，版本号回到 1，`is_snapshot_stale` 把上一世的快照判成"当前" | **仍在**。版本从 1 重开的两个源头都没变：`observe` 的 `map_or(Ok(1), …)`、`set_current_topic` 的同款；`is_snapshot_stale` 仍只比 `conversation_id` + `version` | `working_state.rs:663-668`（判据）、`:351-362`（`:355` 的 `map_or(Ok(1), …)`）、`:460-468`（`:463` 同款）、`:376-386`/`:471-480`（重建点） |
| 上轮 §P2 | 旧版工作记忆载荷（`attempts`）反序列化后静默变成空历史 | **仍在**。`PlannerWorkingMemory` 依旧没有 `deny_unknown_fields`，`entries`/`goal`/`thoughts`/`next_sequence` 四个字段全带 `#[serde(default)]`，未知的 `attempts` 键被丢弃后反序列化照样成功。（本轮另发现同族问题的第二处：`next_sequence`，见 finding 4） | `working_memory.rs:266-287`（`:274`/`:276`/`:283`/`:285`） |
| 上轮 §P2 | 每任务工具预算的配置值在预留阶段被硬编码上限 32 截断 | **不在本片**：常量与预留在 `runtime.rs:43`、`:219`、`:229-238`、`:2963-2977`（`MAX_TOOL_ACTIONS_PER_TRACE` / `MAX_TASK_TOOL_ACTIONS`） | 本片无行号 |
| 上轮 §P2 | `run`（常驻循环）在 100 万回合处静默返回 | **不在本片**（`driver.rs`）。与本片相关的只有：节拍预算不随回合数增长，`TickScheduler` 每拍一份、不跨拍累积（`cognitive_tick.rs:189-193`）——这一点与旧 finding 无关，不构成补偿 | 本片无行号 |

上一轮 `review-P2.md` 未决线索里与本片有关、我逐条回查后的处置：
`working_memory.rs:445/457` 只有消费（`thought.rs` 侧）→ 本轮实测有写点（`runtime.rs:3327/3477`），见 finding 3；
`working_state.rs:625-629` 不去重 → 升级为 finding 5；`working_state.rs:239/253` `last_message_id` 只写不读 → **确认只写**
（生产读点为 0，`runtime.rs:12373` 是测试断言；`plugins/model/src/lib.rs:432` 是另一件事的日志字段），
但它是 `pub` 且随快照序列化出去，属"给宿主的契约字段"，本轮不升级。

## 3. 已确认不是问题（有价值的否定结论）

- **`transition()` 没有"合法性表"，因此不存在"`_ =>` 默认放行非法转移"**：`step` 的 `match input` 覆盖全部 7 个
  `StateInput` 变体（`cognitive_state.rs:647-829`），没有兜底分支。`transition()` 本身在仓内没有生产调用方
  （只有 `:1357`、`:1358`、`:1561` 三处测试），它是"同输入同输出"的纯函数形态。
- **`StateInput` 的每个字段都有消费者**：`elapsed`（`:650`、`:676`、`:835`）、`event`+`attention`（`:679-698`）、
  `message`（`:704`）、`person_id`+`cues`（`:728`）、`error`+`person_id`+`transition`（`:755-790`）、
  `conversation_id`+`topic`（`:805-808`）、`open_loop_id`（`:819-822`）。没有零消费者字段。
- **失败是原子的**：所有错误路径都在改状态之前返回。`Event` 支的 `?`（`:679-682`）先于 `:705-706` 的写入；
  `Cues` 支先算 `evolution` 再赋值（`:728-730`）；`set_current_topic`/`resolve_open_loop_reference` 先算完
  所有新版本再写（`working_state.rs:455-468`、`:514-527`）。所以 `transition(state, …)` 出错时不会留下半改状态。
- **版本号不会静默回绕**：五处自增全部走 `checked_add(1).ok_or(VersionExhausted)?`，且都在任何写入之前
  （`working_state.rs:346-350`、`:455-459`、`:514-527`、`:584-597`、`:633-637`）。
- **`conversations` 与 `conversation_order` 不会失步**：写点只有 `observe`（`:376-386`）、`set_current_topic`
  （`:471-480`）、两处 purge（`:599-603`、`:638-642`），每个插入都紧跟 `touch_lru`，每个删除都同时 `retain`。
  所以 `pop_front` 不会 pop 到陈腐 id，`max_conversations` 不会被绕过。
- **HashMap 迭代序不进入任何结果**：`conversations.iter()`（`:500-509`、`:563-572`）只用来收集"哪些会话受影响"，
  每条各自算版本，结果与顺序无关；`CognitiveState::tasks()`（`cognitive_state.rs:468-470`）只服务诊断，
  其文档已声明"顺序不保证"。
- **`may_derive_thought` 四道闸门都不是恒真/恒假**：`pressure_at` 末尾 `.clamp(0.0, 1.0)`（`thought.rs:311-323`），
  深度上限 0/1/2/3、显著度门槛 0.4–1.0、`thoughts_left` 是真额度（`cognitive_tick.rs:546-549`）。
  Maintenance 恒假是**有意的**（`thoughts: 0, max_thought_depth: 0`，`:246-253`）。
- **`TickSpend` 不透支**：三条 `charge_*` 都是"先判后加"，失败不加（`cognitive_tick.rs:297-322`）；
  `saturating_add` 只出现在判据里。没有负数、没有先扣后退。
- **`TickSpend::charge_tool` 无生产调用方、四个 kind 的 `tool_calls` 都是 0**：这是模块文档写明的
  "今天每一拍都不调模型"，不是缺陷；只是"工具调用额度"这一维在生产里恒为 0。
- **`host_declared_history` 的截断方向是对的**（`working_state.rs:206-222`）：`.iter().rev()` 从最新往回取，
  `.take(MAX_HOST_HISTORY_LINES)` 保留**最近** 6 条，`MAX_HOST_HISTORY_LINE_CHARS` 截的是每条摘要的**串首**
  （摘要的关键信息在前），不是把最近的历史截掉。
- **`bounded_text`（`:703-712`）** 字符与字节双界、不切开 UTF-8、无下溢。
- **平台无关性**：四个文件里没有 QQ/Kovi/OneBot 词汇、命令前缀或平台长度常量；状态一律用不透明 id
  （`PersonId`/`ConversationId`/`EventId`/`MessageId`）。`working_state.rs:783` 的 `qq.call.ended` 是测试夹具，
  上一轮（`review-P1.md:208`、`review-P2.md:681`）已判为夹具、不计泄漏。
- **`Event` 支的 `unreachable!` 与 `expect`**（`cognitive_state.rs:627`、`:633`）结构性不可达：前者有测试钉着
  （`:1204-1227`），后者是"Event 支不解码 cues"的穷尽性事实，不是可被外部触发的 panic。

## 4. 未决线索（未升级为 finding）

1. **被禁节拍是"推迟"不是"丢弃"**：`record_activity` 只改 `last_activity`，不推进被禁 kind 的 `last_run`
   （`cognitive_tick.rs:362-364`、`:402-404`），所以 Offline 24h 之后来一条消息，`due_at` 会一次返回
   `[Fast, Normal, Reflection, Maintenance]`——"她不在场时跳过的复盘"全部补跑在用户刚开口的那一轮。
   文档给 Offline 的理由是"没有新东西可归纳，做也是空转"（`:94-96`），实现却是延后。要定成 finding 需要量化
   `tick_reflection` 最坏耗时（含 `flush_calibration` 落库与逐 owner `open_loops.list`），那些在 `runtime.rs`，不在本片。
2. **`ActivityState::Idle` 的念头额度是硬上限 4，不是文档说的"减半"**（`cognitive_tick.rs:257-269` 与 `:612-631` 的测试口径）：
   Fast 4→4（不变）、Normal 6→4、Reflection 8→4。没有行为后果（Idle 下 Fast 本来不跑），属措辞漂移，未升级。
3. **`next_due_at` 的溢出面**：`self.last_run[&kind] + self.tuning.interval(kind)`（`cognitive_tick.rs:421`）在 chrono 里
   溢出会 panic；`TickTuning::validate`（`:140-163`）只保证正数与递增，没有上界，而配置链
   （`plugins/model/src/config/cognition.rs`）把配置秒数直接做成 `Duration::seconds`。要走通得先确认那里的秒数上界，
   不在本片，未升级。
4. **`purge_conversation_domains` 不清洗全局日志里的 `person_id`**（`working_state.rs:621-645`），
   而兄弟 `purge_person_domain` 会（`:613`，理由写在 `:573-576`）。当前全局日志没有任何读取者
   （只有 `latest_event()` 读 disposition），所以不是泄漏；一旦有人把全局日志接进上下文/提示面，这条立刻变成泄漏。
   需要"全局日志是否计划进提示词"这一产品口径才能定性。
5. **`ConversationSnapshot` 的 `version` 是私有字段但随 serde 出入**：`#[derive(Deserialize)]` 让宿主任意指定
   `version`，配合旧 finding 2 的"版本从 1 重开"，一个"上一世 v1"的快照与"这一世 v1"在类型上仍不可区分。
   是否要引入 `generation`/`epoch`（淘汰时递增、与 version 组合）是产品决策，本轮只记录了取证结论。
