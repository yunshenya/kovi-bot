# 分片：runtime-tests

**覆盖**：`crates/yunxi-core/src/runtime.rs` 第 **5808–15868** 行（`#[cfg(test)] mod tests`，10061 行，122 条 `#[test]`/`#[tokio::test]`，0 条 `ignored`）。所有行号均为 `runtime.rs` 的行号。

- **精读（判据相关的全部行段）**：5808–6057、6294–6350、6408–6533、6555–6599、6898–6987、7144–7243、7440–7534、7901–8010、8430–8540、8586–8745、8822–8905、9334–9423、9720–10030、10207–10356、10669–10683、10811–11090、11150–11329、11427–11466、11468–11556、11826–11905、12017–12066、12146–12295、12339–12477、12479–12850、12851–12900、12940–12960、13000–13093、13095–13190、13260–13390、13386–13455、13547–13649、13658–13716、13737–13846、13890–13999、14170–14350、14346–14475、14605–14694、14790–14850、15245–15365、15365–15510、15512–15610、15774–15868。
- **普查（每 10 条抽 1 条的替代做法，覆盖面更大）**：对 124 个测试函数体做了断言密度普查（断言条数 + `is_ok()` 型 + 单断言 + `let _ = …` 丢弃型），逐条打开每个被标记的用例核对。
- **为判断"改坏实现会不会红"另外读了生产代码**：941–1587、1639–1860、2635–2800、3269–3600、3680–3900、4173–4560、4975–5170、executive/mod.rs:557–586、cognitive_tick.rs:195–330、thought.rs:602–645、driver.rs:380–420、action.rs:20–36。
- **本片未发现 `critical`。**

**基线**：d130798

## 1. findings

### [high] 到期线索"投递成功 + 工具终态失败"这一格没有任何测试能区分对错 —— 新发现（测试缺口；对应 P2 未修结论）

- **位置**：`crates/yunxi-core/src/runtime.rs:3731-3742`（置位）、`:3846-3859`（裁决）；现有用例只有 `:10669-10683`（纯工具轮）与 `:11087-11138`（纯表达轮）
- **证据**（原文引用）：
  ```rust
  // 3731-3742
  // 只有"真的往人面前送"的那个动作才决定这条到期线索结不结。工具成功
  // 不是投递成功：它之后还有一轮可见回复，线索要等那一轮。
  if due_open_loop.is_some() && terminal_non_success {
      due_terminal_non_success = true;
  }
  if due_open_loop.is_some() && action_delivers_to_target(&proposed) {
  ```
  ```rust
  // 3846-3848
  if due_open_loop.is_some() && due_terminal_non_success {
      self.defer_due_open_loop_without_schedule(&input, applied_state_updates)
  ```
- **触发条件**：一份到期事件（`ProspectiveMemoryDue`）的计划里**同时**有一条成功投递的表达（Speak）和一条终态失败的作为（Act，如 `Failed{retryable:false}` 或 `ToolFailed`）。树内可达（P2 已复核 `driver`/宿主路径；core 自己的模型也能产出）。
- **后果**：这一格今天会走 `:3846` 的 `defer_due_open_loop_without_schedule` → `open_loops.defer(id, None, now)`（`:4640-4642`），即"这条提醒已经送到人面前了，却被重新打开且永不再触发、永不成结"，与 `:3731-3732` 的注释相反。而**测试侧没有任何一条用例落在这里**：`10669` 用 `DueActActionModel`（只有工具、无投递），`11088` 用 `DueMultiActionModel` + `DeliverThenIndeterminatePort`（两条都是表达）。把 `:3733` 改成正确形态（加 `action_delivers_to_target(&proposed)` 前置）或保持现状，测试都是全绿——也就是说这条分支改对改错都没人知道，P2 那条 medium 修完之后也不会有人被拦住。
- **建议修法**：新增一条用例（模型：1 条 reply + 1 个必然失败的工具；端口：reply `Delivered`、工具 `Failed{retryable:false}`），断言 `open_loops.resolved == [open_loop_id]` 且 `open_loops.deferred` 为空。修好之前它会红，正是需要的信号。
- **确定性**：`已复核`（逐个核过全部 15 条 due 用例所用的模型与端口，确认无混合覆盖；生产分支逐行走通）

