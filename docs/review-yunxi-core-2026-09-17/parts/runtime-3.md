# 分片：runtime-3

**覆盖**：`crates/yunxi-core/src/runtime.rs`
- 名义行段 **4380–5807 逐行**（4380–4719、4719–4963、4960–5299、5300–5559、5556–5810，无跳读；5808 起是 `mod tests`）。
- 为回答本片问题额外逐行读了相邻的生产区：**3930–4171**（`planner_input_with_context` 全文）、**4204–4383**（`apply_state_updates` 的预校验与提交循环）、**3530–3919**（它的调用方：派发循环 + 到期线索收尾分支）。
- 配套外部证据（只读）：`identity.rs:12-83`、`action.rs:18-19/34-36/788-791/1100-1120`、`planner.rs:1537-1588/1980-1988`、`arbiter.rs:504-561/1280-1310/1379-1458/1640-1670`、`open_loop.rs:626-660`、`ports.rs:440-470`、`plugins/model/src/yunxi/open_loop_scheduler.rs:31-152`、`plugins/model/src/yunxi/open_loop_store.rs:535-570/640-675`、`plugins/model/src/yunxi/core_model.rs:3037-3060/8448-8460/8546-8568`。

**基线**：d130798。本片**未改动任何被评审代码**（唯一写出的文件是本报告）。注明：复核期间工作区里有**别人**的改动——`AGENTS.md`、`plugins/model/src/yunxi/memory_store.rs` 显示为已修改（不是我做的；我进入时只有 `docs/review-yunxi-core-2026-09-17/` 未跟踪）。本片引用的所有宿主文件（`core_model.rs`、`open_loop_store.rs`、`open_loop_scheduler.rs`、`bridge.rs`）与 `crates/` 均未被改动，因此上面的行号与引用在复核时点有效。

> **行号勘误（影响分派）**：简报里给的定位行号与 HEAD 不符——`planner_input_with_context` 实际在 **3956–4171**（不是 4410–4666），`4410–4666` 这一段现在是 `apply_state_updates` 的末尾与 `recent_transitions`/诊断日志。本片按**函数名**覆盖（简报说"不要以此为限"），因此与 runtime-2 可能在 3930–4383 有重叠，重复条目请以函数为单位去重。

## 1. findings

### [high] 到期线索在全 Noop（空 intents）计划 + `ResolveOpenLoop` 下零投递当场结案：提醒没发出去，线索被永久标成已处理（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime.rs:5150-5170`（判据）、`:4433-4454`（当场结案）、`:3849-3859`（收尾分支被整段跳过）
- **证据**（原文引用）：
  ```rust
      let requires_delivery = plan
          .intents
          .iter()
          .any(|intent| !matches!(intent, crate::CognitiveIntent::Noop));
      (resolves_due && requires_delivery).then_some(open_loop_id)
  ```
  ```rust
                  StateUpdateProposal::ResolveOpenLoop { open_loop_id } => {
                      if deferred_open_loop_resolution == Some(*open_loop_id) {
                          continue;
                      }
  ```
- **触发条件**：`ProspectiveMemoryDue` 事件这一轮计划没有任何 intent（`DecisionPlan::silent()` 的 `intents: Vec::new()`，`planner.rs:1980-1988`），但带 `ResolveOpenLoop`。宿主的非消息分支正是这个形状：`core_model.rs:8453-8457` 在 `message.is_none()` 时无条件带上 `visible_reply_state_updates`，而后者对 `ProspectiveMemoryDue` 返回 `[ResolveOpenLoop{..}]`（`core_model.rs:8661-8669`）。`requires_delivery == false` ⇒ `deferred_due_open_loop_resolution` 返回 `None` ⇒ `apply_state_updates` 的跳过判据 `deferred_open_loop_resolution == Some(id)` 为假 ⇒ 走到 `services.open_loops.resolve(...)`（`:4444-4454`）。
- **后果**：这条到期线索被 **resolve 掉**，而本轮一条消息都没发；人从未收到提醒，线索也不再排期。收尾的投递判据（`:3849-3859` 的 `due_delivery_attempted && all_due_deliveries_succeeded`）因 `deferred_due_resolution.is_none()` 整段被跳过，与 `:3850-3852` 的注释"任何没有投递动作的轮次……线索保持打开"直接矛盾。
- **建议修法**：`deferred_due_open_loop_resolution` 只要"计划提议结案"就返回 `Some(id)`（去掉 `requires_delivery` 前置），让结案一律经过投递结果判断。**需要产品口径**：是否允许"到期线索在沉默轮次里保持 Triggered 直到下一次到期"。
- **确定性**：`已复核`（判据、跳过点、resolve 调用点、收尾分支四处逐行核对；上一轮 review-P2.md:175-198 同源）

