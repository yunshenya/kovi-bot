# 分片：runtime-b

**覆盖**：
- `crates/yunxi-core/src/runtime/mod.rs` 第 8300–16337 行（逐段读完，共 9 段：8300–9199 / 9200–10099 / 10100–10999 / 11000–11899 / 11900–12799 / 12800–13699 / 13700–14599 / 14600–15499 / 15500–16337）。
  这 8038 行**全部在 `mod tests` 内**（`#[cfg(test)]` 在 5428、`mod tests {` 在 5429、文件在 16337 收尾），所以本片的直接对象是测试代码；生产侧的判定我按"这一片特别要看什么"逐条回到生产行段复核（擦除入口 / 不变式调用点 / 预算台账 / 提示词装配），复核用到的生产行号都在下面标出。
- `crates/yunxi-core/src/runtime/invariants.rs` 全文（1–165）。
- 为判定擦除残留与"生产者/读者"而额外读的：`runtime/mod.rs` 330–530、640–970、1198–1300、1630–1900、2430–2480、2860–3020、3095–3260、3296–3445、3530–3800、3893–3960、4100–4200、4412–4470；`state/cognitive.rs:545–600`、`state/working.rs:1–60,100–260`、`state/working_memory.rs:475–497`、`thought.rs:100–200,310–320,466–530`、`world_model/*`、`plugins/model/src/yunxi/{affect_store.rs,identity_store.rs,bridge.rs,mod.rs,memory_trace_store.rs}` 的相关行。

**基线**：536ee99349241e82de7a445534c7710df07f92b3

## 1. findings

### [high] 数据擦除不清 `offline_thoughts`：被删会话折出来的念头继续进**任意**会话的提示词（新发现）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:4167-4173`（无作用域过滤的合并点）；擦除入口 `:798-846`（`DataErasureState::begin`，清场只有 `:830-840`）与 `:858-889`（`begin_conversations`，清场只有 `:881-884`）；唯一清除路径 `:1696-1697`
- **原文**：
  ```rust
  // **离线时想出来的事也跟着进这一轮**：她安静的时候没有闲着，只是没有输出。
  let mut thoughts = thoughts;
  for thought in self.offline_thoughts.iter() {
      thoughts.insert(thought.clone(), now, self.thought_tuning);
  }
  input = input
      .with_thoughts(thoughts.iter().cloned().collect())
  ```
  擦除一侧（`:830-840`，会话支 `:881-884`）：
  ```rust
  let removed = cognitive
      .purge_person(person_id, &conversation_ids, now)?
      .conversations_removed();
  predictions.forget_scopes(&erasure_scopes(
      Some(person_id),
      conversation_ids.iter().copied(),
  ));
  ```
- **因果链**：
  1. 复盘那一拍 `think_offline`（`:1758-1784`）按 `tick_scope()`（`:1743-1751`，取 `tick_owners` 里**最近见过**的归属，就是被删的那个会话/人）读该作用域的记忆（`:1769` `MemoryQuery::new_truncating(scope, "", limit)`）与未结之事（`:1773` → `:1808-1831`），再交给纯函数 `crate::think`（`thought.rs:470-497`）：念头的正文**就是 `memory.content()` 与 `activation.summary()` 原文**，落进 `self.offline_thoughts`（`:1799-1803`）。
  2. 数据擦除只清两样东西：`CognitiveState`（工作状态里的会话快照）与 `ExpectationLedger`（`:830-840`、`:881-884`）。`offline_thoughts` 不在其中——`grep -n "offline_thoughts" crates/yunxi-core/src/runtime/mod.rs` 的全部命中是 `:699`（字段）、`:981`（初始化）、`:1518-1519`（getter）、`:1696-1701`（过期）、`:1800-1803`（写入）、`:4169`（读取）、`:16015-16021`（测试），**没有一处是清空**。唯一的移除是按寿命过期（`:1696-1697` `retain_alive`；寿命由 `Thought::new(..., Some(tuning.half_life))` 定，默认 3 小时，`thought.rs:142`）。
  3. 擦除 ack 之后，**任何**一轮装配上下文（`:3333` / `:3487` 两条回合路径都调 `planner_input_with_context`）都会把 `offline_thoughts` 全量并进 `input.thoughts`——`:4167-4173` 这一段没有任何作用域过滤，也不看事件的 scope。
  4. 后果：擦除前由被删会话/被删者原文折出的念头，在擦除之后最长约 3 小时内继续被端到外部模型，并可能被她用在**别的会话**的措辞里（发给第三方）。我用 `grep -rn "offline_thoughts" plugins/ apps/` 确认宿主从不读写它，所以这条通路只有"进模型提示词"这一个出口——但正是这条出口把已删除的正文送出了进程。
