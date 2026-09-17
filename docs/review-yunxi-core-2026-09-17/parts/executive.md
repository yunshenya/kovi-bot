# 分片：executive

**覆盖**（逐行读完的生产区）：
- `crates/yunxi-core/src/executive/mod.rs` 1–869（870–1351 为测试，抽查）、
  `expectation.rs` 1–317（318–385 测试）、`policy.rs` 1–156、`decision_record.rs` 1–265、
  `persistence.rs` 1–143、`snapshot.rs` 1–51、`outgoing.rs` 1–29（全文件）
- `crates/yunxi-core/src/driver.rs` 1–685（686–1599 为测试，抽查）

**为走通因果链另读的（不算本片覆盖，仅取证）**：`runtime.rs` 2468–2530、2630–2760、2860–2900、
3220–3260、3400–3440、3520–3600、3790–3850、5520–5600；`calibration.rs:142–152`；
`planner.rs:1892–1960, 2019–2050`；`intent.rs:14–19`；`event.rs:1405–1416`；
`plugins/model/src/yunxi/{bridge.rs:1140–1160, core_model.rs:76/1445–1490/3512–3546/7824–7840, executive_store.rs:755–800}`

**基线**：d130798

---

## 1. findings

### [high] 多工具计划里的每一条派生预期都永远匹配不上聚合后的 `core.tool_batch` 跟进事件 ⇒ 那些工具每次都被记成一次"落空" —— 新发现
- **位置**：`crates/yunxi-core/src/runtime.rs:2646-2648`（建模式）、`:3839-3845`（聚合）、
  `:5582-5586`（聚合事件的 operation）、`crates/yunxi-core/src/executive/expectation.rs:103-106`（匹配）、
  `crates/yunxi-core/src/runtime.rs:2882-2884`（任务结束时的结算）
- **证据**（原文引用）：
  ```rust
  // runtime.rs:2646  —— 预期的模式：真实工具名
  let pattern = crate::executive::ExpectedEventPattern::ToolCompleted {
      operation: tool_name.clone(),
  };
  // runtime.rs:5583  —— 两个以上 Final 结果被聚合成**一条**事件，operation 换成批名
  WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
      operation: "core.tool_batch".to_owned(),
  // expectation.rs:104 —— 匹配只比 operation 字符串
  WorldEventKind::ToolCompleted(result) => &result.operation == operation,
  ```
- **触发条件**：一个计划里有 ≥2 条 Act intent，且这些 intent 的 `ToolNotificationPolicy` 是
  **`Final`**——此时逐条结果只进 `final_tool_follow_ups`，唯一被入队的是那条聚合事件
  （`runtime.rs:3815-3845`）。`Each`/`EachAndFinal` 会把逐条事件**单独入队**，那一条能匹配上，
  所以不受影响（`Final` 是唯一"只剩批名"的一支）。而 `Final` 正是**生产默认**：
  `ToolNotificationPolicy` 的 `#[default]` 是 `Final`（`intent.rs:14-16`），宿主的解析默认也是
  `Final`（`core_model.rs:1469`、`:1486`、`:7717-7728`），而 `native_calls_to_core_intents`
  会把一次响应里的**全部**工具调用转成 intent（`core_model.rs:3520-3546`，
  `MAX_CORE_TOOL_CALLS = MAX_PLANNER_INTENTS = 32`）。即：模型一次给两个工具调用就命中。
- **后果**：`register_plan_expectations` 为每个工具登记的 `ToolCompleted{operation: <真名>}` 预期
  永远等不到匹配的事件（唯一那条跟进事件的 operation 是 `"core.tool_batch"`）⇒ 它们要么在任务
  结束时被 `settle_trace_expectations` 判 `Violated`（`runtime.rs:2882`），要么 60 秒后
  `Expired`（`runtime.rs:115` 的窗口 + `:3429` 的回合入口结算）；两条路都经
  `record_expectation_results` → `CalibrationOutcome::from_status` 得到 **`Missed`**
  （`calibration.rs:145-148`），对 `CalibrationScope::tool(<真名>)` 记一次"这个工具不准"，
  同时生成一条 `PredictionError` 与一条"没如期发生"的工作记忆观察——**而工具实际上成功了**。
  工具校准账本是"她叫得动它"的唯一来源，也是以后同类预期置信度的来源，所以这是把账本系统性
  往坏里记；多工具计划越常见，扣得越多。