### [high] 中途取消的回归网只盯工具预期，P2 那条"幽灵声明预期"缺陷的修复没有测试守着 —— 新发现

- **位置**：`:10922-10931`、`:10940-10949`、`:11067-11079`（只收集 `ToolCompleted`）；模型 `:7954-7977`（不声明任何预期）；被守的修复在 `:3534`、`:3583`
- **证据**（原文引用）：
  ```rust
  // 11067-11075
  let mut pending_tools = runtime
      .executive()
      .snapshot()
      .pending_expectations
      .iter()
      .filter_map(|expectation| match &expectation.expected_event {
          crate::executive::ExpectedEventPattern::ToolCompleted { operation } => {
              Some(operation.clone())
  ```
  ```rust
  // 7959-7976（DueTwoToolModel）
  fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
      ...
      Ok(DecisionPlan::new(DecisionDisposition::SpecialAction)
          .with_intent(crate::CognitiveIntent::use_tool("step.one", ...))
          .with_intent(crate::CognitiveIntent::use_tool("step.two", ...))
          .with_state_update(StateUpdateProposal::ResolveOpenLoop { open_loop_id }))
  ```
- **触发条件**：宿主守卫（`driver.rs:411` 的 `observer.should_process`，自主续聊租约被顶替）在 intent 循环中途返回 false，且这一轮的计划带 `DecisionPlan.expectations`（声明式预期）。
- **后果**：当前实现确实把声明预期一并撤回了——`withdraw_plan_expectations`（`:2759-2763`）→ `withdraw_expectations` 按 id 撤回、不看作用域（`executive/mod.rs:557-586`），而 `register_plan_expectations` 把声明预期的 id 也放进了同一个 `registered`（`:2731-2736`）。但**没有任何测试能证明这一点**：两条取消用例的模型都不声明预期，`pending_tools` 又只认 `ToolCompleted`。把"声明那一半"退回去（只撤 trace 绑定的工具预期）时，`:10922`/`:10940` 依然全绿，于是 P2 复核过的"幽灵预期最长挂 30 天、可被无关消息兑现或报成没如期发生"（其复现链：`register_conversation_expectation` 不带 `for_trace` → `settle_trace_expectations` 只结算 trace 归属的）可以静默回归。
- **建议修法**：给 `cancelled_turn_with_two_tools` 加一个"声明 `PlanExpectation::ExpectEvent`"的模型变体，并把 `pending_expectations` 的总数（而不是按 pattern 过滤后的数）断言为 0。
- **确定性**：`已复核`

### [medium] `mind_timeout_fails_soft_to_v1_empty_snapshot` 的"软失败"只能靠墙钟断言区分，而 provider 回的本来就是空快照

- **位置**：`:13070-13082`（用例）、`:7468-7477`（`SlowMindProvider`）、`:4198-4201`（被测的 `timeout(...)`）
- **证据**（原文引用）：
  ```rust
  // 13080-13081
  assert!(input.mind.is_empty());
  assert!(started.elapsed() < std::time::Duration::from_millis(25));
  ```
  ```rust
  // 7472-7474（SlowMindProvider）
  Box::pin(async move {
      tokio::time::sleep(std::time::Duration::from_millis(50)).await;
      Ok(MindSnapshot::empty())
  ```
- **触发条件**：把 `retrieve_mind_snapshot` 的 `timeout(mind.timeout, …)` 去掉、改成直接 await（这正是本用例声称守住的那条契约）。
- **后果**：50 ms 后 provider 返回的仍是 `MindSnapshot::empty()`，所以 `input.mind.is_empty()` 照样成立——**唯一能红的只有 `elapsed() < 25ms` 这条墙钟断言**。反过来说，在满载的 CI（`cargo test --workspace` 并行 + 调度抖动）上 25 ms 是可以被吃掉的，这条会随机红。本仓 `AGENTS.md` §1.1 刚刚因为同一类"拿时钟当判据"的问题吃过一次 CI 红。全片只有这一处真实时间等待（其余 6 处 `Duration` 都是纯函数入参）。
- **建议修法**：让 `SlowMindProvider` 睡完返回一个**非空**快照（填上 `version`/`self_model`），于是"超时兜底"由 `input.mind.is_empty()` 独立证明；墙钟断言删掉或放宽到秒级（只作为"没有阻塞住回合"的粗校验）。
- **确定性**：`已复核`