- **为什么算问题**：违反擦除契约（`:341-348` 的 doc：ack 意味着 "the supplied direct-conversation snapshots have been removed"），且**无补偿路径**。这与昨天 runtime-1 报的 `expectation_notes`（见下一条）同族，但那条只在**同一作用域**被读回（`:2464-2471` 按 `ExecutiveScope::for_event(event)` 取，被删的会话/人不会再来事件，实际不可达），本条是**跨作用域可达**：他删掉的那段话会出现在另一个群的回合里。按 §3 属"契约被违反且无补偿路径"，故判 high（比昨天同族的中等更高）。
- **建议**：在 `DataErasureState::begin` / `begin_conversations` 里按同一份 `erasure_scopes(...)` 同时清 `offline_thoughts`；更彻底的做法是给 `Thought` 带上它所属的 `MemoryScope`/`Owner`，在 `:4167-4173` 按事件作用域过滤（那样连"擦除漏调"都不会造成跨作用域泄漏）。

### [medium] `a_turn_records_its_thoughts_into_the_task_working_memory` 是假测试：它自己调 `record_task_thoughts`，删掉生产接线照样全绿（新发现）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:16215`（测试里的手工调用）；它自称钉住的生产接线在 `:3334` 与 `:3488`
- **原文**：
  ```rust
  // 走装配那一步：念头在那里被折出来（`planner_input_with_context` 是只读的，
  // 写回工作记忆由调用方那一层负责）。
  let input = runtime.planner_input_with_context(event).await;
  assert!(!input.thoughts.is_empty(), "这一轮该想到点什么：{:?}", input.thoughts);
  runtime.record_task_thoughts(root, &input.thoughts);
  ```
  而用例的文档注释（`:16181-16185`）写的是："`TaskUpdate::Thoughts` 此前全仓没有一个调用点……**这条钉住生产写入路径**：一轮之后，这一趟任务的工作记忆里装着她刚才想到的事。"
- **因果链**：变异 = 删掉/改错 `:3334`（planning-only 那条）与 `:3488`（带动作那条）里对 `record_task_thoughts` 的调用（也就是"一轮之后写回工作记忆"这件事本身）→ 测试仍自己调 `:16215`，随后在 `:16217-16235` 上断言 `cognitive.task(root).thoughts()`，**全绿**。`grep -n "record_task_thoughts\|task(.*)\.thoughts" runtime/mod.rs` 的结果：生产调用点只有 `:3334`/`:3488`，测试引用只有 `:16215-16232`——**没有任何用例跑完整回合来钉这条接线**。
- **为什么算问题**：brief §3 点名的"假测试"（把实现改错它照样绿），正是 §1.2 的判据。该用例的实际覆盖只有 `record_task_thoughts`（`:1484-1496`）这一个私有函数本身，"一轮会调用它"这一格是空的。
- **建议**：改成跑一个完整回合（`process_event_with_planner_and_actions`）之后读 `cognitive.task(root).thoughts()`；若想保留当前的窄用例，就把注释改成"只钉折出与写入函数"，别声称钉住了生产路径。