- **为什么现有测试没抓到**：`every_tool_call_in_a_plan_gets_its_own_prediction`
  （`runtime.rs:10969-11008`）只断言"两条预期在这一轮之后仍挂着"，**没有驱动那条跟进事件**；
  `tool_notification_policy_controls_follow_up_message_cadence`（`runtime.rs:9335-9343`）只枚举了
  `Each` 与 `EachAndFinal`，恰好漏掉默认的 `Final`——也就是唯一只剩批名的那一支。
- **建议修法**：二选一——① 聚合事件保留逐条 `operation`（批量事件带一个 operations 列表，
  `matches` 对列表做成员判定）；② 派生预期不要再按工具名匹配，改按"这次动作的 idempotency_key /
  action_id"匹配（`ActionSucceeded{idempotency_key}` 这条模式已经存在但零生产者）。需要产品口径时
  再选，但当前形态是明确的错账。
- **确定性**：`已复核`（代码链逐行走通；只读评审，未实跑）

### [medium] 派生工具预期一律登记在 `Global` 作用域 ⇒ 全进程共用一个 8 条的桶，第 9 条起静默丢弃 —— 新发现
- **位置**：`crates/yunxi-core/src/executive/mod.rs:303-305`、`:375-387`；
  调用方 `crates/yunxi-core/src/runtime.rs:2679-2681`；
  宿主配置 `plugins/model/src/config/executive.rs:17,40,54,78`
- **证据**（原文引用）：
  ```rust
  // executive/mod.rs:303 —— 派生预期走这一条，作用域写死 Global
  pub fn register_expectation(&self, expectation: Expectation) -> Result<bool, &'static str> {
      self.register_expectation_for_scope(ExecutiveScope::Global, expectation)
  }
  // executive/mod.rs:385 —— 配额按**精确作用域**数，Global 桶是所有人共用的那一个
  if pending_in_scope >= self.policy.expectation_limit {
      return Ok(false);
  }
  ```
- **触发条件**：进程内同时挂着的派生工具预期达到 `policy.expectation_limit`。宿主把它接成
  `executive.expectation.max_pending_per_scope`，默认 **8**、范围 1..=64
  （`config/executive.rs:40`、`:54`、`:78`）。窗口 60 秒（`runtime.rs:115`），所以 60 秒内
  3 个会话各一次 3 工具计划、或一个 9 工具的计划就够。
- **后果**：第 9 条起 `register_expectation_for_scope` 返回 `Ok(false)`，调用方
  `let registered_ok = self.executive.register_expectation(expectation).unwrap_or(false);`
  （`runtime.rs:2679-2681`）静默跳过——那条工具调用没有预期，失败不进校准/误差账本、也不进
  工作记忆，与上一轮已修的"第 2..N 条被丢弃"是同一类后果；同时配置的名字与语义（`per_scope`）
  与实际行为（一个全进程共享的 Global 桶）不符，运维以为在按会话限流。
  （本片 finding 1 会加重这一点：那些匹配不上的预期会一直占到任务结束或 60 秒到点。）
- **建议修法**：派生预期按登记时事件的作用域归属（`ExecutiveScope::for_event(event)`；工具结果
  事件的作用域来自动作的 scope，见 `runtime.rs:5283-5289`），或给 Global 桶单独一个上限并在
  拒绝时留痕（返回值调用方已经在看，至少该记一条 transition）。
- **确定性**：`已复核`

### [low] `ExecutiveController` 内部直接读挂钟（5 处），与"时间由调用方传入"的确定性契约相悖 —— 新发现
- **位置**：`crates/yunxi-core/src/executive/mod.rs:428`、`:484`、`:521`、`:671`、`:688`
- **证据**（原文引用）：
  ```rust
  // mod.rs:427-429  observe_expectations_resolved
  let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
  let now = Utc::now();
  // mod.rs:519-521  expire_expectations
  pub fn expire_expectations(&self) -> Vec<ResolvedExpectation> {
      let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
      let now = Utc::now();
  ```
- **触发条件**：任何一次结算/过期/恢复。同一 impl 的 `evaluate_expression`（`:598-603`）与
  `record_expression`（`:641`）**是收 `now` 参数的**，于是同一个回合里"许不许开口"用一个钟、
  "预期到没到点"用另一个钟。
- **后果**：预期结算不可重放、不可注入假钟（本片测试只能靠 `Utc::now() - 5min` 这类构造绕过），
  跨进程/跨机器的行为不可比；`restore_snapshot`（`:688`）与 `record_decision_for_scope`（`:671`）
  的 TTL 判定同样如此。行为上暂未发现由此直接产生的错账，故定 low。
- **建议修法**：把这 5 处改成参数（`settle_due_expectations`、`observe_*`、`restore_snapshot`
  都从调用方拿 `now`，runtime 侧本来就有 `now` 在手）。
