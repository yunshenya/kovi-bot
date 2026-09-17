# 分片：runtime-2

**覆盖**（逐行读过，非抽样）：

- `crates/yunxi-core/src/runtime.rs:2900-4410`（本片主体，逐行；4400-4410 为阅读重叠区）
- `crates/yunxi-core/src/runtime.rs:2460-2900`（分片交接段：`register_expectation` / `register_conversation_expectation` /
  `register_plan_expectations` / `withdraw_plan_expectations` / `has_working_memory` / 工具预算账本）
- `crates/yunxi-core/src/runtime.rs:4415-4560`（`apply_state_updates` 尾段，为核错误早退路径）
- `crates/yunxi-core/src/runtime.rs:4985-5075`（幂等键与 `validate_due_open_loop_context`，为核派发中途 `Err`）
- `crates/yunxi-core/src/runtime.rs:5266-5465`（派生事件助手，为核 `Result`/`ProcessingOutcome` 混用）
- `crates/yunxi-core/src/runtime.rs:808-940`（`DataErasureState`）、`:1600-1700`（`next_tick_at`/`run_due_ticks`）、
  `:2770-2830`（预算与跟进队列助手）
- 交叉证据（只读，为把因果链走通）：`executive/mod.rs:283-393`、`:465-586`；`executive/expectation.rs:45-59`、`:271-276`；
  `calibration.rs:142-152`；`intent.rs:228-258`；`action.rs:68-80`；`cognitive_tick.rs:330-426`；`driver.rs:380-500`
- 生产/测试边界：`runtime.rs` 的 `#[cfg(test)]` 起于 5035，本片 2900-4410 全是生产代码

**基线**：d130798

---

## 1. findings

### [medium] 预期登记之后的**每一条错误早退路径**都不撤回预期：假"工具落空"校准读数 + 幽灵声明预期（新发现；上一轮报的取消路径已修，这是它的残余）

- **位置**：`crates/yunxi-core/src/runtime.rs:3534`（登记）、`:3547-3555`、`:3598-3624`、`:3846-3859`（四条早退）；
  撤回只有两处：`:3537`、`:3583`
- **证据**（原文引用）：

  ```rust
  // :3534  登记发生在所有预检之后、第一条动作派发之前
  let plan_expectations = self.register_plan_expectations(&planner_event, &plan);
  // :3547-3555  紧接着就可能 Err 返回，且不撤回
  let applied_state_updates = match self
      .apply_state_updates(&input, &plan, deferred_due_resolution)
      .await
  {
      Ok(applied) => applied,
      Err(error) => {
          return Err(error);
      }
  };
  ```

  对照唯一的两处撤回（都只在守卫取消路径上）：

  ```rust
  // :3535-3537
  if guard.is_some_and(|guard| !guard()) {
      // 这一轮一条动作都不会发出去：刚登记的预期当场收回，不留悬空预期。
      self.withdraw_plan_expectations(&plan_expectations);
  // :3583（循环内被顶替）
  self.withdraw_plan_expectations(&plan_expectations);
  ```

- **触发条件**：一次回合里 `planner.plan` 成功（因而登记了预期），随后任一处 `Err`：① `apply_state_updates` 失败
  ——最现实的是宿主端口写失败（`services.affect.set` / `open_loops.resolve` / `goals.create` 的 `map_err`，
  `:4380-4382`、`:4448-4454`、`:4481-4483`），确定性的一种是"装了 planner、没装 `CoreServices`"的宿主
  （`:4351-4357`、`:4437-4443` 直接 `Err("Core services are unavailable")`，而 `planner_input_with_context`
  在 `:3991-3993` 明确支持这种宿主）；② 循环内 `propose_action` / 幂等键 / 预留预算失败（同 P2 已报的丢前缀形状）。