### [high] 投递成功后的结案失败用 `?` 抛出：已经发出去的消息连同 `actions`/`feedback` 一起丢给宿主一个 planner error（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime.rs:3849-3855`（`?` 的位置）、`:4559-4611`（`resolve_due_open_loop` 把端口错误映射成 `PlannerError::StateUpdate`）、`:3862-3867`（返回值在 `?` 之后才构造）
- **证据**（原文引用）：
  ```rust
              if due_delivery_attempted && all_due_deliveries_succeeded {
                  self.resolve_due_open_loop(&input, applied_state_updates)
                      .await?;
              } else {
  ```
- **触发条件**：到期事件的计划里既投递了可见消息、又提议 `ResolveOpenLoop`，随后 `services.open_loops.resolve(...)` 瞬时失败（DB/端口错误，`:4586-4596`）。
- **后果**：消息真的上了线，但这一轮的 `PlannedProcessingOutcome::Planned{actions, feedback, ..}`（`:3862`）永不构造，宿主只收到 `Err`；宿主侧的投递账/撤回联动/记忆写回都以返回值为入口，于是"她说过的话"在宿主账上不存在，可能被记成沉默轮次。
- **建议修法**：把结案失败降级成该轮反馈里的一个失败结果（或 ActionResult），不要在派发之后让 `?` 直接返回 `Err`。
- **确定性**：`已复核`（core 侧四处位置逐行核对；上一轮 review-P2.md:101-125 同源）

### [medium] `due_terminal_non_success` 不区分"这是不是一个投递动作"：已成功送达的提醒被判成"这轮没办成"，并被永久解除定时（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime.rs:3733-3735`（置位）、`:3846-3848`（优先分支）、`:4640-4642`（`defer(id, None)`）
- **证据**（原文引用）：
  ```rust
              if due_open_loop.is_some() && terminal_non_success {
                  due_terminal_non_success = true;
              }
              if due_open_loop.is_some() && action_delivers_to_target(&proposed) {
  ```
- **触发条件**：同一份到期计划里既有投递成功的表达（Speak）又有终态失败的作为（Act）。`:3711-3730` 的 `terminal_non_success` 覆盖 `ToolFailed`/`Indeterminate`/`TargetUnavailable`/`DeliveryResolutionFailed`/`Failed{retryable:false}`，而 `:3733` 的置位**没有** `action_delivers_to_target(&proposed)` 前置（`:3736` 的 `due_delivery_attempted` 有）。
- **后果**：`:3846` 的分支优先于 `:3849` 的投递判据 → 即使 Speak 已 `Delivered`，也走 `defer_due_open_loop_without_schedule` → `defer(id, None)`；store 侧写成 `status='open', due_at = $2`（`open_loop_store.rs:665`），而 `claim_due` 要求 `due_at IS NOT NULL`（`open_loop_store.rs:599`）⇒ 该提醒**永不再触发、也永不成结**，长期留在未结列表里、每轮进 planner 上下文。
- **建议修法**：`:3733` 的置位加上 `action_delivers_to_target(&proposed)` 前置（或删掉该分支，让 `:3849-3859` 的投递判据统一决定）。
- **确定性**：`已复核`（core 侧因果链完整；上一轮 review-P2.md:204-223 同源，其"树内可达性受限"的限定本轮未推翻）

