# P2 分片评审报告：core 的认知循环（Core purity + 真实缺陷）

- 分片：`crates/yunxi-core/src/runtime.rs`、`driver.rs`、`planner.rs`、`executive/`（14 文件）、
  `working_memory.rs`、`working_state.rs`、`proactive.rs`、`open_loop.rs`、`goal.rs`、
  `attention.rs`、`memory.rs`（共 20 880 行 / 934 KB）
- 基线：当前工作区 HEAD `664bcdb`（只读评审，未改动任何文件）
- 结构事实（影响覆盖解读）：`runtime.rs` 的 `#[cfg(test)] mod tests` 起于 **3741**，一路到文件末
  **10472**；即 runtime.rs 生产代码只有 **1–3740**，其余 64% 是测试。同理 `planner.rs` 生产区
  1–1680（测试 1681–2468）、`driver.rs` 1–610、`attention.rs` 1–187、`proactive.rs` 1–803、
  `open_loop.rs` 1–765、`goal.rs` 1–467。
- findings：**30 条**（high 7 / medium 16 / low 7），最高 **high**。其中 9 条是"重报（仍存在，
  已验证）"（上一轮 H1/H2/H3、working_state LRU 版本、driver 普通回合 Deferred、conflicts 擦除、
  max_revisions、注意力预算、silent 计划结案〔上一轮列为存疑，本轮升级为确证缺陷〕），其余 21 条为
  本轮新发现；另对上一轮 H1 的影响面做了更正（见该条）。
- 一句话摘要：core 的生产代码里**几乎没有宿主词汇泄漏**（P1 仅 1 条文案/命名；P2 仅 1 条硬编码 `#`
  前缀；P3 1 条、P4 3 条），真实缺陷集中在**预期（expectation）与预算的生命周期**：一份计划共用一个
  ActionId 导致第 2..N 条预期静默丢弃（重报）、Executive 快照往返丢掉逐条作用域、取消/失败/结案
  失败路径把已投递动作一起丢掉、**提醒到期而模型不说话时线索被零投递结案（静默丢提醒）**、长期要求
  并发互相删除、`CheckIn` 动机因无生产者而永久失效，以及 `event_is_private_to`/`attention` 对
  `continuation_to_agent` 与 Direct tick 的判据不一致。
- 判据 P1–P6 的净结论：命中的只有 **P1 1 条、P2 1 条、P3 1 条、P4 3 条**（另 1 条 BUG 兼 P5），
  其余 23 条是纯 BUG；**没有任何一条是"某个宿主不支持 X 就降级成 Y"的兜底分支**（详见各条与文末
  「已确认不是问题」）。

> 说明：`sticker`/`sing`/`voice`/`MessageContent` 这些词汇的**定义处**在 `event.rs`（不属本片），
> 本片只核了它们在 `proactive.rs` 的**使用**（low #1）与文末清白清单。

---

## 2. high

### [high] 预期登记的去重键与调用方判据不一致 → 一个计划只有第一条预期被登记 —— 重报（仍存在，已验证）
- 位置：`crates/yunxi-core/src/executive/mod.rs:478-486`（配套 `:450-461`）；调用方
  `crates/yunxi-core/src/runtime.rs:1103`、`:1117`、`:1142`
- 判据：BUG
- 证据链：1) `executive/mod.rs:450-461` `has_pending_expectation` 比的是
  `source_action_id == … && &expected_event == …`（注释明写 "what matters is the pattern and the
  action it came from"）；2) `executive/mod.rs:478-486` `register_expectation_for_scope` 的去重
  **只比 `source_action_id` + scope 索引，完全不比 `expected_event`** → 同 action 的第二条返回
  `Ok(false)`；3) `runtime.rs:1103` 在 intent 循环**之外**只建一个 `ActionId::new()`，整份计划共用
  （`:1104-1126` 每个 Act intent 一个 pattern、`:1136-1151` 每条声明预期也复用它）；
  4) 守卫 `runtime.rs:1111-1116` / `:984-989` 因 pattern 不同而放行，紧接着登记被拒，
  `let _ =` 静默丢弃（`:1117`、`:1142`）；5) 工具类预期 scope 恒为 `Global`
  （`executive/mod.rs:463-465`），声明预期为事件 scope（`runtime.rs:990`），同一计划内相同。
- 触发条件：一个计划含 ≥2 个不同工具的 Act intent（上限 32，`planner.rs:29`）或 ≥2 条
  `DecisionPlan.expectations`（上限 4，`planner.rs:32`）。
- 后果：第 2..N 个工具的"如期发生/没如期发生"不进跟进轮工作记忆，第 2..N 条声明预期永不登记——
  而这套机制存在的理由正是后者。现有测试全是单 Act/单声明，覆盖不到。
- 建议修法：把 `expected_event` 并入登记侧去重键（与 `has_pending_expectation` 对齐），或让每个
  intent/声明各持一个 `ActionId`。
- 置信度：已复核

### [high] Executive 恢复被"配置下调"整份拒绝 → 活版本卡在 1 → 落盘永久 Conflict、每秒重试 —— 重报（仍存在，已验证）
- 位置：`crates/yunxi-core/src/executive/mod.rs:686-692`、`:781`
- 判据：BUG
- 证据链：1) `:688-692` 在
  `attention_budget.total > self.policy.attention_budget_capacity` 或
  `reserved_for_critical > critical_attention_reserve` 时返回
  `Err("Executive snapshot exceeds the current policy budget")`；2) 快照里的 `total` 就是上一版
  策略的 capacity，所以"把 capacity 调小"必触发；3) 配置层允许这么做
  （`plugins/model/src/config/executive.rs:132-139` 只校验 `capacity > 0` 且 `reserve <= capacity`）；
  4) 宿主恢复失败即 "starting with clean state"（`plugins/model/src/yunxi/bridge.rs:1121-1132`），
  此时活版本 = 1；5) `:781` `state.version = snapshot.version.max(1)` 是版本**唯一**来源；
  6) store 对 `stored > version` 直接 `Conflict`（`executive_store.rs:865-866`），保存 worker 对
  Conflict 只置 `dirty`、warn、1s 后重试同一 payload。
- 触发条件：`executive.attention_budget.capacity`（或 critical reserve）被调小一次，然后重启。
- 后果：版本永远停在 1 而库里是 V → pending expectations/decisions/conflicts/plan 从此不再落库
  （重启即丢），同时每秒一次事务与 WARN，直到进程重启或一次 Global 擦除。
- 建议修法：恢复时把活版本抬到 `max(snapshot.version) + 1`（或提供 `adopt_version`）；预算超限用
  clamp 而不是整份拒绝。
- 置信度：已复核

### [high] Executive 快照往返丢掉逐条作用域归属：恢复后一律变 Global → 跨会话兑现 + 按作用域擦除失效（新发现）
- 位置：`crates/yunxi-core/src/executive/mod.rs:740-778`（关键 `:762-772`）；根因
  `crates/yunxi-core/src/executive/snapshot.rs:19-29`
- 判据：BUG
- 证据链：1) `ExecutiveSnapshot`（`snapshot.rs:19-29`）里**没有**任何 per-item scope 字段，
  scope 只存在于 `ExecutiveStore::save(scope, snapshot)` 的文档级区分（`persistence.rs:103-107`）；
  2) `restore_snapshot` 把恢复进来的每条 expectation 的 scope 索引硬写成 `Global`
  （`mod.rs:762-772`），conflict/goal/plan/decision 同样（`:740-745`、`:747-755`、`:757-760`、
  `:774-778`）；3) `ExecutiveScope::admits` 对 `Global` 恒真（`persistence.rs:49-51`），而
  `observe_expectations_resolved` 正是用它决定能否匹配（`mod.rs:541-559`）；4) 生产里确实产生非
  Global 预期：`runtime.rs:986-993` 用 `ExecutiveScope::for_event(event)`，群/私聊事件带
  `EventScope::Conversation` → `Conversation{c}`；声明 pattern 可以是 `EventType(MessageReceived)`
  （`planner.rs:1332-1341`），而 `expectation.rs:54` 对事件类型只比类型不比会话；5) 恢复前这种串味
  是被测试钉死的禁止行为（`mod.rs:1302-1315`）；6) 宿主把整份投影按 Global 存
  （`plugins/model/src/yunxi/executive_store.rs:794-800`）并在启动时读回（`:759-778`）；
  7) 结算后归属也错：`runtime.rs:880-900` 按 `resolved.scope` 归档，而读取端
  `runtime.rs:931-935` 只查 `ExecutiveScope::for_event(event)` → 归到 Global 桶的 note 没有会话回合
  会读；8) `clear_for_scope_data_erasure` 对 expectation 只认 scope 索引（`mod.rs:883-902`，没有
  conflict 那样的参与者兜底 `mod.rs:943-956`）。
- 触发条件：进程重启（或任何一次成功的 `restore_snapshot`）且快照里有 pending expectation；随后
  **另一个**会话产生一条能匹配该 pattern 的事件（例如 `EventType(MessageReceived)` 被别的群的入站
  消息命中）。
- 后果：A 会话的预期被 B 会话的事件吃掉并删除，A 的跟进轮既收不到"如期发生/没如期发生"，note 还被
  归档进无人读取的 Global 桶——静默丢数据 + 跨作用域串味；这些行同时按作用域擦除删不掉。
- 建议修法：把 scope 随条目一起落盘（或在 snapshot 里带上 `expectation_scopes` 等 owner 索引），
  恢复时按存下来的 scope 安装，而不是一律 `Global`。
- 置信度：已复核

### [high] 到期线索投递成功后的结案失败把"已发出去的消息"连同 actions/feedback 一起丢掉，宿主只收到 planner error（新发现）
- 位置：`crates/yunxi-core/src/runtime.rs:2022-2028`（关键 `:2023-2024`）；仓内既有测试即该时序
  `runtime.rs:8558-8624`
- 判据：BUG
- 证据链：1) 派发循环 `:1748-1964` 先把每条结果 `actions.push(result)`（`:1963`），随后
  `:2022-2024` 在 `due_delivery_attempted && all_due_deliveries_succeeded` 时执行
  `self.resolve_due_open_loop(&input, applied_state_updates).await?`——`?` 直接向外抛 `Err`，而
  `PlannedProcessingOutcome` 到 `:2031` 才构造，于是 `actions`、`feedback`（`:1940`/`:1948` 内联
  observation）与 `:2030` 的 `record_planner_decision` 全部丢失；2) `resolve_due_open_loop`
  （`:2622-2669`）把 `services.open_loops.resolve(...)` 的宿主端口错误映射成
  `PlannerError::StateUpdate`；3) 仓内测试 `delivered_due_replay_retries_resolution_without_redelivery`
  （`:8558-8624`）用 `with_resolve_failures(...,1)` 复现：首次调用断言 Err 且 `calls == 1`
  （消息真的发出、端口已被调用），重放只得到 `Rejected(Duplicate)` 且 `calls` 仍为 1 → 那条
  `Delivered` 结果永远不会交回宿主；4) 宿主链：driver 只在 Err 分支调 `on_planner_error`
  （`driver.rs:486`），Kovi 该回调只 retry claim + release + 打一行日志（`bridge.rs:3634-3649`），
  而投递账全在 `record_planned`（`bridge.rs:3652+`）——撤回联动、Memory v2 写回、续聊生命周期一条
  都不走；5) 同一函数的取消路径 `:1750-1768` 已按相反口径修过（返回已执行前缀），这条路径违反同一
  不变量。