### [medium] 数据擦除不清 `expectation_notes`：被删者原话派生的文本仍进提示词（重报，已验证）
- **位置**：写 `crates/yunxi-core/src/runtime/mod.rs:1236` → `:2437-2452`；读 `:2464-2471`；进上下文 `:3974`；擦除入口 `:798-846` / `:858-889`（无清理）
- **原文**：
  ```rust
  fn push_expectation_note(
      &mut self,
      scope: crate::executive::ExecutiveScope,
      observation: crate::WorkingObservation,
  ) {
      let notes = self.expectation_notes.entry(scope.clone()).or_default();
  ```
  ```rust
  fn expectation_notes_for(&self, event: &WorldEvent) -> Vec<crate::WorkingObservation> {
      let scope = crate::executive::ExecutiveScope::for_event(event);
      self.expectation_notes.get(&scope)...
  ```
- **因果链**：`ExpectedEventPattern::MessageContains(needle)` 结算时被 `describe_expectation` 折成「needle」正文（`state/working_memory.rs:483-485`），经 `:1236` → `:2437-2452` 按作用域存进 `expectation_notes`；擦除两条入口（`:830-840`、`:881-884`）只清 `cognitive` 与 `predictions`；同一作用域下一轮装配时 `:3974` 把它带进 `PlannerInput` 发给模型。
- **为什么算问题**：与昨天 `docs/review-yunxi-core-2026-09-17/parts/runtime-1.md` 的 medium 同一条。回到 HEAD 复核：**行为与行号形态都在**（行号第三次平移）。本片的补充：它比上面那条 high 弱，原因是读路径按 `ExecutiveScope::for_event(event)` 过滤，被删的会话/人不再产生事件时读不回来；而 `offline_thoughts` 没有这个过滤。
- **建议**：在 `begin` / `begin_conversations` 里按同一份 `erasure_scopes(...)` 清 `expectation_notes` 与 `expectation_note_order`，顺带清 `expectation_subjects` 里属于该人的条目。

### [medium] `offline_thinking_stays_inside_the_tick_budget` 的全部断言在"这一拍压根没跑"时成立（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:15986-16029`
- **原文**：
  ```rust
  assert!(runtime.offline_thoughts().len() <= crate::MAX_THOUGHTS, "念头集合必须有界：{}", ...);
  assert!(runtime.offline_thoughts().iter().all(|thought| thought.depth() <= 3), ...);
  ...
  assert!(runtime.tick_log().count() <= 16, "节拍的账也要有界");
  let _ = spent_thoughts;
  ```
- **因果链**：变异 = 让 `run_due_ticks` 这一轮不排 `Reflection`（或让 `think_offline`（`:1756-1767`）直接 `return None`）→ 循环里 `report.spend().thoughts <= budget.thoughts` 无报告可比、`offline_thoughts().len() <= MAX_THOUGHTS` 在空集上成立、深度断言在空集上成立、`tick_log().count() <= 16` 成立 → **全绿**；`spent_thoughts` 累加完在 `:16028` 被 `let _ =` 丢弃。
- **为什么算问题**：用例名与注释声称"离线想事有额度、有深度、有寿命"（`:15981-15985`），但四条断言全是"集合的上界"，没有一条是"确实想过事"的正向下限——即 brief §3 的假测试类。这条昨天由 runtime-tests 报过（medium），复核后仍在（行号 15980→15986 平移）。
- **建议**：补一条正向断言（如 `assert!(spent_thoughts > 0)` 或断言出现过 `TickKind::Reflection` 且其 `spend().thoughts > 0`），并把 `let _ = spent_thoughts;` 换成真实断言。

### [low] `a_repeatedly_failing_tool_is_withdrawn_without_touching_her_self_image` 走的是**没有生产调用者**的捷径 API（新发现）
- **位置**：测试 `crates/yunxi-core/src/runtime/mod.rs:13598-13671`（调用点 `:13611`）；它用的 API `:1390`；它声称的那条生产路径 `:1313-1370`
- **原文**：
  ```rust
  // 把同一个工具预期的落空写进账本。走的是 `note_tool_calibration` 那条
  // 同一条路（每一次工具预期结算时由 runtime 自己调），不是绕过它另造一份
  // 状态——所以这里量的就是生产路径上的行为。
  ```
  ```rust
  runtime.observe_tool_outcome("web.search", crate::ExpectationStatus::Expired, now)
  ```
