# 分片：runtime-a

**覆盖**：`crates/yunxi-core/src/runtime/mod.rs` **1–8343**（逐段读完：1–1200、1200–2291、2292–3389、3390–4443、4444–5543、5544–6543、6544–7443、7444–8343；生产代码 1–5427 全部读完，测试模块 5428–8343 读完，8344 以后归 `runtime-b`）。
另读了 `crates/yunxi-core/src/runtime/invariants.rs`（165 行，全读）与交叉证据 `plugins/model/src/yunxi/open_loop_store.rs:574-800`（走调用链用，非本片）。
**基线**：536ee99349241e82de7a445534c7710df07f92b3

## 1. findings

### [medium] `traced_events` 只插不删：每个走到表达闸门的事件永久占一个 EventId（新发现）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:711`、`:985`、`:2183-2185`
- **原文**：
  ```rust
  fn absorb_memory_trace(&mut self, event: &WorldEvent, pass: &ExpressionPass) {
      if !self.traced_events.insert(event.id()) {
          return;
      }
  ```
- **因果链**：入站消息 → `process_event_with_planner(_and_actions)` → 注意力 `Attend/MustHandle` → 表达判定给出 `ExpressionGate::Assessed` → `absorb_memory_trace`（`:3351`、`:3505` 两个调用点）→ `:2184` 把 `event.id()` 插进 `traced_events`。全仓 `grep -rn "traced_events" --include=*.rs .` **只有 3 处命中**（声明 711、初始化 985、插入 2184），没有 `remove`/`clear`/`retain`，也没有任何容量闸门（对比同结构里其它集合一律配了 `MAX_*` + `*_order`）。→ 进程寿命内每处理一条入站消息就永久多一个 `EventId`（16 字节 + HashSet 开销），不落库、不影响功能、也永远不会被剪。
- **为什么算问题**：字段自己的注释（`:706-710`）说明它只服务一件事——"同一个事件走了两条路会被吸收两次"。那是个**一轮之内**的窗口，却用"永不清理"来实现，等于把一个回合级的去重标记做成了进程级的驻留账。§3 判据里的"自持资源耗尽"不成立（速率与流量成正比、不自我加速），但它是确定的资源泄漏，且修复成本极低。
- **建议**：把 `traced_events` 换成按 trace root 的生命周期管理（`release_tool_budget_root_if_terminal` 里随 `delivered_roots`/`foreign_text_roots` 一起 `remove`），或退化成"当前轮事件 id"的单值比较。

### [low] `tool_action_budget_order` 仍然只写不读：旧账记为"已修"，实际只是自我维护（新发现）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:664`、`:2905-2918`、`:2921-2944`
- **原文**：
  ```rust
  if let Some(position) = self
      .tool_action_budget_order
      .iter()
      .position(|existing| *existing == root)
  {
      self.tool_action_budget_order.remove(position);
  }
  ...
  self.tool_action_budget_order.push_back(root);
  ```
- **因果链**：`reserve_tool_actions`（`:2987`）→ `touch_tool_budget_root` → 每次 `Act` 意图对这个 `VecDeque` 做一次 O(n) 扫描 + move-to-back（`:2926-2932`、`:2942`），释放路径再 `retain` 一次（`:2906-2907`）。全仓 grep `tool_action_budget_order`：**只有这 4 组写入点**，没有任何 `front()` / `pop_front()` / 迭代消费。而"挑受害者"这件事在 `:2934-2938` 被明确否决：`// Existing roots are never evicted`，满了就拒新 root。→ 这个顺序结构**永远不参与任何判定**，唯一的作用是被自己维护；它挡不住任何东西，也不减少任何东西。
- **为什么算问题**：`docs/review-2026-09-17/review-P2.md:727-729` 把"`tool_action_budget_order` 只写不读"记为**已修**，依据是"现在被真实读取（`:1296-1303`）"——那一处正是今天的 `:2926-2932`，即"为了维护它自己而读它"。这是我这一片里唯一一条与旧账"已修"结论相反的核对结果，所以单列。
- **建议**：删掉该字段与两处维护代码（连同 `:2906-2907` 的 `retain`）；若本意是未来做 LRU 淘汰，就在 `:2934` 用它选受害者，别让它空转。