- 触发条件：`ProspectiveMemoryDue` 事件计划里既投递可见消息又提议 `ResolveOpenLoop`，随后
  open-loop 存储 resolve 失败（DB/端口瞬时错误）。
- 后果：消息已上线，宿主却收到 planner error → 撤回联动/记忆写回/续聊生命周期全不落，可能被记成
  "这轮没说话"；core 内部工作状态已在 `:1943-1948` 内联更新，两侧不一致。
- 建议修法：把 `:2015-2028` 的结案失败降级成 ActionResult/反馈里的失败结果，不要在派发之后让 `?`
  直接返回 Err。
- 置信度：已复核

### [high] 同一 subject 的两条长期要求并发写入会互相作废，两条都被删掉——静默丢数据（新发现）
- 位置：`crates/yunxi-core/src/memory.rs:849-859`
- 判据：BUG
- 证据链：1) `:849` 先 `store.remember(&draft).await?` 写新条；2) `:851-853` 再
  `store.recall(&MemoryQuery::profile(scope, MAX_PERSON_PROFILE_FACTS))` 读"同 subject 的其它
  条目"；3) `:855-858` 命中即 `store.forget(scope, memory.id())`；4) store 侧锁模式可复核：
  `plugins/model/src/yunxi/memory_store.rs:873` `remember` 取**排他**
  `lock_memory_maintenance`、`:909` `recall` 取**共享** `lock_memory_read`、`:938` `forget` 取排他；
  两写并发时 A 的 recall 被 B 的 remember 排他事务挡住，等 B 提交后才执行 → A 与 B 都看到
  {A1,B1}，双方各删**对方**的新条 → 该 subject 一行不剩；5) 两个调用都返回 `Ok(written)`，宿主
  `plugins/model/src/yunxi/memory_writeback.rs:557-576` 回执仍写"已记住长期要求"。
- 触发条件：同一 person、同一 subject 的两条 `memory.remember(kind=profile)` 的读-改-写交错；
  可达路径是同一个人两个会话回合并发（会话协调器只按会话串行，私聊与群聊回合并发且都带
  `speaker_person_id`）。
- 后果：一条 importance=70、每轮注入、用户与模型都以为已生效的"必须一直遵守"的要求静默消失，回执
  谎报成功。
- 建议修法：把"作废旧条"下沉成 store 的原子操作（按 `(scope, subject)` 条件删 / `ON CONFLICT DO
  UPDATE`），Core 不做 read-then-delete。
- 置信度：已复核（core 因果链已走通；并发交错依据 store 的共享/排他锁与 `memory_store.rs:873/909/938`）

### [high] 主动打分表的 `CheckIn` 分支没有任何生产者（`wellbeing_salience` 恒为 0）→ 默认 `call_motives = ["check_in"]` 永不匹配，"她自己起意打电话"这条入口自 2026-08-26 起永久且静默失效（新发现）
- 位置：`crates/yunxi-core/src/proactive.rs:267-274`（唯一 setter）、`:252`（构造时恒 0）、`:702`
  （分支）；宿主侧 `plugins/model/src/yunxi/proactive.rs:132-145`、
  `plugins/model/src/config/proactive.rs:438`
- 判据：BUG（兼 P5：core 声明了"关怀"这一认知输入，两个宿主都不生产它）
- 证据链：1) `proactive.rs:252` `ProactiveCandidate::new` 把 `wellbeing_salience` 置 0，唯一能改的
  setter 是 `:267` `with_wellbeing_salience`；2) 全仓 grep：除本文件单测（`:942`）外**零调用点**，
  宿主唯一构造点是 `plugins/model/src/yunxi/proactive.rs:132-139`（6 参 `new`，随后直接
  `decide_with` `:145`）→ `0 >= 60`（默认门限）恒假，`:702` 分支不可达；3) 该链路唯一产物是
  `proactive_chat::generate_private_reach_out`（`proactive_chat/mod.rs:568`）→
  `reach_out_medium(motive)`（`:587`）→ `call_medium_wanted`（`:40-41`）→ `may_call_for`
  （`config/proactive.rs:261-266`）；4) 默认白名单只有 check_in（`config/proactive.rs:438`），
  而 `[qq_call] enabled=false / outgoing_enabled=true`（`config/qq_call.rs:609`、`:654`）——按文档
  打开 `enabled=true` 后白名单一半恒真、动机一半恒假；5) 生产可达的动机只剩 React/Share/Curiosity
  （`:708`/`:714`/`:720`）；6) `bad823f`（2026-08-26）删掉了宿主侧的
  `.with_wellbeing_salience(...)` 与关键词 wellbeing 信号（`git show bad823f`），把测试改名为
  `natural_language_content_does_not_override_structured_signal_type`
  （`plugins/model/src/yunxi/proactive.rs:238-254`），但**替代的结构化信号从未补上**，而
  `docs/qq-call.md:460`、`config/proactive.rs:165` 与默认白名单仍按"check_in 可产生"写。
- 触发条件：任何打开 `qq_call.enabled = true`（该功能的文档前置）并保持默认
  `call_motives = ["check_in"]` 的部署，定时器触发一次主动私聊接触即可。
- 后果："她主动打电话"这条入口永久失效且完全静默——`reach_out_medium` 对不在白名单的动机直接返回且
  不打日志（`proactive_chat/mod.rs:547-548`），指标 `proactive_speak_check_in` 恒为 0
  （`proactive_chat/observation.rs:92`）。`#打给我` 与 `call.start` 两条入口不受影响。
- 建议修法：给 CheckIn 接一个**结构化** wellbeing 信号（不是关键词匹配——`bad823f` 的测试钉住了
  这一点），或在补上之前把默认 `call_motives` 改成生产可达的动机并同步文档与配置注释。
- 置信度：已复核

### [high] 全 Noop（silent）计划携带 `ResolveOpenLoop` 时会零投递当场结案：提醒到期而模型这一轮不说话 → 线索被永久标记已处理，人从未收到提醒（重报并升级：上一轮仅列为"存疑"）
- 位置：`crates/yunxi-core/src/runtime.rs:3099-3104`（`deferred_due_open_loop_resolution` 的
  `requires_delivery` 前置）、`:1723-1725`、`:2502-2504`、`:2015-2028`；可达性证据在宿主
  `plugins/model/src/yunxi/core_model.rs:8351-8356` + `:8559-8568`
- 判据：BUG
- 证据链：1) `:3099-3102` `requires_delivery` 只要求"计划里存在非 Noop intent"，全 Noop/空 intents
  的计划在 `:3103` 返回 `None`；2) `apply_state_updates` 的跳过判据是
  `deferred_open_loop_resolution == Some(id)`（`:2502-2504`），`None` 于是**当场**执行
  `services.open_loops.resolve(...)`；3) 收尾分支 `:2015-2028` 因 `deferred_due_resolution.is_none()`
  整段被跳过，`due_delivery_attempted`/`all_due_deliveries_succeeded` 都没机会参与；4) 与
  `:2019-2021` 的注释"纯工具轮次（以及任何没有投递动作的轮次）……线索保持打开"直接矛盾；
  5) **可达性（上一轮列为存疑，本轮走通）**：宿主的 `visible_reply_state_updates`
  （`core_model.rs:8559-8568`）对 `ProspectiveMemoryDue` 返回
  `[StateUpdateProposal::ResolveOpenLoop { open_loop_id }]`，而它正是在 `message.is_none()`（这一轮没有
  可见回复）的分支里被调用（`core_model.rs:8351-8356` 的 `else { visible_reply_state_updates(...) }`）
  → 计划 = 无意图 + `ResolveOpenLoop`，正是上面那个形状。
- 触发条件：提醒/未结之事到期（`ProspectiveMemoryDue`），模型这一轮选择不说话（无可见正文、无工具
  调用）。
- 后果：这条到期线索被永久标记 resolved，而人从没收到过这条提醒；`defer_due_open_loop_without_schedule`
  的保守路径（保持打开、不再排期）没有生效。属"静默丢提醒/未结之事"。
- 建议修法：`deferred_due_open_loop_resolution` 只要"计划提议结案"就返回 `Some(id)`（去掉
  `requires_delivery` 前置），让结案一律经过投递结果判断。
- 置信度：已复核（core 因果链 + 宿主可达路径均逐行核对；上一轮 `code-review-2026-09-16-full-tree.md`
  §5 存疑 2 同源）

---

## 3. medium

### [medium] 到期线索：`due_terminal_non_success` 不区分"是不是投递动作" → 已成功送达的提醒被判成"这轮没办成"并永久不再排期（新发现）
- 位置：`crates/yunxi-core/src/runtime.rs:1904-1906`（对照 `:1902-1903` 的注释与 `:1907-1913` 的投递
  判定）、`:2015-2017`
- 判据：BUG
- 证据链：1) `:1882-1901` 定义 `terminal_non_success`（覆盖 `ToolFailed`/`Indeterminate`/
  `TargetUnavailable`/`DeliveryResolutionFailed`/`Failed{retryable:false}`）；2) `:1904` 只要它成立就置
  `due_terminal_non_success`，**没有** `action_delivers_to_target(&proposed)` 前置，而 `:1907` 的
  `due_delivery_attempted` 有；3) `:2015` 该标志优先于 `:2018` 的投递分支 → 即使
  `due_delivery_attempted && all_due_deliveries_succeeded` 都为真也走
  `defer_due_open_loop_without_schedule`；4) store 侧 `defer(id, None)` = `status='open', due_at=NULL,
  triggered_at=NULL`（`open_loop_store.rs:662-669`，判据在 `open_loop.rs:538-558`）→ 该提醒**永不再
  触发、也永不成结**。
- 触发条件：同一份计划里既有投递成功的表达（Speak）又有终态失败的作为（Act）。**树内可达性受限**：
  QQ 宿主今天不混 Speak+Act（`core_model.rs:3548-3550` 工具计划全 Act），但 core 自己的
  `DueMultiActionModel`（`runtime.rs:5729-5751`）与任何按 Core 契约构造的宿主会产出。
- 后果：提醒已经真的送到人面前，线索却被重新打开并永不成结，长期留在"未结之事"列表里进入每轮
  planner 上下文；与 `:1902-1903` 的注释矛盾。
- 建议修法：`:1904` 的置位加上 `action_delivers_to_target(&proposed)` 前置（或直接删掉该分支，让
  `:2018-2028` 的投递判据统一决定）。