- **后果**（对每一类预期分别成立，都走通了）：
  1. **工具预期被记成假落空。** 它们带了 `for_trace(root)`（`:2677`），回合末 `release_tool_budget_root_if_terminal`
     （`:3418` → `:2882-2883`）会 `settle_trace_expectations(root)`；该函数对每条 `violate()`（`executive/mod.rs:484`）
     → `Violated` → `CalibrationOutcome::from_status` 折成 `Missed`（`calibration.rs:145-149`）。**这一次工具一次都没被调用**，
     却给工具记了一笔"不准"——正是 `withdraw_expectations` 文档（`executive/mod.rs:547-553`）点名要避免的那件事。
  2. **声明预期变成幽灵。** 它们不带 `for_trace`（`:2724-2729` 只 `Expectation::new(...)`，没有 `.for_trace(root)`），
     而 `settle_trace_expectations` 对 `trace_root() != Some(root)` 直接 `continue`（`executive/mod.rs:481-483`）
     → 永久留在 pending：占着 per-scope 配额（`executive/mod.rs:385-387`），随后或被无关事件"兑现"成 `Satisfied`，
     或按钟 `Expired` → 社交域预测误差（`PredictionError::from_resolved` + `moves_affect`，`runtime.rs:1387-1396`）
     ——**为一次根本没发生的交流给她记一记情绪**。
- **建议修法**：把登记下沉到 `apply_state_updates` **成功之后**、第一条动作派发之前（`:3531-3533` 的约束是
  "任何东西派发之前"，而状态更新不派发，因此这个下移不违反该约束），消掉 ①；②那三条 `Err` 按 P2 #357 的建议
  改成"返回已执行前缀 + 失败结果"，或让 `impl` 包装层在 `result.is_err()` 时撤回登记（需要把已登记 id 带出来）。
- **确定性**：`已复核`（错误触发点、结算链、`Missed` 映射三处均逐行核过；旧撤销路径已由 `6f742a8` 接在守卫两支上，
  本条是同一族在错误分支上的残余）

### [low] 预期去重键与调用方判据**仍然不一致**，但方向反转：两边现在都永不命中，文档承诺的"同一件事不重复登记"完全失效（新发现；旧 key 冲突已修）

- **位置**：`crates/yunxi-core/src/runtime.rs:2659`、`:2725`、`:2477-2482`、`:2509-2514`；登记侧 `executive/mod.rs:366-374`
- **证据**（原文引用）：

  ```rust
  // 调用方现在每次都铸一个新 id（工具预期 :2659 / 声明预期 :2725）
  let source_action_id = crate::ActionId::new();          // :2659
  crate::ActionId::new(),                                  // :2725（声明预期）
  // 而守卫比的是"这个 id + 这个模式"
  if self
      .executive
      .has_pending_expectation(expectation.source_action_id, &expectation.expected_event)
  {
      return Ok(false);
  }
  ```

  `ActionId::new()` = `Self(Uuid::new_v4())`（`action.rs:70-72`），登记侧去重键是 `(source_action_id, scope)`
  （`executive/mod.rs:366-374`）——两处都要求 id 相等，而 id 每次都是新的。
- **触发条件**：任何一次登记（不必运行期输入，代码级成立）。
- **后果**：`register_conversation_expectation` 的文档承诺（`:2501-2503` "An equivalent pending expectation is not
  registered twice, so a conversation that keeps restating one wish cannot spend the tracker's bounded quota on it"）
  与 `has_pending_expectation` 的文档（`executive/mod.rs:283-288`）**都不再成立**：逐轮重复声明同一条愿望会逐条登记，
  直到占满 `expectation_limit` / `MAX_EXPECTATIONS`，此后真正的预期在 `:2733` 被 `Ok(false)` 静默拒收（无日志无计数）。
  旧 finding（P2 high #32"一个计划只有第一条被登记"）的症状已被 `6f742a8`（一意图一 id）修掉，代价就是本条：
  连计划内的重复保护也一起没了。
- **建议修法**：在登记侧把 `expected_event` 并进去重键（与 `has_pending_expectation` 对齐），或把 `ActionId` 从
  "每次新铸"改成"由 (root, intent_index/声明下标) 确定性派生"，让跨轮重复可被识别；同时给 `Ok(false)` 加一个计数/日志，
  否则配额满永远是静默的。
- **确定性**：`已复核`（死守卫是代码级事实；"逐轮重复声明"这一步依赖模型行为，未在树内取得实证）

