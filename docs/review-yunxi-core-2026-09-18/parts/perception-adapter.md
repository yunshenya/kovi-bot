# 分片：perception-adapter

**覆盖**（每个文件逐行读完；测试段也全部读过，用于核对判据有没有被钉住）

| 文件 | 读过的行段 | 说明 |
|---|---|---|
| `crates/yunxi-core/src/perception/mod.rs` | 1–17 | 全文 |
| `crates/yunxi-core/src/perception/event.rs` | 1–700 / 701–1450 / 1451–2200 / 2201–2884 | 全文逐行（生产段 1–1669，测试段 1670–2884） |
| `crates/yunxi-core/src/perception/attention.rs` | 1–492 | 全文逐行 |
| `crates/yunxi-core/src/perception/intent.rs` | 1–199 | 全文逐行 |
| `crates/yunxi-core/src/adapter/mod.rs` | 1–19 | 全文 |
| `crates/yunxi-core/src/adapter/channel.rs` | 1–382 | 全文逐行 |
| `crates/yunxi-core/src/adapter/driver.rs` | 1–720 / 721–1450 / 1451–1850 | 全文逐行（生产段 1–798，测试段 800–1850） |
| `crates/yunxi-core/src/adapter/ports.rs` | 1–560 / 561–1122 | 全文逐行（生产段 1–887，测试段 889–1122） |
| `crates/yunxi-core/src/lib.rs` | 116 / 139–146 / 257 附近（门面 `pub use`，只按需取证） | 抽查 |

**为走通因果链额外读的旁证**（不是本片，但每条后果都落到这些行）：
`plugins/model/src/yunxi/bridge.rs`（`1220` spawn、`3594–3628` 驱动装配、`3669–3980` 观察者实现、`4289–4346` 入站事件构造、`4762–4778` 附件归一）、
`plugins/model/src/yunxi/host_perception.rs`（`59–113` 宿主声明通道的唯一生产构造点）、
`plugins/model/src/yunxi/core_model.rs`（`5824/6040/6916` 附件消费者、`7107` 编码强度读者、`1796/8072` 贴纸标签归一）、`plugins/model/src/yunxi/delivery.rs`、`plugins/model/src/sticker_library.rs:620`、
`apps/yunxi-cli/src/lib.rs`（`852–1000` 第二宿主的驱动路径）、`apps/yunxi-cli/src/main.rs`、
`crates/yunxi-core/src/runtime/mod.rs`（`1860–1880`/`2090`/`2154–2172`/`2225–2260`/`2296–2335`/`3040–3116`/`3300–3339`/`5418–5428`）、
`crates/yunxi-core/src/memory/encoding.rs`、`crates/yunxi-core/src/motivation/open_loop.rs:125–181`、`crates/yunxi-core/src/state/tick.rs:107–175`、`crates/yunxi-core/src/memory/mod.rs:535–553/825–846`、`crates/yunxi-core/src/executive/plan.rs:676–706`。
未修改任何文件（唯一写入是本报告）。

**基线**：536ee99349241e82de7a445534c7710df07f92b3。本片所有行号取自该 HEAD 的工作区文件。
说明：本片开工时工作区干净；收尾复核时 `git status --porcelain` 多出 `M docs/yunxi-core-architecture-current.{png,svg}` 与 `M scripts/gen-core-architecture-svg.py`——**不是本片改的**（本片只写了这一个报告文件，`crates/` 一个字节未动，也未做任何 git 操作），按仓库规则 §6 不提交、不清理。

---

## 1. findings

### [medium] `run()` 在常驻生产循环里跑满 1,000,000 个回合后**静默返回**，宿主不检查返回值 —— 认知核心从此不再消费事件（新发现）

- **位置**：`crates/yunxi-core/src/adapter/driver.rs:39-40`、`:431-435`、`:437-441`、`:457`；生产调用点 `plugins/model/src/yunxi/bridge.rs:3623`；spawn 点 `plugins/model/src/yunxi/bridge.rs:1220`
- **原文**：
  ```rust
  /// Upper bound for one `run` call without an explicit `max_turns` limit.
  const MAX_TURNS_WITHOUT_LIMIT: usize = 1_000_000;          // driver.rs:39-40
  ```
  ```rust
  let limit = match max_turns {                              // driver.rs:431-435
      Some(0) => return 0,
      Some(limit) => limit,
      None => MAX_TURNS_WITHOUT_LIMIT,
  };
  let mut driven = 0;
  while driven < limit {                                     // driver.rs:437
  ```