- 置信度：已复核（代码级矛盾已复核；树内触发条件如上述受限）

### [medium] 数据擦除不清 `expectation_notes`：擦除后过期元数据继续回注提示词（影响面比上一轮描述的小，定性需修正）—— 重报（仍存在，已验证）
- 位置：`crates/yunxi-core/src/runtime.rs:544-546`、`:879-901`、`:904-937`、`:2118`、`:1469-1499`
  （上一轮报 `runtime.rs:904-928`、`:1462-1502`，行号已平移）
- 判据：BUG
- 证据链：1) `:544` `expectation_notes: HashMap<ExecutiveScope, VecDeque<WorkingObservation>>` +
  `:546` `expectation_note_order`，`:745-746` 初始化，是 runtime **私有字段**（不在 `WorkingState` 里）；
  2) `:904-928` `push_expectation_note` 唯一的删除路径是 scope 数超限淘汰（`:922-926`，上限
  `MAX_EXPECTATION_NOTE_SCOPES = 1024`，`:58`），每 scope 上限 8 条（`:910-912`，`:56`）；
  3) `:931-937` `expectation_notes_for` 只 clone 不消费，每轮经 `:2118`
  `.with_expectation_notes(...)` 注入 `PlannerInput`；4) 四个擦除分支 `:1469-1499` 只调
  `DataErasureState::{begin,end,begin_conversations,end_conversations}`，内部只操作 `WorkingState`
  （`:632` `state.purge_person_domain(...)`、`:671` `state.purge_conversation_domains(...)`），
  **没有任何一处碰 `expectation_notes`/`expectation_note_order`**。
  **对上一轮影响描述的修正**：上一轮写成"被删者原话派生的文本继续进提示词"。本轮核实：全仓
  **生产代码没有任何 `ExpectedEventPattern::{MessageContains,Custom}` 构造点**
  （`expectation.rs:21/31` 只有类型与匹配、`working_memory.rs:445/457` 只有消费、
  `executive/mod.rs:1436` 与 `executive_store.rs:2639/2731/2770` 都在测试里），且**派生工具预期一律
  `for_trace(root)`**（`:1124`）→ 其解析结果走 `:890-895` 进工作记忆、**永远进不了 notes**。
  树内唯一能进 notes 的是宿主的声明预期（`core_model.rs:3350-3351` 白名单只有 `message_received`，
  `:3471-3474` 构造 `ExpectEvent{MessageReceived}`），`describe_expectation` 产出的是枚举名文本，
  不含用户内容。
- 触发条件：对某 person/conversation 完成擦除（barrier 成功返回）后，该作用域再出现任意新事件。
- 后果：树内影响是**过期元数据（含该作用域的 person/conversation id 与陈旧"预期结果"文本）在擦除后
  继续回注提示词**，与 `docs/privacy.md` 的删除口径不一致；但**只要宿主改用公开的
  `MessageContains`/`Custom` 模式注册预期，同一缺口立刻变成真实原话泄漏**——这才是这条缺口必须修的
  理由（`ExpectedEventPattern` 是 core 公开类型，第二个宿主完全可以这么用）。
- 建议修法：擦除 arm 里按 person 的直连会话集合与 conversation 同时删 `expectation_notes` 条目并清
  `expectation_note_order` 对应项；同时明确 note 是否应改为"读后即焚"。
- 置信度：已复核（含对上一轮结论的更正；更正依据：全仓构造点 grep + `:1124` 的 `for_trace`）

### [medium] 私聊自主回合（Direct tick）被 `event_is_private_to` 判成非私密 → person 名下的未完结线索与目标在该轮不水合，且计划一旦提及它们整轮报错（新发现）
- 位置：`crates/yunxi-core/src/runtime.rs:2213`（判据 `:2871-2883`；`person_id` 来源 `:2150-2156`、
  `:2885-2906`）
- 判据：BUG
- 证据链：1) `planner_input_with_context` 先用 `:2151-2156` 拿到 `person_id`（`event_person_id`
  `:2856-2863` 对 tick 走 `tick.person_id`，或 `autonomous_direct_person` `:2885-2906` 专门认
  "Conversation scope + Direct + person" 的 tick）；2) `:2201-2211` 用这个 person 无条件召回 person
  记忆/档案，紧接 `:2213` `if event_is_private_to(&event, person_id)` 才水合
  `OpenLoopOwner::Person`（`:2214-2217`）与 `GoalOwner::Person`（`:2218-2223`）；
  3) `event_is_private_to`（`:2871-2883`）对 `EventScope::Conversation` **只认
  `WorldEventKind::MessageReceived` 且 Direct**（`:2876-2880`），tick 不是 MessageReceived ⇒ 恒
  false，而它的文档（`:2867-2870`）与 `docs/privacy.md:53` 的口径都是"私聊就展开"；
  4) 两个宿主都以 Conversation scope + Direct + person_id 发这种 tick（`bridge.rs:1287-1292`、
  `apps/yunxi-cli/src/lib.rs:651-655`），`WorkingState` 也会把 tick 记进会话态
  （`working_state.rs:415-417`）——即同一轮里判得出这是私聊，只有 `:2213` 那个判据判不出来；
  5) 对照 Mind 那条路：`mind/snapshot.rs:664-677` 对同一 tick 正是靠 `autonomous_direct_person`
  恢复 person 私密作用域。
- 触发条件：私聊里由宿主发起自主/续聊回合（QQ 侧 autonomous 调度、CLI 侧 `run_autonomous_turn`），
  且该人有 person 名下的未完结线索或目标。
- 后果：她"自己想说话"的私聊回合里看不到自己欠这个人的事，可能重复追问或错过跟进；若计划真提出
  `ResolveOpenLoop`/`DeferOpenLoop`，`apply_state_updates` 的校验（`:2362-2381` →
  `planner_input_contains_open_loop` `:3106-3111`）会因"未水合"直接 `Err`，整轮计划被丢。
- 建议修法：`event_is_private_to` 改用会话类型判定（Direct tick 也算私密），或直接复用
  `autonomous_direct_person` 的判据。
- 置信度：已复核

### [medium] core 的四个可选打分/压制输入（prospective / availability / suppression / global suppression）在两个宿主都零调用 → 1 个动机、3 个 silence reason 生产不可达，限频规则实际活在 core 之外（新发现，P4）
- 位置：`crates/yunxi-core/src/proactive.rs:262`、`:277`、`:283`、`:107`（不可达分支 `:497-506`、
  `:538-540`、`:693-701`）
- 判据：P4
- 证据链：1) `with_prospective_signal`（`:262`）、`with_availability`（`:277`）、`with_suppression`
  （`:283`）、`ProactiveContext::with_global_suppression`（`:107`）全仓 **零调用点**（仅 `:881` 测试
  用到 availability）；2) 生产唯一打分入口只用 `ProactiveCandidate::new` +
  `ProactiveContext::new`（`plugins/model/src/yunxi/proactive.rs:132-143`）→ `prospective` 恒 None、
  `delivery_available` 恒 true、`cooldown_active`/`daily_limit_reached`/`global_*` 恒 false；
  3) 于是 `FollowUp` 支（`:693-701`）不可达（宿主为它准备的指标键 `proactive_speak_follow_up`
  （`proactive_chat/observation.rs:91`）与账本桶 `:47` 成为死键），
  `GlobalCooldown`/`GlobalDailyLimit`/`NoEligibleCandidate` 三个 silence reason 也不可达；
  4) 限频其实由宿主在 core **之前**判定（`proactive_chat/mod.rs:325-331` →
  `can_send_within_budget` `:336-369`；`observation.rs:7-11` 注释亦如此写）；5) core 给出的原因还被
  宿主丢弃（`plugins/model/src/yunxi/proactive.rs:147` `Silent(_) => Ok(None)`）。
- 触发条件：任何一次主动打分（宿主只传 1 个候选）。
- 后果：今天可观察行为与"core 只打分、宿主做门禁"等价；损失的是契约一致性——core 公开的压制输入与
  `ProactiveSilenceReason` 会被第二个宿主误读（照它实现会得到与 QQ 宿主不同的门禁语义），限频阈值
  因此有两处说法；`call_motives = ["follow_up"]` 这类合法配置同样永远不生效。
- 建议修法：二选一——把宿主的门禁结论真的灌进 `ProactiveContext`/候选（让 core 的 reason 成为唯一
  出处），或删掉这四类无人填的输入与对应不可达分支。
- 置信度：已复核

### [medium] `run`（生产常驻循环）在 1 000 000 回合处静默返回：宿主只 spawn 一次、无 supervisor、无日志，此后所有消息只能得到 `RuntimeClosed`（新发现）
- 位置：`crates/yunxi-core/src/driver.rs:37`（配合 `:311-315`、`:242-251`）；生产唯一调用点
  `plugins/model/src/yunxi/bridge.rs:1188`
- 判据：BUG
- 证据链：1) `driver.rs:37` `const MAX_TURNS_WITHOUT_LIMIT: usize = 1_000_000;`；2) `run` =
  `drive(..., None)`（`:252-259`），`drive` 把 `None` 映射成该常量（`:311-312`）并
  `while driven < limit`（`:315`），到点直接 `return driven`，返回值不区分"队列关闭"与"被上限截断"；
  3) 文档承诺相反：`:242-251` 写 "returns when every producer has dropped their handle"；4) 宿主只
  spawn 一次（`bridge.rs:1188`），全仓无第二处生产调用点、无 supervisor，`run_runtime` 返回后
  receiver 被 drop；5) 之后 `RuntimeHandle::submit` 只会返回 `Err(RuntimeClosed)`
  （`runtime.rs:232-259`），而 `driver.rs` 里没有任何日志。
- 触发条件：一条常驻 Core 循环累计消费 1e6 个事件（每条入站消息、每个工具跟进轮、每 300s 一条
  IdleTick 都计入）。按每天约 1e4 事件量约 100 天连续运行；重启进程会重置计数。
- 后果：认知循环永久消失且不报错，此后所有消息只得到 submit 错误，直到进程重启；队列里的工作丢失。
- 建议修法：把上限变成显式参数（或到达上限时返回可区分的结果并让宿主告警/重启），不要在"无界"路径
  上塞 1e6 且静默截断。
- 置信度：已复核

### [medium] 普通（非自主）回合的 `Deferred` 没有任何重试裁决 —— 重报（仍存在，已验证）
- 位置：`crates/yunxi-core/src/driver.rs:507-517`（配合 `:71-73`、`:540-552`）；上一轮记录在
  `docs/code-review-2026-09-16-full-tree.md:1036`