### [low] 效果上限拒绝的 `Act` 仍然**先扣掉一格工具预算**：预留不在它自己承诺的"紧邻派发"处（新发现）

- **位置**：`crates/yunxi-core/src/runtime.rs:3620-3624`（预留）与 `:3634-3654`（上限裁决）顺序
- **证据**（原文引用）：

  ```rust
  if matches!(&proposed, crate::ProposedAction::Act(_))
      && let Err(error) = self.reserve_tool_actions(&planner_event, 1)
  {
      return Err(error);
  }
  // ……中间没有 await，紧跟着就是 Core 自己的效果上限裁决，判否后 continue
  if let crate::action::ActionClass::Act { tool_name } = proposed.classify()
      && let Some(effect) = arbiter.config().capabilities.effect_of(tool_name)
      && !effect.within(round_effect_ceiling)
  ```

  而 `reserve_tool_actions` 的文档写的是 "Reserves one or more tool-action budget units **immediately before
  dispatch**"（`:2950-2952`）。
- **触发条件**：任务读过外部材料（`foreign_text_roots`，`:2602-2604`）或上一步失败（`:2609-2615`）→ 本轮
  `round_effect_ceiling` 收紧，而计划里仍有一条 `Act`。
- **后果**：这条动作一条都没派发，账本却 `*entry += requested`（`:2981-2985`）；此后 `effective_tool_actions_used`
  读到的就是被虚耗的值，`tool_actions_remaining`（`:3498`）随之变小，剩余为 0 时 `Act` 直接从能力表里被过滤掉
  （`:3503-3521`）——任务会因"被拒绝的动作"更早失去工具。
- **建议修法**：把 `reserve_tool_actions` 移到上限裁决之后（真正的紧邻派发处），或在上限判否的那个分支里归还这一格。
- **确定性**：`已复核`（顺序、账本写入、能力过滤三处逐行核过）

### [low] `planner_input_with_context` 的服务容器早退把**纯本地推导**的念头与预测误差一起挡掉，与同文件自己给的理由矛盾（新发现）

- **位置**：`crates/yunxi-core/src/runtime.rs:3991-3993`（早退）对照 `:3978-3989`（刻意放在服务容器之前的理由）、
  `:4119-4123`、`:4129-4145`、`:4146-4154`（被挡在后面的本地量）
- **证据**（原文引用）：

  ```rust
  // :3978-3980 的理由：这几项不依赖 store，没 store 的宿主同样该看得见
  // 它挂在**服务容器之前**：这几项要么是 runtime 自己记的账，要么来自
  // 宿主装进来的来源，都不依赖 store——一个没有 store 的宿主同样该看得见
  // "这个工具她最近老用不准"。
  ...
  let Some(services) = self.services.as_ref() else {
      return input;                                   // :3991-3993
  };
  ```

  而 `prediction_errors = self.predictions.salient_for(...)`（`:4119-4123`，账本在 runtime 自己手里）、
  `crate::think(...)`（`:4129-4139`，纯函数）、`self.offline_thoughts`（`:4143-4145`）全在这条早退之后。
- **触发条件**：装了 `Planner`、没装 `CoreServices` 的宿主（`:3952-3955` 的文档明确欢迎这种"迁移期"宿主）。
- **后果**：该宿主的每一轮 `PlannerInput` 都 `thoughts` 空、`prediction_errors` 空——"她此刻想到什么"这条纯本地回路
  静默消失，而同一函数紧邻的校准/自我评估却被特意提到了门外以免受影响。
- **建议修法**：把 `prediction_errors` / `think` / `offline_thoughts` / 这几条 `with_*` 移到 `services` 早退之前，
  与校准那一段同一个位置。
- **确定性**：`已复核`

### [high] 到期线索结案失败时 `?` 直接返回，**已投递的消息连同 `actions`/`feedback` 一起丢掉** —— **重报，已验证**（旧 P2 high，行号平移）