- **因果链**：`observe_tool_outcome`（`:1385-1413`）自己的文档写的是"供测试与宿主诊断；生产路径上由 `note_prediction_calibration` 在每次预期结算时调用"；`grep -rn "observe_tool_outcome" crates/ plugins/ apps/` 全仓只有两处命中：定义 `:1390` 与这个测试 `:13611`——**零生产调用者**（它也在 `scripts/wired-baseline.txt:50` 里，属已知的未接线公开面）。生产那条路是 `record_expectation_results`（`:1198`，调用点在 `:1211`）→ `note_prediction_calibration`（`:1313-1370`），两份实现各写一遍（tool scope + domain scope）。因此"连续 6 次落空 → `tool_is_unusable` → 该工具从能力表里消失"（`:13617-13663`）这一格只被**捷径**守着：把生产侧 `:1347-1362` 的两条 `calibration.observe` 改错，本用例不会红（另一条用例 `a_tool_miss_moves_only_that_tools_calibration`（`:15159`）走的是真生产路径，但只断言"置信度被压低"，不断言"工具被收起"）。
- **为什么算问题**：测试注释与注释里声称的路径不符（注释与行为不符 = low；若把"工具被永久收起"当成契约，则这一格其实没有生产网的守），属 §3 的"机制存在但没有生产者/假测试"家族，只是影响面比上面那条小。
- **建议**：把这条用例改成走真生产路径（注册一条 `ToolCompleted{operation}` 预期、让它过期、再跑一趟回合），或至少补一条走生产路径的"6 次落空后工具从能力表消失"的用例。

### [low] `mind_timeout_fails_soft_to_v1_empty_snapshot` 的区分力全压在一个 25ms 墙钟断言上（重报，复核后降级）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:13010-13021`；假 provider `:7125-7134`
- **原文**：
  ```rust
  assert!(input.mind.is_empty());
  assert!(started.elapsed() < std::time::Duration::from_millis(25));
  ```
  ```rust
  tokio::time::sleep(std::time::Duration::from_millis(50)).await;
  Ok(MindSnapshot::empty())
  ```
- **因果链**：变异 = 去掉 `retrieve_mind_snapshot` 里的 `timeout(mind.timeout, …)`（这正是用例声称守的契约，`:4224`）→ `input.mind.is_empty()` 仍然成立（provider 本来就回空），**只有** `elapsed < 25ms` 会红。所以它不是纯假测试：今天这条墙钟断言确实能红。缺陷是断言承重点选错了——它守的是"这一轮没被 provider 拖住"，而不是"超时兜底把快照换成空的那一份"；反过来，把 provider 改成立刻返回空快照也会绿（而那时超时那条路一次都没被走过）。
- **为什么算问题**：昨天 runtime-tests 判 medium，复核后我降为 low，理由是上面这条：当前实现下"删掉超时"会红，用例有效，问题只是断言脆（25ms 在负载高的机器上是假红风险）且没验证真正的兜底语义。
- **建议**：让 `SlowMindProvider` 睡完返回一个**非空**快照（填 `version`/`self_model`），于是"超时 → `input.mind.is_empty()`"由语义独立证明；墙钟断言放宽到秒级或删掉。

## 2. 旧 finding 复核表