### [low] `RuntimeConfig` 只放行 `cognitive` / `ticks`；`ThoughtTuning`、`TraceTuning`、`AffectTransition` 在生产里永远是 `default()`（新发现）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:186-208`（配置面）、`:978`、`:984`、`:988`、`:1677`、`:3231`、`:4339`
- **原文**：
  ```rust
  thought_tuning: crate::ThoughtTuning::default(),
  trace_tuning: crate::TraceTuning::default(),
  affect_transition: crate::AffectTransition::default(),
  ...
  crate::AffectTuning::default(),   // :1677 / :3231 / :4339 三处内联
  ```
- **因果链**：`RuntimeConfig` 的字段只有 `event_queue_capacity / max_trace_depth / working_state / task_budget / cognitive / ticks`；`CognitiveRuntime` 的 `with_*` / `set_*` / `install_*`（`:1014-1180`）里没有任何一个碰这三张表；`CoreServices`（`adapter/ports.rs:216-232`）也不带它们。全仓 grep：`thought_tuning`、`trace_tuning`、`affect_transition` 作为字段名在 `runtime/mod.rs` 之外 **0 命中**，`ThoughtTuning` / `TraceTuning` 类型在 `plugins/` 下 **0 命中**。→ 念头生成/衰减的判据表、痕迹衰减与升格的判据表、预测落空折成情绪演化的判据表，**在生产里全部取死值**；其中 `AffectTuning` 更是被内联写了三遍，连一个字段都没有。
- **为什么算问题**：同一个 struct 自己的文档（`:196-200`）把这件事定义为缺陷并已修过一次：*"在此之前这几个表永远取 `default()`——`set_cognitive_parameters` 全仓没有一个调用者，于是'调参'这件事在生产里根本不存在。"* 修的时候只把 `cognitive` 与 `ticks` 搬进了 `RuntimeConfig`，另外三张表留在原地。触发现象很具体：运维想"让痕迹淡快点"或"让她少想点"时没有任何入口。
- **建议**：把这三张表按 `cognitive` / `ticks` 的同一口径并入 `RuntimeConfig`（并在 `new()` 里 `validate()`），三处内联的 `AffectTuning::default()` 收进 `affect_transition.equilibrium`。