- 判据：BUG
- 证据链：1) `TurnReport.autonomous` 只在事件是 `AutonomousConversationTick` 时填充（`driver.rs:495`、
  `:507`），普通回合恒为 `None`（`:73`）；2) 重试裁决只在这一支里算（`:509-516` → `:540-552`），
  普通回合的 `Deferred` 只留在 `actions` 里交给宿主；3) `Deferred` 会打在普通可见回复上
  （`plugins/model/src/yunxi/delivery.rs:897-899` mind 快照变更、`:909-911` 投递被顶替、`:680-682`
  源消息撤回）；4) 宿主对普通回合的 `Deferred` 只有一行 warn（`bridge.rs:3794-3801`），并把
  `delivered_replies` 为空记成"沉默回合"（`bridge.rs:3739-3749`），全仓无普通回合重试路径。
- 触发条件：普通回合的可见回复在投递端口拿到 `Deferred`（瞬态顶替）。
- 后果：那条回复永远不发，而系统认为"她选择沉默"。
- 建议修法：把"回合是否需要重排"提升为 `TurnReport` 的通用字段，而不只是自主回合的裁决。
- 置信度：已复核

### [medium] 每任务工具预算的配置值在预留阶段被硬编码上限 32 截断，预检已放行的回合被整轮判失败（新发现）
- 位置：`crates/yunxi-core/src/runtime.rs:1349`（配套 `:1354`、`:1359-1365`、`:1691-1698`、`:1793-1796`）
- 判据：BUG
- 证据链：1) 配置允许到 128：`TaskBudget::validate` 只拒 0 与 `> MAX_TASK_TOOL_ACTIONS`
  （`:167-174`），`MAX_TASK_TOOL_ACTIONS = MAX_PLANNER_INTENTS * 4`（`:43` × `planner.rs:29`=32）
  ⇒ 33..=128 合法；2) per-trace 上限却是另一个更小的常量
  `MAX_TOOL_ACTIONS_PER_TRACE = MAX_PLANNER_INTENTS = 32`（`:40`）；3) 预检用配置值
  （`validate_tool_action_budget` `:1322-1333` → `tool_action_budget()` `:1169-1171`，调用点
  `:1708`）；4) 预留用硬编码常量：`:1349`
  `requested > MAX_TOOL_ACTIONS_PER_TRACE.saturating_sub(used)`，错误里的 `maximum` 也是常量
  （`:1354`、`:1359-1365`）；5) 能力过滤按 `tool_actions_remaining`（`:1691-1698`、`:1210-1213`）
  仍向模型宣告 Act 可用；6) 逐意图预留失败即 `return Err`（`:1793-1796`），整轮以
  `ToolActionBudgetExceeded` 结束，前面已派发的 Speak 结果也随 Err 丢掉（同 H5 的丢投递形态）。
- 触发条件：宿主配置 `task_budget.max_tool_actions = 33..=128`，某因果根已累计用满 32 次工具动作。
- 后果：配置超过 32 的部分完全失效（配 128 实际仍是 32）；合法回合被整轮判失败并丢弃已执行投递；
  错误文案 `maximum: 32` 与配置自相矛盾。默认配置与仓内宿主都不触发 → 潜伏缺陷，只对新宿主爆出。
- 建议修法：让预留与预检共用同一上限（`reserve_tool_actions` 改用 `self.tool_action_budget()`），
  或让 `TaskBudget::validate` 拒绝 `> MAX_TOOL_ACTIONS_PER_TRACE`，并让错误取真实上限。
- 置信度：已复核

### [medium] 多意图计划在派发中途遇到非法意图时 `Err` 直接返回，已投递前缀被丢弃（新发现）
- 位置：`crates/yunxi-core/src/runtime.rs:1771-1797`（循环 `:1748-1964`）
- 判据：BUG
- 证据链：1) 循环逐条派发，成功即 `actions.push(result)`（`:1963`），靠前意图可能已真发出；
  2) 循环体内三处 `return Err`：`propose_action()`（`:1771-1777`）、
  `apply_planned_action_idempotency`（`:1784-1792`）、`reserve_tool_actions`（`:1793-1797`）；
  3) 派发前预检不查内容：`validate_intent_targets`（`:3015-3052`）只比作用域、
  `validate_tool_action_budget`（`:1317-1334`）只数 Act 意图；4) 内容确实可能非法：
  `intent.rs:228-229` → `SpeakAction::validate` → `validate_message`（`action.rs:1043-1060`，空文本/
  NUL/超 32 KiB 或 8192 字符/附件过多都会失败），而 `DecisionPlan::with_intent` 只 push 不校验；
  5) 后果链同 H5（`driver.rs:486` → `bridge.rs:3634-3649`，`record_planned` 全跳过）。
- 触发条件：任何 `ModelBackend` 返回多意图计划，靠前意图正常投递、靠后意图 `propose_action()` 失败。
- 后果：已发消息的投递登记/撤回联动/记忆写回不落，core 把"部分成功"报成"整体失败"。
- 建议修法：派发开始后的任何 Err 都改成返回已执行前缀（`Planned{actions, feedback}` + 失败结果）。
- 置信度：已复核（core 内部因果链走通；现实触发面取决于模型后端输出非法后续意图）

### [medium] 会话被 LRU 淘汰后重建，版本号回到 1，`is_snapshot_stale` 会把上一世的快照判成"当前" —— 重报（仍存在，已验证）
- 位置：`crates/yunxi-core/src/working_state.rs:351-362`（配套 `:376-382`、`:654-659`）
- 判据：BUG
- 证据链：1) `:355` `map_or(Ok(1), ...)`：会话不存在时版本取 1；2) `:376-382` 达到
  `max_conversations` 时 `pop_front()` + `conversations.remove()`，版本随状态销毁；3) `:386`
  `entry().or_default()` 重建同一 conversation_id → 版本重新从 1 起；4) `:654-659`
  `is_snapshot_stale` 只比 `state.version != snapshot.version`，撞号即返回 false（不陈旧）；
  5) 单调不回退的 `global_version`（`:662-664`）没有被该判据使用。
- 触发条件：宿主持有 `state.conversation()` 的快照跨过一次 LRU 淘汰 + 重建，且两世达到同一版本号
  （例如都在 v1 被读）。**可达性说明**：仓内无生产调用方（`is_snapshot_stale` 只在
  `working_state.rs:921` 等测试中出现），触发面是 core 公开 API 契约。
- 后果：上一世甚至擦除前的快照被判为"当前"；`:546-547` 文档承诺的"擦除后调用方不会把旧快照误当
  当前状态"在该路径不成立。
- 建议修法：会话版本改成不随状态销毁的单调计数器，或把 `global_version` 一并纳入陈旧判据。
- 置信度：已复核

### [medium] 旧版工作记忆载荷（`attempts`）反序列化后静默变成空历史（新发现）
- 位置：`crates/yunxi-core/src/working_memory.rs:260`（相关 `:250-263`、`:311-314`）
- 判据：BUG
- 证据链：1) `d074199` 把 `attempts: Vec<WorkingAttempt>` 改成 `entries: Vec<WorkingEntry>`，**无
  `serde(alias)`**；2) `:250-263` 无 `deny_unknown_fields`（全仓仅 `planner.rs:126`、`:536` 有）
  → 旧载荷的 `attempts` 数组被忽略；3) `:260-263` 两字段带 `#[serde(default)]` → 反序列化**成功**
  得空历史；4) `:311-314` `is_empty()` 为真，配合 `planner.rs:793` 的 `skip_serializing_if`，下次
  落盘整个字段被省略 → 丢失被写回。
- 触发条件：宿主落盘 `PlannerInput` 后用新版本读回一份 `d074199` 之前写下的文档。
- 后果：该任务整段工具历史（参数+结果摘要）静默消失，无错无日志。**可达性**：仓内无生产落盘
  `PlannerInput` 的路径。
- 建议修法：给该类型加 `deny_unknown_fields`（让旧形状响亮失败），或补一个能读旧 `attempts` 数组的
  兼容反序列化。
- 置信度：已复核（改名与缺省链逐条核对；触发面取决于宿主是否落盘）

### [medium] "同 subject 只留最新一条"只在旧条落在档案展示窗口（12 条）内时成立，窗口外的旧条永不作废（新发现）
- 位置：`crates/yunxi-core/src/memory.rs:852`（配合 `:44`、`:500`、`:855-858`）
- 判据：BUG
- 证据链：1) `:852` 用 `MemoryQuery::profile(scope, MAX_PERSON_PROFILE_FACTS)` 当"同 subject 扫描
  器"；2) `:500` `limit: limit.clamp(1, MAX_PERSON_PROFILE_FACTS)`，`:44` 该常量 = 12，调用方**无法**
  放大窗口；3) store 严格执行 limit 且排序 importance DESC/occurred_at DESC
  （`plugins/model/src/yunxi/memory_store.rs:602-603`、`:928`），同 importance=70 时等于按写入时间
  倒序；4) 该人已有 ≥12 条带 subject 的 profile 行时，被改写的旧条必然落选，`:856` 永不命中；
  5) 台账 §18/§19.2 与工具描述（`plugins/model/src/model/tool_access.rs:983`）把它写成保证，但真库
  用例只用 1 个 subject，Core 内存替身（`memory.rs:1088-1099`）的 `recall` 不应用 `query.limit()`，
  两条测试都照不到。
- 触发条件：同一个人先写下 12 个不同 subject 的长期要求，再改写最早那个 subject（如"称呼"改口）。
- 后果：库里同时存在两条互斥的长期要求；旧条 importance=70 永不进入保留期清理
  （`memory_store.rs:228-237` 只删 `importance < 70`），成为永久残留；一旦前 12 条中有任一条被删，
  旧口径就重新出现在"必须一直遵守"的档案块里，每轮误导模型。
- 建议修法：作废旧条按 `(scope, subject)` 直接查库（store 提供按 subject 的查找/条件删除），不要
  复用带展示上限的 profile 查询。
- 置信度：已复核

### [medium] profile 正文写入上限 1000 字符、注入上限 200 字符，超出部分每轮静默丢掉且无标记（新发现）
- 位置：`crates/yunxi-core/src/memory.rs:878`（配合 `:32`、`:38`）
- 判据：BUG
- 证据链：1) `:38` `MAX_MEMORY_REQUEST_CONTENT_CHARS = 1_000` 是模型经工具写入 profile 正文的上
  限，`bounded_request_text`（`:798-803`）只按它 `.chars().take()`；2) `:843-845` 用该正文整条落
  库，`validate` 只查 4096 字符/8192 字节（`:646-666`）；3) 注入侧 `:878`
  `.chars().take(MAX_PERSON_PROFILE_LINE_CHARS)`，而 `:32` 该常量 = 200；4) 宿主真的这么注入：
  `plugins/model/src/yunxi/core_model.rs:6643`；5) 全程无省略号、无截断标记，写入侧也不按 200 校验。
- 触发条件：模型一次 `memory.remember(kind=profile, subject=...)` 写入 200–1000 字符正文（工具
  schema 的 content 无长度约束）。
- 后果：长期要求的后半段永远不进上下文（如"别提我的工作"后面的例外条件被吃掉），用户以为整条已
  被记住；而正文在库里完好，排查时看不出问题。