- **因果链**（逐行走完）：
  1. QQ 宿主开机时 `kovi::tokio::spawn(run_runtime(...))`（`bridge.rs:1220`）——**JoinHandle 被丢弃**，没有人 await、没有人看返回值；
  2. `run_runtime` → `drive_core` → 装了 arbiter+port 的分支调 `yunxi_core::run(runtime, arbiter, port, &mut observer).await`（`bridge.rs:3623`，返回值 `usize` 被丢弃，函数体 `bridge.rs:3594-3603` 也不接）；
  3. `run` = `drive(..., None)`（`driver.rs:368`）→ `limit = 1_000_000`；
  4. 累计 `driven == limit` 后 `while driven < limit` 为假 → 直接 `return driven`（`driver.rs:457`）。计数只数回合，**节拍不计数**（`driver.rs:452-454`：`Step::Ticked(_) => observer.on_tick(&reports).await` 里没有 `driven += 1`）；
  5. 该 spawn 的 future 结束 ⇒ `runtime` 随 `run_runtime` 的按值形参析构 ⇒ 之后所有提交只能失败，宿主侧的可见表现是 ingress 那一族的日志 `"Yunxi Core ingress closed ... action=drop"`（`bridge.rs:1574/1584/1851`）。
- **为什么算问题**：契约 1 的"持续认知"终止了，而终止原因既不在日志里、也不在宿主的控制流里；`run` 的文档（`driver.rs:352-361`）只说 "returns when every producer has dropped their handle"，把这个 1e6 的终止条件说成不存在。按 §3 判据属"静默停机"。可达性：每个入站事件/工具跟进算一个回合，一条常年在线、每天数千条消息的部署在数月量级上会走到。
- **建议**：到顶时不要静默——`drive` 返回前记一条 error（或给 `CognitiveTurnObserver` 加一个 `on_loop_end` 钩子），并让 `drive_core` 检查 `run` 的返回值后重启循环。
- **确定性**：`已复核`（上限常量、limit 选择、循环条件、Ticked 分支不计数、生产调用点与 spawn 点、宿主侧丢弃返回值，六处原文都读到）。

---

### [medium] `drain` 是第二宿主（CLI）唯一的驱动方式，而它不会为到点的节拍唤醒 —— 四拍认知维护在该宿主里实际不运行（新发现）

- **位置**：`crates/yunxi-core/src/adapter/driver.rs:393-421`（循环条件 `:400`）、`:387-392`（文档）、`crates/yunxi-core/src/adapter/channel.rs:98-122`（`:115` 调用）、`apps/yunxi-cli/src/lib.rs:968-973`（`:972` 调用）
- **原文**：
  ```rust
  let mut driven = 0;
  while runtime.has_pending_event() {          // driver.rs:400
      observer.before_turn().await;
      let Some(step) = step(runtime, arbiter, port, observer).await else {
          return driven;
      };
  ```
- **因果链**：
  1. CLI 宿主每一次驱动都走 `CoreHost::process_event_observed`（`channel.rs:109-122`）→ `driver::drain`（`channel.rs:115`）；
  2. `drain` 的循环条件是"队列里还有事件"，队列一空就返回（`driver.rs:400-404`）——**不会**像 `drive` 那样在没有事件时用 `wait_for_work` 等下一拍（`driver.rs:437-441` 与 `:489-493`）；`wait_for_work` 里那条"到点就先跑一拍"（`runtime/mod.rs:3100-3107`）只有在**恰好有事件在排队**时才会被 `drain` 摸到一次；
  3. 全仓 grep：`run_due_ticks` / `next_tick_at` / `TickReport` 在 `apps/` **零命中**，`on_tick` 的实现只有 QQ 宿主一处（`bridge.rs:3702`）、CLI 用默认空实现；
  4. 于是 `TickKind::{Fast,Normal,Reflection,Maintenance}`（`state/tick.rs:109-175` 的 `TickTuning`）在 CLI 宿主里不运行：`tick_fast` 的情绪落账、`tick_reflection` 的复盘与**校准落库**、`tick_maintenance` 的衰减/清理都不会发生。
- **为什么算问题**：`channel.rs:98-106` 把 `process_event_observed` 写成"需要回合报告的宿主应该调它"，而它落到 `drain`，`drain` 自己的文档（`driver.rs:387-392`）写着 "It is not the production loop"。两个文档互相矛盾，且本仓该 API 唯一的非测试调用者就是 CLI 宿主——这正是简报 §3 的"机制存在、文档齐、没有生产读者"。第二宿主是"平台无关"这条契约的活证据，它跑不跑节拍不是无关紧要的细节。
- **建议**：给 `CoreHost` 一个常驻驱动入口（内部用 `run_bounded` + 自己的 deadline），或让 `process_event_observed` 至少把到点的节拍跑掉（`run_due_ticks`）；若决定 CLI 就是"不跑节拍"的调试宿主，把这句话写进 `channel.rs` 的文档。
- **确定性**：`已复核`（drain 的循环条件、`drive` 的对比路径、`wait_for_work` 的先后顺序、CLI 的两处调用与 `apps/` 全量 grep 结果都读到）。