| 旧 finding（一句话） | 来源文件 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| 数据擦除不清 `expectation_notes`，被删者原话继续进提示词（medium） | `review-yunxi-core-2026-09-17/parts/runtime-1.md` §1 | **仍在**（已重报） | 写 `:1236`/`:2437-2452`；读 `:2464-2471`；进上下文 `:3974`；擦除入口 `:798-846`、`:858-889` |
| 「擦除后 Core 把被删者情绪写回库」这条复活路径不成立（runtime-1 §3.4 的否定结论） | 同上 §3 | **结论仍成立**（我重新走了 FK 与同事务删除两条证据） | `plugins/model/src/yunxi/identity_store.rs:1048`（`DELETE FROM yunxi_persons`，同一事务 `:1115` 提交）+ `affect_store.rs:22-24` 的 `REFERENCES yunxi_persons(id) ON DELETE CASCADE`；`affect_store.rs:69-80` 缺行返回 `Ok(default)` 而不是 `Err`，所以"写失败被吞"（`runtime/mod.rs:1869`）成立、行不会重建 |
| `mind_timeout_fails_soft_to_v1_empty_snapshot` 的软失败只能靠墙钟区分（medium） | `review-yunxi-core-2026-09-17/parts/runtime-tests.md` §1 | **仍在**（已重报为 §1 的 low：删掉 `timeout(...)` 今天确实会红，provider 睡 50ms > 断言 25ms，所以缺陷是断言脆而不是用例无效） | 用例 `:13010-13021`；provider `:7125-7134`（`:7130-7132` 睡 50ms 后回 `MindSnapshot::empty()`） |
| `offline_thinking_stays_inside_the_tick_budget` 的预算断言是收费函数自己的不变式（medium） | 同上 §1 | **仍在**（已重报） | `:15986-16029`（`:16028` `let _ = spent_thoughts;`） |
| 中途取消只被测过"延迟结案"那一种状态更新，进循环前已落库的那一半无人能测（medium） | 同上 §1 | **仍在**（未重复升级为 finding） | 用例 `:10543-10602`（`:10598-10601` 断言 `plan.state_updates.is_empty()`），而 fixture `DueMultiActionModel`（`:7558-7580`）唯一的 state update 是 `ResolveOpenLoop`，到期事件下必走 `deferred_due_open_loop_resolution`（`:3561`）——"已经写进端口但没回给宿主"那一格仍无专用夹具 |
| `scenario_4_waiting_survives_the_turn_and_then_speaks` 的后半段没有断言"她开口了" | 同上 §1 | **仍在**（未重复升级） | `:14374-14384`（只断言 `Planned` + `calls == 1`，然后 `let _ = seen;`） |
| `tick_owners` 的"最近优先"没有任何多归属用例 | 同上 §1 | **仍在**（未重复升级） | 取值 `:1743-1751`；本片的 `initiative_*` / `a_quiet_afternoon_*` 用例都只喂一个归属 |
| 到期线索"投递成功 + 工具终态失败"这一格没有任何测试能区分对错（high） | 同上 §1 | **已修**（见 §3） | `:11198-11271` |
| 中途取消的回归网只盯工具预期（high） | 同上 §1 | **已修**（见 §3） | `:10693-10706` |

## 3. 已修复确认

1. **到期线索"投递成功 + 工具终态失败"**：新增 `a_failed_tool_does_not_undo_a_delivered_reminder`（`:11198-11271`）——同一轮里表达投递成功、工具失败，断言线索被结案且没有 defer。昨天 runtime-tests 的 high 已被这一格补上。
2. **中途取消返回给宿主的计划必须带"已派发前缀"**：新增 `a_mid_turn_cancellation_returns_the_prefix_it_already_delivered`（`:10693-10706`），并明确写出旧测试`actions` 数得对但 `plan.intents` 改回 `Vec::new()` 仍全绿。生产侧对应 `:3603`（`intents: plan.intents[..intent_index].to_vec()`）。
3. **工具台账溢出分支归还预算**：`:2861-2872` 的注释记录的那一格已有 `tool_follow_up_overflow_releases_the_dropped_roots_budget`（`:8985-9022`）守着，我复核了实现与断言一致。
4. **不变式测试改成走生产派生**：`due_idempotency_keys_are_stable_and_distinguish_intent_positions`（`:11334-11361`）不再自带 `format!("open-loop:...")` 副本，改调 `apply_planned_action_idempotency`（生产函数），旧"测试与生产漂开"已消除。

## 4. 已确认不是问题（有价值的否定结论）