- **诚实标注**：`Utc::now()` 在 core 是**全 crate 惯例**（`runtime.rs` 145 处、`arbiter.rs` 32 处），
  不是本模块独有。我按简报 §2.7 的判据报这一条，但请父 agent 决定是作为"executive 的不一致"
  处理，还是升格成一条跨片的口径问题。
- **确定性**：`已复核`

### [low] 同一个 impl 里两种锁毒化策略：4 处 `.expect` 会把"可恢复"变成"永久 panic" —— 新发现
- **位置**：`.expect("executive state lock")` 在 `mod.rs:339`、`:613`、`:622`、`:642`；
  其余 14 处用 `unwrap_or_else(|lock| lock.into_inner())`（`:247`、`:266`、`:275`、`:295`、`:314`、
  `:362`、`:427`、`:477`、`:520`、`:561`、`:670`、`:714`、`:743`、`:766`）
- **证据**（原文引用）：
  ```rust
  // mod.rs:613 / :622  evaluate_expression 内部
  let state = self.state.lock().expect("executive state lock");
  // mod.rs:642  record_expression
  let mut state = self.state.lock().expect("executive state lock");
  ```
- **触发条件**：任何一次持锁 panic（本 impl 内目前没有已知的 panic 点，属加固面）。
- **后果**：一旦毒化，走 `into_inner` 的 14 条路径会照常工作，而表达闸门那 3 个方法
  （`pending_expectation_ids_for`、`evaluate_expression`、`record_expression`，共 4 处加锁）
  **每次都 panic**——driver 没有 `catch_unwind`，一次 panic 会带走常驻循环。两种策略并存且没有
  注释说明取舍。
- **建议修法**：统一成一种（建议全部 `into_inner`，与同文件多数派和 `runtime` 侧一致），
  或在文档里写明为什么表达闸门要求 fail-fast。
- **确定性**：`已复核`（策略不一致是读代码即见；panic 触发面未证实）

---

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P2 high#1（重报两轮） | 登记按 `action_id+scope` 去重、调用方按 `action+pattern` 判 ⇒ 一个计划只登记第一条预期 | **已修（调用方侧）**：一意图一 `ActionId`、每条声明一 `ActionId`，并新增测试。控制器的两个判据口径仍不一致（潜伏陷阱，不再有实际丢弃路径） | 登记 `mod.rs:366-374`；调用方 `runtime.rs:2655-2666`、`runtime.rs:2724-2726`；新测试 `runtime.rs:10969-11008`；判据不一致 `mod.rs:296-300` vs `:366-374` |
| P2 high#2 | Executive 恢复被"配置下调"整份拒绝 ⇒ 活版本卡 1 ⇒ 落盘永久 Conflict | **已改形态**：`attention_budget*` 字段与配置已删，原触发链不存在；"整份拒绝 → 版本回落 → store 永久 Conflict"的机制仍在，但没找到必然可达的输入（见未决线索 2） | `mod.rs:687`（`snapshot.validate()?`）、`:735`（`state.version = snapshot.version.max(1)`）；宿主 `bridge.rs:1148-1152`；store `executive_store.rs:850-851` |
| P2 high#3 | Executive 快照往返丢掉逐条作用域归属 ⇒ 恢复后一律 `Global` | **仍在**（重报，已验证）：`expectation_scopes.clear()` 后无条件插 `Global`；快照结构里依旧没有 per-item scope 字段 | `mod.rs:714-733`（关键 `:716-726`）；根因 `snapshot.rs:13-19` |
| P2 medium | 被取消的一轮已登记的声明预期没有任何路径撤回 ⇒ 幽灵预期 | **已修**：`withdraw_expectations` 有了生产调用方与两条测试 | `mod.rs:557-586`；调用方 `runtime.rs:2759-2762`；取消分支 `runtime.rs:3537`、`:3583`；测试 `runtime.rs:10920-10947` |
| P2 low | `executive.plan.max_revisions` 放行 1..=16、实现被 `MAX_PLAN_REVISIONS = 3` 硬夹 | **已修（随机制删除）**：`executive/plan.rs` 整个文件与配置段都不在了 | `ls executive/` 只剩 7 个文件；`grep max_revisions` 仅剩测试夹具串 `plugins/model/src/config/mod.rs:1143` |
| P2 medium | `run`（生产常驻循环）在 1 000 000 回合处静默返回 | **仍在**（重报，已验证）：`MAX_TURNS_WITHOUT_LIMIT` 仍是唯一上限，宿主仍只 spawn 一次 | `driver.rs:37`、`:330-334`、`:336-356` |
| P2 medium | 普通（非自主）回合的 `Deferred` 没有任何重试裁决 | **仍在**（重报，已验证）：`TurnReport.autonomous` 只在自主 tick 填 | `driver.rs:582-592`、`:615-666` |
| P2 low | 注意力预算零生产调用 + `try_consume(0,false)` 判成拒绝 | **已删** | `executive/attention_budget.rs` 不存在；`policy.rs:1-26` 记录了删除理由 |
| P2 low | 按作用域擦除漏掉 `Deferred`/过 TTL 的冲突 | **已删** | `executive/conflict.rs` 不存在 |
| P2 未决#2 | `HardPriority` 的 `Ord` 与 `rank()` 相反 | **已删** | 全仓 `grep HardPriority` 0 命中 |