---

### [low] 三个驱动变体在生产里零调用者：`run_bounded` / `run_observed_bounded` / `drain_observed`（新发现）

- **位置**：`crates/yunxi-core/src/adapter/driver.rs:377`（`run_bounded`）、`:548`（`drain_observed`）、`:556`（`run_observed_bounded`）；导出 `crates/yunxi-core/src/lib.rs:140-142`
- **原文**：
  ```rust
  /// [`run_observed`] with a bound on how many turns one call may consume.
  pub async fn run_observed_bounded(          // driver.rs:555-556
      runtime: &mut CognitiveRuntime,
      observer: &mut dyn CognitiveTurnObserver,
      max_turns: Option<usize>,
  ) -> usize {
  ```
- **因果链 / 证据**：全仓 grep（`crates/`、`plugins/`、`apps/`）逐个变体：
  `run_bounded` 只出现在 driver.rs 自己的测试（`:1186`、`:1234`）；`drain_observed` 只有一处测试（`:1734`）；`run_observed_bounded` **连测试都没有**——除定义外全仓仅 `lib.rs:142` 的 `pub use`；`run_observed` 只有 `bridge.rs:3628` 一处生产调用，`run` 只有 `bridge.rs:3623` 一处，`drain` 只有 `channel.rs:115` 一处。
  后果有两层：(a) `run_observed_bounded` 是纯死面（因为 `pub` 所以 `dead_code` 也不会响）；(b) `run_bounded` 是唯一"跑满 N 个回合就把控制权交还宿主"的入口，没有宿主用它，于是上一条 finding 里那个 1e6 的静默上限成了唯一的终止条件。
- **为什么算问题**：简报 §3 的高产形态（声明了机制、没有生产者），且它是**能救上一条 finding 的那个机制**。
- **建议**：要么删掉零调用者的变体，要么让宿主的常驻循环用 `run_bounded` 并处理返回值；二选一都要写进文档。
- **确定性**：`已复核`（六个变体逐个 grep，命中行已列全）。

---

### [medium] `stands_alone` 形态可以没有 `history_label`：`is_empty()==false`（算说了话）与 `history_text()==""`（历史与账本里空白）同时成立（重报，已验证）

- **位置**：`crates/yunxi-core/src/perception/event.rs:384-408`（`HostForm::validate` 缺这条蕴含）、`:496-514`（`history_text`）、`:540-542`（`is_empty`）
- **原文**：
  ```rust
  let Some(label) = self.form.as_ref().and_then(HostForm::history_label) else {
      return text.to_owned();                              // event.rs:498-500
  };
  ```
  ```rust
  pub fn is_empty(&self) -> bool {                         // event.rs:540-542
      self.text.trim().is_empty() && self.attachments.is_empty() && !self.form_stands_alone()
  }
  ```
- **因果链**：宿主声明 `HostForm::new("x.reaction").with_stands_alone(true)`（合法：`validate` 只查 `history_includes_detail ⇒ detail`，`event.rs:401-405`）→ `MessageContent::text("")` → `is_empty()==false` ⇒ 动作层放行、真的投递出去；同一份内容 `history_text()` 因为 `history_label == None` 返回空串 ⇒ `state/working.rs:145` 一族把空串 `.filter(|v| !v.is_empty())` 丢掉、`driver.rs:201-205` 的 `collect_delivered` 也丢掉 ⇒ `driver.rs:695` 的 `let delivered = !delivered_replies.is_empty();` 把**一次成功送达**记成 `delivered: false`。
- **为什么算问题**：契约 2 要求"是否表达"与"表达了什么"由同一处判定；这里同一份内容在两个判据下结论相反。本仓两个宿主今天都不构造这种声明（QQ 宿主的 `sticker_form` 声明了 `history_label`，`plugins/model/src/yunxi/host_mediums.rs:82-88`；CLI 不声明形态），命中的是"第二个宿主只加一条声明"这个扩展点。
- **建议**：`HostForm::validate` 补 `stands_alone ⇒ history_label.is_some()`，或在 `MessageContent::validate`（`event.rs:544-574`）里要求非空内容必须能渲染出非空历史文本。
- **确定性**：`已复核`（声明合法性、两个判据、下游两个丢弃点与 `delivered` 的计算全部读到）。

---

### [medium] `AttentionResult::salience` 的文档说它"只服务排序与诊断"，实际已经是记忆编码的注意权重（重报，已验证）