- **位置**：`crates/yunxi-core/src/runtime.rs:3846-3859`（旧报告记在 `:2022-2028`）
- **证据**（原文引用）：

  ```rust
  if due_delivery_attempted && all_due_deliveries_succeeded {
      self.resolve_due_open_loop(&input, applied_state_updates)
          .await?;                       // :3853-3855
  } else {
      self.defer_due_open_loop_without_schedule(&input, applied_state_updates)
          .await?;                       // :3857-3858
  }
  ```

  而 `Ok(PlannedProcessingOutcome::Planned { actions, feedback, .. })` 到 `:3862-3867` 才构造，
  `record_planner_decision` 在 `:3861`。
- **触发条件 / 后果**：同旧报告（投递已跨过端口边界、open-loop 存储写入失败 → 宿主只收到 `PlannerError`，
  撤回联动、记忆写回、续聊生命周期全不落）。仓内测试 `delivered_due_replay_retries_resolution_without_redelivery`
  仍是该时序的复现夹具。
- **建议修法**：把这两条结案失败降级成 `ActionResult`/反馈里的失败结果，不要在派发循环之后让 `?` 直接返回。
- **确定性**：`已复核`（重报：代码原样仍在，只是行号从 2022 平移到 3846；本次复核了新行号与调用链）

### [medium] 多意图计划在派发中途遇错时 `Err` 直接返回，已投递前缀被丢弃 —— **重报，已验证**

- **位置**：`crates/yunxi-core/src/runtime.rs:3598-3624`（旧报告记在 `:1771-1797`）
- **证据**（原文引用）：

  ```rust
  let mut proposed = match intent.propose_action() {
      Ok(proposed) => proposed,
      Err(error) => {
          return Err(PlannerError::InvalidOutput(
              PlannerOutputValidationError::InvalidIntent(error),
          ));                                  // :3600-3604
  ```

  同形状的还有 `apply_planned_action_idempotency` 失败（`:3611-3619`）与 `reserve_tool_actions` 失败（`:3620-3624`），
  三者都在 `actions.push(result)`（`:3794`）之后可能触发。
- **可达性补正（本轮新增证据，对旧结论有收窄）**：`Planner::plan` 在返回前会跑 `output.validate()`
  （`planner.rs:2161` → `DecisionPlan::validate` → `intent.validate()`，`planner.rs:2033-2037`），
  **所以"仓内自带 planner + 模型后端"这条路上，能过预检的计划其 `propose_action()` 不会再失败**；
  这条路径对自实现 `Planner` 的宿主（trait 不强制校验）仍然成立。
- **后果**：同旧报告（已发消息的投递登记/撤回联动/记忆写回不落，core 把"部分成功"报成"整体失败"）；
  另外叠加本片 F1——这三处 `Err` 也都不撤回已登记的预期。
- **建议修法**：派发开始后的任何 `Err` 都改成返回已执行前缀 + 失败结果。
- **确定性**：`已复核`（行号、三条 `Err`、`planner.rs` 的预校验均逐条核过）

### [medium] 工具预算的预留用硬编码上限、预检用配置上限 —— **重报，已验证**

- **位置**：`crates/yunxi-core/src/runtime.rs:2931-2948`（预检，`self.tool_action_budget()`）对照 `:2963-2970`（预留，
  `MAX_TOOL_ACTIONS_PER_TRACE`）
- **证据**（原文引用）：

  ```rust
  if requested > self.tool_action_budget().saturating_sub(used) {   // :2938 预检：配置值
  ...
  if requested > MAX_TOOL_ACTIONS_PER_TRACE.saturating_sub(used) {  // :2963 预留：常量 32
  ```

- **触发条件 / 后果**：同旧报告（`task_budget.max_tool_actions = 33..=128` 合法，某根累计用满 32 次后，
  预检放行的回合在预留处整轮判失败，并丢掉已派发前缀；错误文案 `maximum: 32` 与配置矛盾）。
- **建议修法**：预留改用 `self.tool_action_budget()`（`TaskBudget::validate` 拒绝 `> MAX_TOOL_ACTIONS_PER_TRACE`
  也可以），错误里的上限取真实值。
- **确定性**：`已复核`

### [medium] 到期线索：`due_terminal_non_success` 不区分"是不是投递动作"，已成功送达的提醒被判成"这轮没办成" —— **重报，已验证**