### [medium] 到期分支的幂等键不含"这一次到期"：同一线索第二次到期会被静默判重，并可能被当成"已送达"结案（新发现）
- **位置**：`crates/yunxi-core/src/runtime.rs:4995-5012`（`planned_action_idempotency_key`）、`:3690-3700`（把 replay 的终态算成本轮投递成功）、`:5266-5274`（`duplicate_action_already_succeeded` 只覆盖 Act）
- **证据**（原文引用）：
  ```rust
      if let Some(open_loop_id) = due_open_loop_id(event) {
          return format!("open-loop:{open_loop_id}:delivery:{intent_index}");
      }
  ```
- **触发条件**：同一个 `OpenLoopId` 第二次到期（core/store 明确支持：`claim_due` + `stale_recovery` 会把租约过期仍在 `Triggered` 的线索重新打开，`defer(id, Some(t))` 就是为重新排期准备的）。
- **后果**：键只由 `(open_loop_id, intent_index)` 决定，两次到期时 index 相同 ⇒ **同一个键**。arbiter 的 `admitted_keys` 是**按字符串**去重的有界表（`arbiter.rs:1300-1305`，容量 4096，只在满时淘汰已终态条目），第一次投递成功时那条记录带着 `terminal = Some(Succeeded)` 被保留（`arbiter.rs:1647`）⇒ 第二次的动作在 `admit_at` 被判 `Duplicate`，一条消息都不会发；更糟的是运行时把 `replay_terminal == Some(Succeeded)` 算作**本轮投递成功**（`:3690-3700`），于是这一轮可能在 `:3853-3854` 走 `resolve_due_open_loop`，把"没送出的提醒"记成已办。
- **建议修法**：due 分支的键加一个"这一次到期"的维度（事件 id 或 `due_at`），例如 `open-loop:{id}:{event_id}:delivery:{index}`；`requires_delivery`/`duplicate_action_already_succeeded` 之外的重复语义再单独评审。
- **未走通的一环（诚实标注）**：本仓当前宿主里我没找到"第一次到期投递成功、线索却仍留在 `Triggered`"的生产路径——宿主对非消息事件无条件带上 `ResolveOpenLoop`（`core_model.rs:8453-8457`），会把线索结掉或（失败时）解除定时；三处 `DeferOpenLoop` 生产点都是 `due_at: None`（`core_model.rs:3057`、`:8556`、`:14621`），没有把线索排到未来。所以这是**有明确触发条件的设计缺陷**，不是已发生的线上故障。
- **确定性**：`报告`（键的构造、arbiter 去重与终态保留、`replay_terminal` 计入投递成功三条已逐行复核；"同一线索二次到期"的生产触发者未找到）

### [medium] 私聊自主回合（Direct tick）被 `event_is_private_to` 判成非私密 → person 名下的未结线索/目标在该轮不水合，计划一旦提及它们整轮报错（重报，已验证）
- **位置**：`crates/yunxi-core/src/runtime.rs:4057`（水合闸门）、`:4939-4951`（判据）、`:4059-4067`（被跳过的水合）、`:4268-4285` + `:5172-5188`（报错路径）
- **证据**（原文引用）：
  ```rust
          EventScope::Conversation { .. } => matches!(
              event.kind(),
              crate::WorldEventKind::MessageReceived(message)
                  if message.conversation_kind == ConversationKind::Direct
          ),
  ```
- **触发条件**：宿主持有 `EventScope::Conversation` + `ConversationKind::Direct` + person 的自主回合（`AutonomousConversationTick`）。`person_id` 侧认得出这是私聊（`:3995-4000` 的 `autonomous_direct_person`，`:4953-4973`），但 `event_is_private_to` 对 `EventScope::Conversation` 只认 `MessageReceived`，tick 不是 ⇒ 恒 false。
- **后果**：这一轮 `Owner::Person` 的未结线索与目标**不水合**（`:4059-4067` 被跳过），"她主动想说话"时看不到自己欠这个人的事；若计划真的提出 `ResolveOpenLoop`/`DeferOpenLoop`，`apply_state_updates` 的预校验（`:4268-4287` 用 `planner_input_contains_open_loop`，`:5172-5177`）会因"未水合"返回 `Err`，整轮计划被丢弃。
- **建议修法**：`event_is_private_to` 改用会话类型判定（Direct tick 也算私密），或直接复用 `autonomous_direct_person` 的判据。
- **确定性**：`已复核`（本轮在 HEAD 上复核判据、水合闸门与报错路径三处；上一轮 review-P2.md:255-278 同源，行号已平移）