### [low] `invariants.rs` 里"不存在第二条合法到期"这句前提被宿主 store 的 SQL 证伪（新发现）
- **位置**：`crates/yunxi-core/src/runtime/invariants.rs:48-52`
- **原文**：
  ```rust
  // 代价写在明处：如果一条线索真的需要**第二次**到期（同一个 `(open_loop_id,
  // intent_index)` 再送一次），它会撞上上一次那条终态而被判 `Duplicate`。当前
  // 到期链路上没有任何路径会产生"第二条合法到期"——终态失败之后一律不再重排
  // （见 `defer_due_open_loop_without_schedule`），成功则结案或租约关闭。
  ```
- **因果链**：到期线索被投递成功但**计划没有提出 `ResolveOpenLoop`** 时 → `deferred_due_resolution` 为 `None`（`:4786-4809`）→ `:3869-3886` 既不 `resolve` 也不 `defer`，线索原样留在 store → 宿主 `claim_due_inner` 只写 `SET status='triggered', triggered_at=$1`（`plugins/model/src/yunxi/open_loop_store.rs:607`）**不清 `due_at`** → 租约过期后 `recover_stale_triggered` 把它改回 `status='open', triggered_at=NULL`（同文件 `:778` 的 `stale_recovery` + `:783-789` 的 UPDATE，`due_at` 仍未清；`:754-756` 的注释也写明"过期 → `Expired`，否则回 `Open`"）→ `claim_due` 的判据是 `status='open' AND due_at <= now`，于是**同一条线索第二次到期**，`open_loop_id` 与 `intent_index` 都不变 → 键完全相同。→ 注释里"没有任何路径"是错的；而注释上一段（`:43-47`）恰好把"租约过期后被 `recover_stale_triggered` 重新打开"列为这条稳定键要覆盖的场景——两段自相矛盾。
- **为什么算问题**：这不是重报 `runtime-3` 的行为结论（把键加上"这一次到期"反而会发重复消息，`full #11` 判误报是对的，我复核后同意）；要报的是**支撑"不修"的那句前提不成立**，而 `full #11` 的裁定正是引用这句注释。实际后果本身是有界的（第二次投递被判 `Duplicate`，`replay_terminal == Some(Succeeded)` 使 `:3716-3717` 把上一次的成功算作这一次的成功，于是结案判据仍成立），所以只定 low。
- **建议**：把这一句改成事实描述——"第二次到期确实存在（租约回收 + 计划未结案），届时靠稳定键把重复投递挡在门外，并把上一次的成功回放成本次的成功"。

### [low] `flush_prediction_affect` 的整段文档挂到了 `remember_tick_owner` 头上（新位置；`runtime-3` 报过同类的一处）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:1447-1467`、`:1833`
- **原文**：
  ```rust
  /// 把排队的预测误差落进状态里。
  ...
  /// 记下最近见过的未结之事归属（有界、去重、最近的在后面）。
  fn remember_tick_owner(&mut self, event: &WorldEvent) {
  ```
- **因果链**：`:1447` 起 18 行 `///` 讲的是 `flush_prediction_affect`（"它不是第二个 Affect 写入器 / 没有 store 时直接丢掉"），与紧邻的 `:1466` 那一行合成了一个文档块，整体挂到 `:1467` 的 `remember_tick_owner` 上；真正的 `flush_prediction_affect` 在 `:1833`，**一行文档都没有**。读者按 `remember_tick_owner` 的文档去找"排队的预测误差"会被引到错误的地方。
- **为什么算问题**：纯文档漂移（§3 low）。与 `runtime-3` 报的 `note_state_transition` / `note_startup_failure` 是**同一类、不同位置**（那一处我也复核了，仍在，见 §2 表）。
- **建议**：把 `:1447-1465` 整块移到 `:1833` 之前。

### [medium] 预期登记之后的每一条错误早退路径都不撤回预期（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:3549`（登记）、`:3552`/`:3598`（仅有的两处撤回）、`:3567-3569`、`:3613-3619`、`:3626-3634`、`:3635-3639`、`:3873-3884`
- **原文**：
  ```rust
  let plan_expectations = self.register_plan_expectations(&planner_event, &plan);
  ...
  let applied_state_updates = match self.apply_state_updates(&input, &plan, deferred_due_resolution).await {
      Ok(applied) => applied,
      Err(error) => { return Err(error); }        // :3567-3569 无 withdraw
  };
  ```
- **因果链**：登记在 `:3549` 之后，只有守卫那两支撤回（`:3552`、`:3598`）。`apply_state_updates` 失败、`propose_action()` 失败、幂等键校验失败、`reserve_tool_actions` 失败、以及 `:3873-3884` 的三个 `?`，全部直接 `return Err`。后果分两支：① 本轮计划里**靠前的 Act 意图**登记的 `ToolCompleted` 预期带 `trace_root`，回合末 `release_tool_budget_root_if_terminal`（`:3429` → `:2897`）把它们结算成 `Violated` → `record_expectation_results` 记下一次"工具落空"的预测误差与校准读数，而那个工具**根本没有被调用**；② `plan.expectations` 那条是**会话所有**（`register_conversation_expectation`，`:2519-2539`），`settle_trace_expectations(root)` 够不着它，它会带着 `window_secs`（可达 30 天）留在账上，被无关消息兑现或报成"没如期发生"。
- **为什么算问题**：`register_plan_expectations` 的注释（`:2648-2649`）写明返回 id 就是为了"一轮被顶掉时收回这一轮许下的愿"；错误路径与"被顶掉"在本轮作废这件事上等价，却没有收回。§2 契约 5（置信度四要素）里 `evidence` 必须是真证据——这里记进去的是假证据。
- **建议**：把 `apply_state_updates` 之后的整段包成一个闭包/finally，或在每个 `return Err` 前调用 `self.withdraw_plan_expectations(&plan_expectations)`（抽象成"本轮失败 ⇒ 全撤"的单点）。

### [high] 到期线索结案/重排失败时 `?` 直接返回：已经发出去的消息连同 `actions`/`feedback` 一起丢（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:3869-3886`
- **原文**：
  ```rust
  if due_open_loop.is_some() && due_terminal_non_success {
      self.defer_due_open_loop_without_schedule(&input, applied_state_updates).await?;
  } else if deferred_due_resolution.is_some() {
      if due_delivery_attempted && all_due_deliveries_succeeded {
          self.resolve_due_open_loop(&input, applied_state_updates).await?;
  ```
- **因果链**：这三行的 `?` 在**派发循环结束之后**执行（`:3586-3818` 已完成投递、`actions`/`feedback` 已填好）。`resolve_due_open_loop` 至少有两处必然可失败：store `resolve()` 报错（`:4324-4334`），以及 `planner_input_contains_open_loop` 为假（`:4310-4316`，直接线索私聊/Direct tick 那条老账）。任一失败 → `Err(PlannerError::StateUpdate)` 上抛 → 宿主收到 `Err`，`:3888` 的 `Planned { plan, actions, feedback }` 根本没被构造 → **一条已经投递成功的可见消息在宿主的账上不存在**（`record_silent_turn`），投递与撤回联动、冷却、决策记录一起丢。
- **为什么算问题**：与同一个函数里已修的取消路径（`:3587-3610` 返回"已执行的前缀"）口径相反，属同一不变量被违反。
- **建议**：把这两处 `?` 降级为"把失败记进返回的 outcome"（例如 `Planned` 里带一个 `state_update_error` 字段，或至少先构造 outcome 再补记），别让账已经记下的投递因为事后结案失败而消失。

### [medium] `expectation_subject_order` 只增不减：`MAX_EXPECTATION_SUBJECTS` 形同虚设（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:1433-1445`（写入）、`:1212`（唯一的表删除）
- **原文**：
  ```rust
  if !self.expectation_subjects.contains_key(&id) {
      while self.expectation_subjects.len() >= MAX_EXPECTATION_SUBJECTS {
          let Some(expired) = self.expectation_subject_order.pop_front() else { break; };
          self.expectation_subjects.remove(&expired);
      }
      self.expectation_subject_order.push_back(id);
  }
  ```
- **因果链**：`record_expectation_results` 在 `:1212` 从**表**里删条目，但从不从**队列**里删。淘汰循环的前置条件是 `表.len() >= 512`；只要并发在挂的预期数长期低于 512（`ExecutiveController` 的每作用域配额远小于它），这个条件永不成立 → 每次新预期登记（每个工具意图一条，`:2674`；每条声明式预期一条，`:2740`）都 `push_back` 一次，队列随进程寿命线性增长，每条 16 字节。
- **为什么算问题**：`:75-83` 的注释与 `MAX_EXPECTATION_SUBJECTS` 共同承诺了"有界"，实现只保证了表有界。与上面那条 `traced_events` 是同一类、同一修法。
- **建议**：`record_expectation_results` 里删除表条目的同时把 id 从队列里 `retain` 掉（或在 `:1440` 的淘汰之外再加一道按队列长度的界）。

### [low] 效果上限拒绝的 `Act` 仍然先扣掉一格工具预算（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:3635-3639`（预留）、`:3649-3671`（拒绝并 `continue`）
- **原文**：
  ```rust
  if matches!(&proposed, crate::ProposedAction::Act(_))
      && let Err(error) = self.reserve_tool_actions(&planner_event, 1)
  { return Err(error); }
  ...
  if let crate::act::action::ActionClass::Act { tool_name } = proposed.classify()
      && let Some(effect) = arbiter.config().capabilities.effect_of(tool_name)
      && !effect.within(round_effect_ceiling)
  { ...; actions.push(result); continue; }
  ```
- **因果链**：`reserve_tool_actions` 的文档（`:2965-2967`）承诺"immediately before dispatch"，但上限检查、`proposed.classify()` 与 `effect_of` 判定都夹在预留与 `dispatch_with_timeout`（`:3677`）之间。逐条扣减只发生在根条目被整体移除时（`:2905`）→ 一个持续提出"超出本轮档位的工具"的任务会把 `max_tool_actions` 耗在**一次都没派发**的意图上；同时 `tool_actions_remaining`（`:3513-3524`）随之降到 0，于是 `Act` 能力从给模型的表里消失。
- **建议**：把 `reserve_tool_actions` 挪到 `dispatch_with_timeout` 正前方（档位检查之后），或在 `continue` 之前归还这一格。

### [low] 工具预算的预留用硬编码 `MAX_TOOL_ACTIONS_PER_TRACE`、预检用配置值（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:2946-2962`（预检）、`:2978`（预留）
- **原文**：
  ```rust
  if requested > self.tool_action_budget().saturating_sub(used) {   // :2953 配置值
  ...
  if requested > MAX_TOOL_ACTIONS_PER_TRACE.saturating_sub(used) {  // :2978 常量 32
      ... maximum: MAX_TOOL_ACTIONS_PER_TRACE,                      // :2983 错误文案也是常量
  ```
- **因果链**：`TaskBudget::validate`（`:244-249`）允许 `max_tool_actions` 到 `MAX_TASK_TOOL_ACTIONS`（= `MAX_PLANNER_INTENTS * 4`，`:59`）。宿主把 `max_tool_actions` 配成 32 以上时，整个计划能在 `:2946` 的预检通过、前几条正常派发，直到 `:2978` 在派发循环中途报 `ToolActionBudgetExceeded` → 又是一次"多意图计划派发中途 `Err`"（旧账 A12）。本仓宿主（`plugins/model/src/yunxi/bridge.rs:1114-1116`）只用 `..TaskBudget::default()` 覆盖 `max_rounds`，所以**生产暂时打不到**，故定 low。
- **建议**：两处同源——预留也用 `self.tool_action_budget()`（或让 `TaskBudget::validate` 直接拒 `> MAX_TOOL_ACTIONS_PER_TRACE`）。

### [low] `a_plan_declared_expectation_is_registered_and_settled` 把实现改错也照样绿（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime/mod.rs:5684-5712`
- **原文**：
  ```rust
  runtime.process_event_with_planner_and_actions(event, &arbiter, &DeliveringPort).await.expect("turn runs");
  // The turn sent a message and declared that it expects the send to happen;
  // the delivery settled it, so nothing is left pending.
  assert!(runtime.executive().snapshot().pending_expectations.is_empty(), ...);
  ```
- **因果链**：这条用例的模型（`DeclaredOnlyModel`，`:5715-5738`）只声明了一条 `ExpectEvent { MessageSent, 60 }` 且只发一条消息，名字承诺"registered and settled"，但**唯一的断言是"空集合"**。把 `register_plan_expectations` 里那段 `for declared in &plan.expectations`（`:2714-2752`）整段删掉（即"从不登记"），`pending_expectations` 同样是空的 → 测试仍然绿。它只钉住了"结算"，没有钉住"登记"。
- **为什么算问题**：AGENTS.md §1.2 的判据（"把实现改错之后会不会红？"）在这里答不上来；这一格等于没有网。
- **建议**：在 `process_event...` 之前先断言登记发生了（例如先跑一轮只声明不投递的路径，断言 `pending_expectations.len() == 1`），或改断言"消息送达后集合从 1 变 0"。

## 2. 旧 finding 复核表

| 旧 finding（一句话） | 来源文件 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| `expectation_subject_order` 只增不减、512 上限形同虚设 | runtime-1（新发现） | **在**（已写入 findings） | `mod.rs:1433-1445`、`:1212` |
| 预期登记后每条错误早退路径都不撤回预期 | runtime-2（新发现） | **在**（已写入 findings） | `mod.rs:3567-3569`、`:3613-3619`、`:3626-3634`、`:3635-3639`、`:3873-3884` |
| 到期线索结案失败 `?` 丢掉已投递消息（high） | runtime-2/3、full §2.2、P2 | **在**（已写入 findings） | `mod.rs:3873-3884` |
| 效果上限拒绝的 `Act` 先扣一格预算 | runtime-2（新发现） | **在**（已写入 findings） | `mod.rs:3635-3671` |
| 工具预算预留用硬编码上限、预检用配置上限 | runtime-2、P2、full §3 | **在**（已写入 findings） | `mod.rs:2953` vs `:2978` |
| `a_plan_declared_expectation_is_registered_and_settled` 只有空集合断言 | runtime-tests（测试缺口） | **在**（已写入 findings） | `mod.rs:5684-5712` |
| `note_state_transition` 的文档被并进 `note_startup_failure` | runtime-3（新发现） | **在**（同类第二处在 findings 里报） | `mod.rs:4416-4425`（`note_state_transition` 在 `:4439` 无文档） |
| 全 Noop 计划 + `ResolveOpenLoop` 零投递当场结案 | runtime-3、P2、full #1 | **不在**（见 §3） | `deferred_due_open_loop_resolution` `:4786-4809` 已无"计划里要有动作"那半 |
| 一个计划只有第一条预期被登记（去重键撞车） | runtime-1/2、P2、full §5 | **不在**（见 §3） | `:2674`、`:2740` 已一意图一 id |
| 被取消的一轮登记的声明预期没有撤回路径 | runtime-2、runtime-tests、full §5 | **一半还在**（守卫两支已撤，错误支仍缺 → 见 findings） | 撤回：`:3552`、`:3598` |
| `enqueue_tool_follow_up` 溢出分支漏归还预算 | P2 白名单 | **不在** | `:2861-2872` 已调 `release_tool_budget_root_if_terminal` |
| `tool_action_budget_order` "只写不读" | P2 白名单（记为已修） | **仍在**（旧账的"已修"依据是自维护读取 → 见 findings） | `mod.rs:664`、`:2906-2907`、`:2926-2942` |
| 注意力预算零生产调用 | runtime-1、P2、full §5 | 不在（模块已删，本片无符号） | — |
| `due_terminal_non_success` 不区分是不是投递动作 | runtime-2/3、P2、runtime-tests | 分类那一半不在（`:3754` 已用 `action_delivers_to_target` 把两半分开）；"投递失败后不再自动重排"是有意行为，未重报 | `:3748-3763` |
| 私聊自主回合被 `event_is_private_to` 判成非私密 | runtime-3、P2、full §3 | **在**，但 `runtime-b` 片负责 `:8300` 以后的用例；生产侧 `:4727-4739` 逻辑未变 | `:4727-4739` |
| 到期幂等键"第二次到期发不出去" | runtime-3（medium）/ full #11（误报） | 行为未改（同意 full 的裁定）；但其**注释前提**不成立 → 见 findings | `invariants.rs:41-67` |

## 3. 已修复确认

- **全 Noop 计划 + `ResolveOpenLoop` 当场结案**：`deferred_due_open_loop_resolution`（`mod.rs:4786-4809`）现在无条件推迟到投递结果之后，注释也写明了理由；`requires_delivery` 全仓 0 命中。旧账（runtime-3 / P2 / full #1）确认已修。
- **一个计划只有第一条预期被登记**：`:2674`（每个工具意图 `ActionId::new()`）与 `:2740`（每条声明式预期 `ActionId::new()`）各自 mint 一个 id，并有长注释解释为什么不能共用。
- **`enqueue_tool_follow_up` 溢出分支归还预算**：`:2861-2872` 会 `pop_front` + `process_event`（观察）+ `release_tool_budget_root_if_terminal(stale_root)`，`:2866-2870` 的注释把 2026-09-15 那次漏归还记得很清楚。
- **取消路径返回已执行前缀**：`:3587-3610` 返回 `plan.intents[..intent_index]` 与已填好的 `actions`/`feedback`，并撤回整轮预期。
- **`apply_state_updates` 的失败带 `applied_before_failure`**：`:4282-4288` 把已应用条数带进错误文案（旧账判定为有意为之，我复核一致）。
- **`install_calibration_source` 在生产被真的接上**：`plugins/model/src/yunxi/bridge.rs:3589`（→ `world_model.rs:114`），`world_confidence_readings`（`:1245-1252`）不是空转。

## 4. 已确认不是问题（有价值的否定结论）

- **准入/排队/丢弃**：`RuntimeHandle::submit`（`:306-339`）对 `requires_backpressure()`（Critical/High）走 `send().await`，其余走 `try_send` 并把 `Full` 如实报成 `Admission::DroppedAtCapacity`；两处 `unreachable!("submit only sends event commands")` 与 `RuntimeCommand` 的实际构造点一致。全仓 grep `Admission` / `DroppedAtCapacity`：宿主侧有 6 处真实消费者（`plugins/model/src/yunxi/events.rs:39/100/198`、`bridge.rs:2850/4447/4624`、`open_loop_scheduler.rs:139`）。没有静默丢弃、没有"丢了但计数没减"的槽位泄漏（预留记在 `tool_action_budget_by_trace`，随 root 一起 `remove`，`:2905`）。与旧账 C1 一致，不重报。
- **有界性逐项核对**（`grep` 了每一个集合字段的写入点与删除点）：`probed_commands`（受通道容量 ≤4096 约束）、`pending_tool_follow_ups`（≤128）、`expectation_notes`+order（≤1024 scope / 每 scope ≤8，`:2442-2460`）、`tool_action_budget_by_trace`（≤1024，满了拒新 root，`:2934-2941`）、`closed_tool_budget_roots`/`order`（≤4096，`:2912-2917`）、`TraceLifecycle`（≤4096，`:5031-5036`）、`transition_log`（≤16，`:4432-4435`）、`turn_transitions`（≤16，`:4452-4456`）、`tick_log`（≤16）、`tick_owners`（≤16，`:1473-1475`）、`pending_prediction_affect`（≤256 人 × 每人 ≤4，`:1281-1290`）、`delivered_roots`/`foreign_text_roots`（随 root 释放，`:2902-2904`）、`tool_domains`（键来自宿主声明的工具表）。**只有 `traced_events` 与 `expectation_subject_order` 无界**（已写入 findings）。
- **幂等键的构成是稳定的**：`planned_action_idempotency_key`（`invariants.rs:41-67`）三个分支分别是 `open-loop:{id}:delivery:{index}`、`message:{message_id}:intent:{index}`、`crate::event_action_idempotency_key(event.id(), index)`——**都不含时间、不含序号计数器**，不存在"因为包含时间戳而永远不命中"的问题；重复提交同一条根消息会命中同一个键（这正是设计意图），派生事件用**自己的** `EventId` 从而不与根撞键。长度上界也远小于校验上限。
- **到期线索第二次到期**：我按调用链走了一遍（core `:3869-3886` → 宿主 `open_loop_store.rs:607` / `:778-789`），确认第二次到期**确实会发生**，但第一次到期那一刻若已经投递成功，稳定键会把第二次的投递判成 `Duplicate`，而 `:3699-3717` 的 `replay_terminal` 会把原来的终态回放成"这次也成功了"，于是结案判据 `due_delivery_attempted && all_due_deliveries_succeeded` 仍然成立、且不会发出第二条可见消息。**投递语义是安全的**，我不重报旧的行为结论（full #11 的裁定成立）；只有支撑它的那句注释不成立（已单列为 low）。
- **`tick_log` / `activity_state` / `observe_tool_outcome` / `process_event_with_planner` / `is_notable` 没有生产读者**：前四个在 `scripts/wired-baseline.txt` 里**已显式记账**（`:71` tick_log、`:11` activity_state、`:50` observe_tool_outcome、`:57` process_event_with_planner），即工具已经在报，按 §0.4 不作为 finding；`is_notable`（`:176`）只有一条测试调用（`:5946`），`mind/self_evidence.rs:242-302` 用的是自己的 `SelfEvidenceTuning` 门槛——两处口径确实并存，但它属未接线公开面（同类已被门禁覆盖），只记在这里不做 finding。旁证：`take_turn_transitions` / `recent_transitions` / `next_tick_at` / `has_working_memory` / `restore_calibration` / `note_startup_failure` **都有** `adapter/driver.rs` 的真实读者，说明这套门面整体是接上的，上述四个是例外而非通例。
- **`let _ = <Result>` 的几处**：`:1347/1357/1365/1406`（校准 observe）、`:1869`（affect 写回）、`:1875`（关系写回）、`:2171`（未结之事建档）、`:2240/2250/2257`（痕迹 upsert / 记忆强化）、`:2397/2416/2431/4654`（决策账本写入）、`:3012`（`run_due_ticks`）。逐处看：校准 observe 的键映射问题在 `calibration.rs`（非本片，旧账 full §3 已报）；`:1869` 的"情绪写回失败"旧账 C4 已裁定为不构成复活路径；其余都是"诊断/遥测/加分项"性质的写，失败被丢弃是有意取舍且都有注释。**没有一处会把状态机推进错误吞掉**（状态迁移错误走的都是 `expect` 或 `?`，见 `:1864`、`:4282-4288`）。
- **擦除路径**：`DataErasureState` 的三个集合都受 `MAX_*` 约束且 `end` 会成对释放（`:809-828`、`:848-900`），`erasure_scopes`（`:782-795`）集中决定清哪些作用域。与旧账 C3 一致。
- **`trace()` 与 `MAX_TOOL_ACTIONS_PER_TRACE` 的关系**：`effective_tool_actions_used`（`:2816-2834`）对"未知深度的派生事件"与"账本已满"两种未知情形一律 fail-closed 返回满预算，`closed_tool_budget_roots` 的墓碑也让它不会误判成新任务。设计自洽（旧账 C15 已确认）。

## 5. 未决线索

1. **"投递成功但计划没提 `ResolveOpenLoop`"时线索一直留在 `Triggered`**：`mod.rs:3869-3886` 只有在 `deferred_due_resolution.is_some()` 时才动线索；模型投递了却没提结案 → 宿主 `claim_due_inner` 已把状态置成 `triggered` 且 `due_at` 未清 → 租约回收后同一条线索会**再到期一次**，每次都要花一轮模型调用、而投递会被稳定键判成 `Duplicate`。这究竟是有意的"她没结案就继续提醒"，还是模型漏提结案的兜底缺口，需要产品口径裁定。我只走了 core → store 这一半，没有确认宿主驱动是否对 `Duplicate` 的回合做了特殊处理（`plugins/model/src/yunxi/bridge.rs` 未读）。
2. **`rounds_by_trace` 的释放依赖"队列里没有该 root 的 pending follow-up"**：`release_tool_budget_root_if_terminal`（`:2881-2884`）在有 pending 时直接早退，`rounds_by_trace`/`delivered_roots`/`foreign_text_roots` 全部留到下一条同 root 的事件。我没有构造出"某 root 的 follow-up 永久留在 `pending_tool_follow_ups` 里"的生产路径（驱动每次都会取走），因此没有升级为 finding；但如果宿主停止驱动而队列仍有残留，这条就是驻留项。
3. **`RuntimeConfig.max_trace_depth` 完全没有校验**（旧账 runtime-1 §4.1 已列为线索）：`new()`（`:931-941`）只校验 `event_queue_capacity` / `task_budget` / `ticks`；`max_trace_depth = 0` 会让所有派生事件构造失败（`derived_from` 返回 `Err`）。生产用默认 8，未升级。
4. **`MAX_TASK_ROUNDS = 32`（`:61`）与宿主可配的 `tools.max_rounds`（1..=20，`plugins/model/src/config/tools.rs:112`）是两个不同源的上界**：`TaskBudget::validate` 只拒 `> 32`，所以任何值都能过；这不是缺陷（上限只是硬天花板），但两侧数字各自演化时没有任何东西提醒它们对齐。仅记录。
5. **本片未覆盖**：`mod.rs` 第 8344 行以后的测试（`runtime-b`），以及 `adapter/driver.rs` 的常驻循环（另一片）。本片对 `invariants.rs` 的结论只基于它 165 行的全文。