1. **`invariants.rs` 里每一条判定都有生产调用点，且失败是响亮的**（我逐条 grep + 读调用点）：
   | 判定 | 生产调用点 | 失败时怎么处理 |
   |---|---|---|
   | `target_of_event`（`:27`） | `:1916`（`ExpressionRequest::inbound(...)`） | 是判定不是错误，只决定 `deliverable` 位 |
   | `due_open_loop_id`（`:31`） | `:3560`、`:4303`、`:4365`、`:4765`、`:4790` | `Option`，无错误可吞 |
   | `planned_action_idempotency_key`（`:41`，`pub`，`lib.rs:286` 再导出） | 经 `apply_planned_action_idempotency` → `:3627` | — |
   | `apply_action_idempotency_key`（`:69`） | `:87`（同一文件内） | `Result` 原样上抛 |
   | `apply_planned_action_idempotency`（`:82`） | `:3627` | `:3626-3634` 包成 `PlannerError::InvalidOutput(InvalidIntent)`，整轮 `Err`（不丢、不降级、不日志了事） |
   | `validate_intent_targets`（`:90`） | `:3364`（planning-only）、`:3545`（带动作） | 同上，`IntentOutsideEventScope` 带 reason 上抛 |
   | `scope_matches_action_scope`（`:136` 转口） | 只在 `validate_intent_targets` 内用，唯一实现在 `state/transition.rs` | — |
   | `action_delivers_to_target`（`:144`） | `:3754` | 判定，决定到期线索结不结案 |
   `#[cfg(test)] pub(crate) fn apply_event_action_idempotency`（`:155-165`）是文档明说的"只有测试用它"，不算"没有生产者"。
2. **工具预算台账没有泄漏路径，"台账攒满→工具永久关闭"在生产里不可自持达到。** 我读了全部归还点：`process_next`（`:3018`）、`process_event_with_planner_and_actions_impl` 的收尾（`:3429`，注释就是"保留出错根会把有界台账耗尽"）、擦除窗口丢弃（`:3131`、`:3164`）、follow-up 溢出（`:2871`）；`release_tool_budget_root_if_terminal`（`:2881-2919`）只在"该根还有 pending follow-up"时不归还（`:2882-2884`），而 pending 队列自己有界（`MAX_PENDING_TOOL_FOLLOW_UPS`）并有溢出归还。所有队列入口（`:3905`/`:3919`/`:3933`）都汇流到带归还的那条。`touch_tool_budget_root`（`:2934-2939`）在满台账时拒绝新根，语义被 `full_budget_ledger_never_resets_an_existing_trace`（`:9699-9776`）记录在案，且已有根的余额不被重置——即"满"是可达但不可自持的状态。
3. **擦除残留不是"到处都是"**：我按 brief 提示的几个域逐个查过——`transition_log` / `turn_transitions`（`:4439-4457`）里只有数字与 id（`state/cognitive.rs:949-1000` 的 `describe_changes` 全是格式串，不带正文），不是文本残留；`pending_tool_follow_ups` 的消费点先过 `data_erasure.blocks()`（`:3128-3132`、`:3161-3164`）并归还预算；`expectation_subjects` / `tick_owners` / `tool_action_budget_*` / `rounds_by_trace` / `delivered_roots` / `foreign_text_roots` / `traced_events` / `closed_tool_budget_roots` 只存 `PersonId`/`Owner`/`EventId`，不含正文。真正带正文的残留就是上面两条（`offline_thoughts`、`expectation_notes`）。
4. **数据库层的擦除是真的做了**（不是"Core 报成功、库还在"）：人级擦除在**同一个事务**里删 `yunxi_persons`（`identity_store.rs:1048`，`:1115` 提交）、`yunxi_memories`（`:997`）、`yunxi_memory_traces`（`:1013-1014` 调 `delete_memory_traces_for`，函数在 `:154`）、`yunxi_open_loops`（`:1016`）、`yunxi_goals`（`:1023`）、`yunxi_affect_states`（`:1029`）、`yunxi_relations`（`:1035`）；痕迹表的 SQL 只有一份（`memory_trace_store.rs:26-38` 注释 + `DELETE_TRACES_BY_SCOPES` 常量在 `:32`），注释也点明"两处各写一条 SQL 迟早漂开"。心智存储的删除由宿主显式调用 `MindDataErasure::erase_person/erase_conversation`（`plugins/model/src/yunxi/mod.rs:1420-1429`，私有/群命令分别接在 `model/private.rs:1043`、`model/group.rs:1616`），Executive 作用域清理由 `erase_executive_scopes_with_store` + `clear_for_scope_data_erasure`（`plugins/model/src/yunxi/mod.rs:899-908`）完成——所以"这两个机制没有生产者"是**错的**，宿主侧都在调（我特意跑了这两个 grep 才下结论，见 brief §4 的"不要猜"）。世界模型那段另起一个事务、在上面的身份擦除提交之后跑（`identity_store.rs:1118-1121` 的注释），属于宿主侧，不在本片判据内。
5. **`hydrate_working` / `observe_tool_outcome` 的"没有生产调用者"是已知债务，不是新发现**：两者都在 `scripts/wired-baseline.txt`（第 34、50 行）里登记。前者意味着**工作状态没有恢复路径**（`state/cognitive.rs:552` 全仓零调用者），重启后 `ConversationSnapshot`（话题、active_people、recent_events、last_message_id…）从空开始；但这属于台账已知项，我按 brief §4 不把它当新 finding 报（只在 finding #5 里指出它对测试可信度的影响）。
6. **本片没有随机数**：`grep -n "rand::\|thread_rng\|random" crates/yunxi-core/src/runtime/mod.rs` 零命中。测试里的 `Utc::now()` 是测试夹具，符合契约 7；生产半段有 40 处 `Utc::now()`（都在 1–5428，runtime-a 的片），本片不做判断。