- 建议修法：把 profile 正文的写入上限对齐 `MAX_PERSON_PROFILE_LINE_CHARS`（或超限显式拒绝）。
- 置信度：已复核

### [medium] `continuation_to_agent` 在 core 内部有三处判据不一致：权威表认它、`mind/decision.rs` 与 `attention.rs` 都不认（新发现）
- 位置：权威规则 `crates/yunxi-core/src/planner.rs:1040-1046`；过期副本
  `crates/yunxi-core/src/mind/decision.rs:89-95`；漏读
  `crates/yunxi-core/src/attention.rs:66-89`（来信分支落在 `:73` 的最后一级）
- 判据：P4
- 证据链：1) `event.rs:682-689` 的字段契约写明"判定成立时这条按'对她说的'处理——可以产生可见回复"；
  2) 权威表 `planner.rs:1040-1046` 含 `!continuation_to_agent` + `:1068-1072`（非 ambient → `Reply`）；
  3) **`mind/decision.rs:89-95`** 手写同一析取，**缺 `!continuation`** →
  `:94 push_reason(MindReasonTag::LowSocialValue)`；该字段由 `4d7e41f` 引入，同一提交给宿主那份加了
  条件，`git show 4d7e41f -- crates/yunxi-core/src/mind/decision.rs` 为空——core 这份没跟上；
  4) **`attention.rs:66-89`** 逐条只读 `Direct / stop_requested / replies_to_agent /
  addressed_to_agent / explicit_request`，没有 `continuation_to_agent`，于是落到
  `priority == High ? Attend : ObserveOnly`；而这是**规划前的硬门**——
  `runtime.rs:1678` `if !observation.attention.should_invoke_planner() { return
  observed_without_planning(...) }`，连一轮模型都不花，`baseline_disposition` 永远读不到；
  5) 今天只有 QQ 宿主用一个隐藏约定兜住：`bridge.rs:4138-4140` 把该字段也抬成
  `EventPriority::High`（引入提交即明说"入站优先级按 High"），所以线上看不出问题；
  6) 台账 `docs/core-abstractions-ledger.md:2236` 自己点过"attention.rs 与 mind/decision.rs 各写了
  一遍同样的析取"，`:2289` 把收口记为已完成，但 `5a759f6` 只改了 `planner.rs` + `core_model.rs`。
- 触发条件：任何宿主按字段文档构造 `continuation_to_agent: true` 的群消息，Mind 非 Disabled 时
  `low_social_value` 标签进决策记录与模型上下文；若优先级留 Normal（core 不报错、不告警）则更重——
  该消息被判 ObserveOnly 永不回复。
- 后果：同一条消息 core 基线判"该回"、Mind 投影打低社交价值、注意力阶梯直接不叫 planner——正是这张
  表要消灭的静默失败形态；第二条宿主照文档实现会静默丢回复。
- 建议修法：`mind/decision.rs:89-95` 改为调用 `crate::planner::is_ambient_group_message`，
  `attention.rs` 来信分支补上 `continuation_to_agent`（或让注意力直接复用 `baseline_disposition`）。
- 置信度：已复核（三条链均逐行走通；现实影响依赖宿主是否抬优先级）


### [medium] core 里硬编码了 QQ 宿主的命令前缀 `#`，与 planner.rs 自己声明的边界相反（新发现，P2）
- 位置：被违反的声明 `crates/yunxi-core/src/planner.rs:1056-1057`；违反点
  `crates/yunxi-core/src/mind/decision.rs:85-88`、`crates/yunxi-core/src/model/intrinsic/mod.rs:100`
- 判据：P2
- 证据链：1) `planner.rs:1056-1057` 明确写"**平台自己的闸门仍然归宿主**：命令前缀（`#`）……由宿主
  在提交事件或做计划时收窄"；2) 宿主确实自己做：`bridge.rs:38-41` `is_host_command_text`、
  `core_model.rs:2960-2965`；3) **但 core 自己也做了两遍**：`mind/decision.rs:85-88`
  `trim_start().starts_with('#')` → `DecisionDisposition::Silent` 直接 return；
  `model/intrinsic/mod.rs:100` `text.starts_with('#')` → `None`（直接拒答）；4) `#` 不在 core 任何
  协议里（core 的标记是 `[[…]]`），`apps/yunxi-cli` 全仓 `starts_with('#')` 零命中。
- 触发条件：任何宿主提交一条以 `#` 开头的用户消息（Markdown 标题、话题标签等），或第二个宿主根本
  没有 `#` 命令。
- 后果："谁是命令"从宿主口径变成 core 无条件知识：对没有 `#` 命令的宿主，用户消息被静默降级
  （Mind 投影置 Silent 使 `changes_baseline()` 为真 → `mind_outgoing_fence_required` 为真，
  `core_model.rs:3225-3231`；intrinsic 后端直接拒答），宿主没有开关能关掉它。当前
  `IntrinsicModelBackend` 无生产构造点，现实损害限于 Mind 投影那条。
- 建议修法：删掉 core 这两处 `#` 判断，改由宿主提交事件时收窄（`visible_reply_allowed` 或宿主
  plan 侧）。
- 置信度：已复核

### [medium] `relation_read`/`affect_read` 的 `#[serde(default)]` 默认 `Ok`，把这两个字段存在的唯一理由（fail-closed）又打开了（新发现，P3）
- 位置：`crates/yunxi-core/src/planner.rs:774`、`:779`（默认值定义 `:726-736`）；消费点
  `crates/yunxi-core/src/runtime.rs:2463`
- 判据：P3
- 证据链：1) `:719-736` `PersonStateRead` 的 `Unavailable` 文档写"Core must not persist anything
  derived from this snapshot — least of all a fresh default over a real row"，而 `#[default]` 落在
  **`Ok`**（`:731-732`）；2) 两个字段都是 `#[serde(default)]`，注释自称"V1 payloads default to `Ok`,
  which preserves their original write behavior"（`:772-775`、`:777-780`）；3) 缺字段的载荷 →
  `relation_read == Ok` 且 `relation == None`（Option 缺省也是 None）→ `runtime.rs:2463`
  `if !input.relation_read.is_writable() { continue; }` 放行 → 整行回写覆盖库里那一行；
  4) 那个 `None` 会被折成"刚认识"：`core_model.rs:8471-8481` 用 `evolve_interaction_state`
  （`planner.rs:292-293` 对 None 走 `RelationState::new`）后无条件产出
  `StateUpdateProposal::Relation(...)`；5) 同批的 `:782-802`（`mind`/`executive`/`effect_ceiling`）
  也带着"Older payloads and V1 hosts"注释且未与 `skip_serializing_if` 配对，按台账 §15.2 自己的
  判据（配对=结构性，单独出现=兼容）同属兼容一类；全仓没有任何生产路径反序列化 `PlannerInput`
  （`from_value::<PlannerInput>` 只在 `planner.rs:2325`/`:2365` 的测试里）。
- 触发条件：一份不带这两个字段的 `PlannerInput` 载荷被读入（注释说 V1 载荷就是），或宿主手搓
  `PlannerInput::new()` 后忘记标 unavailable，且该轮存储读失败。**当前仓内不可达**（无生产反序列化
  路径），是潜伏缺陷。
- 后果：静默数据损坏——把真实的关系/情绪行覆盖成默认值，正是 `:719-725` 与
  `runtime.rs:2249-2254` 的注释要防的那件事。
- 建议修法：把 `#[default]` 移到 `Unavailable`（缺字段即 fail-closed），或为 `PlannerInput` 写自定义
  `Deserialize`，让"字段缺失"取 `Unavailable`。
- 置信度：已复核（代码路径逐段核过；触发面潜伏）

### [medium] 被取消的一轮已经把声明预期登记进 Executive，而没有任何路径撤回它：幽灵预期最长挂 30 天，可被无关消息"兑现"或报成"没如期发生"（新发现）
- 位置：`crates/yunxi-core/src/runtime.rs:1713-1721`（登记在守卫检查之前）、`:1136-1151`
  （声明预期不带 `for_trace`）、`:1266-1270`（`settle_trace_expectations` 只结算 trace 归属的）
- 判据：BUG
- 证据链：1) `:1713` `register_plan_expectations(&planner_event, &plan)` 在 `:1714` 的守卫检查
  **之前**执行（注释解释说"结果先于预期到达会漏"，这个顺序本身是对的）；2) `:1136-1151` 里声明
  预期走 `register_conversation_expectation`，最终 `executive.register_expectation_for_scope(scope,
  expectation)`，**从未 `.for_trace(root)`**（对比 `:1117-1125` 的工具派生预期带了 `.for_trace`
  `(root)`）→ 它的 `trace_root` 恒为 `None`（`executive/expectation.rs:171-172`、`:202-205`）；
  3) 守卫拒绝时 `:1714-1721` 直接返回一个 `DecisionPlan::silent()`，而
  `:1255-1290` `release_tool_budget_root_if_terminal` 里唯一的清理是
  `:1270 settle_trace_expectations(root)`，它对 `trace_root != Some(root)` 的条目 `continue`
  （`executive/mod.rs:592-595`）→ 幽灵预期留在 pending 集合里；4) 它的窗口由模型给
  （`planner.rs:1316-1319`，上限 30 天）；5) 之后同一会话再来一条入站消息时
  `executive/mod.rs:553-559` 会调用 `observe()`，`EventType(MessageReceived)` 型 pattern 直接被
  判 Satisfied（若已过期则 Expired），随后 `runtime.rs:880-900` 把它写进该会话的
  `expectation_notes`，下一轮注入提示词。
- 触发条件：宿主守卫（`should_process`）在 `:1714` 或 `:1749` 处返回 false（自主续聊的租约被顶替是
  已知场景），且该计划带 `DecisionPlan.expectations`。
- 后果：模型被告知"你等的回复来了"或"你等的事没发生"，而那两个分支都建立在"上一轮真的发出去了"
  的前提上——这一轮根本没派发；同时它白占 `expectation_limit` 配额。
- 建议修法：声明预期也带上 `trace_root` 并让取消路径按 root 结算，或在 `:1714-1721` 的取消分支里
  显式取消刚登记的这批预期（按 `source_action_id`/id 撤回）。
- 置信度：已复核（登记与清理链已逐行走通）；可达性依赖宿主守卫返回 false，已由
  `driver.rs:352-359` + `runtime.rs:1670/1714/1749` 三处调用坐实存在。

---

## 4. low