### [low] `note_state_transition` 的文档被并进了 `note_startup_failure`，前者反而没有文档（新发现）
- **位置**：`crates/yunxi-core/src/runtime.rs:4670-4681`（错位的文档 + 被文档的函数）、`:4691-4700`（真正无文档的 `note_state_transition`）
- **证据**（原文引用）：
  ```rust
      /// 记下这次迁移改了什么。
      ///
      /// 只留一行摘要、只留最近 [`MAX_TRANSITION_LOG`] 次：它是给人看的诊断面，不是
      /// 账本。真要复盘一次决策的因果，请用决策记录与校准账本那几本有界的持久账。
      /// 记一条**开机期**的存储失败。
  ```
- **触发条件**：任何读这段文档的人。
- **后果**：`note_startup_failure` 的文档首句在描述另一个函数，"有界、只留最近 N 次"的规则被误挂到开机失败记录上；`note_state_transition`（`:4691`，唯一写 `transition_log` 的迁移路径）没有文档。功能无影响，但 `recent_transitions`（`:4666-4668`）的语义说明因此失锚。
- **建议修法**：把前三行切回 `note_state_transition` 上方（它才是被描述的那个函数）。
- **确定性**：`已复核`

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| review-P2.md:101（high） | 结案失败用 `?` 抛出，丢掉已投递的 actions/feedback | **仍在** | `runtime.rs:3853-3855`、`:4559-4611` |
| review-P2.md:175（high） | 全 Noop 计划带 `ResolveOpenLoop` → 零投递当场结案 | **仍在** | `runtime.rs:5150-5170`、`:4433-4454` |
| review-P2.md:204（medium） | `due_terminal_non_success` 不看是否投递动作 → 送达了却永久解除排期 | **仍在** | `runtime.rs:3733-3735`、`:3846-3848` |
| review-P2.md:255（medium） | Direct tick 被 `event_is_private_to` 判成非私密 → person 线索/目标不水合、提及即整轮报错 | **仍在** | `runtime.rs:4057`、`:4939-4951` |
| full-tree §5 存疑 2 | 同"silent 计划当场结案" | 已由 P2 升级为 high，本轮复核仍在 | 同上 |
| review-P2.md 未决 13 | 到期投递失败后线索被永久解除定时（`defer(id,None)` vs `claim_due` 要求 `due_at IS NOT NULL`） | **仍在**（本轮把机制走到 SQL 层，见未决 3） | `runtime.rs:4640-4642`；`open_loop_store.rs:665`、`:599` |
| review-P2.md 未决 14 | `event_person_id` 不认 `event.actor()`（工具跟进轮没有 person 身份） | **仍在**（见未决 4） | `runtime.rs:4924-4931` vs `:5256-5264` |
| review-P2.md 未决 15 | 静默计划可当场结掉到期线索 | 已并入 P2:175，本轮复核仍在 | 同上 |
| review-P2.md:771（覆盖声明） | `planned_action_idempotency_key`：根消息绑 `message_id`、派生事件绑自己的 `EventId`，"撞键"已被注释解释 | **结论仍成立，但漏了 due 分支**（本轮 F4） | `runtime.rs:4995-5012` |
| code-review-2026-09-16-full-tree.md:64（medium） | 出站记录可被立即淘汰，而幂等键就存在那张表里 | **不在本片**（`plugins/model/src/model/interrupt.rs`），本轮未复核 | — |

## 3. 已确认不是问题（有价值的否定结论）