- **位置**：`crates/yunxi-core/src/runtime.rs:3733-3735`（置位，无投递前置）对照 `:3736-3742`（投递判定有前置）
- **证据**（原文引用）：

  ```rust
  if due_open_loop.is_some() && terminal_non_success {
      due_terminal_non_success = true;                  // :3733-3735
  }
  if due_open_loop.is_some() && action_delivers_to_target(&proposed) {
      due_delivery_attempted = true;                    // :3736-3738
  ```

  收尾处 `:3846` 的 `due_terminal_non_success` 分支优先于 `:3849-3859` 的投递分支。
- **触发条件 / 后果**：同旧报告（同一计划里既有投递成功的 Speak 又有终态失败的 Act → 走
  `defer_due_open_loop_without_schedule`，线索被重新打开且永不再排期）。
- **建议修法**：`:3733` 加 `action_delivers_to_target(&proposed)` 前置。
- **确定性**：`已复核`

### [low] 派发结果分支体只剩注释：能力释放调用被删除后留下空 `if` 块与一段说它还在的注释 —— **重报，已验证**（死代码）

- **位置**：`crates/yunxi-core/src/runtime.rs:3663-3681`（旧报告记在 `:1834-1852`）
- **证据**（原文引用）：

  ```rust
  {
      // Rejections, port failures, and deferred outcomes can all
      // leave a host-side capability live. Release is idempotent and
      // only disarms still-Prepared host state. ...
  }                                                     // :3675-3681 空块
  ```

- **触发条件 / 后果**：同旧报告（读代码即见；条件与注释描述的行为都不存在）。
- **建议修法**：整块删除，或把注释改成"预留由宿主按租期回收"。
- **确定性**：`已复核`

---

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P2 high（预期去重键 vs 调用方判据） | 一个计划只有第一条预期被登记 | **已修**（`6f742a8` 一意图一 id）；去重键本身仍不一致，副作用反转见本片 F2 | `runtime.rs:2659`、`:2725` vs `:2477`、`:2509` |
| P2 medium（幽灵预期） | 被取消的一轮登记的声明预期没有撤回路径 | **部分已修**：仅守卫两处撤回；四条错误早退仍不撤回 → 见本片 F1 | 撤回 `:3537`、`:3583`；缺口 `:3547`、`:3600`、`:3611`、`:3620` |
| P2 high（结案失败丢前缀） | 到期线索结案失败时已发消息随 `?` 丢失 | **仍在** | `:3846-3859` |
| P2 medium（多意图中途非法意图） | 派发中途 `Err` 丢掉已投递前缀 | **仍在**（可达性对内置 planner 收窄，见该条） | `:3598-3624` |
| P2 medium（预留硬编码 32） | 配置上限在预留阶段被常量截断 | **仍在** | `:2963` vs `:2938` |
| P2 medium（due_terminal_non_success） | 不区分投递动作 → 已送达的提醒被判没办成 | **仍在** | `:3733-3735` |
| P2 low（空 `if` 块） | 能力释放调用被删后留下空块与注释 | **仍在** | `:3663-3681` |
| P2 high（全 Noop + ResolveOpenLoop 零投递结案） | `requires_delivery` 前置让空计划当场结案 | **仍在**（判据在 planner 侧助手；本片复核了当前实现） | `:5150-5170` |

---

## 3. 已确认不是问题（有价值的否定结论）

- **守卫的进出是成对的。** 三个检查点（`:3456` 规划前、`:3535` 派发前、`:3572` 每次跨边界前）覆盖了
  "规划之后"到"每一跳"的全部区间，而检查点与 `arbiter.dispatch_with_timeout`（`:3660-3662`）之间
  **没有任何 `await`**，不存在"检查通过后在让出点被置否"的窗口。
- **`wait_for_work` 不会自旋、不会丢唤醒。** `next_tick_at` 与 `run_due_ticks` 内的 `due_at` 用同一组过滤
  （`activity.allows` + `interval`，`cognitive_tick.rs:388-399`、`:414-425`），跑过的那一拍 `mark_ran`
  立刻不再 due；`allows` 在三种活动态下都至少放行一拍（`:98-104`），所以 `deadline` 永远拿得到，
  不存在"到点却不 due → 热循环"。超时用的是 `tokio::time::timeout(_, receiver.recv())`，mpsc `recv` 取消安全，
  且已取出的命令落在 `probed_commands`（`:3122-3123`），超时不吃消息——`:3109-3110` 的注释与实现一致。