### [low] 公开错误的变体名与文案把"电话"和表情包/唱歌写进 core 公共错误，与它自己"只认媒介属性"的判据矛盾（新发现，P1）
- 位置：`crates/yunxi-core/src/proactive.rs:770-771`（`:789-790` 分支体、`:792` 抛出）
- 判据：P1
- 证据链：1) `ProactiveValidationError::CallRequiresSpeech` 的文案是
  `"a speech-only medium cannot carry attachments, stickers or singing"`，该错误类型经
  `lib.rs:142` 出现在 core 公共 API，并被 `action.rs:554-555` 包进动作校验/反序列化的失败信息；
  2) 同一函数的文档（`:780-782`）却明确声明 core 不认识"电话"、只按 `is_speech_only()` 属性判定，
  而 `SpeakMedium::HostDeclared` 的存在正是为了让宿主自己命名媒介（`action.rs:253-271`）；
  3) 分支体写死两种内容形态：`message.sticker_label().is_some() || message.is_sing()`
  （`:789-790`）——这两个字段的定义与"宿主没有表情包库/唱歌通道就退化"的后向兼容说明在
  `event.rs:283-293`、`:341-353`（本条的根，不在本片）。
- 触发条件：任何宿主声明的 `speech_only` 媒介配上带 sticker/sing 的内容，或反序列化这样的动作。
- 后果：跨宿主语义错误仅限文案与 API 命名（行为判据本身按属性走，没有错），但对没有通话概念的宿主，
  日志/回执会把任意只出声的媒介说成"call"。
- 建议修法：变体与文案改成媒介属性口径，并把 sticker/sing 换成内容侧的通用属性（一并处理 `event.rs`
  那三个字段的根）。
- 置信度：已复核

### [low] 派发结果分支体只剩注释：能力释放调用被删除后留下一个空 `if` 块与一段说它还在的注释（新发现，死代码）
- 位置：`crates/yunxi-core/src/runtime.rs:1834-1852`
- 判据：BUG
- 证据链：1) `:1834-1846` 的 `if matches!(... Rejected/Failed/Deferred ...)` 条件仍在，`{}` 体内
  **只有注释**，没有任何语句；2) 注释写 "Release is idempotent and only disarms still-Prepared host
  state"，描述的是已经不存在的行为；3) `git log -p -L 1830,1855:crates/yunxi-core/src/runtime.rs`
  显示 `6ddbd7d`（"删掉 `ActionPort::release_unexecuted`——端口回到两个方法"）删掉了唯一的语句
  `port.release_unexecuted(&proposed).await;`，注释与条件被原样留下；4) 全仓
  `grep -rn "release_unexecuted\|no_host_reservations"` 0 命中，台账 §17.2 也与代码一致。
- 触发条件：无（读代码即见）。
- 后果：不是运行期错误，而是死条件 + 与代码相反的注释；本项目明令"删死代码"，且这段注释会让下一个
  读者以为放弃路径已经通知过宿主。
- 建议修法：整块删除，或把注释改写成"预留由宿主自己按租期回收，Core 不再通知"的说明。
- 置信度：已复核

### [low] `planner.rs` 的迁移不彻底：核心谓词 `is_ambient_group_message` 在 Kovi 宿主里仍有一份逐字重复的实现（新发现，P4）
- 位置：`crates/yunxi-core/src/planner.rs:1035-1046`（生产重复处
  `plugins/model/src/yunxi/core_model.rs:5816-5821`）
- 判据：P4
- 证据链：1) `planner.rs:1040-1046` 是 core 的通用实现，`#[must_use] pub fn`，与
  `WorldEvent::baseline_disposition`（`:1062-1073`）同源；2) 宿主另有一份逐字相同的实现
  `core_model.rs:5816-5821`，并在 5 处生产分支里用它（`core_model.rs:3067`、`:5962`、`:5979`、
  `:6000`、`:6484`），而不是用 core 的；3) `crates/yunxi-core/src/lib.rs:117-127` 的
  `pub use planner::{...}` 常量/类型清单里**没有** `is_ambient_group_message`（虽然
  `pub mod planner` 使其仍可经 `yunxi_core::planner::…` 触达），所以最自然的写法是就地再抄一份；
  4) `planner.rs:1052-1054` 的注释声称"以前这张表整个写在 QQ 宿主里……于是第二条宿主必须重写一遍"
  ——迁移把 `baseline_disposition` 收口了，但**没有**把这个谓词一起收口，两份实现今天仍会各自漂移
  （例如给 core 版补一条 `continuation_to_agent` 之外的判据时，宿主那份不会跟着变，而它决定群聊
  配额与互注意向否决）。
- 触发条件：任何一次只改其中一份的修改（不需要运行期输入）。
- 后果：core 与宿主对"这句话是不是对她说的"给出不同答案；`baseline_disposition` 说 Silent、宿主的
  配额/否决却按另一份判据走。
- 建议修法：把 `is_ambient_group_message` 加进 `lib.rs` 的 `pub use planner::{...}`，让宿主改用
  core 的那一份并删掉本地副本（或至少加一条测试钉住两者等价）。
- 置信度：已复核

### [low] 按作用域擦除漏掉 Deferred/已过 TTL 的冲突，且随后的 prune 顺手删掉它们的归属索引 —— 重报（仍存在，已验证）
- 位置：`crates/yunxi-core/src/executive/mod.rs:826-845`、`:959-968`
- 判据：BUG
- 证据链：1) 擦除枚举用 `state.conflicts.active()`（`:826-828`）→ `active_at(now)` →
  `is_active_at` 要求 `status == Open` 且未过 TTL（`conflict.rs:123-125`、`:254-268`）；2) 队列仍保留
  `Deferred`（非终态，`conflict.rs:37-42`）与"已过 TTL 但还没被 `purge_expired` 处理"的条目；
  3) 于是这些 id 不在 `conflict_ids` 里（`:826-838`），`remove_where` 删不到（`:839-845`）；
  4) 紧接着 `prune_scope_indexes`（`:925`）又用同一个 `active()` 集合重建 `conflict_scopes`
  （`:959-968`），把它们的归属索引删掉，之后参与者兜底也救不回 Person 归属
  （`conflict_participates_in_scope` 对 Person 直接 false，`:943-945`）。
- 触发条件：一条冲突被 `resolve_conflict(_, Deferred)`，或 TTL 过期后尚未再 `detect`，此时对该 scope
  发起擦除。**可达性**：全仓 `detect_conflict*`/`resolve_conflict` 无生产调用方，只能由"恢复进来的
  冲突 + TTL 过期"触发（上一轮按 medium 记，按可达性降为 low）。
- 后果：擦除完成后这些记录（`participants` 可含自由文本 `ConflictRef::Label`）仍留在进程内存且永远
  不再属于任何人。
- 建议修法：擦除枚举改用队列全量（状态无关）迭代器，且不要用 `active()` 判定归属存活。
- 置信度：已复核

### [low] `executive.plan.max_revisions` 允许 1..=16，实现被 `MAX_PLAN_REVISIONS = 3` 硬夹 —— 重报（仍存在，已验证）
- 位置：`crates/yunxi-core/src/executive/plan.rs:10`、`:181-183`、`:275`
- 判据：BUG
- 证据链：1) 配置层放行 1..=16（`plugins/model/src/config/executive.rs:140-143`），策略校验同样放行
  到 16（`policy.rs:39-43`）；2) `plan.rs:275` `let max_revisions = max_revisions.min(MAX_PLAN_REVISIONS);`
  而 `:10` `MAX_PLAN_REVISIONS = 3`；3) `:181-183` 还把 `revision_count > MAX_PLAN_REVISIONS` 当非法；
  4) 全仓无 `revise(` 调用方。
- 触发条件：任何 `executive.plan.max_revisions = 4..=16` 的配置。
- 后果：管理员以为在调整计划修订预算，实际恒定 3，无日志、无校验报错。
- 建议修法：让配置校验上限与 `MAX_PLAN_REVISIONS` 共用同一常量，或把常量改成策略值。
- 置信度：已复核

### [low] 注意力预算零生产调用；整数版 `CognitiveBudget::try_consume(0, false)` 在可用量低于预留时把零成本请求判成"拒绝" —— 重报（仍存在，已验证）
- 位置：`crates/yunxi-core/src/executive/attention_budget.rs:222-233`（配套 `:102-107`、
  `executive/mod.rs:661-678`）
- 判据：BUG
- 证据链：1) `:228` `self.available < units || self.available - units < floor`：`units == 0` 且
  `available < reserved_for_critical` 时第二项成立 → 返回 false；2) 兄弟实现
  `AttentionBudget::try_consume` 对 `cost == 0.0` 直接放行（`:102-107`），两者语义相反；
  3) `executive/mod.rs:661-678` 的 `try_consume_attention`/`replenish_attention` 全仓**零生产调用**
  （只有 `lib.rs:74`、`mod.rs:95` 的 re-export），`replenish_attention` 还无条件 `bump` 版本。
- 触发条件：接上该预算后，在 `available <= reserved` 时请求 0 单位；或每轮调用 `replenish_attention`。
- 后果：零成本动作被拒；`replenish` 造成无意义版本自增与落盘。当前是潜伏不一致。
- 建议修法：整数版对 `units == 0` 与浮点版一致地直接放行；`replenish` 只在数值真变了时 `bump`。
- 置信度：已复核

### [low] `MemoryQuery` / `MemoryDraft` 的 `Serialize` 与手写 `Deserialize` 不对称：自己序列化的产物读不回来（新发现）
- 位置：`crates/yunxi-core/src/memory.rs:447` + `:598-620`；`:229-240` + `:622-643`
- 判据：BUG
- 证据链：1) `:447` `MemoryQuery` derive `Serialize` 且 6 个字段全无 skip（`:449-456`），会输出
  `kinds`/`require_subject`；2) 手写 Deserialize 的 `Wire` 只收 4 个字段并 `deny_unknown_fields`
  （`:603-610`）→ `to_value` 的产物再 `from_value` 必然报 unknown field；3) 即便放过，
  `MemoryQuery::profile` 的 `kinds=[Profile]`（`:491`）与 `require_subject=true`（`:499`）在
  `:612-613` 重建时也会丢；4) `MemoryDraft` 同理：`with_subject` 的值会被写出（`:229-239`），而
  Wire 无 `subject` 且 `deny_unknown_fields`（`:627-636`）；对照 `Memory` 的 Wire 显式给了
  `subject` + `default`（`:426-428`），三个类型口径不一致。
- 触发条件：任何 `serde_json::from_value(serde_json::to_value(&query_or_draft))`。
- 后果：core 公开类型的往返契约不成立。仓内目前无生产消费者（唯一相关落盘是
  `apps/yunxi-cli/src/state.rs:102` 的 `Vec<Memory>`，那条能往返），故为潜在缺陷。
- 建议修法：给 Wire 补上 `kinds`/`require_subject`/`subject`（带 `default` 保持旧文档可读），或删掉
  这两个类型用不到的 `Serialize`。
- 置信度：已复核

---

## 已确认不是问题（清白白名单）

**宿主泄漏（P1/P2/P3/P4/P6）判为清白的部分**

- `AutonomousConversationTickEvent`（parent 点名的疑点）：core 自己的通用事件
  （`event.rs:840` 结构、`:980` `WorldEventKind` 变体），且**第二个宿主真的在构造它**
  （`apps/yunxi-cli/src/lib.rs:651`），runtime 只用通用方式处理（`runtime.rs:2860`、`:2886-2906`）
  → 不是"只有 QQ 适配器会产生"的 P1/P6。