---

## 3. 已确认不是问题（有价值的否定结论）

1. **`ExpectationStatus` 四个终态都有生产结算路径**，没有"永远悬着"的状态：
   `Satisfied` ← `mod.rs:441-442`（事件匹配）；`Expired` ← `mod.rs:443`、`:525`
   （回合入口 `runtime.rs:3429` + 快/常规节拍 `runtime.rs:1685`、`:1691`）；
   `Violated` ← `mod.rs:484`（任务结束 `runtime.rs:2882`）；`Cancelled` ← `mod.rs:565`
   （`runtime.rs:2760`）。**并且**结算是"同一趟里 `retain(Pending)` 清账"（`mod.rs:456-462`、
   `:496-502`、`:537-543`、`:578-584`），终态不会占着配额等下一次变动。
2. **预期不会无界堆积**：两条生产登记路径都给窗口——工具派生 60 秒（`runtime.rs:115`、`:2675`），
   声明式 1 秒..30 天（`planner.rs:1914-1917`、`runtime.rs:2723-2731`）；再加
   `MAX_EXPECTATIONS = 64`（`expectation.rs:19`，`mod.rs:363-365` 先判）与 per-scope
   `expectation_limit`。只有宿主直接调 public `register_expectation_for_scope` 传
   `expires_at = None` 才会永不过期，那时也仍受两个上限约束。
3. **`DecisionRecordRetention` / `MAX_SNAPSHOT_ITEMS` 不会淘汰"还没结算的预期"**：
   决策记录是另一个容器（`decision_record.rs:218-236` 只动 `records`），快照截断只影响投影与
   落盘，逾期清理走 `purge(now)`（`:221`）。账本不会因此不平。
4. **`record_decision_for_scope` 用 `recent().last()` 取回刚写入的 id 是安全的**：
   `record()` 先按 `event_id` 去重、再 `purge`、`pop_front`、`push_back`
   （`decision_record.rs:197-216`），`recent()` 就是插入序，所以 `.last()` 必然是刚接受的那条，
   归属不会写到别人的决策上。事件重放只会得到 `Ok(false)`（不写归属）。
5. **`drain` 是真的排空，不是"看一眼"**：`has_pending_event` 会先探 `pending_tool_follow_ups`
   再逐个 `try_recv` 把控制命令停到 `probed_commands`（`runtime.rs:3025-3052`），`drain` 循环到
   队列真空才返回。它**不跑节拍**是"不等人"的定义（`driver.rs:286-291` 文档写明），不是缺陷。
6. **driver 没有空转热循环**：`wait_for_work` 只在 `next_tick_at <= now` 时交 `Ticked`
   （`runtime.rs:3089-3092`，与 `due_at` 同源），`run_due_ticks` 对每一拍 `mark_ran`
   （`runtime.rs:1667`、定义 `cognitive_tick.rs:402-404`），且 interval 有 `> 0` 校验
   （`cognitive_tick.rs:118-131`）⇒ `Step::Ticked` 不可能连续空转；`step` 返回 `None` 只有
   "队列关闭"一条（`driver.rs:388-392`），不是空队列。
7. **"hook 报错会把整轮丢掉"这个形态不存在**：`TurnHook` 的类型是
   `Pin<Box<dyn Future<Output = ()> + Send>>`（`driver.rs:249`），没有错误通道；`record()`
   （`driver.rs:522-563`）在所有分支都恰好调用一次 `on_turn`/`on_planner_error`。反过来说
   宿主 hook 的失败只能自己吞或 panic，而 panic 会穿过常驻循环（无 `catch_unwind`）——
   这是类型层面的设计取舍，不是本片可判定的缺陷。
8. **`run_bounded(Some(0))` 不会做半件事**：`drive` 先 `restore_durable_state`（只恢复校准账本）
   再返回 0（`driver.rs:329-334`），没有派发、没有 hook。
