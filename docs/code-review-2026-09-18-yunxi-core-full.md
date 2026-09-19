# yunxi-core 全量代码评审（2026-09-18）

> **状态：** 评审记录 · 2026-09-18 · 基线 536ee99；当前评审基线（新发现 + 上一轮 11 条 high 复核）

**评审对象**：`crates/yunxi-core` 全部 **105 文件 / 87,070 行**（生产 ≈56,107 · 测试 ≈30,963，测试占 36%）。
宿主侧（`plugins/model`、`apps/yunxi-cli`）只在为判定 core 行为提供证据时引用，不作为评审对象。

**基线修订**：`536ee99349241e82de7a445534c7710df07f92b3`（工作区干净）。HEAD 的前一提交刚做完
全仓路径收敛——删掉 17 个纯转口文件、41 个文件里 246 处调用点改到新路径，所以本轮有一项
额外任务：**找这次搬迁留下的静默漂移**。

**方法**：

1. **机器层先行（我亲跑）**：`cargo fmt --all -- --check` 干净；
   `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` 干净；
   `cargo test --workspace --all-targets --locked` → **1974 passed / 0 failed / 86 ignored**
   （`yunxi-core` lib 685 passed / 0 failed / 1 ignored）；平台依赖边界脚本通过；
   `./scripts/ci-check-wired.sh` 通过（97 = 97）。
   **所以本文不报格式、lint、编译、缺测试覆盖这类问题。**
2. **11 个并行分片审查员逐行深读**，覆盖全部 105 个文件。判据、分级与"必须避免重复上报"的
   定义在 [`brief.md`](review-yunxi-core-2026-09-18/brief.md)；原始报告 11 份在
   [`parts/`](review-yunxi-core-2026-09-18/parts/)（约 400 KB）。
3. **父 agent 逐条复核 headline**：本文每条标确定性——
   `[已复核]` = 我亲自打开 `file:line` 把因果链走通；`[报告]` = 分片给了完整证据链
   （含只读探针实测），我未逐链复核。
4. 每位审查员都必须**回到 HEAD 复核旧账**：已修的写进"已修复确认"，仍在的才带当前行号重报。

---

## 0. 结论摘要

一句话：**yunxi-core 没有 critical 问题，四条核心架构边界（模型不被前八步调用、四类
"未来/过去"不混、MustHandle 由"冲她说的"独占、置信度四要素）在代码里仍然真的成立**；
但本轮抓到 **7 条 high，全部是"看起来在工作、实际那一格不生效或无声丢失"**，其中
**4 条是不可自愈的静默失效**（冻结、泄漏、记错账）。机器层看不见它们——fmt / clippy /
1974 条测试 / 未接线门禁全绿。

**本轮共产出 109 条 finding**（7 high / 38 medium / 64 low；其中 **49 条是新发现**，
59 条是回到 HEAD 复核后**仍然存在**的旧账，另 1 条是旧账的**新位置**）。分片分布与原始报告见附录 B。

**7 条 high**（明细与我的复核见 §1）：

| # | 性质 | 一句话 | 确定性 |
|---|---|---|---|
| H1 | 记错账（新） | 批次信封只按 `operation` 名对账、忽略逐条 `status` ⇒ **一批里失败的工具被记成一次"命中"**，校准置信度被推高 | 已复核 |
| H2 | 不可自愈冻结（新） | 自我看法的证据攒到 16 条就 `Err`，而那个 `?` 把**整次反思永久打死**（重启也救不回） | 已复核 |
| H3 | 隐私泄漏（新） | 数据擦除不清 `offline_thoughts`：被删会话的原文折成的念头，擦除后仍进**任意**会话的提示词 | 已复核 |
| H4 | 静默停机（重报） | 到期线索结案/重排失败时 `?` 直接返回：**已经发出去的消息**连同 `actions`/`feedback` 一起丢 | 已复核 |
| H5 | 状态撕裂（新） | 状态批次中途端口失败：前几条已落库且**不进 `transition_log`**，"唯一写入口"的诊断面断在这里 | 已复核 |
| H6 | 死动机（重报） | `ProactiveMotive::FollowUp` 生产无生产者：跟进分支永不成立，三个配置键 + 三个指标键全是死键 | 已复核 |
| H7 | 永久卡死（重报） | `expire_stale_situations` 候选集漏了转换表支持的 `OutcomeUnknown`、却留着表里禁止的 `Unknown` ⇒ 闲置会话的情境永久 Active，该会话**再也不会记录新情境** | 已复核 |

**三类反复出现的形态**（比单条 finding 更值得记住）：

- **"声明了但没有生产者 / 没有读者"** 仍是最高产的一类：本轮 49 条新发现里约一半属于它，
  且至少有 4 条**不在** `wired-baseline.txt` 里（门禁的已知盲区，见 §5）。
- **假测试**：至少 8 条测试在"把实现改错"之后依然全绿（§5.3），其中 2 条还把**错行为**
  钉成了预期（`expectation.rs:390` 是 H1 的同谋）。
- **不可自愈的静默失效**：H2 / H7 / 幂等键淘汰这三条形态相同——一次越界之后系统不再报错、
  也不再恢复，只在日志里留一行 warn/debug。

**与上一轮的关系**：昨天的 11 条 high **10 条确认修好**（复核表见 §2），
**1 条（#8 多工具批次对账）修得不完整**，翻成了本轮 H1——把"永远记落空"改成了
"失败也记命中"。这条同时说明：**修法的回归测试必须能区分对错**，而它自带的那条用例
把中间态钉死了。

---

## 1. 七条 high：证据与复核

### H1 [已复核] 批次信封只按 `operation` 名对账、忽略逐条 `status` ⇒ 失败的工具被记成"命中"

- **位置**：`crates/yunxi-core/src/world_model/expectation.rs:146-164`（匹配）、
  `runtime/mod.rs:5249-5260`（生产者写 `status:"failed"`）、`runtime/mod.rs:2661-2663`（登记侧）、
  `world_model/expectation.rs:389-401`（把错行为钉死的用例）