### [medium] `offline_thinking_stays_inside_the_tick_budget`：预算断言是收费函数自己的不变式，"这一拍压根没跑"时全绿，累计量算了却丢掉

- **位置**：`:15516-15560`
- **证据**（原文引用）：
  ```rust
  // 15531-15543
  let mut spent_thoughts = 0;
  for round in 1..=4 {
      ...
      for report in runtime.run_due_ticks(now).await {
          spent_thoughts += report.spend().thoughts;
          if report.kind() == crate::TickKind::Reflection {
              let budget = crate::TickBudget::for_kind(crate::TickKind::Reflection);
              assert!(report.spend().thoughts <= budget.thoughts, ...);
  ```
  ```rust
  // 15558-15559
  assert!(runtime.tick_log().count() <= 16, "节拍的账也要有界");
  let _ = spent_thoughts;
  ```
- **反例（具体）**：
  1. 生产用的是**打折后**的预算 `TickBudget::for_kind(kind).quietened(activity)`（`:1644`），测试比的是**未打折**的常量，即更松的一个上界；
  2. `charge_thoughts` 自己就拒绝超额（`cognitive_tick.rs:316-322`），`think_deeper` 也以额度为停止条件（`thought.rs:613-641`），所以 `spend.thoughts <= budget.thoughts` 是"收费函数的不变式"，不是"她这一拍守不守预算"这个行为；
  3. 把 `run_due_ticks` 改成什么都不返回（例如 `Reflection` 那一拍不再排期），剩下的三条上界断言（`spend <= 常量`、`offline_thoughts().len() <= MAX_THOUGHTS`、`tick_log().count() <= 16`）在 0 上全部成立 → **全绿**，而用例名声称的"离线想事有额度有深度有寿命"一件都没被验证。
- **后果**：三条声称里只有 `thought.depth() <= 3`（`:15550-15556`）有区分度；跨拍累计的 `spent_thoughts` 正是"想太多"唯一能现形的地方，却在最后一行被显式丢弃。
- **建议修法**：先断言"至少有一拍 Reflection 且 `report.spend().thoughts > 0`"；把 `spent_thoughts` 与一个显式上限（或 `4 * TickBudget::for_kind(Reflection).quietened(activity).thoughts`）比较，而不是 `let _ =`。
- **确定性**：`已复核`

### [medium] 中途取消只被测过"延迟结案"那一种状态更新；进入循环前已落库的那一半无人能测

- **位置**：`:3547-3555`（先落库）、`:3571-3595`（再问守卫）、`:10811-10871` / `:11026-11085`（两条取消用例）
- **证据**（原文引用）：
  ```rust
  // 3547-3549：apply_state_updates 在 intent 循环之前调用
  let applied_state_updates = match self
      .apply_state_updates(&input, &plan, deferred_due_resolution)
      .await
  ```
  ```rust
  // 3571-3572：守卫在循环里面；3578-3579 的注释与 3589 的返回
  for (intent_index, intent) in plan.intents.iter().enumerate() {
      if guard.is_some_and(|guard| !guard()) {
          // 未执行的部分连同状态更新一起丢掉——这一轮已经不属于她了。
          ...
          state_updates: Vec::new(),
  ```