- **位置**：`crates/yunxi-core/src/perception/attention.rs:150-161`（文档 + `host_attention_salience`）；唯一读者 `crates/yunxi-core/src/memory/encoding.rs:36-37`；抬档点 `crates/yunxi-core/src/motivation/open_loop.rs:176-180`（`ESCALATED_ATTENTION_SALIENCE = 70`，`:128`）
- **原文**：
  ```rust
  /// 分值只服务排序与诊断，档位本身才决定要不要花一轮（`should_invoke_planner`）。
  /// 它按档位取固定值，不额外读 `EventPriority`：声明了哪一档就是哪一档。
  const fn host_attention_salience(attention: AttentionDisposition) -> u8 {   // attention.rs:150-154
  ```
  ```rust
  EncodingEvidence {
      attention: f32::from(attention.salience) / 100.0,    // memory/encoding.rs:37
  ```
- **因果链**：`AttentionSystem::evaluate` 产出 `salience`（20/30/55/70/100…）→ `runtime/mod.rs:2090` 的 `encoding_evidence(...)` 把它除以 100 当作编码证据的 attention 维 → `executive/plan.rs:385-387` 的 `with_encoding`（`admits()` 才带上）→ 宿主按它决定记不记、记多重（`plugins/model/src/yunxi/core_model.rs:7107`、`plugins/model/src/yunxi/memory_writeback.rs:612`）。同时 `escalate_attention` 把一条本来 `ObserveOnly`（salience 20）的旁听消息抬成 `Attend` 且 `salience = base.salience.max(70)`——一个纯排序侧的抬档把编码注意从 0.2 改成 0.7。
- **为什么算问题**：文档与读者不一致 ⇒ 任何一次"按档位统一 salience 数值"的改写都会静默改变记忆编码权重，而改的人以为只动了诊断面。属文档漂移 + 行为值被藏起来。
- **建议**：二选一——(a) 承认它是行为值：把注释改成"它是编码证据的 attention 维"，并把各分支的数值收敛到一处（现在 `host_attention_salience` 与各分支手写值并存）；(b) 让 salience 真的只做诊断，另给记忆编码一个显式的注意档字段。
- **确定性**：`已复核`（写入方、唯一读者、四跳链路与抬档常量都读到；数值饱和面未发现累加）。

---

### [medium] 八个 Store trait 的 `*Error` 变体在生产里没有被区分：core 侧零匹配、宿主侧只生产两种，失败的写入还被 `let _ =` 吞掉（重报 + 新证据）

- **位置**：定义 `crates/yunxi-core/src/adapter/ports.rs:50-59`（Affect）、`:69-78`（Relation）、`:118-135`（Goal）、`:169-181`（Calibration）、`:361-375`（Identity）、`:414-425`（ConversationMember）、`:487-507`（OpenLoop）、`:577-588`（Memory）；吞掉点 `crates/yunxi-core/src/runtime/mod.rs:1869`、`:1875`、`:2171`、`:2240-2241`、`:2250-2258`
- **原文**：
  ```rust
  let next = self.cognitive.affect();
  let _ = services.affect.set(person_id, next).await;                  // runtime/mod.rs:1868-1869
  let next_relation = self.cognitive.relation();
  if next_relation != relationship
      && let Some(relation) = next_relation
  {
      let _ = services.relations.set(relation).await;                  // runtime/mod.rs:1875
  }
  ```
- **因果链**（两半，都走完）：
  1. **变体是装饰**：宿主（`plugins/model`）构造的只有 `MemoryStoreError::storage(..)` / `MemoryStoreError::InvalidRequest{..}`（`memory_store.rs` 多处）与 `IdentityStoreError::ConversationKindMismatch`（`identity_store.rs`）。`RelationStoreError::InvalidState`、`AffectStoreError::InvalidState`、`GoalStoreError::{NotFound,CapacityExceeded,Conflict}`、`OpenLoopStoreError::{NotFound,CapacityExceeded,Conflict,InvalidTransition}`、`MemoryStoreError::UnsupportedScope`、`ConversationMemberStoreError::InvalidRequest` 在 `crates/`+`plugins/`+`apps/` 全仓**没有任何构造点**（只有 `ports.rs` 的 `Unavailable*` 兜底）。core 侧对这 8 个错误类型的**匹配是 0 处**：`runtime/mod.rs` 里所有 `*StoreError::` 出现都在 `#[cfg(test)] mod tests`（该文件 `:5428`）之后，生产段唯一一处构造是 `memory/mod.rs:875` 把域校验错误折成 `InvalidRequest`。
  2. **真出错时被吞**：生产写侧一律 `let _ =`（`runtime/mod.rs:1869` affect、`:1875` relation、`:2171` open_loops.create、`:2240/:2257` memory_traces.upsert、`:2250` reinforce），读侧一律 `.ok()?` / `if let Ok(..)`（`:1770`、`:1848`、`:4037`、`:4074`）。关系/情绪写回失败时，这一轮的状态迁移账（`:1867` 的 `note_state_transition` 通道）里也不会出现"写失败"，宿主后来读到的是旧值。