9. **`TurnReport` 六个字段都有生产者**：`outcome`/`observed`/`delivered_replies`/
   `expected_directive`/`autonomous_tick`/`autonomous` 分别在 `driver.rs:97-125`（取消/非法）、
   `:496-514`（兼容模式）、`:565-604`（计划成功）三条构造路径里赋值。
   `expected_directive` 需要 `observation.scope.conversation_id()`；自主 tick 的作用域被
   `event.rs:1412-1415` 强制为 `Conversation`，所以那条路拿得到，不是缺陷。
10. **`observe_expectations_resolved` 的作用域判定方向是对的**：匹配要同主体
    （`mod.rs:441` + `persistence.rs:59-81`），到期只看钟、不看主体（`:443`）——注释把这两件事
    分开是有意的，且被 `mod.rs:1060-1096` 的用例钉住。
11. **本片平台无关性干净**：`executive/` 7 个文件与 `driver.rs` 生产区
    `grep -i "qq|onebot|napcat|kovi|sticker|voice|sing|群|私聊|好友"` 只命中注释举例与
    `SingleDirectStatement` 这类子串假命中 → 无宿主词汇。
12. **`ExecutiveScope::for_event` 的优先级正确**：会话优先于个人（`persistence.rs:32-47`），
    与"两个人的预期不该被对方的流量兑现"一致。

---

## 4. 未决线索（未升级为 finding）

1. **快照截断方向相反，而这份快照现在真的会落盘/回读**：`snapshot()` 对
   `pending_expectations` 用 `truncate(8)`（保留**最旧** 8 条，`mod.rs:248-249`），对
   `recent_decisions` 用 `split_off`（保留**最新** 8 条，`:250-253`）。上一轮把它列为"无可证后果"，
   但它现在进 `ExecutiveSnapshot` 被宿主持久化并回读
   （`bridge.rs:1148`、`executive_store.rs:760-783`）⇒ 重启时丢的是**最新**的待结算预期。
   要定性需要知道"最旧的 8 条更该活下来吗"这个产品口径，故不擅自升级。
2. **旧 high#2 的残余触发面**：`restore_snapshot` 仍是"任何一条不合法就整份 `Err`"
   （`mod.rs:687`、`:698`、`:694`），失败后宿主 `bridge.rs:1148-1152` 以干净状态继续、活版本
   回到 1，而 store 对 `stored > version` 直接 `Conflict`（`executive_store.rs:850-851`）。
   当前我能构造的输入只有"库里存着 core 自己永远不会写出的快照"（>8 条、pattern 文本为空/超长、
   置信度越界），这些字段在写入侧都被校验过 ⇒ 缺的是"谁能写进这条不合法快照"的证据
   （旧版本 core / 外部写入 / 手工改库），拿到就能把它变成一条 high。
3. **`ExpectedEventPattern::Custom` 用 `format!("{:?}", event.kind().event_type())` 比对**
   （`expectation.rs:117-119`）：比的是 Rust `Debug` 名（`IdleTick`），而唯一的仓内构造用的是
   wire 拼写（`mod.rs:1181` 的 `"idle_tick"`）——两者不相等。但 `Custom` / `MessageContains` /
   `ToolFailed` / `ActionSucceeded` 四种模式在生产代码里**零生产者**（只有测试与宿主测试夹具），
   所以当前不可达；要升级只需一个真实生产构造点。
4. **`pending_expectation_count_for` 与 `pending_expectation_ids_for` 对"没有归属索引"的条目
   给出相反答案**：前者 `is_none_or(...)`（无索引算属于每个作用域，`mod.rs:319-324`），后者
   `is_some_and(...)`（无索引算不属于任何人，`:344-349`）。当前所有登记路径都会写索引、
   `prune_scope_indexes`（`:849-868`）也会同步清理 ⇒ 造不出"无索引的待结算预期"，
   所以只记录口径差异。
5. **评审期间 HEAD 动过一次**：`d130798` → `903f892`（`fix(model): 真库用例别再拿读回来的时间跟内存里的
   Utc::now() 比`，只改 `AGENTS.md` 与 `plugins/model/src/yunxi/memory_store.rs`）。我逐文件核过
   `git diff --stat d130798 HEAD -- crates/yunxi-core/src/{executive,driver.rs,runtime.rs}` 为**空**，
   所以本片所有行号对当前 HEAD 依然有效；但父 agent 汇总时若看到别的分片引用了
   `memory_store.rs`，要注意那是评审中段的另一份代码。