- **我核到的原文**：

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
      result.insert("operation".to_owned(), …bounded_tool_batch_text(&tool.operation, …)…);
      result.insert("status".to_owned(), serde_json::Value::String("failed".to_owned()));
  ```

- **因果链**：默认 `ToolNotificationPolicy::Final` ⇒ 一轮里 ≥2 个工具结果只入队一条聚合事件
  （`runtime/mod.rs:3862-3868`）→ 失败条目在载荷里写 `status:"failed"`，信封本身仍是
  `ToolCompleted{operation:"core.tool_batch"}` → 登记侧只登记 `ToolCompleted{<真名>}`
  （`:2661-2663`）→ 匹配时 `status` 不参与 → `Satisfied` → `CalibrationOutcome::Confirmed`
  → `self.calibration.observe(tool(<失败的工具>), Confirmed)`：**失败被记成命中、置信度被推高、
  还产生一条正向的 confirmation 预测误差**。
- **反证（同一事实的另一条路）**：单工具失败走 `ToolFailed` → 匹配不上 `ToolCompleted` → 记 `Missed`。
  **同一个事实多工具批次记"准"、单工具轮记"不准"。**
- **修法建议**：`tool_batch_covers` 必须同时看 `status`（`completed` 才算命中），并**改掉**
  `expectation.rs:390` 那条把 `status:"failed"` 断言成命中的用例——它是本轮唯一"实现错了、
  测试却是绿的"的正面样本。

### H2 [已复核] 自我看法的两条上限会把整次反思永久打死，且不自愈

- **位置**：`crates/yunxi-core/src/mind/self_model.rs:385-391`（证据 ≥16 直接 `Err`）、
  `mind/self_evidence.rs:120-131`（文档承诺的 `limit` 在签名里不存在）、
  宿主 `plugins/model/src/yunxi/mind_runtime.rs:2379-2381`（`?`）→ `:2411/:2415`（成功收尾被跳过）
- **我核到的原文**：

  ```rust
  // mind/self_model.rs:385
  if self.evidence.len() >= MAX_SELF_BELIEF_EVIDENCE {
      return Err(MindValidationError::TooManyItems { field: "self belief evidence", … });
  }
  ```

  ```rust
  // plugins/model/src/yunxi/mind_runtime.rs:2379
  if should_create_episode {
      self.consolidate_self_model(&input).await?;   // ← 这个 ? 让 record_reflection_success / remove_through 都不执行
  }
  ```

- **因果链**：宿主效能计数是**单调**的（`fetch_max`，`mind_runtime.rs:591-595`）⇒ 每次反思都为
  同一句固定陈述产出一条观察（`self_evidence.rs:134-146`）⇒ 第 17 次 `revise` 在第 385 行 `Err`
  ⇒ `?` 一路上抛 ⇒ `record_reflection_success` / `remove_through` **不执行** ⇒ 同一批事件下个 tick
  再次入队 ⇒ 再次失败。库里那条看法停在 16 条证据上，**重启也救不回来**（计数回零，攒到 3 之后照旧）。
  副产物：`form_stances` 从此永不执行，每轮失败还照插一条同内容 episode。
- **分片实测**（只读探针）：`round 16: OK / round 17..20: ERR self belief evidence contains too many items: 17, maximum 16`。
- **修法建议**：证据到顶时**淘汰最旧一条**而不是报错；`apply_self_belief_observation` 补 `MAX_SELF_BELIEFS`
  前置检查；把自我模型巩固与整轮成败**解耦**（它有独立的 `put` 兜底，不该用 `?` 拖垮整轮）。

### H3 [已复核] 数据擦除不清 `offline_thoughts`：被删会话的原文继续进任意会话的提示词

- **位置**：`crates/yunxi-core/src/runtime/mod.rs:4167-4173`（无作用域过滤的合并点）、
  擦除清场 `:824-846` 与 `:881-884`、唯一清除路径 `:1696-1697`（只按寿命过期）
- **我核到的原文**：

  ```rust
  // runtime/mod.rs:4167 —— 任何一轮装配上下文都会把离线念头全量并进来
  let mut thoughts = thoughts;
  for thought in self.offline_thoughts.iter() {
      thoughts.insert(thought.clone(), now, self.thought_tuning);
  }
  ```

  `grep -n offline_thoughts runtime/mod.rs` 共 7 处：字段、初始化、getter、**过期**、写入、读取——
  **没有一处是擦除**。
- **因果链**：复盘那一拍 `think_offline` 按 `tick_scope()` 读被删会话的记忆与未结之事，念头正文
  **就是原文**（`thought.rs:470-497`）→ 数据擦除只清 `CognitiveState` 与 `ExpectationLedger`
  → 擦除 ack 之后，任何会话的回合装配都会把这些念头端给外部模型（寿命默认 3 小时）。
  与昨天的 `expectation_notes` 同族，但那条只在同一作用域可达，**这条跨作用域**：他删掉的那段话
  会出现在另一个群的回合里。
- **修法建议**：在 `DataErasureState::begin` / `begin_conversations` 里按同一份 `erasure_scopes(...)`
  同批清 `offline_thoughts`；更彻底的是给 `Thought` 带上所属 scope，在装配处按事件作用域过滤。

### H4 [已复核] 到期线索结案/重排失败时 `?` 直接返回：已投递的消息连同 `actions`/`feedback` 一起丢

- **位置**：`crates/yunxi-core/src/runtime/mod.rs:3869-3886`
- **我核到的原文**：

  ```rust
  if due_open_loop.is_some() && due_terminal_non_success {
      self.defer_due_open_loop_without_schedule(&input, applied_state_updates).await?;
  } else if deferred_due_resolution.is_some() {
      if due_delivery_attempted && all_due_deliveries_succeeded {
          self.resolve_due_open_loop(&input, applied_state_updates).await?;
  ```

- **因果链**：这三行在**派发循环结束之后**执行（`:3586-3818` 已完成投递、`actions`/`feedback` 已填好）。
  `resolve_due_open_loop` 至少两处必然可失败：store `resolve()` 报错、以及
  `planner_input_contains_open_loop` 为假（`:4310-4316`）。任一失败 → `Err` 上抛 →
  `:3888` 的 `Planned { plan, actions, feedback }` 根本没被构造 ⇒ **一条已经投递成功的可见消息
  在宿主账上不存在**，投递/撤回联动、冷却、决策记录一起丢。
- **为什么与"已修"不冲突**：昨天修的是**分支判据**（工具终态失败不该决定投递结论）；这条是
  **错误传播**（结案失败不该抹掉已完成的派发）。同一个函数里取消路径已经按"返回已执行的前缀"办了，
  这两处口径相反。
- **修法建议**：把这两个 `?` 降级为把失败记进 outcome（`Planned` 里带 `state_update_error`），
  先构造 outcome 再补记。

### H5 [已复核] 状态批次中途端口失败 ⇒ 部分落库且不进 `transition_log`

- **位置**：`crates/yunxi-core/src/state/transition.rs:341-346`（逐条 `?`）、
  `runtime/mod.rs:4279-4293`（`?` 之后 `into_changes()` 与 `note_state_transition` 都不执行）
- **我核到的原文**：

  ```rust
  // state/transition.rs:341 —— 端口彼此独立，fail-fast，不假装这一批是原子的
  for update in updates {
      if self.apply(update, turn, applied_updates).await? == ApplyOutcome::Written {
          applied_updates += 1;
      }
  }
  ```

- **因果链**：生产批次常是 `[Affect, Relation, SetTopic, ConversationDirective, DeferOpenLoop]` 的子集
  （宿主 `core_model.rs:8612-8637`）→ 前两条写成功、第三条端口报错 → `?` 返回 `Err`，
  **已生效的情绪/关系不回滚**；同时 runtime 的 `?` 让 `reducer.into_changes()`（`:4289`）与
  `note_state_transition(&changes)`（`:4293`）都不执行 ⇒ 那几条真落库的迁移**在诊断面一条都没有**。
  下一次水合读回来的是"改了一半"的状态。
- **边界（免得误判）**：`StateWriteScope` 越界**不是**部分落盘——runtime 在 `:4251-4255` 对整批预校验，
  越界会整批拒绝。触发条件只有"批次中途端口失败"。
- **修法建议**：错误路径也要交出已产生的差分（`apply_all` 返回 `(applied, changes, Option<Failure>)`，
  或在 `map_err` 之前先取一次 `into_changes()` 并记账）。

### H6 [已复核] `ProactiveMotive::FollowUp` 生产无生产者

- **位置**：`crates/yunxi-core/src/proactive.rs:671-680`（唯一产生点）、`:293-296`（`prospective: None` 写死）、
  `:311-315`（唯一 setter）、`:421`（唯一的非测试调用者：本文件的 `Deserialize`）
- **我核到的证据**：全仓 `grep with_prospective_signal` 只剩 4 处——定义、`Deserialize`、
  以及 `runtime/mod.rs:14401/14511/14660`（**都在 `#[cfg(test)] mod tests` 里**）。
  宿主两个投影函数（`plugins/model/src/yunxi/proactive.rs:186/242`）只调 `with_wellbeing_salience`。
- **后果**：`grounding_of` 里"先看跟进"这一支永不成立（它按优先级返回第一个成立的动机），
  `follow_up = MotiveCriterion::new(80, 10)`、`follow_up_base = 35`、宿主三个 `follow_up_*` 配置键、
  三个 `proactive_*_follow_up` 指标键、以及 `call_motives` 白名单里的 `follow_up` **全是死键**。
  昨天的 #9 只修了 `CheckIn` 那一半。
- **修法建议**：这属于产品口径（"什么算该跟进"），按仓规 §5 做选项题让用户拍板；Core 侧的形状
  （`ProspectiveSignal` + `with_prospective_signal` + 判据表）已经齐了，缺的是宿主喂读数。

### H7 [已复核] `expire_stale_situations` 的候选集与转换表不一致 ⇒ 情境永久 Active

- **位置**：`crates/yunxi-core/src/world_model/mod.rs:875-896`（候选集）、
  `world_model/situation.rs:82-96`（转换表）、宿主唯一调用点 `plugins/model/src/yunxi/world_model.rs:661`
- **我核到的原文**：

  ```rust
  // world_model/mod.rs:880 —— 候选集是 Planned | Unknown
  && matches!(situation.state(),
              situation::SituationState::Planned | situation::SituationState::Unknown)
  ```

  ```rust
  // world_model/situation.rs:82 —— 转换表里有 (OutcomeUnknown, Expired)，没有 (Unknown, Expired)
  | (OutcomeUnknown, Expired)
  ```

- **因果链**：真正会卡住的 `OutcomeUnknown` **不在候选集里**；候选集里的 `Unknown` 又转换失败，
  而且失败被 `.is_ok()` 吞掉（连 warn 都没有）。宿主把闲置会话置成 `OutcomeUnknown`（`:763-788`）
  ⇒ 该情境永久 Active ⇒ 宿主 `already = status()==Active` 闩锁使**该会话再也不会记录新的
  `ConversationState` 情境**，而它一直以"单聊正好聊着"进提示词。
- **回归网**：`expire_stale_situations` 全仓零测试，`situation.rs:744-784` 那条用例只调 `expire()`，
  盖不到候选集——又一例假测试。
- **修法建议**：候选集改成 `Planned | OutcomeUnknown`（与转换表对齐），并把 `.is_ok()` 的吞掉
  改成计数 + `warn`。

---

## 2. 上一轮（2026-09-17）11 条 high 的复核

| # | 上一轮结论 | 现在 | 证据 |
|---|---|---|---|
| 1 | 零投递计划携带 `ResolveOpenLoop` 时当场结案 | **已修** | `runtime/mod.rs:3879` 现在要求 `due_delivery_attempted && all_due_deliveries_succeeded` |
| 2 | 同批工具终态失败污染投递结论 | **已修**（判据那一半） | `:3869-3874` 注释明确"工具的成败不算"；残留的错误传播见 **H4** |
| 3 | 低于编码门槛的痕迹永远升不了格 | **已修** | `apply_admitted`（`memory_trace.rs:1004-1010`）+ 变异有效用例 `:1246-1288` |
| 4 | 自我模型一次巩固自增 2 版 ⇒ 永久冻结 | **已修** | 单次 `with_consolidated_limitations_and_beliefs`；分片探针每轮 +1 |
| 5 | 数据擦除不碰 `yunxi_memory_traces` | **已修** | 宿主 `identity_store.rs:154/1014/1068/1289` 已进擦除事务 |
| 6 | 生产侧世界快照从不带 person | **已修** | 宿主 `plugins/model/src/yunxi/world_model.rs:1332-1350` 已接上 `with_person` |
| 7 | `ExpressionBrief` 零读者 | **已修** | `expression.rs:210-246` `render_lines` + 宿主 `core_model.rs:867-880` |
| 8 | 多工具计划的派生预期匹配不上 `core.tool_batch` | **修得不完整 → 本轮 H1** | `expectation.rs:146-164` 只看 `operation`，不看 `status` |
| 9 | `ProactiveMotive::CheckIn` 无生产者 | **CheckIn 已修；`FollowUp` 仍在 → 本轮 H6** | `1d081a1` 落地 `CheckInTuning::salience`；`FollowUp` 侧无生产者 |
| 10 | 自查分类器手搓 ChatML、不中和正文 | **已修** | `6d65e32`；回归测试去掉中和会让计数 3→5 |
| 11 | 到期线索幂等键（被判**误报**） | **维持误报** | 分片复核同意：`replay_terminal` 把上次成功回放成本次成功，不会发重复消息 |

另外确认修好的（分片逐条复核）：`AttentionLedger::salient` 有了 `expectation_id` 次级判据、
`SelfBelief` 断链、`for_person` 读系统时钟、`#` 前缀硬编码、情境"全局 8 条桶"改成按作用域计数。

---

## 3. medium（38 条）按主题归一

### 3.1 接线缺口：声明了但生产没有生产者（10 条）

| 一句话 | 位置 |
|---|---|
| `StateUpdateProposal::{StartGoal, CancelGoal, CreateOpenLoop}` 无生产者 ⇒ **durable Goal 在生产永远不会被创建**，`goal → open_loop` 整条链不可达 | `state/transition.rs`、`runtime/mod.rs` |
| `EpisodeStore` 生产零调用：宿主实现了它，但 `put`/`list_recent` 的调用点**全在测试段**——情节表既没有写侧也没有读者（另有 5 个单记录 `put` 同样零调用） | `mind/ports.rs:201`、宿主 `mind_store.rs:1707` |
| `WorldModel::erase_person/erase_conversation` 生产零调用，且这份实现漏了 `timeline` 与 `social_scene.recent_speaking_order` | `world_model/mod.rs:984-1033` |
| 授权位、限频、日限、冷却、陈旧世代在两台宿主里**全是默认值**，`CoreHost` 无配置入口（只有 `capabilities`/`execution_timer` 是 fail-closed） | `executive/arbiter.rs:630-650`、`adapter/channel.rs:68-71` |
| 派生工具预期一律登记在 `Global` ⇒ 全进程共用一个 8 条桶，第 9 条起静默丢弃 | `executive/mod.rs:305-307/377-389` |
| `ConsolidationConfig.confidence` 被宿主配置、被 validate，却在 belief/preference 两条路上被 `ConfidenceTuning::default()` 顶掉 | `memory/consolidation.rs:1000/1202` |
| `run()` 跑满 1,000,000 回合后**静默返回**，宿主的 `tokio::spawn` 丢弃返回值 ⇒ 认知核心静默停机 | `adapter/driver.rs:39-40/431-435` |
| `drain` 是 CLI 宿主唯一驱动方式，而它不为到点的节拍唤醒 ⇒ 四拍认知维护在该宿主里不运行 | `adapter/driver.rs:400`、`adapter/channel.rs:98-115` |
| `MemoryStore::reinforce` 不收 `now`：core 唯一一个"端口自己读系统时钟"的状态变更 | `adapter/ports.rs:571-574` |
| `MindServices.data_erasure` 零读者（唯一读者是 core 自己的测试） | `mind/ports.rs` |

### 3.2 静默丢失 / 记账不一致（9 条）

| 一句话 | 位置 |
|---|---|
| 执行层快照"待结算预期"：写侧丢**最新**的、读侧把**每作用域**配额用在**全局**列表 ⇒ 重启静默丢预期 | `executive/mod.rs:250-255/704-712` |
| 幂等记忆在容量满时淘汰"已经成功"的条目 ⇒ 同一幂等键可被再次受理并**二次投递** | `executive/arbiter.rs:1379-1391` |
| `traced_events` 只插不删：每个走到表达闸门的事件永久占一个 `EventId` | `runtime/mod.rs:711/985/2184` |
| `expectation_subject_order` 只增不减：`MAX_EXPECTATION_SUBJECTS` 形同虚设 | `runtime/mod.rs:1433-1445` |
| 预期登记之后的每一条错误早退路径都不撤回预期 ⇒ 未被调用的工具被记"落空" | `runtime/mod.rs:3567-3639` |
| 会话被 LRU 淘汰后重建，版本号回到 1 ⇒ `is_snapshot_stale` 把上一世的快照判成"当前" | `state/working.rs` |
| `PurgeOutcome` 的会话计数把重复 id 计两次（`purge_conversation_domains` 不去重） | `state/cognitive.rs` |
| 观察账本满了既拒收新的、又不腾空：唯一排空路径挂在持久化上，`persist=false` 时**永久停更** | `world_model/mod.rs:630-636`、宿主 `world_model.rs:181-226` |
| `restore_from_parts` 把 `confidence_tuning` 重置为默认值 ⇒ 重启后宿主配置的判据表被静默换掉 | `world_model/mod.rs:455-461` |

### 3.3 契约与文档漂移（8 条）

| 一句话 | 位置 |
|---|---|
| `AttentionResult::salience` 文档说"只服务排序与诊断"，实际已是记忆编码的注意权重 | `perception/attention.rs:150-161` |
| `stands_alone` 形态可以没有 `history_label`：`is_empty()==false` 与 `history_text()==""` 同时成立 | `perception/event.rs:384-408` |
| 八个 Store trait 的 `*Error` 变体在生产里没有被区分（core 零匹配、宿主只生产两种），失败的写入还被 `let _ =` 吞掉 | `adapter/ports.rs` 八处 |
| 标定作用域键上限 64 与"工具名合法到 128"不一致，`observe` 的 `Err` 在四处调用点被 `let _ =` 丢掉 ⇒ 该工具永远不产生标定读数 | `calibration.rs:51-55`、`runtime/mod.rs:1347-1406` |
| 主动开口的社交电量硬闸门 `30` 仍是写死常量（只是从 `proactive.rs` 搬到了 `runtime`） | `runtime/mod.rs:4525` |
| `AwaitingOtherPerson` 的等待仍是一件没有时点、也不会被它等的那件事叫醒的未结之事 | `expression.rs` |
| 节拍的时间预算恒不生效：`stop_for_budget("time")` 是死分支，`elapsed` 判据永远读 0 | `state/tick.rs` |
| manifest 的 label 顺序没有任何校验，而权重按**位置**索引 ⇒ 顺序一换头静默反相 | `model/turn_gate.rs:1036-1043` |
| **根消息的幂等键"文档承诺的"与"生产实际派发的"不是同一个**：文档说 `event:<event_id>:intent:<i>`，生产是 `message:<message_id>:intent:<i>` ⇒ 照文档接线的宿主去重栅栏永不命中（后果是重复可见消息） | `act/action.rs:27-36` vs `runtime/invariants.rs:61-65` |

### 3.4 消化/归纳与模型侧（5 条）

| 一句话 | 位置 |
|---|---|
| `plan_consolidations`"每拍最多 4 群"按 `(kind, scope)` 的 **Debug 字符串字典序**挑，与它上面那句"按最久没动静先来"相反 | `memory_trace.rs:648` |
| `MAX_CONSOLIDATION_MEMBERS` 截断 `members` ⇒ 第 33 条起不被标记，下一拍另起一组、同一次归纳写第二遍 | `memory_trace.rs:688-692` |
| `strip_quoted` 把 ASCII `"` 当开引号却没有任何字符能闭上它 ⇒ 其后全部内容逃过两道判据 | `memory_trace.rs:925-937` |
| 训练器把 pending/最近轮截到 160 字，Rust 抽取层只按 512 截（兄弟常量两侧都没执行） | `model/turn_gate.rs:332-350` |
| 视觉推理仍没有取消通道：engine 内部 new 出来的 control 无人持有 | `model/intrinsic/runtime.rs:400-412` |

### 3.5 其余（5 条）

- 会话状态的 LRU 淘汰只有一条 `debug!` 可观察，`evicted_conversation` 没有生产消费者（`state/working.rs`）。
- `PlannerWorkingMemory.thoughts` 有生产者、没有生产读者；`is_empty()` 也不把它算进去。
- 两条"长期要求"旧账仍在：并发写互相作废；旧条只在 12 条窗口内才会被作废。
- 数据擦除不清 `expectation_notes`：被删者原话派生的文本仍进提示词（**H3 的同族、同作用域可达**）。
- `offline_thinking_stays_inside_the_tick_budget` 的全部断言在"这一拍压根没跑"时成立（假测试，见 §5.3）。

---

## 4. low（64 条）的性质归类

low 数量最多，但形态高度集中，按性质归一后只有六类（全量清单见附录 A）：

1. **零读者/零生产者的投影面**（约 24 条）：`weakest → PlannerInput.tool_reliability` 无读者、
   `ToolExpectationEvidence::magnitude` 被唯一消费者丢掉、`MemoryTraceStore::delete_scopes` /
   `source_traces` 零调用、`ConversationPhase` / `set_topic` / `current_topic()` 零读者、
   `ExpectationOutcome::Withdrawn` 生产不可达、`ModelHealth::Loading` 零生产者、
   `WorldUpdateProposal` 提案管道零生产者零读者、`ExpectedEventPattern` 7 变体里 5 个无生产者、
   `MindSnapshot.reason_tags` 无生产者无读者、`run_bounded`/`drain_observed` 零调用、
   `validate_resolved_image` 零调用（core 唯一的附件校验入口）、`OpenLoop::is_unfinished`（仅测试读，
   与 `runtime:2298` 自称"唯一判据"冲突）、`OpenLoopLifecycle::as_str`、`OpenLoopActivation::age_secs()`、
   `DeliveryRoute` 的返回值零读者（只当布尔闸门用）……
   这一类**不在** `wired-baseline.txt` 里或**以"有引用"混过门禁**，原因见 §5.2。
2. **假测试**（6 条，见 §5.3）。
3. **参数不集中/不可配**（契约 6，约 8 条）：`decision.rs` 五个门槛是私有常量、
   `ThoughtTuning` 有 6 处内联字面量、`CheckInTuning` 三个数无配置入口、
   `proactive.rs` 两处打分常量、`MINIMUM_DRIFT` 死区没实现、`AffectTuning::default()` 三处内联……
4. **确定性与时钟**（契约 7，约 8 条）：`EnvironmentState::default()` 读 `Utc::now()`（core 唯一一处
   非测试时钟）、`ActionMetadata::new` 每意图每轮铸两次 UUID 并读墙钟（`act/action.rs:71/155`）、
   `state/transition.rs` 生产区 9 处 `Utc::now()`、`ExecutiveController` 内部读挂钟 5 处、
   同一次判定的第二个钟（`runtime/mod.rs:2117`）……
5. **排序不确定**（约 4 条）：`list_recent` 并列序由 `HashMap` 决定（7 处里唯一漏修的）、
   `CalibrationLedger` 运行期 FIFO vs `restore`/文档的 LRU、`prior_observations` 三处口径差 1。
6. **注释/文档与行为不符**（约 12 条）：`invariants.rs` 的"不存在第二条合法到期"被宿主 SQL 证伪、
   `flush_prediction_affect` 的文档挂错函数、`EncodingTuning` 两处注释与算式不符、
   `proactive.rs` 一处恒定撒谎的错误 payload、`with_self_belief` 命中同句时整体替换……

**这一轮新出现的 low 里最值得单独一提的**（它是我自己核出来的，属 §5.1）：
路径收敛之后**文档层没有跟着收敛**——`cargo doc` 有 18 条警告，其中 3 条是这次搬迁直接造成的
（`lib.rs` 认知闭环表里的 `attention::AttentionSystem`、`open_loop`、`attention::AttentionDisposition`
指向已删模块），另有 4 处注释仍在说"住在 `state_transition` / `planner.rs` / `arbiter` 里"。
**act-motivation 片独立命中了同一处**（`motivation/open_loop.rs:127` 的 `[`crate::attention`]`）——
两片各自用 `cargo doc` 复现，说明这不是孤例而是系统性缺口。

---

## 5. 工具链的三个盲区（本轮新增的三条"门禁建议"）

### 5.1 `cargo doc` 没有任何门禁：18 条 rustdoc 警告长期无人管

我亲跑 `cargo doc -p yunxi-core --no-deps --locked`：**18 条警告**，包括

- 3 条**这次路径收敛造成的**坏链：`lib.rs:13` `attention::AttentionSystem`、`lib.rs:18` `open_loop`、
  `lib.rs:56` `attention::AttentionDisposition`——提交信息里"全仓 grep 旧路径引用 = 0"查的是代码路径，
  没查文档链接；
- 5 条**公开文档链到私有项**（`MemoryTrace::activation`、`SelfBelief::revise`、`grounding_of`、
  `Self::note_prediction_calibration`、`world_model::update`）；
- 另有 4 处注释仍在说"住在 `state_transition` / `planner.rs` / `arbiter` 里"（`runtime/mod.rs:1849/4247/4261`、
  `runtime/invariants.rs:26`、`model/backend.rs:3/24`、`mind/decision.rs:83`、`mind/tests.rs:116`、
  `perception/event.rs:791`）。

**建议**：CI 加一条 `RUSTDOCFLAGS="-D warnings" cargo doc -p yunxi-core --no-deps --locked`
（它不需要任何服务，成本与 fmt 同级），一次把 18 条清掉。

### 5.2 `ci-check-wired.sh` 的两个已知盲区，本轮被证实会漏

脚本自己写明了"有引用 ≠ 接线了"，本轮实测还有两条更细的漏网：

- **只认 `pub fn`**：trait 方法（如 `MemoryTraceStore::delete_scopes`）与枚举变体不在记账范围；
- **按裸名字记账**：不同模块的同名方法会互相"洗白"；`lib.rs` 的 re-export 也算"被引用"
  （`source_traces` 就因为出现在 `lib.rs` 的再导出清单里而被判为已接线）。

**建议**：把记账键改成 `<定义文件>#<名字>`、并把 trait 方法纳入；仍然不能覆盖"有引用、无消费"，
那一格只能靠人读——**这正是本轮 44 条新发现里最主导的一类**。

### 5.3 假测试：至少 8 条测试在实现被改错之后仍然全绿

按仓规 §1.2 的判据（"把实现改错之后它会不会红"），本轮抓到：

| 用例 | 位置 | 为什么是假测试 |
|---|---|---|
| `a_plan_declared_expectation_is_registered_and_settled` | `runtime/mod.rs` | 删掉登记那一段仍绿 |
| `a_turn_records_its_thoughts_into_the_task_working_memory` | `runtime/mod.rs:16215` | 自己调 `record_task_thoughts`；删掉生产接线 `:3334/:3488` 仍绿 |
| `offline_thinking_stays_inside_the_tick_budget` | `runtime/mod.rs:15986-16029` | 断言在"这一拍压根没跑"时成立；`let _ = spent_thoughts;` |
| 幂等键"对拍"用例 | `runtime/mod.rs:11391` | 两侧调**同一个**函数，中间走 `#[cfg(test)]` 的测试替身（`invariants.rs:153-165` 自述只有测试用）⇒ 改坏任一实现都照样绿；`message:` 那一支**全仓零断言** |
| `inference_stays_within_loose_budget` | `model/turn_gate.rs:1677-1726` | 用**累计**耗时当 per-call 样本（实跑 p50≈total/2）；把 `logits()` 改慢 5 倍照样绿 |
| 情境过期那一格 | `world_model/situation.rs:744-784` | 只调 `expire()`，盖不到 `expire_stale_situations` 的候选集（H7） |
| `a_host_event_expectation_matches_only_its_own_kind` | `world_model/expectation.rs` | 守的是一个生产够不着的分支 |
| `scenario_j_self_identity_is_identical_across_host_contexts` | `mind/tests.rs` | 恒等式 |

**建议**：这 8 条按仓规 §1.2 逐条做变异验证——**其中 `expectation.rs:390` 属于"测试把错行为钉死"**，
修 H1 时必须同时改它。

---

## 6. 架构现状

### 6.1 两张图（本轮都刷新过）

| 图 | 文件 | 说明 |
|---|---|---|
| 现状架构图（11 层 + 两轴 + 单向边界） | `docs/yunxi-core-architecture-current.svg` / `.png` | 生成器 `scripts/gen-core-architecture-svg.py` |
| 可下钻逐模块图（201 模块 / 160 叶 / 462 API / 45 条依赖箭头） | `docs/yunxi-core-architecture.html` | normify 结构库 `~/normify-yunxi-core`（validate 0 error） |

**这一轮我把现状图的生成器改成了"数字实测 + 结构自证"**（原来是手抄常量，已经和代码漂开
17 个文件 / 3,402 行，而 README 却写着"图上每个数字都是实测"）：

- 每个框绑定真实源码路径，路径不存在直接 `AssertionError`；
- 图上每个数字（文件数 / 行数 / 生产与测试行数 / 各层行数 / 顶层模块数）**渲染时实测**；
- **覆盖断言**：`src` 下每个 `.rs` 必须被某个框认领——新增文件不补进脚本就渲染失败。

### 6.2 结构（2026-09-18 实测）

| 层 | 文件 | 行数 | 主要内容 |
|---|---|---|---|
| ① 知觉 Perception | 4 | 3,592 | event（事件与校验）· attention（注意档位）· intent |
| ② 世界模型 World Model | 15 | 10,148 | 本体/情境/观察账本/实体/因果/时间线/推演/快照 |
| ③ 记忆 Memory | 6 | 6,281 | 长期记忆 · 痕迹（衰减/强化/吸收）· 编码 · 巩固 · 晋级 |
| ④ 心智 Mind | 19 | 9,998 | 自我模型/信念/偏好/兴趣/好奇/未解之间/议程/情景/反思 |
| ⑤ 认知基本件 Cognition | 7 | 6,905 | 置信度 · 预测误差 · 标定 · 思维 · 目标 · 未结之事 |
| ⑥ 短期状态 State | 8 | 7,129 | 工作状态 · 工作记忆 · 认知状态 · 状态写入通道 · 节拍 · 情绪 · 关系 |
| ⑦ 思索与表达 Deliberation | 12 | 8,931 | 规划器（唯一调模型处）· 决策档案 · 表达判定 · 主动 · 冲动 |
| ⑧ 作为与投递 Act | 5 | 5,530 | 动作类型 · 动作意图 · 投递路由 · 仲裁（能力/授权/限频/幂等） |
| ⑨ 模型 Model | 20 | 6,972 | 栈与降级 · 模型端口 · 清单 · 媒体 · 轮次闸门 · 内置 MiniMind + 视觉塔 |
| ⑩ 运行时 Runtime | 4 | 17,919 | kernel（准入/水合/派发/记账/擦除）· 不变量 · 身份 · 会话 |
| ⑪ 适配器 Adapter | 4 | 3,373 | 宿主接缝 · 回合驱动 · 持久化端口（8 个 Store trait） |

- **单点最大的文件**：`runtime/mod.rs` 16,337 行（生产 5,427 + 测试 10,910），占全 crate 的 19%。
  它一个文件承担准入、水合、派发、预期记账、工具预算、擦除、节拍七件事；本轮 **50 条 finding
  的位置或证据链里出现这个文件**，是全仓最集中的风险面。
  **建议按职责拆成 `runtime/kernel/{turn,tools,erasure,expectations,ticks}.rs`**
  （结构库里已经按这七个名字建了框，代码侧尚未落地）。
- **测试占比 36%**（30,963 / 87,070），分布合理；`mind/`、`world_model/` 各有一个独立的
  可靠性测试文件，是本仓测试纪律的来源。

### 6.3 核心边界：仍然成立（分片逐条核过）

- **模型只被"措辞"那一步调用**：core 里 `planner.plan` 只有两处调用点（`runtime/mod.rs:3362/3543`），
  都在 `ExpressionGate` 之后；判 Silence/Wait 的那一轮模型一次都不会被调用。
- **未结之事永远够不到 `MustHandle`**：宿主声明通道唯一的生产构造点是 `host_perception.rs:101-112`，
  kind 是常量、档位只由"她自己拨出 + 未接通"折出，外部消息抬不动它。
- **四类"未来/过去"没有混**：Goal / OpenLoop / Expectation / Memory 的 owner 与结算方与文档一致
  （唯一缺口是 `StartGoal` 无生产者，见 §3.1）。
- **置信度四要素**在 `confidence.rs` 的四条修订路径上同时更新。
- **平台无关**：`yunxi-core` / `yunxi-cli` 的依赖树里没有 kovi / onebot / sqlx / postgres / redis；
  源码里 41 处 "QQ/Kovi/OneBot" 全部是文档举例或测试数据。
- **擦除的四个域**里三个已经干净（痕迹表、情绪行复活、世界模型），**剩 `offline_thoughts`（H3）
  与 `expectation_notes`（medium）两个洞**。

---

## 7. 有价值的否定结论（省下一轮重复劳动）

1. **宿主声明通道不能被外部抬到 `MustHandle`**（上面 §6.3 已述，全链核对）。
2. **`AttentionReason` 在生产只进 Debug 日志**：档位 reason 的优先级选择不影响行为。
3. **冷却/配额账本的写入与读取作用域完全一致**（回复=Conversation、主动找人=Person，
   由 `perception/event.rs:1452-1471` 强制），不存在经典的"写一处读另一处"错配。
4. **`MAX_PLANNER_*` 超界是报错而不是裁剪**，且生产供给撑不破上限；但 `MAX_PLAN_GOAL_CHARS`
   是例外（只查字节 + 构造器静默截断）。
5. **`invariants.rs` 的 8 条不变式全部有生产调用点，失败一律响亮上抛**（不是"只在测试里跑"）。
6. **工具预算台账没有泄漏路径**："满台账 → 工具永久关闭"不可自持达到。
7. **`MEMORY_PROTECTED_IMPORTANCE` 在写入/衰减/强化/保留期清理四条路上都生效**，
   没有路径会降级或吞掉 protected 条目。
8. **`StateWriteScope` 越界是整批预校验拒绝**，不是部分落盘（H5 的触发条件只有端口中途失败）。
9. **`core.tool_batch` 幂等键判定不是缺陷**（维持上一轮"误报"裁定）。
10. **core 侧无 SQL、无注入面、无字节切片截断**；宿主截断都做了 `is_char_boundary` 回退。
11. **`mind/` 13 个文件零宿主词汇**；`world_model` 的 `HostId` 是不透明标识。
12. **`calibration` 的 `weakest` 不过滤零观察记录**这条旧 finding 今天**没有可观测影响**
    （它的输出整仓零读者），不必单独修。

---

## 8. 方法学与局限

**局限**（读结论时请一并读这一节）：

1. 分片覆盖 105 个文件，`runtime/mod.rs` 与 `mind/` 的**测试段**只做了抽查（生产段逐行）。
2. 需要真库的路径（PostgreSQL / Redis）本机跑不了，涉及 store SQL 的结论以**宿主源码 + 端口契约**
   为依据，未做端到端复现（例如 H5 的"连接池超时"是推演而非注入实测）。
3. **部署开关前提**：`bot.conf.toml` 没有 `[world_model]` 段、默认 `enabled=false`，
   world-model 片的"生产可达"判断都以"部署开了这个开关"为前提。
4. 本轮 7 条 high 我逐条打开了 `file:line` 走通因果链；medium/low 里标 `[报告]` 的未逐链复核，
   分片报告里各带证据与实测。
5. 上一轮的报告我做了**去重**：still-open 的旧账在本轮只保留"仍在 + 当前行号"，
   不重复计数为新发现（附录 A 的"新/重报"列）。

---

## 附录 A：全量 finding 索引

| 级别 | 新/重报 | 分片 | 一句话 | 位置 |
|---|---|---|---|---|
| high | 新 | executive | 批次信封只按 `operation` 名对账、忽略逐条 `status` ⇒ 一批里**失败**的工具被记成一次"命中" | `crates/yunxi-core/src/world_model/expectation.rs:146-164、:103-108` |
| high | 重报 | expression-thought | `ProactiveMotive::FollowUp` 在生产仍然没有任何生产者：跟进这一条动机永不成立 | `crates/yunxi-core/src/proactive.rs:671-680、:295` |
| high | 新 | mind | 自我看法的两条"攒满就报错"上限会把**整次反思永久打死**，且不自愈 | `crates/yunxi-core/src/mind/self_model.rs:385-391、self_model.rs:226-236` |
| high | 重报 | runtime-a | 到期线索结案/重排失败时 `?` 直接返回：已经发出去的消息连同 `actions`/`feedback` 一起丢 | `crates/yunxi-core/src/runtime/mod.rs:3869-3886` |
| high | 新 | runtime-b | 数据擦除不清 `offline_thoughts`：被删会话折出来的念头继续进**任意**会话的提示词 | `crates/yunxi-core/src/runtime/mod.rs:4167-4173 ；擦除入口 :798-846 与 :858-889 ；唯一清除路径 :1696-1697` |
| high | 新 | state-memory | 批次中途端口失败 ⇒ 前几条已落库、且这些已落盘的迁移**不进 `transition_log`** | `crates/yunxi-core/src/state/transition.rs:341-346、:350-363 ；` |
| high | 重报 | world-model | `expire_stale_situations` 的候选集仍把真正会卡住的状态排除在外；生产上被置成 `OutcomeUnknown` 的会话情境**永久 Active**，宿主因此永久不再记新情境、且它一直进提示词 —— | `crates/yunxi-core/src/world_model/mod.rs:875-896、crates/yunxi-core/src/world_model/situation.r…` |
| medium | 新 | act-motivation | 普通（根）消息的幂等键：文档承诺的键与生产派发不是同一个，而唯一名字像在断言它的用例是自指的假测试 | `crates/yunxi-core/src/act/action.rs:27-36` |
| medium | 新 | executive | 执行层快照的"待结算预期"：写侧丢**最新**的、读侧又把**每作用域**配额用在**全局**列表上 ⇒ 重启静默丢预期 | `写侧 crates/yunxi-core/src/executive/mod.rs:250-255 ）；` |
| medium | 重报 | executive | 幂等记忆在容量满时淘汰"已经成功"的条目 ⇒ 同一幂等键可被再次受理并二次投递 | `crates/yunxi-core/src/executive/arbiter.rs:1379-1391、:1644-1648` |
| medium | 重报 | executive | 授权位、限频、日限、冷却、陈旧世代在两台宿主里全部是默认值，`CoreHost` 也没有配置入口 | `默认值 crates/yunxi-core/src/executive/arbiter.rs:630-650；策略判据 :504-561` |
| medium | 重报 | executive | 派生工具预期一律登记在 `Global` ⇒ 全进程共用一个 8 条的桶，第 9 条起静默丢弃 | `crates/yunxi-core/src/executive/mod.rs:305-307、:377-389 ；` |
| medium | 重报 | expression-thought | `AwaitingOtherPerson` 的等待仍然是一件**没有时点、也不会被它等的那件事叫醒**的未结之事 | `crates/yunxi-core/src/executive/decision.rs:377-384` |
| medium | 重报 | expression-thought | 主动开口的社交电量硬闸门 `30` 仍是写死常量，只是从 `proactive.rs` 搬到了 `runtime` | `crates/yunxi-core/src/runtime/mod.rs:4525、:4514-4516` |
| medium | 新 | mind | `EpisodeStore` 在生产里**零调用**：情节只有写侧、没有任何读者 | `crates/yunxi-core/src/mind/ports.rs:201-210、实现 in_memory.rs:660-708 / plugins/model/src/yunxi/…` |
| medium | 重报 | model | manifest 的 label 顺序没有任何校验，而权重按**位置**索引：顺序一换，头静默反相 | `crates/yunxi-core/src/model/turn_gate.rs:1036-1043、:674-692` |
| medium | 重报 | model | 训练器把 pending/最近轮截到 160 字，Rust 抽取层只按 512 截 | `crates/yunxi-core/src/model/turn_gate.rs:332-350、:188-189` |
| medium | 重报 | model | 视觉推理仍然没有取消通道：engine 内部 new 出来的 control 无人持有 | `crates/yunxi-core/src/model/intrinsic/runtime.rs:400-412` |
| medium | 新 | perception-adapter | `run()` 在常驻生产循环里跑满 1,000,000 个回合后**静默返回**，宿主不检查返回值 —— 认知核心从此不再消费事件 | `crates/yunxi-core/src/adapter/driver.rs:39-40、:431-435` |
| medium | 新 | perception-adapter | `drain` 是第二宿主（CLI）唯一的驱动方式，而它不会为到点的节拍唤醒 —— 四拍认知维护在该宿主里实际不运行 | `crates/yunxi-core/src/adapter/driver.rs:393-421、:387-392` |
| medium | 重报 | perception-adapter | `stands_alone` 形态可以没有 `history_label`：`is_empty()==false`（算说了话）与 `history_text()==""`（历史与账本里空白）同时成立 | `crates/yunxi-core/src/perception/event.rs:384-408、:496-514` |
| medium | 重报 | perception-adapter | `AttentionResult::salience` 的文档说它"只服务排序与诊断"，实际已经是记忆编码的注意权重 | `crates/yunxi-core/src/perception/attention.rs:150-161 ；唯一读者 crates/yunxi-core/src/memory/encod…` |
| medium | 重报 | perception-adapter | 八个 Store trait 的 `*Error` 变体在生产里没有被区分：core 侧零匹配、宿主侧只生产两种，失败的写入还被 `let _ =` 吞掉 | `定义 crates/yunxi-core/src/adapter/ports.rs:50-59、:69-78` |
| medium | 重报 | perception-adapter | `MemoryStore::reinforce` 不收 `now`：core 唯一一个"由端口自己读系统时钟"的状态变更 | `crates/yunxi-core/src/adapter/ports.rs:571-574、文档 :535-570；调用点 crates/yunxi-core/src/runtime/m…` |
| medium | 新 | runtime-a | `traced_events` 只插不删：每个走到表达闸门的事件永久占一个 EventId | `crates/yunxi-core/src/runtime/mod.rs:711、:985` |
| medium | 重报 | runtime-a | 预期登记之后的每一条错误早退路径都不撤回预期 | `crates/yunxi-core/src/runtime/mod.rs:3549、:3552/:3598` |
| medium | 重报 | runtime-a | `expectation_subject_order` 只增不减：`MAX_EXPECTATION_SUBJECTS` 形同虚设 | `crates/yunxi-core/src/runtime/mod.rs:1433-1445、:1212` |
| medium | 新 | runtime-b | `a_turn_records_its_thoughts_into_the_task_working_memory` 是假测试：它自己调 `record_task_thoughts`，删掉生产接线照样全绿 | `crates/yunxi-core/src/runtime/mod.rs:16215 ；它自称钉住的生产接线在 :3334 与 :3488` |
| medium | 重报 | runtime-b | 数据擦除不清 `expectation_notes`：被删者原话派生的文本仍进提示词 | `写 crates/yunxi-core/src/runtime/mod.rs:1236 → :2437-2452；读 :2464-2471；进上下文 :3974；擦除入口 :798-846…` |
| medium | 重报 | runtime-b | `offline_thinking_stays_inside_the_tick_budget` 的全部断言在"这一拍压根没跑"时成立 | `crates/yunxi-core/src/runtime/mod.rs:15986-16029` |
| medium | 新 | state-memory | `StateUpdateProposal::{StartGoal, CancelGoal, CreateOpenLoop}` 在生产里**没有生产者**：`goal → open_loop` 那条动机链整条不可达 | `crates/yunxi-core/src/state/transition.rs:139-171、:585-628` |
| medium | 新 | state-memory | `ConsolidationConfig.confidence` 被校验、被宿主配置，却在 belief / preference 两条路径上被硬编码的 `ConfidenceTuning::default()` 顶掉 | `crates/yunxi-core/src/memory/consolidation.rs:996-1003、:1199-1203` |
| medium | 重报 | state-memory | 节拍的时间预算恒不生效：`stop_for_budget("time")` 是死分支，`elapsed` 判据永远读 0 | `crates/yunxi-core/src/state/tick.rs:466-469、:476-480 ；` |
| medium | 重报 | state-memory | LRU 淘汰掉的会话状态只有一条 `debug!` 可观察，`evicted_conversation` 没有生产消费者 | `crates/yunxi-core/src/state/working.rs:292、:374-383` |
| medium | 重报 | state-memory | 会话被淘汰后重建，版本号回到 1，`is_snapshot_stale` 把上一世的快照判成"当前" | `crates/yunxi-core/src/state/working.rs:353-364 , …)）、:462-470` |
| medium | 重报 | state-memory | `PlannerWorkingMemory.thoughts` 有生产者、没有生产读者；`is_empty()` 也不把它算进去 | `crates/yunxi-core/src/state/working_memory.rs:283-284、:334-337` |
| medium | 重报 | state-memory | `PurgeOutcome` 的会话计数会把重复 id 计两次（`purge_conversation_domains` 不去重） | `crates/yunxi-core/src/state/working.rs:627-631、:646 ；对照兄弟函数 :555-563` |
| medium | 重报 | state-memory | 两条"长期要求"的旧账仍然成立：并发写互相作废、旧条只在 12 条窗口内才会被作废 | `crates/yunxi-core/src/memory/mod.rs:878-889` |
| medium | 重报 | trace-prediction | 标定作用域键上限 64 与"工具名合法到 128"不一致，而 `observe` 的 `Err` 在四处生产调用点被 `let _ =` 丢掉 → 该工具/领域永远不产生标定读数 | `crates/yunxi-core/src/calibration.rs:57、:96-104 ；丢弃点 crates/yunxi-core/src/runtime/mod.rs:1347` |
| medium | 重报 | trace-prediction | `plan_consolidations` 的"每拍最多 4 群"按 `(kind, scope)` 的 **Debug 字符串字典序**挑，与它上面那句"超出按最久没动静先来"相反 | `crates/yunxi-core/src/memory_trace.rs:605-606、:634-638` |
| medium | 重报 | trace-prediction | `MAX_CONSOLIDATION_MEMBERS` 截断 `members`，与紧随其上的注释（和自称钉住它的用例）相反：第 33 条起不被标记 → 下一拍另起一组、同一次归纳写第二遍 | `crates/yunxi-core/src/memory_trace.rs:688-692、:576-579` |
| medium | 重报 | trace-prediction | `strip_quoted` 把 ASCII `"` 当开引号却没有任何字符能闭上它：第一个 ASCII 双引号之后的全部内容都逃过"叙述口吻/相对时间"两道判据 | `crates/yunxi-core/src/memory_trace.rs:925-937、:824` |
| medium | 新 | world-model | `restore_from_parts` 把 `confidence_tuning` 重置成默认值：重启后宿主配置的判据表被静默换掉，且"空库启动"与"有库启动"行为不一致 —— | `crates/yunxi-core/src/world_model/mod.rs:455-461 ；plugins/model/src/yunxi/world_model.rs:82-87…` |
| medium | 重报 | world-model | 观察账本满了既不会腾空、也拒收新的：唯一的排空路径挂在持久化上，`persist=false` 时它永远不运行 —— | `crates/yunxi-core/src/world_model/mod.rs:630-636、mod.rs:915-918` |
| medium | 新 | world-model | `WorldModel::erase_person/erase_conversation` 在生产上**零调用**，"Every is the contract" 由一条不在生产路径上的实现承担；且该实现漏了 `timeline` 与 `social_scene.recent_speaking_order` —— | `crates/yunxi-core/src/world_model/mod.rs:984-1033、mod.rs:1006-1007 ；对照 temporal.rs:200-214` |
| low | 新 | act-motivation | 536ee99 删掉旧路径之后，`open_loop.rs:127` 的 `[crate::attention]` 成了坏文档链接 | `crates/yunxi-core/src/motivation/open_loop.rs:127-128` |
| low | 新 | act-motivation | Core 侧 `DeliveryRoute` 的返回值零读者：解析只当布尔闸门，宿主随后自己再解析一次 | `crates/yunxi-core/src/act/delivery.rs:9-17` |
| low | 新 | act-motivation | 三处 pub 面在生产路径零读者，其中一处还与"唯一判据"的自述冲突 | `crates/yunxi-core/src/motivation/open_loop.rs:709-713` |
| low | 新 | act-motivation | core 生产路径在构造动作元数据时读墙钟 + 铸随机 UUID：`validate()` 因此不是纯校验 | `crates/yunxi-core/src/act/action.rs:68-72、:153-172；crates/yunxi-core/src/act/intent.rs:197-231` |
| low | 重报 | act-motivation | `HostMedium` 的 `derive(Deserialize)` 让媒介名绕过构造器的四条形状判据 | `crates/yunxi-core/src/act/action.rs:318-324、:331-360` |
| low | 重报 | act-motivation | `MAX_MEDIUM_NAME_CHARS` 用 `trimmed.len()`（字节）判，常量名与错误文案都说"字符" | `crates/yunxi-core/src/act/action.rs:20-21、:334-343` |
| low | 重报 | executive | `MAX_RATE_LIMIT_WINDOW_ENTRIES` 会静默把配置的 `max_actions` 压到 4096，并给出 `retry_at = now` | `crates/yunxi-core/src/executive/arbiter.rs:1360-1365` |
| low | 重报 | executive | `allowed_conversations` / `allowed_people` 对 `Act` 不生效 | `crates/yunxi-core/src/executive/arbiter.rs:519-557` |
| low | 重报 | executive | 两个"安全开关"的默认方向与文档声明相反 | `crates/yunxi-core/src/executive/arbiter.rs:102 vs :240、:255 ；` |
| low | 重报 | executive | `ExecutiveController` 内部直接读挂钟（5 处），与"时间由调用方传入"的确定性契约相悖 | `crates/yunxi-core/src/executive/mod.rs:430、:486` |
| low | 重报 | executive | 同一个 impl 里两种锁毒化策略：4 处 `.expect` 会把"可恢复"变成"永久 panic" | `.expect 在 crates/yunxi-core/src/executive/mod.rs:341、:615` |
| low | 重报 | executive | 计划器上限家族：检查到的字段是**报错**，但 `MAX_PLAN_GOAL_CHARS` 从不校验、构造器静默截断 | `crates/yunxi-core/src/executive/plan.rs:547-598` |
| low | 重报 | executive | `PlannerInput::validate` 漏掉 6 个被文档称为"有界"的上下文字段 | `crates/yunxi-core/src/executive/plan.rs:547-598 vs` |
| low | 新 | executive | `ActionArbiterConfig::effect_ceiling` 是一个死旋钮：文档说"宿主按轮设置"，但没有宿主能设置、也没有按轮设置的入口 | `crates/yunxi-core/src/executive/arbiter.rs:613-620、:641 ）` |
| low | 新 | executive | `ExpressionPolicy::daily_limit` 的字段文档说"主动开口的上限"，实现把**答话**也计入并否决 | `crates/yunxi-core/src/executive/policy.rs:44、:63-67 ，无上限）；` |
| low | 重报 | expression-thought | `proactive.rs` 三处老账：`GROUNDING_BASE` / `idle ÷ 72` 未进判据表，以及一处恒定撒谎的错误 payload | `crates/yunxi-core/src/proactive.rs:659、:766` |
| low | 重报 | expression-thought | `ThoughtSet` 的两个不变量仍在：`insert` 替换分支不重排、`strongest(now, tuning)` 把两个参数全部忽略且整仓零调用者 | `crates/yunxi-core/src/thought.rs:346、:362-383` |
| low | 新 | expression-thought | `ThoughtTuning` 自称"每一个数都有名字与理由，全部可注入"，`think` 里却有 6 个内联字面量在决定行为 | `crates/yunxi-core/src/thought.rs:101-102 vs :486、:527` |
| low | 新 | expression-thought | 私聊回话的动机被标成 `CheckIn`（"关心一下对方"），`Reply` 在私聊里不可达——而这个标签现在真的进提示词 | `crates/yunxi-core/src/expression.rs:476-485、:100` |
| low | 新 | expression-thought | `must_address` 的文档承诺它含"刚被打中的预测误差"，代码只放未结之事 | `crates/yunxi-core/src/expression.rs:188-192 vs :420-434` |
| low | 新 | expression-thought | `CheckInTuning` 的三个数没有配置入口：宿主写死 `CheckInTuning::default()`，绕开了"配置 → Core 的唯一入口" | `crates/yunxi-core/src/proactive.rs:485-498` |
| low | 新 | expression-thought | `ExpressionSilenceReason::NotTheRightMoment` 零生产者，而它的文档指向一个已经被删掉的函数 | `crates/yunxi-core/src/executive/decision.rs:210-216` |
| low | 新 | expression-thought | 死投影面：一批生产零读者的公开项，且刚装上的 `ci-check-wired.sh` 结构上看不见它们 | `crates/yunxi-core/src/thought.rs:404-409、:713-719 ；` |
| low | 新 | mind | `MindServices.data_erasure` 零读者：唯一的读者是 core 自己的测试 | `字段 crates/yunxi-core/src/mind/ports.rs:238 ；唯一读点 crates/yunxi-core/src/mind/tests.rs:1827-1831` |
| low | 新 | mind | `MindSnapshot.reason_tags` 既没有生产者也没有读者 | `字段 crates/yunxi-core/src/mind/snapshot.rs:416-417、装配处 snapshot.rs:905-909` |
| low | 新 | mind | `decision.rs` 的五个"多容易开口"门槛与打分权重是私有常量，不在任何参数表里 | `crates/yunxi-core/src/mind/decision.rs:7-11、:60 ）` |
| low | 重报 | mind | `list_recent` 的并列次序仍由 `HashMap` 迭代序决定——7 处里唯一漏掉的一处 | `crates/yunxi-core/src/mind/in_memory.rs:703` |
| low | 重报 | mind | 测试 `scenario_j_self_identity_is_identical_across_host_contexts` 仍是恒等式 | `crates/yunxi-core/src/mind/tests.rs:789-798` |
| low | 重报 | mind | `with_self_belief` 命中同一句话时整体替换，已有证据与修订痕迹一起丢 | `crates/yunxi-core/src/mind/self_model.rs:1001-1025、self_model.rs:281-285` |
| low | 新 | model | 闸门的"性能预算"测试测的不是它声称的东西：p50/p95 是**累计**耗时，输入还只有 7 个字 | `crates/yunxi-core/src/model/turn_gate.rs:1706-1725` |
| low | 新 | model | `ModelHealth::Loading` 全仓零生产者：状态机的"加载中"这一格没人能填 | `crates/yunxi-core/src/model/health.rs:8、:17-19` |
| low | 新 | model | 媒体/闸门面还剩四个零调用者的公开入口，其中 `validate_resolved_image` 是 core 唯一的"附件确实是图 + 媒体上限"校验入口 | `crates/yunxi-core/src/model/media.rs:147-157` |
| low | 新 | perception-adapter | 三个驱动变体在生产里零调用者：`run_bounded` / `run_observed_bounded` / `drain_observed` | `crates/yunxi-core/src/adapter/driver.rs:377、:548` |
| low | 重报 | perception-adapter | `HostDeclaredEvent.kind` 只查长度与 NUL，不查字符集与控制字符，而另外两处"宿主声明的名字"的注释都写着"与它同规矩" | `crates/yunxi-core/src/perception/event.rs:1061-1081、:19-20` |
| low | 重报 | perception-adapter | `Attachment.media_type` / `Attachment.file_name` 仍然既没有生产者也没有消费者 | `crates/yunxi-core/src/perception/event.rs:166-171、:188-204` |
| low | 新 | runtime-a | `tool_action_budget_order` 仍然只写不读：旧账记为"已修"，实际只是自我维护 | `crates/yunxi-core/src/runtime/mod.rs:664、:2905-2918` |
| low | 新 | runtime-a | `RuntimeConfig` 只放行 `cognitive` / `ticks`；`ThoughtTuning`、`TraceTuning`、`AffectTransition` 在生产里永远是 `default()` | `crates/yunxi-core/src/runtime/mod.rs:186-208、:978` |
| low | 新 | runtime-a | `invariants.rs` 里"不存在第二条合法到期"这句前提被宿主 store 的 SQL 证伪 | `crates/yunxi-core/src/runtime/invariants.rs:48-52` |
| low | — | runtime-a | `flush_prediction_affect` 的整段文档挂到了 `remember_tick_owner` 头上（新位置；`runtime-3` 报过同类的一处） | `crates/yunxi-core/src/runtime/mod.rs:1447-1467、:1833` |
| low | 重报 | runtime-a | 效果上限拒绝的 `Act` 仍然先扣掉一格工具预算 | `crates/yunxi-core/src/runtime/mod.rs:3635-3639、:3649-3671` |
| low | 重报 | runtime-a | 工具预算的预留用硬编码 `MAX_TOOL_ACTIONS_PER_TRACE`、预检用配置值 | `crates/yunxi-core/src/runtime/mod.rs:2946-2962、:2978` |
| low | 重报 | runtime-a | `a_plan_declared_expectation_is_registered_and_settled` 把实现改错也照样绿 | `crates/yunxi-core/src/runtime/mod.rs:5684-5712` |
| low | 新 | runtime-b | `a_repeatedly_failing_tool_is_withdrawn_without_touching_her_self_image` 走的是**没有生产调用者**的捷径 API | `测试 crates/yunxi-core/src/runtime/mod.rs:13598-13671 ；它用的 API :1390；它声称的那条生产路径 :1313-1370` |
| low | 重报 | runtime-b | `mind_timeout_fails_soft_to_v1_empty_snapshot` 的区分力全压在一个 25ms 墙钟断言上 | `crates/yunxi-core/src/runtime/mod.rs:13010-13021；假 provider :7125-7134` |
| low | 新 | state-memory | 情绪演化的参数在生产里被 `::default()` 绕过：`CognitiveParameters.affect` 只被 `validate` 读过 | `crates/yunxi-core/src/expression_drive.rs:413-417、:522-524 ；生产写死处 crates/yunxi-core/src/runtim…` |
| low | 新 | state-memory | 本片一整片 pub 面在生产里没有读者或没有强制力 | `—` |
| low | 新 | state-memory | `MINIMUM_DRIFT` 的"死区"语义在 core 自己的漂移函数里没有实现 | `crates/yunxi-core/src/state/affect.rs:166-175、:152-164` |
| low | 重报 | state-memory | `PlannerWorkingMemory` 的反序列化过宽：未知键静默丢弃、缺 `next_sequence` 会把最新一条排到最前并第一个被淘汰 | `crates/yunxi-core/src/state/working_memory.rs:266-287 ]）、:459-467` |
| low | 重报 | state-memory | `MemoryQuery` / `MemoryDraft` 的 `Serialize` 与手写 `Deserialize` 不对称：自己序列化的产物读不回来 | `crates/yunxi-core/src/memory/mod.rs:468-478 vs :626-631 ；:250-261 vs :648-657` |
| low | 重报 | state-memory | `EncodingTuning` 的两处注释仍与算式不符 | `crates/yunxi-core/src/memory/mod.rs:1034-1037、:1054-1055 ；算式 :1152-1166，默认权重 :1064-1075` |
| low | 重报 | state-memory | profile 正文写入上限 1000 字符、注入上限 200 字符，超出静默丢弃且无标记 | `crates/yunxi-core/src/memory/mod.rs:827-833 ，常量 :61）、:898-911 ，常量 :55）` |
| low | 新 | trace-prediction | `CalibrationLedger::weakest` 的输出在整仓没有任何读者：`PlannerInput.tool_reliability` 被写完就没有下文 | `crates/yunxi-core/src/calibration.rs:614-633、crates/yunxi-core/src/runtime/mod.rs:4011-4014` |
| low | 新 | trace-prediction | `ToolExpectationEvidence::magnitude` 被它唯一的消费者丢掉：文档说"世界模型要的校准强度就是它"，实际喂进去的是一段固定权重的文本 | `crates/yunxi-core/src/prediction.rs:400-409、plugins/model/src/yunxi/core_model.rs:6332-6352` |
| low | 新 | trace-prediction | `memory_trace.rs` 两处公开面在生产里零调用：`MemoryTraceStore::delete_scopes` 与 `source_traces` | `crates/yunxi-core/src/memory_trace.rs:1075-1084、:963-982 ；` |
| low | 新 | trace-prediction | `ConversationPhase` / `ConversationLifecycle::set_topic` / `current_topic()` 全仓零读者零调用 | `crates/yunxi-core/src/conversation.rs:16-23、:103-118` |
| low | 新 | trace-prediction | `ExpectationOutcome::Withdrawn` 在生产里不可达：唯一生产者被 `from_resolved` 当场丢弃 | `crates/yunxi-core/src/prediction.rs:65-66、:87-95` |
| low | 重报 | trace-prediction | `CalibrationLedger` 运行期淘汰是"首次插入序"（FIFO），而 `restore` 保留"最后更新的那些"、文档声称两者同一条 LRU 口径 | `crates/yunxi-core/src/calibration.rs:461-464、:466-480` |
| low | 重报 | trace-prediction | `ConfidenceRevision::of_step` 的 `prior_observations` 在 `calibration` 是"含本次"、在 `belief`/`self_model` 是"不含本次" | `crates/yunxi-core/src/confidence.rs:305-307、crates/yunxi-core/src/calibration.rs:553-558 与 :58…` |
| low | 新 | world-model | `update.rs` 的"提案 → 校验 → 合并"管道在生产上零生产者、零读者，而它不在未接线基线里 —— | `crates/yunxi-core/src/world_model/update.rs:18-46、update.rs:65-70` |
| low | 新 | world-model | `expectation.rs` 的模式词汇表 5/7 变体在生产路径上没有生产者；为它们写的两处"修复 + 用例"守的是够不着的分支 —— | `crates/yunxi-core/src/world_model/expectation.rs:22-42、expectation.rs:86-123` |
| low | 新 | world-model | `EnvironmentState::default()` 直接读系统时钟，`WorldModel::new()` 因此不是纯函数（违反契约 7） —— | `crates/yunxi-core/src/world_model/environment.rs:415-425` |
| low | 重报 | world-model | `TimePrecision`（及 `MAX_TIMELINE_ENTRIES`）仍不在 `world_model` 的 `pub use` 名单里 ⇒ crate 外无法构造 `TimeInterval`/`TimelineEntry`，整条 timeline 生产零生产者 —— | `crates/yunxi-core/src/world_model/mod.rs:165-168、temporal.rs:53` |
| low | 重报 | world-model | `WorldSnapshotLimits` 的 `observations` 不参与校验，而快照校验用的是**默认** limits ⇒ 自定义 limits 一旦把观察调大，整个 `snapshot_for` 必失败 —— | `crates/yunxi-core/src/world_model/snapshot.rs:64-101、snapshot.rs:881-889 ）` |
| low | 重报 | world-model | `WorldModelSnapshot::is_empty()` 仍漏 `recent_observations` —— | `crates/yunxi-core/src/world_model/snapshot.rs:1001-1010` |

## 附录 B：分片报告索引

| 分片 | 覆盖 | 原始报告 |
|---|---|---|
| runtime-a | `runtime/mod.rs` 1–8343 + `invariants.rs` | 11 条（1 high / 3 medium / 7 low） · [runtime-a.md](review-yunxi-core-2026-09-18/parts/runtime-a.md) |
| runtime-b | `runtime/mod.rs` 8300–16337（全在测试段）+ 擦除/不变式/预算复核 | 6 条（1 high / 3 medium / 2 low） · [runtime-b.md](review-yunxi-core-2026-09-18/parts/runtime-b.md) |
| executive | `executive/` 9 文件全文 | 14 条（1 high / 4 medium / 9 low） · [executive.md](review-yunxi-core-2026-09-18/parts/executive.md) |
| mind | `mind/` 19 文件全文 | 8 条（1 high / 1 medium / 6 low） · [mind.md](review-yunxi-core-2026-09-18/parts/mind.md) |
| world-model | `world_model/` 16 文件全文 | 10 条（1 high / 3 medium / 6 low） · [world-model.md](review-yunxi-core-2026-09-18/parts/world-model.md) |
| state-memory | `state/` 8 文件 + `memory/` 5 文件生产段 | 16 条（1 high / 8 medium / 7 low） · [state-memory.md](review-yunxi-core-2026-09-18/parts/state-memory.md) |
| perception-adapter | `perception/` 4 文件 + `adapter/` 4 文件全文 | 9 条（0 high / 6 medium / 3 low） · [perception-adapter.md](review-yunxi-core-2026-09-18/parts/perception-adapter.md) |
| act-motivation | `act/` 4 文件 + `motivation/` 3 文件全文 | 7 条（0 high / 1 medium / 6 low） · [act-motivation.md](review-yunxi-core-2026-09-18/parts/act-motivation.md) |
| model | `model/` 9 文件 + `intrinsic/` 11 文件全文 | 6 条（0 high / 3 medium / 3 low） · [model.md](review-yunxi-core-2026-09-18/parts/model.md) |
| expression-thought | `expression.rs` / `expression_drive.rs` / `thought.rs` / `impulse.rs` / `proactive.rs` | 11 条（1 high / 2 medium / 8 low） · [expression-thought.md](review-yunxi-core-2026-09-18/parts/expression-thought.md) |
| trace-prediction | `memory_trace.rs` / `prediction.rs` / `calibration.rs` / `confidence.rs` / `identity.rs` / `conversation.rs` | 11 条（0 high / 4 medium / 7 low） · [trace-prediction.md](review-yunxi-core-2026-09-18/parts/trace-prediction.md) |

---

## 9. 变更本文的规矩

- 行号一律以 `crates/yunxi-core/src` 当前 HEAD 为准；重报旧账必须回到 HEAD 复核，不许转抄。
- 修掉一条就在 §2 或附录 A 里标注（不要删原文），并在下一轮评审里验证"改回去会不会红"。
- 新发现的 critical/high 必须带 `[已复核]` 或 `[报告]` 标注，并说明是谁复核的。