- **`process_next` / `process_next_with_event` 的队列语义正确。** 空 → `None`；关闭 → `EventWait::Closed` → `None`；
  擦除窗口内的命令退回阻塞事件（`:3113-3119`）就地丢弃（`:3150`），不污染后续事件序。
- **`record_expression` 不会被工具结果冒名。** `WorldEventKind::ActionSucceeded` 的唯一生产者是
  `ExpressionOutcome::Delivered`（`:5330-5334`），工具成功走 `ToolCompleted`，所以 `process_event` 里
  "投递成真才记账"（`:3237-3251`）成立。
- **`has_working_memory` 只是 `task_count() > 0`**（`:2770-2772`）；`tasks` 只由 `update_task` 的
  `entry().or_default()` 建（`cognitive_state.rs:482`），`observe_event` 不建条目——所以只观察不规划的宿主
  （`driver.rs:481-485` 不调释放函数）也不会漏工作记忆。
- **`reserve_tool_actions` 里那个 `expect`（`:2981-2984`）不是 panic 面**：`touch_tool_budget_root` 返回 `true`
  只有"已存在"与"刚插入"两条路（`:2906-2929`），两条都保证 key 存在。
- **数据擦除窗口不会永久屏蔽某人**：`begin` 有容量上限（`:820-839`），`end` / `end_conversations` 会移除
  `blocked_conversations`（`:859-867`、`:902-911`），`blocks` 只按人/会话/actor 命中（`:913-937`）。
- **`apply_state_updates` 不是事务是**有意**的**，且已写在代码里（`:4332-4334` "fail-fast commits … instead of
  pretending the batch is transactional"），并把已应用条数带进错误文案——不按缺陷记。

---

## 4. 未决线索（未升级为 finding）

1. **跟进队列溢出时可能对"当前 root"提前结算。** `enqueue_tool_follow_up` 在队列满时挤掉队首，并对**被挤掉那条的
   root** 调 `release_tool_budget_root_if_terminal`（`:2846-2857` → `:2866`）。若被挤掉的恰好属于当前回合的 root
   且该 root 已无其它 pending（`:2867-2869` 的前置不成立），当前任务会在回合中途被 `end_task` 并把 root 记进
   `closed_tool_budget_roots`，随后同一循环的下一条 `Act` 会在预留处 `return Err`（`:2972-2980`）→ 已派发前缀被丢。
   需要同时满足"队列满（128）+ 队首同 root"，我没能构造出生产时序，**缺什么证据**：一次真实的
   `MAX_PENDING_TOOL_FOLLOW_UPS` 打满的时序（或一个钉住该交错的用例）。
2. **登记失败被 `unwrap_or(false)` 合并成"没登记"。** `register_plan_expectations` 的两处（`:2682`、`:2731-2733`）
   把 `Err`（`Expectation::validate()` 失败，`executive/expectation.rs:271-276`：模式文本为空或 > 2048 字节）
   与 `Ok(false)`（配额满 / 重复）折成同一个"静默不登记"，无日志无计数。仓内 QQ 宿主的声明预期只产
   `EventType(MessageReceived)`（`planner.rs:1930-1939` 的 pattern 映射），要走 `ExpectHostEvent{kind:""}`
   需要第二个宿主的 `ModelBackend`。**缺什么证据**：宿主侧是否存在不校验 kind 文本的解析路径。
3. **擦除窗口内两处口径不同**：`has_pending_command_event` 的注释说被挡的事件"留在原地、下次探测时可用"
   （`:3056-3057`），而 `wait_for_event` 一旦弹出被挡事件就丢弃（`:3146-3151`）。同一事件先被 `has_pending_event`
   探到还是先被 `wait_for_event` 取到，结局不同。丢弃本身对"擦除窗口内的入站"是合理口径，因此未升级为 finding，
   但两条注释应当统一措辞。