- **触发条件**：计划里带**不延迟**的状态更新（`Affect` / `Relation` / `SetTopic` / `CreateOpenLoop` / `DeferOpenLoop`…），且守卫在 intent 循环中途返回 false（`driver.rs:411` 是活的生产调用方）。
- **后果**：`apply_state_updates` 在进入循环之前就已经执行，循环内的守卫拦不住它；`3578-3579` 的注释与 `:10868-10870` 的断言（`plan.state_updates.is_empty()`，"被顶替的回合不再写状态"）说的都只是**返回的 plan 向量**。两条取消用例的模型（`DueMultiActionModel` `:7901-7923`、`DueTwoToolModel` `:7954-7978`）唯一的更新是 `ResolveOpenLoop`，而事件是到期事件 → `deferred_due_open_loop_resolution`（`:5150-5169`）把它推迟，落库那一步本来就走 `continue`（`:4433-4436`）。所以这两条用例无论"丢弃"那一半是对是错都不会红：把更新换成 `CreateOpenLoop`，被顶掉的一轮会在库里留下一条未结之事，而宿主收到的 `plan.state_updates` 是空的（宿主无法知道、也无法补偿）。
- **建议修法**：加一条用例——到期事件 + `CreateOpenLoop`（或 `SetTopic`）+ 两条 intent，守卫放行第一条后失效，断言 fake store 的 `created_owners` 为空；若确认"已落库的更新不回头"，就把 `:3578-3579` 的注释改成如实描述，并在返回里让宿主看得见已落库的那部分。
- **确定性**：`已复核`

### [low] `a_plan_declared_expectation_is_registered_and_settled` 只有一条空集合断言，"registered" 那一半不被验证

- **位置**：`:6030-6057`
- **证据**（原文引用）：
  ```rust
  // 6049-6056
  assert!(
      runtime.executive().snapshot().pending_expectations.is_empty(),
      "the declared expectation must be settled by the event it named"
  );
  ```
- **反例**：把 `register_plan_expectations`（`:2699-2736`）里 `for declared in &plan.expectations` 整段删掉（声明预期一条都不登记）→ 这一轮照样把消息发出去，`pending_expectations` 照样是空的 → **全绿**。用例名前半句 "is registered" 因此是空的。
- **补偿（必须一起看）**：`:6409-6481` 用 `pending_expectations.len() == 1` 真的验证了"声明预期登记 → 不被别的会话兑现 → 被它等的那个事件兑现"，所以这条的实际影响限于"名字比断言大"，不是没有回归网。
- **建议修法**：改成两侧断言（注册后 `pending == 1`，被声明的事件到达后 `pending == 0`），或直接删除与 `:6409` 重复的部分。
- **确定性**：`已复核`

### [low] `scenario_4_waiting_survives_the_turn_and_then_speaks` 的后半段没有断言"她开口了"

- **位置**：`:14339-14421`（用例与其文档）、`:13303-13314`（`RecordingModel`）；`:14420` 的 `let _ = seen;`
- **证据**（原文引用）：
  ```rust
  // 14343 文档：之后同一件未结之事到点了 → `SPEAK`（这一次真的花掉一轮）
  // 14418-14420
  assert!(matches!(outcome, PlannedProcessingOutcome::Planned { .. }));
  assert_eq!(calls.load(Ordering::SeqCst), 1, "到点就该真的想一想");
  let _ = seen;
  ```
  ```rust
  // 13310-13312
  Box::pin(async {
      Ok(DecisionPlan::silent().with_intent(crate::CognitiveIntent::noop()))
  })
  ```
- **反例**：`PlannedProcessingOutcome::Planned` 对 `SILENT` 与 `SPEAK` 都成立，而这个 stub **恒返回 `DecisionPlan::silent()`**。把到期那一轮的表达判定改成沉默（例如让 `expression_lets_the_model_through` 对到期事件也按住）：`calls == 1` 仍成立、`matches!(… Planned { .. })` 仍成立 → **全绿**，而这条用例的标题与文档声称的"然后是 SPEAK"没有任何断言守着。`RecordingModel` 记下的 `PlannerInput`（`:13306-13309`）在同一行被 `let _ = seen;` 丢掉，本该用来断言"这一轮拿到的是那件到期线索的上下文"。
- **建议修法**：让到期轮的 stub 返回 `DecisionDisposition::Reply` 并断言 `plan.disposition`/`actions` 里有一条投递成功；把 `seen` 用起来（断言 `activated_open_loops` 含那条线索）或删掉这个变量与 `RecordingModel` 的 recorder，别留着"看起来在测"的样子。
- **确定性**：`已复核`

### [low] `tick_owners` 的"最近优先"没有任何多归属用例