- `SpeakMedium::HostDeclared`（P4 疑点）：抽象在位（`action.rs:266-271`）；`runtime.rs` 生产代码
  **一处都不引用 `SpeakMedium`**（全部命中都在 3742 之后的测试里），既没绕开也没硬编码媒介字段。
- `driver.rs:6` 的注释（"Kovi adapter 与 yunxi-cli 各写一份循环"）：现在**两个宿主都走 core 的
  驱动**——Kovi 用 `yunxi_core::run`（`plugins/model/src/yunxi/bridge.rs:3493`，无 planner/port 的
  兼容模式退化为 `run_observed` `:3498`），CLI 用 `yunxi_core::drain`
  （`apps/yunxi-cli/src/lib.rs:719`）。`run` vs `drain` 的差别是文档写明的"常驻 vs 静止即返回"
  （`driver.rs:242-300`），不是宿主特判。
- `planner.rs:1052` / `:1690` 注释声称的迁移：`baseline_disposition` 这张表**确实已经通用**
  （判据全部来自 `MessageReceivedEvent` 自己的字段，无平台概念）；`planner.rs:1686-1723` 的测试
  `the_reply_baseline_is_a_core_rule` 覆盖了它。唯一未收口的是同名谓词在宿主的重复实现（见 low #4）。
- `executive/` 全目录 grep `qq|onebot|napcat|sticker|voice|sing|group|private|message_id|friend|
  表情|语音|唱歌|群聊|私聊|好友|昵称`：只命中举例注释（`persistence.rs:29-30`）与子串假命中
  （`confidence.rs:77` 的 `SingleDirectStatement` 被 `sing` 命中）→ **P1-P4 零命中**。
- `working_memory.rs`/`working_state.rs` 代码中无 QQ/onebot/kovi/sticker/群-私聊词汇、无"宿主不支持
  X 就 Y"的兜底分支、无宿主版本兼容分支；`working_state.rs:129-130`/`:200`/`:774` 的语音/唱歌/
  `qq.call.ended` 属举例注释与测试 fixture。
- `memory.rs` 的 `qq|群|表情|voice|message_id` 命中全部落在注释/文档示例
  （`:26`、`:480`、`:495`、`:823`、`:915`、`:1121`、`:1244-1245`）或测试夹具
  （`:1322-1323`、`:1521`）。
- `runtime.rs` 中 `"group.send"`（`:4990`/`:5045`/`:5084`/`:5156`）、`"qq-message:42"`（`:6213`、
  `:9677`、`:9717`）、`group_message()` 测试夹具（`:5320-5347`）都只是测试里的不透明名字符串，
  按简报豁免；`ConversationKind::{Direct,Group,System}`（`identity.rs:205-209`）是通用会话形状。
- `SelfEfficacyEvidence` 的 `#[serde(default)]`（`runtime.rs:104`/`:107`）：只对两个计数器生效，
  不含任何宿主概念，也没有"旧 payload round-trip"注释 → 不是 P3 垫片。
- `proactive.rs:770`/`:789` 的 `sticker_label`/`is_sing`：字段定义在 `event.rs`（不在本片），本片
  只把它当作 low #1（文案/命名层 P1）上报；`event.rs` 那三个字段本身是否算泄漏请与 `event.rs` 的
  审查员合并裁定（见未决线索 1）。
- `open_loop.rs` 本片**未发现缺陷**：`is_expired_at` 的 `<=` 边界与两个 store 的 SQL 一致
  （`:585-587` vs `open_loop_store.rs:601`/`:957`、`state.rs:1045-1053`）；`deferred`（`:538-558`）
  三条判据齐备且两个 store 都只调它；`stale_recovery`（`:563-583`）边界与候选过滤一致；
  `transition`（`:589-629`）禁止终态复活、`version` 用 `checked_add`；dedupe key 只做形状校验
  （`:731-745`），唯一性由宿主按 (owner, active) 落地且两宿主一致；文件里无 `#[serde(default)]`
  垫片（手写 `Deserialize` 用 `deny_unknown_fields`，`:632-706`）；QQ 字样只在测试 fixture。
- `goal.rs` 状态机正确：`transition`（`:357-378`）先拒终态改判、同态幂等返回 Ok、`completed_at` 只在
  Completed 置位；无宿主词汇、无 serde 兼容垫片（`:247`/`:387` `deny_unknown_fields`）；
  `Deserialize` 不校验 `completed_at ↔ state`（`:400-416`）但两条落盘读路径各自拦了
  （`goal_store.rs:515-520`、`identity_store.rs:2757`）；`CancelGoal` 打在终态目标会使整轮 planner
  error（`runtime.rs:2585`）但全仓无生产者，属未接线能力。
- `attention.rs` 的 salience 数值只服务诊断（全仓无消费点，`working_state.rs:159` 只读 disposition），
  `:105-109` 的 55 与 `background()` 的 70/30 不一致不构成缺陷；`:61` Critical 覆盖宿主声明的
  `Ignore` 是有测试钉住的有意行为（`:437-457`）；`ReminderDue`/`GoalCompleted` 判 MustHandle 而
  `planner.rs:1093-1095` 基线判 Silent，只是多花一轮，不算错误。
- `driver.rs:6` 的宿主等价性已逐项核对（见上文"两个宿主都走 core 驱动"），唯一会造成宿主间差异的是
  medium 里的 `1e6` 静默上限；`drain` 静默即返回 / `run` 静默即阻塞是有意设计（`:277-282`）。
- `driver.rs:128-161` `collect_delivered` 的 `zip` 对位安全：每个 intent 恰好 push 一个结果
  （`runtime.rs:1738`/`:1823`/`:1963`），guard 取消时返回截断到 `intent_index` 的 plan 且长度匹配
  （`runtime.rs:1749-1768`）；自主回合 `Finish{delivered:false}` 只认 `is_turn_output: true`
  （台账 §6.2，测试 `driver.rs:1429-1465`），不等于"没说话"。
- 台账 §17.2 声称删除 `ActionPort::release_unexecuted` / `no_host_reservations`：全仓 0 命中，
  `ActionPort` 只剩两个方法（`arbiter.rs:930-940`）→ 台账与代码一致（留下的空块见 low #1）。

**核查后判为不是缺陷的状态机疑点**

- `runtime.rs:1201-1207` 未知深度的派生事件 fail-closed 返回满预算、`:1276-1289` closed tombstone
  有界（`:48`、`:52`）：有界淘汰是显式设计（注释 `:1198-1200`），不是无界增长。
- `runtime.rs:1221-1249` `enqueue_tool_follow_up`：不溢出时 `len < 128` 才 push、溢出时先 pop 再
  push，上界恒为 `MAX_PENDING_TOOL_FOLLOW_UPS`；溢出分支归还被挤掉根的预算（`:1240-1245`，测试
  `:6903-6941`）。上一轮 said "溢出分支漏归还" → **已修**。
- `runtime.rs:1440-1467` `has_pending_event`/`next_event`：控制命令只被 park 不丢，`probed_commands`
  先于通道 pop，FIFO 与擦除屏障语义保持一致（`:1414-1429` 注释即为此）。
- `runtime.rs:1339-1373` `reserve_tool_actions` + `:1292-1315` `touch_tool_budget_root`：每条路径都
  先过 `validate_tool_action_budget`（`:1587`/`:1708`），累计不会超过硬上限；`tool_action_budget_order`
  现在被真实读取（`:1296-1303`），上一轮"只写不读"已修。
- `runtime.rs:1002-1017` `note_task_self_efficacy` 读 `rounds_by_trace` 在 `:1274` 删除**之前**
  （`:1260`），计数正确；`saturating_add` 无溢出。
- `working_memory.rs:421-429` `push()`：`next_sequence` 单调（`saturating_add`），淘汰恒取最小
  sequence（最旧），缓冲区恒 ≤ 16（测试 `:653-674`）；`:498-500` `bounded()` 用 `chars().take()`
  不切 UTF-8；`:437-461` 的 `describe_expectation` 文本有界。
- `working_state.rs:682-692` `validate` 拒绝 0 与超上限；`push_bounded`/`push_unique_bounded` 恒保持
  `len == maximum`（测试 `:903-906`、`:1004-1017`）；`:376-382` + `:602-603`/`:641-642` 的
  `conversation_order` 不变量在四处变更点都维持 ⇒ `max_conversations` 是硬上限。
- `working_state.rs:694-703` `bounded_text`：字符+字节双界，不切 UTF-8，无下溢；`:364` 全局 compact
  用 `include_text=false`；`:450-491` `set_current_topic` 的限长由 `planner.rs:1654-1676` 双重校验。
- `proactive.rs:476-550` `decide_with`：全局冷却/日限/社交能量/系统负载四道门在候选打分之前；
  salience 相同用 `person_id` 定序（`:529-533`），无 HashMap 迭代顺序依赖；`:544` 低于
  `minimum_salience` 才沉默；`eligible_count == 0` 与"有候选但无理由"分别报不同的 silence 原因。
- `memory.rs` 无无符号减法/除法，无 NaN 路径：重要度收口是 `:927` `clamp(0, MAX_MEMORY_IMPORTANCE)`、
  `:303-309` 上界检查、`:745-746` `u8::try_from(...clamp(0,100)).unwrap_or(DEFAULT)`（clamp 后
  `unwrap_or` 分支不可达）；`:807-816` `truncate_request_to_bytes` 全程 `is_char_boundary` 收边界；
  `:519-539` `new_truncating` 按字符边界截断并剔 NUL；`unwrap/expect` 只在 `#[cfg(test)]`。
- `policy.rs:60-70` 对 `critical_attention_reserve` 显式加了 `is_finite()`（NaN 会被拒），
  `attention_budget.rs:66-81`、`confidence.rs:229-235` 同样在 clamp 前挡非有限值。
- `executive/mod.rs:686-709` restore 对 budget/conflicts/decisions 都是"先构造再替换活状态"
  （`:738`），失败不污染当前控制器——这部分设计是对的（问题只在 `:688-692` 的整份拒绝，见 high #3）。
- `executive/mod.rs:939-941` `bump` 用 `saturating_add`；`conflict.rs:250`/`:276`、
  `decision_record.rs:188`/`:201` 的减法都在 `retain` 之后；锁一律
  `unwrap_or_else(|lock| lock.into_inner())`，不 panic。
- `executive/plan.rs:193-263` 的状态机、`:314-317` `is_stale_for`、`:291-307` `revise`、
  `mod.rs:414-441` `set_active_plan*`：全仓无生产调用方（`active_plans` 只由 `restore_snapshot`
  填充），其边界问题当前不可达，故不单列 finding。
- `executive/persistence.rs:64` `Goal { .. } => false`：无人登记 Goal 作用域预期（`runtime.rs:992`
  用 `for_event`、`mod.rs:463-465` 用 Global）→ 无触发路径。