- **为什么算问题**：简报 §3 的高产形态 + 静默丢数据。8 个错误类型共 20 个变体，实际有生产者的只有 3 个；"没接端口 / 存储坏了 / 查不到 / 容量满 / 状态非法 / 冲突"这六种语义在运行时全不可分辨。
- **建议**：把 8 个 `*Error` 收敛成最小集（`Unavailable` / `InvalidRequest` / `Storage` / `NotFound`），删掉没有生产者的变体；写侧不要丢返回值——`if let Err(e) = .. { self.note_state_transition(format!("store write failed: {e}")) }` 就有现成通道。
- **确定性**：`已复核`（8 个错误类型的定义与全部构造/匹配点逐个 grep；生产段与测试段的分界按 `runtime/mod.rs:5428` 的 `#[cfg(test)] mod tests` 核对；五处 `let _ =` 的上下文都读了）。

---

### [medium] `MemoryStore::reinforce` 不收 `now`：core 唯一一个"由端口自己读系统时钟"的状态变更（重报，已验证）

- **位置**：`crates/yunxi-core/src/adapter/ports.rs:571-574`（签名与默认实现）、文档 `:535-570`；调用点 `crates/yunxi-core/src/runtime/mod.rs:2250-2256`；宿主实现 `plugins/model/src/yunxi/memory_store.rs:438`
- **原文**：
  ```rust
  fn reinforce(&self, scope: MemoryScope, id: MemoryId, gain: u8) -> MemoryStoreFuture<'_, bool> {   // ports.rs:571
      let _ = (scope, id, gain);
      Box::pin(async { Ok(false) })
  }
  ```
- **因果链**：`absorb_memory_trace` 在 core 的 `now` 时间轴上判定"同一件事又发生了一次"（`runtime/mod.rs:2226` 用 `occurred_at: now`，`:2230` 把同一个 `now` 交给 `absorb`），交出去时却把时间丢了；宿主只能自己造 `now = Utc::now()`（`memory_store.rs:438`）去算 `decayed_strength(importance, now - strength_updated_at)`。于是同一次强化在不同驱动时间下得到不同强度、`strength_updated_at` 与同一轮里写的 `MemoryTrace.last_seen` 不同源。今天两个宿主同进程同钟，业务值正确；违反的是契约 7（时间由调用方传入）。
- **为什么算问题**：端口签名把"现在"从契约里漏掉了，这是确定性与可回放性的根因（`ports.rs:876` 的 `Clock` 文档正是为确定性测试而写，而它零消费，见复核表）。
- **建议**：`reinforce(&self, scope, id, gain, now: DateTime<Utc>)`，与 `OpenLoopStore::{claim_due,defer,resolve,cancel,recover_stale_triggered}`（`ports.rs:452-472`）一致。
- **确定性**：`已复核`（签名、文档算式、调用点手上的 `now`、宿主自造时钟四处原文）。

---

### [low] `HostDeclaredEvent.kind` 只查长度与 NUL，不查字符集与控制字符，而另外两处"宿主声明的名字"的注释都写着"与它同规矩"（重报，已验证）

- **位置**：`crates/yunxi-core/src/perception/event.rs:1061-1081`（validate）、`:19-20`（形态名注释）、`crates/yunxi-core/src/act/action.rs:311-312`（媒介名注释）
- **原文**：
  ```rust
  if self.kind.trim().is_empty() || self.kind.contains('\0') {        // event.rs:1077
      return Err(EventValidationError::InvalidHostEventKind);
  }
  ```
- **因果链**：`HostDeclaredEvent::new("build\nfailed", AttentionDisposition::Attend, "x")` 通过校验 → `kind` 进期望匹配键（`world_model/expectation.rs:91` 的精确串比较）、进序列化载荷与日志、并被宿主当查表键用（`host_perception.rs:119-134` 的 `task_prompt(declaration.kind())`；进有界工作状态的是 `summary`，`state/working.rs:145`）。带换行/控制字符的 kind 会原样进入日志行与落盘载荷，而且永远不会与 `ExpectHostEvent` 写出的 kind 相等。影响有限（kind 由宿主声明，本仓两个宿主都写常量：`host_perception.rs:21`），所以是 low。
- **建议**：`HostDeclaredEvent::validate` 复用 `validate_host_form_field`（`event.rs:414-437`）那套判据，或把三处收敛成一个 `validate_declared_name`。
- **确定性**：`已复核`（三处校验器与两处"同规矩"注释的原文逐个读过）。