- **位置**：`:1575-1587`（有界 LRU）、`:1851-1859`（`tick_scope` 取 `.iter().rev()`）、`:1734`/`:1924`（`take(MAX_TICK_OWNERS_REVIEWED)`）；相关用例 `:13895-13981`、`:14610-14683`、`:15372-15465`、`:15472-15510`、`:15517-15560`
- **证据**（原文引用）：
  ```rust
  // 1851-1856
  fn tick_scope(&self) -> Option<crate::MemoryScope> {
      self.tick_owners.iter().rev().find_map(|owner| match owner {
          crate::Owner::Conversation(conversation_id) => {
              Some(crate::MemoryScope::Conversation(*conversation_id))
  ```
- **反例**：去掉 `:1852` 的 `.rev()`（改成"最久没出现过的那个会话优先"）→ 6 处 `run_due_ticks` 的调用点每个都只登记过**一个**归属，全部照绿。后果是维护那一拍的记忆痕迹落盘（`settle_memory_traces` → `tick_scope`）与离线想事都作用在"最久没出现过的会话"上：她复盘、衰减的是已经没人说话的会话。
- **建议修法**：用两个会话（只有后者关联未结之事），跑一拍维护，断言 `TestTraceStore` 里被写回的是后者。
- **确定性**：`已复核`

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P2 §3 [medium]「被取消的一轮已经把声明预期登记进 Executive，没有任何路径撤回」 | 撤回逻辑**已修**（`withdraw_plan_expectations` 覆盖声明预期），但**本片没有能守住该修复的测试** | 代码已修 / 回归网缺失（见 finding 2） | `runtime.rs:3534`、`:3583`、`:10922-10949`、`:11067-11079` |
| P2 §3 [medium]「到期线索 `due_terminal_non_success` 不区分是不是投递动作」 | **仍在**：`:3733-3735` 置位处没有 `action_delivers_to_target(&proposed)` 前置，`:3846` 该标志优先于投递分支；本片无混合用例 | 仍在（重报，已验证）→ 本片把它落成 finding 1 | `runtime.rs:3733-3735`、`:3846-3859` |
| P2 §2 [high]「预期登记去重键与调用方判据不一致 → 一个计划只有第一条预期被登记」 | **已修**：每个意图一个 `ActionId::new()`，且 `every_tool_call_in_a_plan_gets_its_own_prediction` 的断言能红 | 已修 | `runtime.rs:2649-2659`；用例 `:10961-11009` |
| P2 §3 [medium]「会话被 LRU 淘汰后重建，版本号回到 1，`is_snapshot_stale` 撞号」 | 判据在 `working_state.rs`（非本片）；本片**没有任何测试**把 `RuntimeConfig.working_state.max_conversations` 调小，因此本片看不到这条路径 | 仍在（非本片；本片无覆盖） | `runtime.rs` 测试模块 0 处 `max_conversations`（配置字段在 `:182`） |

## 3. 已确认不是问题（有价值的否定结论）