1. **幂等键长度不可能溢出**。`MessageId`/`OpenLoopId`/`EventId` 都是 `domain_id!` 生成的 UUID 包装（`identity.rs:12-83`），`Display` 固定 36 字符 ⇒ 最长键 `open-loop:` + 36 + `:delivery:` + index ≈ **76 字符**，`message:` 分支 ≈ 72，均远小于 `MAX_ACTION_IDEMPOTENCY_KEY_CHARS = 128`（`action.rs:18-19`）。所以"宿主给的 message id 太长导致 `metadata.validate()` 失败"这条不成立。
2. **同一条计划的两个意图不会撞键**：运行时用 `plan.intents.iter().enumerate()` 取 index（`:3571`）并在 `:3611-3612` 逐个贴键，index 不同 ⇒ 键不同。
3. **水合裁剪有界，且各上限的算术刚好放得下**：memories ≤ 32（会话召回）+32（person 召回）+32（到期线索触发的补召回）= 96 < `MAX_PLANNER_MEMORIES`(128)；open_loops ≤ 32+32 = 64 < 128；goals ≤ 4 个 owner × `MAX_GOALS_PER_CONTEXT_OWNER`(32) = 128 = `MAX_PLANNER_GOALS`（`hydrate_goal_owner` 按剩余额度申请 `:5226-5230`，`extend_unique_goals` 到顶即 `break` `:5247-5249`）。截断确实按插入序（会话 → 人 → Global/目标 owner），但只有在**每个** owner 都满 32 条时才会挤到最后一档，而那正好等于总上限 ⇒ 不是"按插入序把最显著的挤掉"。
4. **三个 `extend_unique_*` 的去重键就是各类型的身份**：都用 `id()`（`MemoryId`/`OpenLoopId`/`GoalId`，同为 `domain_id!`）⇒ 既不会漏去重，也不会把不同东西当同一个。（同一句话在 person 与 conversation 两个作用域各有一条时不会合并——那是作用域身份，不是去重键的错误。）
5. **`open_loop_owner_is_visible` 不是唯一闸门**：它只被 `planner_input_contains_open_loop`（`:5172-5177`）调用，而后者还要求这个 id **出现在本轮 `input.open_loops` 里**；`input.open_loops` 只由按 owner 的水合填充（`:4015` 会话、`:4059` 人，且要过 `event_is_private_to`）。"看得见"必须同时"这一轮真的水合过"，因此单靠构造作用域骗不到可见性。
6. **三个状态写入口都先过预校验，没有"用一条事件写到别人名下"的路径**：`ResolveOpenLoop`/`DeferOpenLoop` 走 contains（`:4268-4287`），`CreateOpenLoop`/`StartGoal`/`CancelGoal` 走 `scope_matches_action_scope`（`:4290-4328`），且这个 `match` 故意不留 `_` 兜底（`:4221-4225` 的注释）。我按"构造事件 → 走到哪一行 → 什么后果"逐个试过，没有走通 A 会话影响 B 名下状态的链。
7. **`action_delivers_to_target` 只看分类不看目标，是安全的**：动作落点唯一来源是 intent 自带的 scope，而 `validate_intent_targets`（`:5081-5118`）+ `scope_matches_action_scope`（`:5120-5133`）要求它与事件作用域**精确相等**；到期事件的作用域由宿主按 owner 生成（`open_loop_scheduler.rs:146-152`），core 侧再由 `open_loop_owner_is_visible` 兜一层 ⇒ 不存在"送到了别的会话却算这条线索办完"。
8. **`trusted_action_actor` 不构成越权面**：模型意图选不了 actor（`action.rs:788-791` 原文："Model intents intentionally do not get to choose this value"），actor 只来自事件本身（消息发送者 / 工具事件自己的 actor）；arbiter 对 `ActionScope::Person` 的 Act 强制 `action.actor() == Some(person_id)`（`arbiter.rs:552-556`）；宿主也只把 `action.actor()` 原样传进派生事件（`bridge.rs:2152-2156`）。链上只有"这条消息的发送者"，唯一能放开的是宿主配置 `admin_override`（`arbiter.rs:506`）。**本片未发现可被外部消息触发的跨人越权**。
9. **`TraceLifecycle` 有界且两结构恒同步**：`record_ended` 只在 `insert` 成功时 push（`:5405-5409`），淘汰时 `pop_front` 同时 `remove`（`:5410-5415`）⇒ 集合与队列大小恒等、无重复；不持有资源，因此没有 `Drop` 语义可谈。"墓碑过期后极老的 root 不再被认成已结束"这一已知弱化写在 `:5392-5397` 的文档里，后果只是 `register_expectation`（`:2474`）接受一条陈旧预期。
10. **校验失败是响亮报错，不是静默降级**：`validate_intent_targets` 返回 `PlannerError::InvalidOutput(IntentOutsideEventScope{reason})`（`:5112-5114`，reason 里带意图与两个作用域），`state_update_error` 构造带 `kind`/`message`/`applied_before_failure` 的 `PlannerError::StateUpdate`（`:5190-5200`）。预校验阶段固定传 0 是正确的（那时确实一条都没写）。唯一的两处 `continue`（`:4341` affect、`:4387` relation）是"快照没读到就不写"的显式设计，注释就在旁边（`:4339-4343`、`:4385-4389`），不是降级。
11. **`recent_transitions` 有界**：返回 `transition_log` 的逆序克隆（`:4666-4668`），队列本身由 `MAX_TRANSITION_LOG` 封顶（`:4684-4700`），没有无界增长。