---

### [low] `Attachment.media_type` / `Attachment.file_name` 仍然既没有生产者也没有消费者（重报，已验证）

- **位置**：`crates/yunxi-core/src/perception/event.rs:166-171`（字段）、`:188-204`（两个 `with_*`）、`:233-246`（两条校验分支）、`:256-270`（`Deserialize` 的 `Wire`）
- **原文**：
  ```rust
  pub struct Attachment {                     // event.rs:166-171
      kind: AttachmentKind,
      reference: String,
      media_type: Option<String>,
      file_name: Option<String>,
  }
  ```
- **因果链 / 证据**：全仓 `with_media_type` / `with_file_name` / `media_type()` / `file_name()` 的调用点只有 `event.rs:2655-2660`、`:2746-2763` 两处**测试**；唯一的宿主构造器 `plugins/model/src/yunxi/bridge.rs:4762-4778` 只填 `kind` + `reference`（`:4778` 是 `Attachment::new(kind, reference).ok()`），消费侧 `core_model.rs:5824-5827`、`:6040-6043`、`:6916-6919` 只读 `kind()`。两个字段还让 `Attachment` 的反序列化接受一份"本仓任何宿主都不会写"的载荷。
- **为什么算问题**：死载荷 + 死校验分支（API 面积负担，不是错误结论）；按本仓判据（Core 生产代码从不构造它 ⇒ 该归宿主声明）。
- **建议**：删掉两个字段与两条 `MAX_ATTACHMENT_MEDIA_TYPE_BYTES/FILE_NAME_BYTES` 校验，或补上明确的消费者与用途。
- **确定性**：`已复核`（两轮 grep：定义/构造/读取三个方向，生产命中 0）。

---

## 2. 旧 finding 复核表

| 旧 finding（一句话） | 来源文件 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| `stands_alone` 无 `history_label` ⇒ "算说了话"与"历史空白"同时成立 | `review-yunxi-core-2026-09-17/parts/event-action.md` §1.1（medium） | **仍在**（本轮重报） | `event.rs:384-408` / `:496-514` / `:540-542` |
| `HostMedium` 的反序列化比构造器宽松（名字判据只在 `new`） | 同上 §1.2（low） | 未复核（`act/action.rs` 不在本片） | — |
| `*_BYTES` 恒为 `*_CHARS` 的 4 倍 ⇒ 字节判据永不先触发 | 同上 §1.3（low） | **仍在** | `event.rs:10,17`（32 KiB vs 8192 字符）、`:27-30`（16 KiB/4096、4 KiB/1024）；对照组 `:23-24` 是 2 倍（中文时字节先触发） |
| 三个"宿主声明的名字"三套拼写，注释却写"同规矩" | 同上 §1.4（low） | **仍在**（本轮重报 kind 那一半） | 弱：`event.rs:1061-1081`；强：`event.rs:414-437`；媒介：`act/action.rs:326-360` |
| `Attachment.media_type/file_name` 无生产者无消费者 | 同上 §1.5（low） | **仍在**（本轮重报） | `event.rs:166-171`/`:188-204`/`:233-246`/`:256-270` |
| `event.rs` 测试模块开头的孤儿文档注释 | 同上 §1.6（low） | **仍在** | `event.rs:1672-1680`（那段 `history_text_keeps_how_it_was_said` 的说明仍挂在 `fn voice_form()` 上） |
| `AttentionResult::salience` 文档说"只服务排序与诊断"，实际是编码权重 | `parts/cognition.md` §1（medium）+ 汇总 §219 | **仍在**（本轮重报） | `attention.rs:150-161` + `memory/encoding.rs:36-37` + `open_loop.rs:176-180` |
| `MemoryStore::reinforce` 不收 `now` | `parts/identity-ports.md` §1.1（medium）+ 汇总 §220 | **仍在**（本轮重报） | `ports.rs:571-574` + `runtime/mod.rs:2250-2256` + 宿主 `memory_store.rs:438` |
| `Clock` / `SystemClock` 全仓零消费 | 同上 §1.3（low）+ 汇总 §222 | **仍在** | `ports.rs:876-887`；全仓 `\bClock\b` 仅 3 处命中：`ports.rs:876`、`:883`、`lib.rs:146` |
| 端口"不可用"有四种表达，宿主无法区分"没接"与"坏了" | 同上 §1.4（low） | **仍在**（并入本片 §1 第 6 条） | 显式变体 `ports.rs:125-126`/`:421-422`；假 source `:599-607`+`:652-672`；静默成功 `:200-208`；文档与行为不符 `:609-614` vs `:626-631` |
| `MemoryTraceStoreFuture` 未导出、`with_memory` 缺 `#[must_use]` | 同上 §1.5（low） | **仍在** | `ports.rs:517`（别名）、`:294`（无属性）；`lib.rs:146` 的 `pub use ports::{…}` 里没有它 |
| `reinforce` 默认 `Ok(false)` 静默、调用点丢返回值 | 同上 §1.6（low） | **仍在**（并入本片 §1 第 6 条） | `ports.rs:568-574` + `runtime/mod.rs:2250-2256` |
| `MAX_TOOL_NAME_*` 同名两值、crate 根被显式导出遮蔽 | 同上 §1.2（medium） | **仍在**（归 `act`/`world_model` 分片，本片只记状态） | `lib.rs:116`；`act/action.rs:22-23`（256/128）；`world_model/environment.rs:13-14`（128/64） |
| `Attachment.reference` 上限与宿主截断不同源、失败被静默吞 | `event-action.md` §4.1（未决线索） | **仍在，仍未定性** | `event.rs:23`（4 KiB）+ `bridge.rs:4778`（`.ok()` 丢弃） |
| 模型侧 `ExpectHostEvent{kind}` 无界 | `event-action.md` §4.2（未决线索） | 未复核（planner 分片） | — |
| P1 §3 公共文档把字段理由写成"与旧宿主向后兼容" | `event-action.md` §2 行 | **仍在（措辞未变）** | `MessageSentEvent.content` 的文档 `event.rs:813-817` |