1. **测试间没有共享可变状态**：122 条用例各自构造 runtime 与 fake store；模块内没有 `static mut`/`OnceLock`/`lazy_static`，没有 `std::env::set_var`（唯一 `static` 命中是 `Vec<&'static str>` 类型标注），也没有跨用例的执行顺序依赖。多线程 fake 一律用 `Mutex` + 显式 `expect("… lock")`。
2. **真实时间等待只有一处**：`SlowMindProvider` 的 50 ms（`:7474`）——已单列为 finding 3。其余 `Duration`（`:9012-9026`、`:15153-15157`、`:13895-13902` 等）都是纯函数入参或显式传入的 `now`，符合 core"时间由调用方传入"的契约。
3. **数据擦除那一段（`:12458-12850`）判据扎实**，不需要再加东西：FIFO 屏障用的是"后续事件**不得**被观察到"（`:12758-12759` `assert_eq!(recv(), Some(unrelated_id)); assert!(try_recv().is_err())`）而不是"数量对得上"；擦除作用域既有负例（`:12543-12552` "擦掉的作用域不该还有误差压力"）又有正例（`:12553-12561` "擦除不能顺手清掉别人的误差"）；批量擦除断言每个陈旧 canonical id 都被覆盖（`:12818-12819`）。
4. **`erasure_barrier_blocks_derived_events_by_trusted_actor`（`:12647-12687`）不是"手搓状态"式的假测试**：它直接构造 `super::DataErasureState` 私有字段看似可疑，但该形态与 `begin()` 真实产出的形态一致（`:852-855` 同时写 `blocked_conversations` 与 `conversations_by_person`），而且规则与两条反例（别的 actor、没有 actor）都断言了。我另外查了"person 擦除与 conversation 擦除重叠会不会互相解锁"：`begin`（`:825-832`）与 `begin_conversations`（`:876-883`）双向都拒绝已阻塞的会话，所以 `end`（`:859-867`）的无条件 `remove` 不会提前解封，没有漏洞。
5. **测试 fixture 里的宿主词汇不按泄漏计**：`:8435`、`:12392`、`:12432` 的 `"qq-message:42/43"` 是 fake 端口回执里的外部引用字符串。P1 §4 已定过口径（测试 fixture 不计宿主泄漏），本片沿用，不报。
6. **以下强用例我逐条核过，双侧/反例成对，不必再动**：`state_update_targets_are_preflighted_before_any_store_mutation`（`:12149-12246`）、`an_unreadable_person_state_is_never_written_back_as_a_default`（`:12017-12061`）、`an_ordinary_turn_never_creates_a_durable_goal`（`:6926-6986`，两侧断言）、`the_calibration_ledger_survives_a_restart`（`:14610-14683`）、`maintenance_settles_decayed_memory_traces`（`:13895-13981`，含"没沉的一条都不写"）、`a_quiet_afternoon_still_runs_reflection_and_maintenance`（`:15372-15465`）、`custom_cognitive_parameters_change_production_behaviour`（`:15775-15867`，高低门槛两侧）、`her_traits_move_the_impulse_the_model_receives`（`:13548-13649`，三方严格序）、`a_must_handle_message_is_never_swallowed_by_the_expression_gate`（`:14177-14256`，同场景 0 次/1 次调用对照）、`a_task_that_read_foreign_text_may_still_reply`（`:7242+`，同一轮里"回复必须送达"与"对外写必须被挡"同时成立）。

## 4. 未决线索（未升级为 finding）

1. **`conversation_data_erasure_purges_state_and_discards_late_feedback_in_fifo`（`:12690-12770`）的"晚到反馈被丢弃"是靠"未观察到"证明的**，没有断言"如果它被观察到了会怎样"。要定性需要一条对照：同一份输入、屏障关掉时那两条晚到事件**确实**被观察到。缺这条就无法排除"它们只是被别的机制顺手挡掉了"（例如队列优先级）。目前按 `try_recv().is_err()` 与状态清空两条看，证据链是自洽的，故不升级。
2. **`tool_notification_policy_controls_follow_up_message_cadence`（`:9335-9416`）只枚举了 `Each` 与 `EachAndFinal`**，没有 `Final` 这一档的端到端对照（`Final` 的聚合在 `:9559-9637` 有单独用例）。这两条是否等价于"三档全覆盖"我没有读到能定性的证据，未升级。
3. **`TestMemoryStore`（`:8452-8500`）的 `recall` 恒返回恰好一条人造记忆、`forget` 恒 `Ok(false)`**，`TestOpenLoopStore::get` 恒 `Ok(None)`（`:8630-8632`）。这类"恒真 fake"本身不算错（它们只做记录器），但任何依赖 `forget` 返回值或 `get` 命中的生产分支在本片都不可能被区分。需要父 agent 判断：是否有一条**真实端口契约**（`ports.rs` 文档）要求 fake 至少能表达"删掉了"这一结果。
4. **`an_unanswered_conversation_expectation_is_reported_as_missing`（`:6486-6533`）直接用 `runtime.process_event(unrelated)`（一个 `IdleTick`）来触发到期结算**，而没有走 `process_event_with_planner*` 入口那条回合开始时的 `settle_due_expectations()`（`:3411`）。两条路径今天等价，但如果将来只在回合入口结算，"任何事件路过都结算"这条注释（`:6512-6514`）就与实现分叉，而这条用例不会红。未升级（需要先确认产品口径：到期结算应该挂在"时辰"还是"任何事件"上）。