## 5. 未决线索

1. **契约 7 的时间审计只做了一半**：`runtime/mod.rs` 生产半段（1–5428）有 40 处 `Utc::now()`（例如 `:3140`、`:3200`、`:3220`、`:3230`、`:3422`、`:4116`）。runtime 是"调用方"还是"core 内部"，按契约 7 的措辞有解释空间；本片没把它升级成 finding，请父 agent 与 runtime-a 的结论对账（若 runtime-a 也报了，请不要重复计数）。
2. **`conversation_data_erasure_batch_covers_every_stale_canonical_id_atomically`（`:12712-12759`）名字里的 "atomically" 没有被验证**：断言只覆盖"两个会话快照都没了"（`:12757-12758`）。批命令是否原子地全部 begin / 全部失败，要看 `RuntimeCommand::BeginConversationDataErasure` 的处理（`:3186-3197`，runtime-a 片）与 `DataErasureState::begin_conversations`（`:858-889`）的容量判据——我读到的是"先判容量再逐条写入"，没看到中途失败回滚；但我没有构造出"部分写入"的输入，故不升级为 finding。
3. **`aggregated_tool_follow_up_is_structured_and_bounded`（`:9291-9367`）的两条断言可能很弱**：`:9353-9354` 与 `:9365-9366` 对"completed 与 failed 两种记录"都断言 `output` 与 `error` 两个键 `is_some()`。若序列化器永远同时写这两个键（另一个为 null），这些断言就与状态无关。聚合序列化器在 `:5218-5290`（runtime-a 片），我没有读它以确认，故留在未决。
4. **擦除窗口内、scope=Global 且无 actor 的工具 follow-up**：`blocks()`（`:902-927`）按 actor/scope/person 三路判，而 follow-up 的作用域来自动作的 `ActionScope`（`action_result_event`，`:4904-4912`）。模型工具动作一般会带上 message sender 作为 actor（`trusted_action_actor`，`:4877-4886`，测试 `:8801-8830` 守着），所以这类事件会被挡住；但"Global 作用域 + 没有 actor"的组合会漏过屏障并把工具结果正文带进下一轮提示词。我没有找到能稳定构造该组合的生产路径（需要工具动作的 `ActionScope::Global` 且 actor 缺席），故不升级为 finding。
5. **`the_calibration_ledger_survives_a_restart`（`:15079-15152`）的"重启"是同一个进程里建第二个 runtime**：它没有覆盖"进程真的重启后 `driver.rs:469` 的 `restore_calibration` 在什么时机被调用、以及它的失败会不会拦住启动"。生产调用点存在（`crates/yunxi-core/src/adapter/driver.rs:469`），且昨天 runtime-1 已报过"失败前置位"的 low，我这里只记录"进程级重启未覆盖"，不重复报。