---

## 3. 已修复确认

（旧账里与我这片相关、已在当前 HEAD 修掉的；本轮只做状态确认，不算战果）

1. **`MessageContent` 的 `voice`/`sing`/`sticker` 三个 QQ 媒介字段已不存在**：现在是通用 `HostForm{name,detail,speech_compatible,stands_alone,history_label,history_includes_detail}`（`event.rs:288-309`、`:414-437`），core 生产代码零具体形态名——本片复核：`crates/yunxi-core/src` 里 `sticker_label`/`is_sing()`/`MAX_STICKER_LABEL_CHARS` 只剩 `event.rs:1845` 一句历史注释，其余命中全在 `event.rs` 的测试夹具（`:1680-1698`）。
2. **`CallRequiresSpeech` 与硬编码贴纸标签规则已消失**：全仓 0 处 `CallRequiresSpeech`；`MAX_STICKER_LABEL_CHARS` 0 处；形态判据统一到 `validate_host_form_field`（`event.rs:414-437`）。
3. **`SpeakMedium::HostDeclared` 与 `HostForm` 两条轴各自只按宿主声明的属性判**：`HostDeclared` 的档位单点映射在 `attention.rs:154-161`，与 `executive/plan.rs:686-695` 的"必办才回"一致。

---

## 4. 已确认不是问题（有价值的否定结论）