## 4. 未决线索（未升级为 finding）

1. **F4 的生产触发者**：需要"同一 `OpenLoopId` 第二次到期"。core/store 契约支持（`stale_recovery` 重开 Triggered、`defer(id, Some(t))` 重新排期），但仓内三个 `DeferOpenLoop` 生产点都是 `due_at: None`。缺的证据：一个真实宿主路径（或用户对"提醒该不该在投递失败后重试"的产品口径）。
2. **`participants` 是本批水合里唯一没有本地裁剪的集合**：`:4024-4030` 直接 `participants = listed;`，只把 `MAX_PLANNER_PARTICIPANTS` 当**请求上限**；而 `PlannerInput::validate` 对超限是**报错**不是截断（`planner.rs:1565-1569`）⇒ 一个不守 `limit` 的 `ConversationMemberStore` 会把该会话**每一轮**都变成硬错误（不是静默降级，但是"宿主小错 → 全轮不可用"）。仓内两个 store 都遵守；`ports.rs:400-405` 的 trait 签名没有把 limit 写成契约。缺的证据：是否存在违反的实现。
3. **未决 13：`defer(id, None)` = 永久解除排期**。本轮把机制走到 SQL：`open_loop_store.rs:665` 写 `SET status='open', due_at = $2`，`:599` 的 `claim_due` 要求 `due_at IS NOT NULL`；core 内没有任何再把 `due_at` 写回去的路径。因此 `:3846-3848` 与 `:3856-3858` 两条分支上的"瞬时投递失败"都等价于**这条提醒就地丢弃**（线索留在 open、永不再到期）。是"一次性提醒"的口径还是漏了重试，需要裁定——本轮不擅自定级。
4. **未决 14：`event_person_id` 与 `trusted_action_actor` 的口径不一致**。`:4924-4931` 只认 `MessageReceived`/`InteractionCuesObserved`/`AutonomousConversationTick`，而 `:5256-5264` 对 `ToolCompleted`/`ToolFailed` 认 `event.actor()`。后果：工具跟进轮 `person_id` 为 None ⇒ 不召回该人 person 记忆/档案、不注入 relation/affect，该轮写 Affect/Relation 也会在 `:4228-4234`/`:4236-4244` 被拒（"the event has no person identity"）。仓内两宿主跟进轮都不写这两类更新，故无现行缺陷；对第二个宿主是坑。
5. **`EventScope::Goal` 对一切动作都是 fail-closed**：`scope_matches_action_scope`（`:5120-5133`）没有把 Goal 折成任何 `ActionScope`，`:5130` 还显式写了 `(EventScope::Goal{..}, ActionScope::Global) => false` ⇒ goal 作用域的事件只能产生 Noop 意图（否则整轮 `InvalidOutput`）。生产代码里我没有找到 `EventScope::Goal` 的构造点（`runtime.rs:11773` 是测试、`event.rs:2145` 是校验辅助），`expression.rs:2248` 也把 Goal 当"无落点"。现在不是缺陷，但"目标作用域的事件永远不能说话"是否是有意契约，值得写进文档。