- `policy.rs:96-117` `HardPriority` 派生 `Ord` 与 `rank()` 相反：仍然相反，但 `hard_priority` 全仓
  无人写入（唯一出现是 `mod.rs:1010` 的 `None`），也无按它排序/取 max 的代码 → 无触发路径
  （列为未决线索 2）。
- `executive/attention_budget.rs` 的浮点版 `AttentionBudget::try_consume`：`cost == 0.0` 放行、
  非有限值被 `:66-81` 拦掉，无除零。
- `driver.rs:302-366` `drive`/`step`：`max_turns = Some(0)` 直接返回；无 `max_turns` 时上限
  `MAX_TURNS_WITHOUT_LIMIT = 1_000_000`（`:37`），"无界循环"是常量有界的；守卫答案用
  `AtomicBool` 记录（`:343-359`），Core 多次咨询守卫不会丢"曾经说过不"。
- `planner.rs:314` `ConversationKind::Group => 0.005` 的熟悉度速率：是会话形状的函数（Direct 更高、
  System 为 0），对任何 IM 宿主成立，且 `:316-322` 的加项只看事件自己的标志位 → 不是 QQ 策略。
- `planner.rs:761` `participants` 的文档明确"never a platform-specific nickname or external user
  id"，字段类型是 `ConversationMember`（core 身份投影），不是宿主昵称。
- `runtime.rs:2929-2946` `planned_action_idempotency_key`：根消息按稳定 `message_id` 绑定、派生事件
  按自己的 `EventId`，注释解释了为什么派生事件不能继承根的消息 id（否则与根自己的意图撞键）。

---

## 6. 覆盖声明（读了哪些行段）

| 文件 | 生产区 | 测试区 | 覆盖 |
|---|---|---|---|
| `runtime.rs`（10472） | 1–3740 | 3741–10472 | 1–2100 逐行（另由本片负责人重读 1–2200）、2101–4200 逐行、4201–6300 逐行、6301–8400 逐行、8401–10472 逐行；**全文件覆盖** |
| `driver.rs`（1466） | 1–610 | 611–1466 | 全文件逐行（1–1466） |
| `planner.rs`（2468） | 1–1680 | 1681–2468 | 全文件逐行（1–2468） |
| `executive/mod.rs`（1475） | 全文 | — | 全文件逐行（1–1475） |
| `executive/{plan,expectation,conflict,confidence,attention_budget,persistence,policy,priority,outgoing,decision_record,consistency,snapshot}.rs` | 全文 | — | 13 个文件全量逐行（合计 2543 行） |
| `working_memory.rs`（751） | 1–501 | 502–751 | 全文件逐行 |
| `working_state.rs`（1209） | 1–704 | 705–1209 | 全文件逐行 |
| `proactive.rs`（970） | 1–803 | 804–970 | 全文件逐行 |
| `open_loop.rs`（988） | 1–765 | 766–988 | 全文件逐行 |
| `goal.rs`（518） | 1–467 | 468–518 | 全文件逐行 |
| `attention.rs`（492） | 1–187 | 188–492 | 全文件逐行 |
| `memory.rs`（1546） | 全文 | — | 全文件逐行 |

`runtime.rs` 的分段读取：**本片负责人自己**读了 1–300、300–560、560–860、880–960、960–1240、
1240–1440、1425–1560、1560–1800、1800–2060、2060–2200、4201–4900、4901–5600、5601–6300、
6301–7000、7001–7700、7701–8400、8401–9100、9101–9800、9801–10472（外加若干定点区间取证）；
**并为该文件另开四个独立逐行阅读任务**补齐 1–2100、2101–4200、4201–6300、6301–8400、8401–10472
（各任务均声明连续无跳读）。两路合起来覆盖 1–10472 全文件；行号均为当前 HEAD。
其余文件（`driver.rs`、`planner.rs`、`executive/` 14 文件、`working_memory.rs`、`working_state.rs`、
`proactive.rs`、`open_loop.rs`、`goal.rs`、`attention.rs`、`memory.rs`）由本片负责人逐行读完，
其中 `driver.rs`/`planner.rs`/`executive/`/`proactive.rs`+`open_loop.rs`/`memory.rs` 另有一路
独立逐行阅读交叉复核（两条路线出现分歧的只有"silent 计划结案"的可达性，已在对应 finding 里注明并
复核）。

---

## 7. 未决线索（未升级为 finding，供父 agent 裁定）

1. **`MessageContent` 的 `voice`/`sing`/`sticker` 与 `history_text` 的 `[语音]/[唱歌]/[表情包]`
   前缀**（`event.rs:317/331/345`、`:392-411`）正是简报 P1 点名的形状，QQ 宿主在
   `plugins/model/src/yunxi/core_model.rs:5064-5070` 使用；但定义处不在本片，且台账
   `core-abstractions-ledger.md:1435-1438` 明确称它们"往返所必需，不是兼容"。请父 agent 与
   `event.rs` 的审查员合并裁定（本片只在 `proactive.rs:770`/`:789` 的**使用**侧取证）。
2. **`HardPriority` 的 `Ord` 与 `rank()` 相反**（`executive/policy.rs:96-117`）：本轮确认仍相反，
   但 `hard_priority` 全仓无人写入（唯一出现 `mod.rs:1010` 的 `None`），无按它排序/取 max 的代码
   → 无触发路径，未列为 finding；上一轮已把它记在 medium 列表里，如需保留请按"接口矛盾"归档。
3. **`MessageSentEvent.message_id` 是必需字段**（`event.rs:712-713`），Core 只在宿主回
   `Some(message_id)` 时派生 `MessageSent`（`runtime.rs:3702`、`:3730-3735`）并据它标记"这一轮真的
   说了话"（`:1516-1519` 的 `delivered_roots`）。一个没有 message id 概念的宿主（离线/CLI）能否
   满足该契约没有走完整链——属 P1/P6 味道，但落在 `event.rs` 与 `runtime.rs` 生产区，需与对应
   审查员合并。
4. **`reserve_tool_actions` 在 arbiter 判定之前就扣预算**（`runtime.rs:1794` 早于 `:1831` 的
   dispatch）：被 arbiter 拒绝/重复的意图也消耗 per-trace 预算。未找到"有意保守计数"的注释，但也
   没证明会造成可复现的错误回合。
5. **`runtime.rs:891`/`:1131` 用 `working_memory.entry(root).or_default()` 可在 `:1272` 移除后重建
   条目**：实务上被 `settle_trace_expectations` 挡住；若存在"先 release 再为同一 root 登记计划预期"
   的宿主路径（混用 `process_next` 与 `process_event_with_planner`），map 会重新长出永不被剪的键。
6. **`working_state.rs:625-629` `purge_conversation_domains` 不过滤重复 id**（兄弟函数 `:559` 有
   `!removed_conversations.contains` 去重），`Ok(removed.len())` 会把重复算两次；仓内两个调用方都
   传唯一 id，当前不可达。
7. **`working_memory.rs:440`** `format!("接下来应当出现 {event_type:?} 事件")` 把 Rust 枚举名写进
   模型可见文本，与本函数 `:433-435` 的文档"不点内部 pattern 名"相悖；无失败后果。
8. **`working_state.rs:239`/`:253` `last_message_id` 只写不读**（仓内仅测试断言），属死状态。
9. **`open_loop.rs` 终态行永不清理**（上一轮 §14.3 报的是 `open_loop_store.rs:408-429`，宿主侧）：
   本片只核了 core 的 `OpenLoop` 校验与 dedupe key，未发现 core 侧新增问题。
10. **`apps/yunxi-cli/src/state.rs:1034-1043` 的 `remove_oldest_memory` 无视保护阈值**，与
    `memory.rs:19-23` 的"达到 70 的记忆不会被清理"承诺相反；位置在 CLI 侧，可能已由 CLI 线覆盖。
11. **`AutonomousConversationTickEvent` 的三个可选路由字段**（`event.rs:833-849`）注释原文
    "deliberately optional so events written by older hosts (whose payload was `{}`) remain
    readable" / "Older hosts may omit it"，且被测试钉死（`event.rs:1859-1863`
    `from_value(json!({})) == default()`），消费侧无"缺字段即报错"路径（`runtime.rs:2860`、
    `:2886-2898` 静默少给上下文）。两份独立阅读都把这条列为最像 P3 的候选；但它在 `event.rs`
    （不在本片），请父 agent 路由给该文件的责任人（若已有人负责则去重）。
12. **`DecisionDisposition::Respond` / `::Ignore`**（`planner.rs:1119-1126`，带
    `#[allow(non_upper_case_globals)]`）：全仓零调用方（`DecisionDisposition::Respond` 只有定义处），
    台账 §15 确立了"一个概念只有一个拼写"并删掉了五个文件里的同类别名；但台账 §7（`:643-660`）当年
    正是把这两个常量当作"保留旧拼写"的先例。是"有意先例"还是"§15 的漏网"需口径裁定，故未列为
    finding（证据齐全，便于直接裁）。
13. **到期投递失败后线索被永久解除定时**（`runtime.rs:2672-2707` `defer_due_open_loop_without_schedule`
    用 `defer(id, None)`，而 store 的 `claim_due` 要求 `due_at IS NOT NULL`，
    `open_loop_store.rs:599`）：`:2015-2017` 与 `:2025-2027` 两条分支都这么走，瞬时失败会静默丢失
    提醒。看起来与 `open_loop_scheduler.rs:104-110` 同义，但建议核对产品口径。
14. **`event_person_id` 不认 `event.actor()`**（`runtime.rs:2856-2863` vs `trusted_action_actor`
    `:3190-3198`）：工具跟进轮 person_id 为 None ⇒ 不召回该人 person 记忆/档案、不注入 relation/affect
    （`:2250-2262`），该轮写 Affect/Relation 也会被 `:2322-2338` 拒绝。仓内两宿主跟进轮都不写这两类
    更新，故未构成现行缺陷。
15. **静默计划可当场结掉到期线索**（`runtime.rs:3084-3103` + `:2502-2505` 与 `:2019-2021` 注释互相
    矛盾，上一轮存疑 #2 同源）：两名阅读者都核查了可达性——QQ 宿主在计划不可见时提前返回
    （`core_model.rs:8213-8230`），CLI `/done` 总带回复意图，**当前两宿主都构造不出该组合**，故只列
    口径待定。
16. **`mind/snapshot.rs:664-677` 与 `runtime.rs:2885-2906` 对同一 tick 用了两套"私聊"判据**：本条已
    在 medium 里按 `event_is_private_to` 上报（`:2213`），此处只记录 Mind 那条路是对的、可直接复用。
17. **`executive/mod.rs:235-244` 的投影方向不一致**：conflicts/goals/expectations 用 `truncate` 保留
    **最旧** 8 条，decisions 用 `split_off` 保留**最新** 8 条；因 goals/plans 生产写入方为零、宿主
    load 侧还会再截一次，无可证后果，未列 finding。