1. **宿主声明通道不能把"注意力档"从外部抬到 `MustHandle`**（本片重点核查项）。全仓 `HostDeclaredEvent::new` 的生产命中只有 `plugins/model/src/yunxi/host_perception.rs:101-112` 一处：`kind` 是编译期常量 `"qq.call.ended"`（`:21`），`attention` 由 `call_ended_attention(initiated_by_self, outcome)`（`:59-68`）从**宿主内部状态**折出（只有"她自己拨出且未接通"才是 `MustHandle`），`summary` 是固定散文 + 三个枚举取值 + 一个 `u64` 十进制（`:73-87`，注释明写"不写联系人、不写消息正文"）。外部消息不参与这条构造，也没有任何宿主把入站文本塞进 `kind`/`summary`。所以"声明成 `MustHandle` 就升档"是宿主自己的判断，不是注入面。
2. **`EventPriority::Critical` 在生产里没有生产者**：`attention.rs:61-63` 的"Critical 优先于一切（包括宿主声明的 `Ignore`）"这条短路只被测试走到——全仓 `EventPriority::Critical` 的构造点只有 `bridge.rs:6756`，位于 `#[cfg(test)]` 内；宿主真实的入站分档只有 `High`/`Normal`（`bridge.rs:4307-4318`）。这条分支目前是防御性的，不是活路径（是否保留属口径问题，见 §5）。
3. **`AttentionReason` 在生产里没有行为读者**：全仓对它的命中只有构造（`state/cognitive.rs:1098`、`expression.rs:793/837/954`、`thought.rs:683/968/1013`、`motivation/open_loop.rs:178/1554/1622/1658`），`reason` 字段的消费点是把整个 `AttentionResult` 交给 `Debug` 打进日志（`bridge.rs:3742-3751`、`:3963-3980`）。因此"`Direct` 优先于 `StopRequested`"（`attention.rs:66-76`：私聊里说"别回了"报的是 `DirectConversation` 而不是 `StopRequested`）**只影响日志措辞，不影响行为**（两者都是 `MustHandle`），不构成 finding。
4. **`continuation_to_agent` 不是无生产者的字段**（我最初怀疑 attention 忽略它会让"接续"消息进不了规划）：宿主把它折进了优先级——`bridge.rs:4307-4318` 只要 `continuation_to_agent` 为真就发 `EventPriority::High`，于是 `attention.rs:77-82` 给 `Attend`、`should_invoke_planner()` 为真，规划一定会跑；`expression_drive.rs:106/946` 与 `executive/plan.rs:652` 的接续档语义因此可达。生产构造点在 `bridge.rs:2473`（`continuation_to_agent: true`）。
5. **`HostForm.detail` 允许 `/` 与 `..`，但不会变成文件路径**：core 只要求非空、单行、≤64 字符、无控制字符（`event.rs:414-437`），字符集不限制；宿主侧的消费点是 `normalize_core_sticker_label`（`core_model.rs:1796`）与 `sticker_library::resolve_label`（`sticker_library.rs:620`），按**已知标签**匹配后才取素材，模型输出的原文不参与路径拼接。路径分隔符在这里不构成穿越面。
6. **reaction 边界内的字节截断不会劈开字符**：本片四个 perception 文件与四个 adapter 文件里没有任何字节切片/`truncate`（`grep -n "\.truncate(\|\[\.\." ` 在这些文件 0 命中；校验一律 fail-closed 拒绝而不是截断）。宿主侧的截断点都做了 `is_char_boundary` 回退（`memory/mod.rs:546-553`、`:835-846`），不会切出半个 UTF-8 字符。
7. **`attention.rs` 的档位分支逐个显式写、不留 `_` 兜底**（`:133-137` 的注释 + `:138-146` 的全枚举）确实做到了"新增事件种类时编译器拦住"：`WorldEventKind` 的 19 个变体在 `evaluate` 里全部分类，`cargo clippy -D warnings` 基线干净，所以这不是遗漏而是机制。
8. **`intent.rs` 的两条通道分工自洽**：`apply_interaction_cues`（`:111-141`）确实只改 `affect`，`relation` 只做"同一人 + 有效"过滤后原样返回（`:118-120`），并且注释与 `state/cognitive.rs:1252` 的说明一致；`InteractionCues` 有双闸校验（`intent.rs:44-72` 的有限性/区间 + `event.rs:880-901` 对定点值的复核）。

---

## 5. 未决线索（不升级为 finding）

1. **钩子 panic 没有隔离，但缺"哪个输入能让它 panic"这一环。** 全仓 0 处 `catch_unwind`；`record()` 先 `runtime.take_turn_transitions()`（`driver.rs:643`/`:657`）再 `await` `observer.on_turn(...)`，钩子若 panic，本轮报告与那批状态迁移一起丢、`on_turn_end()`（`:448-449`）不会执行；常驻循环由 `kovi::tokio::spawn(run_runtime(...))`（`bridge.rs:1220`）启动且 JoinHandle 被丢弃 ⇒ 一次 panic 会让整条认知循环静默结束（tokio 只在 stderr 打一行 task panicked）。我在 `KoviCoreObserver` 的实现体（`bridge.rs:3669-3960`）里 grep `unwrap()/expect(/panic!` **0 命中**，也找不到确定的 panic 输入，所以不升级。要定性需要一份真实的 panic 样本或宿主侧某个 `expect` 的分析。
2. **`MessageReceivedEvent.stop_requested` 无生产者**（`event.rs:787-799` 自己写明了：宿主侧四处构造点硬编码 `false`，`bridge.rs:2382/2421/2476`）。这份缺口在代码里已经如实记录并且明确要求"不要因为恒为 false 就删字段"，我不重开；本片只补一条证据：`bridge.rs:4341` 转发的是那个恒 false 的宿主字段。
3. **`Attachment.reference` 的 4 KiB 上限与宿主 32 KiB 截断不同源、失败被 `.ok()` 静默丢弃**（`event.rs:23` + `bridge.rs:4778`）：复核仍在，但没有"哪个 OneBot 字段会超过 4 KiB"的真实样本，仍不升级（与昨天同结论）。
4. **`EventPriority::Critical` 这条分支要不要留**（见 §4.2）：生产无生产者，但它是公开枚举值的合法语义。删或留属口径决策，不判缺陷。
5. **`run_bounded` / `run_observed_bounded` / `drain_observed` 的空位**（见 §1 第 3 条）：是"删掉"还是"补调用点"取决于宿主循环要不要按回合数让出控制权——这正是 §1 第 1 条那个 1e6 静默上限暴露出来的设计空位，建议与架构口径一起定。
