# 分片：trace-prediction

**覆盖**（本片六个文件全部逐行读完，含各自 `#[cfg(test)]` 区）：

| 文件 | 行数 | 读法 |
|---|---|---|
| `crates/yunxi-core/src/memory_trace.rs` | 2109 | 1–2109 逐行 |
| `crates/yunxi-core/src/prediction.rs` | 1394 | 1–1394 逐行 |
| `crates/yunxi-core/src/calibration.rs` | 1158 | 1–1158 逐行 |
| `crates/yunxi-core/src/confidence.rs` | 806 | 1–806 逐行 |
| `crates/yunxi-core/src/identity.rs` | 787 | 1–787 逐行 |
| `crates/yunxi-core/src/conversation.rs` | 630 | 1–630 逐行 |

为把因果链走通另读的仓内代码（只读，不改）：`crates/yunxi-core/src/memory/decay.rs`（1–67，衰减/强化算式已从这里迁出，1–67 逐行）、
`memory/mod.rs:33/39/46/1237-1251`（`MemoryDraft` 上限与 `apply_admitted`）、`executive/plan.rs:149-154/329/420-421`、
`runtime/mod.rs:716/801-990/1047-1117/1211/1245-1250/1313-1423/1603-1610/1731/1930/2050/2183-2261/3516-3530/4007-4015`、
`act/action.rs:22-23/686/1045-1068`、`state/transition.rs:99-107`、`mind/belief.rs:243-255`、`mind/self_model.rs:380-415`、
`adapter/ports.rs:570/639`、`scripts/ci-check-wired.sh:41-74`、`scripts/wired-baseline.txt`；
宿主机侧：`plugins/model/src/yunxi/{bridge.rs,autonomous.rs,identity_store.rs,memory_trace_store.rs,mind_runtime.rs,core_model.rs,calibration_store.rs,world_model.rs}`、
`plugins/model/src/model/tool_access.rs:1405-1425/1916-1935`、`apps/yunxi-cli/src/{lib.rs,main.rs}`。
全仓 grep 过的名字：`AutonomyPolicy`、`ConversationPhase`、`.phase()`、`set_topic`、`.set_topic(`、`current_topic()`、`is_in_flight()`、
`tool_reliability`、`ConfidenceRecord`、`weakest`、`self_assessment`、`delete_scopes`、`source_traces`、`promoted()`、
`ExpectationOutcome`、`Withdrawn`、`is_a_miss`、`calibrates()`、`ObservedReality`、`outcome_label`、`PredictionCorrelation`、
`tool_expectation_evidence`、`MAX_REINFORCEMENT_GAIN`、`reinforcement_gain`、`decayed_strength`、`reinforced_strength`、
`MAX_TOOL_NAME_CHARS`、`owner_parts`、`Owner::from_parts`。

**基线**：536ee99349241e82de7a445534c7710df07f92b3（未修改 `crates/` 下任何文件，未做任何 git 操作）

---

## 1. findings

### [medium] 标定作用域键上限 64 与"工具名合法到 128"不一致，而 `observe` 的 `Err` 在四处生产调用点被 `let _ =` 丢掉 → 该工具/领域永远不产生标定读数（重报，已验证）

- **位置**：`crates/yunxi-core/src/calibration.rs:57`、`:96-104`（校验）；丢弃点 `crates/yunxi-core/src/runtime/mod.rs:1347`、`:1357`、`:1365`、`:1406`；
  合法上限 `crates/yunxi-core/src/act/action.rs:23`（校验在 `:686` → `:1045-1068`）；域键来源 `plugins/model/src/model/tool_access.rs:1419`（`format!("mcp:{server}")`）
- **原文**：
  ```rust
  pub const MAX_CALIBRATION_KEY_CHARS: usize = 64;          // calibration.rs:57
  ...
  if name.trim().is_empty() || name.chars().count() > MAX_CALIBRATION_KEY_CHARS {   // :98
      return Err(CalibrationError::InvalidKey {
  ```
  ```rust
  let _ = self.calibration.observe(                          // runtime/mod.rs:1365-1369
      crate::CalibrationScope::domain(domain.as_str()),
      outcome,
      now,
  );
  ```
- **因果链**：模型或宿主给出 65–128 字符的工具名（`validate_tool_name` 在 `act/action.rs:686` 放行，上限 128）→ 宿主执行后回
  `ActOutcome::ToolCompleted { operation }` → `runtime/mod.rs:2588/2661` 折成 `ExpectedEventPattern::ToolCompleted` → 结算时
  `note_prediction_calibration`（`:1211` 调用）→ `:1347` 用这个名字建 `CalibrationScope::tool(...)` → `observe` 第一行
  `scope.validate()?` 返回 `Err(InvalidKey)` → `let _ =` 吞掉。域标签同形（`ActionDescriptor::domain` 是宿主声明的 `Option<String>`，
  Core 侧只查"非空"，`arbiter.rs:287`）→ `:1357`/`:1365`/`:1406` 同样静默失败。
- **后果**：这个工具/领域**一条读数都不进账本**，于是 `is_unusable`（`calibration.rs:606-612`，要求 `observations >= min_observations`）
  恒为假，"反复不准的工具这一轮不端给模型"（`runtime/mod.rs:3525` 的注释 → `:3533` 调 `tool_is_unusable`
  → `:1420-1423` 读 `is_unusable`）对它永不生效；`restore`（`calibration.rs:468`
  的 `.filter(|record| record.scope.validate().is_ok())`）还会把库里这样一条记录静默丢掉。全程无一行日志。
- **为什么算问题**：同一个字符串同一条链上有两个上限（128 与 64），且失败被两处静默吞掉——不是"配置不同"，是"核载了却没人知道"。
  当前仓内**未证**存在 65+ 字符的工具名（内建名都很短），所以这是潜伏缺陷；一旦 MCP 服务器名或工具名过线，立刻变成实证缺陷。
- **建议**：把 `MAX_CALIBRATION_KEY_CHARS` 提到 ≥ `MAX_TOOL_NAME_CHARS`（并对 `ActionDescriptor::domain` 加同一个界），
  或把键定长化（截断/散列）；四处 `let _ =` 至少记一次 `[WARN]`。

---

### [medium] `plan_consolidations` 的"每拍最多 4 群"按 `(kind, scope)` 的 **Debug 字符串字典序**挑，与它上面那句"超出按最久没动静先来"相反（重报，已验证）

- **位置**：`crates/yunxi-core/src/memory_trace.rs:605-606`（承诺）、`:634-638`（按 `last_seen` 排）、`:642`（组键）、`:648`（重排）、`:652-654`（截断）
- **原文**：
  ```rust
  /// 一次反思节拍上最多处理几群（含 Direct）。超出按"最久没动静"先来。   // :605
  pub const MAX_CONSOLIDATIONS_PER_BEAT: usize = 4;
  ...
  let slot = format!("{:?}|{:?}", trace.kind(), trace.scope());           // :642
  groups.sort_by(|left, right| left.0.cmp(&right.0));                     // :648
  ```
- **因果链**：宿主一拍里列出多个作用域的成熟痕迹（`mind_runtime.rs:2918` 拿到 `plan_consolidations` 的结果）→ `:634-638` 先把
  `ripen` 按 `last_seen` 升序（最久没动静在前）→ 按 slot 分组 → **`:648` 按 slot 字典序整体重排**，把 `:634` 的顺序抹掉 →
  `:652` 只取前 4 群。`MemoryKind` 的 Debug 是变体名，`memory/mod.rs:153-160` 的声明序在字典序下是
  `Conversation < Emotion < Event < Fact < Preference < Profile`，同类内再按 `MemoryScope` 的 Debug（含 UUID 串）排。
- **后果**：只要一拍里有 4 个字典序更小的 slot 成熟，`Preference`/`Profile` 这些排在后面的类别（以及 UUID 串偏大的某些人）
  **长期一次都轮不到**；它们一直 ripe、一直不升格，还持续占着池子。`:621-622` 的输出顺序承诺成立，`:605` 的"最久没动静先来"不成立。
- **建议**：给组带上"组内最早 `last_seen`"再截断（或直接按 `:634` 的首次出现顺序收集组），并让 `:605` 与 `:621-622` 两处口径一致。

---

### [medium] `MAX_CONSOLIDATION_MEMBERS` 截断 `members`，与紧随其上的注释（和自称钉住它的用例）相反：第 33 条起不被标记 → 下一拍另起一组、同一次归纳写第二遍（重报，已验证）

- **位置**：`crates/yunxi-core/src/memory_trace.rs:688-692`（截断）、`:576-579`（承诺）、`:1886-1892`（用例）
- **原文**：
  ```rust
  let all_keys = members
      .iter()
      .take(MAX_CONSOLIDATION_MEMBERS)      // :690  = 32
      .map(|trace| trace.key().to_owned())
      .collect::<Vec<_>>();
  ```
  ```rust
  assert_eq!(
      only_group(&planned).members.len(),
      MAX_CONSOLIDATION_EVIDENCE + 4,       // :1890  = 12，够不到 32
      "没进提示词的那几条也要算在这次归纳头上"
  );
  ```
- **因果链**：同一 `(scope, kind)` 组里成熟且未升格的痕迹 > 32 条（输入上限是宿主 `list(.., MAX_MEMORY_TRACE_LIST = 256)`，
  `memory_trace_store.rs:161-169`，完全够得着）→ `:690` 只把前 32 条写进 `members` → 宿主 `mind_runtime.rs:2972-2983`
  只对 `group.members` 里的 key 调 `marked_promoted` → 第 33 条起没被标记 → 下一拍它们照样 ripe、独立成组、再调一次模型、
  再写一条长期记忆。
- **为什么算问题**：注释 `:576-579` 明说这样做的后果就是"同一次归纳被写第二遍"，而实现正在做那件事；用例名字指向这一格
  （"没进提示词的那几条也要算在这次归纳头上"）但断言值是 12，`take(32)` 改成任意 ≥12 的值它都绿——**把实现改错它照样绿**。
- **建议**：`members` 不做 `.take()`（它只是键，来源已被 `MAX_MEMORY_TRACE_LIST` 限死）；用例补一条真正越过 32 的。

---

### [medium] `strip_quoted` 把 ASCII `"` 当开引号却没有任何字符能闭上它：第一个 ASCII 双引号之后的全部内容都逃过"叙述口吻/相对时间"两道判据（重报，已验证）

- **位置**：`crates/yunxi-core/src/memory_trace.rs:925-937`（`strip_quoted`）、`:824`（唯一调用点）
- **原文**：
  ```rust
  for character in content.chars() {
      match character {
          '"' | '“' | '「' => depth += 1,          // :930 —— ASCII " 只加不减
          '”' | '」' => depth = depth.saturating_sub(1),
          _ if depth == 0 => out.push(character),
          _ => {}
      }
  }
  ```
- **因果链**：模型给出一句话里带一个 ASCII 双引号（如 `老板说"好"，然后我慢慢发现了规律`）→ `:824` 调 `strip_quoted` →
  遇到 `"` 后 `depth` 永久 ≥ 1 → 后半句整段被丢弃 → `unquoted` 只剩 `老板说` → `:825-832` 的 `我`/`NARRATIVE_MARKERS` 与
  `:833-838` 的 `RELATIVE_TIME_MARKERS` 都查不到东西 → 返回 `Ok(())`，这句第一人称叙述被当成合格的中性事实写进长期记忆。
- **后果**：`PersonaVoice` / `RelativeTime` 两道判据对"含 ASCII 引号且引号不平衡"的内容完全失效；`:1976-1980` 的用例
  （`他说过"我会回来"`）恰好因为整段被剥掉而通过，看不出这一点。
- **建议**：`'"'` 同时作为开/闭（按出现次序翻转 `depth`，或用 `split` 配对处理），并在用例里补一条"引号之后仍要被判据覆盖"。

---

### [low] `CalibrationLedger::weakest` 的输出在整仓没有任何读者：`PlannerInput.tool_reliability` 被写完就没有下文（新发现）

- **位置**：`crates/yunxi-core/src/calibration.rs:614-633`（`weakest`）、`crates/yunxi-core/src/runtime/mod.rs:4011-4014`（唯一写入点）、
  `crates/yunxi-core/src/executive/plan.rs:329`（字段）
- **原文**：
  ```rust
  /// 一次校准读数最多带几个作用域进规划输入。
  ///
  /// 它每轮都在场，条数就是它的价钱；也保证"她最近在哪些地方不准"这件事
  /// 不会把提示词挤满。
  pub const MAX_CALIBRATION_RECORDS: usize = 16;             // calibration.rs:51-55
  ```
  ```rust
  .with_tool_reliability(
      self.calibration
          .weakest(calibration_now, MAX_CALIBRATION_RECORDS),   // runtime/mod.rs:4012-4013
  )
  ```
- **因果链**：每轮装配 `PlannerInput` 时把 16 条"最不可靠"的读数塞进 `tool_reliability` → 宿主在 `ModelBackend::plan(&PlannerInput)`
  拿到它 → **全仓 grep：`tool_reliability` 在 `plugins/` 与 `apps/` 零命中**（`ConfidenceRecord` 在宿主只出现在
  `calibration_store.rs` 的 load/save，不做渲染）；宿主的提示词是逐字段手拼 `String` 的
  （如 `core_model.rs:1618` 的 `core_working_memory_instruction`），没有整份 `PlannerInput` 序列化进提示词
  （全仓 `serde_json::to_value(&input)` 只出现在测试里）。
- **后果**：`calibration.rs:51-55` 那句"它每轮都在场"不成立——**"她最近在哪些地方不准"从来没进过提示词**，模块头部
  `Prediction → Outcome → Error → Calibration → FuturePrediction` 的最后一跳只由 `is_unusable`（`:607`）那一半撑着。
  连带后果：`weakest` 的两个已知问题今天都**没有可观测影响**——它不过滤"观察 0 次"的记录（旧 finding，见 §2 表），
  以及它的次级判据只到 `scope.name()`（`:626-630`，`Tool{x}` 与 `Domain{x}` 同名同分时仍由 `HashMap` 迭代序决定顺序），
  因为整份输出没有任何消费者。这两条因此**不单独升级**，只在复核表里记录。
- **建议**：要么在宿主真的渲染它（core_model 的 planner 上下文里加一格），要么按 `ci-check-wired.sh` 的第二条出路把
  这条接线撤掉并把 `MAX_CALIBRATION_RECORDS` 的文档改对。

---

### [low] `ToolExpectationEvidence::magnitude` 被它唯一的消费者丢掉：文档说"世界模型要的校准强度就是它"，实际喂进去的是一段固定权重的文本（新发现）

- **位置**：`crates/yunxi-core/src/prediction.rs:400-409`（类型与文档）、`plugins/model/src/yunxi/core_model.rs:6332-6352`（唯一消费者）
- **原文**：
  ```rust
  /// 这一次差了多少（`0..=1`）——世界模型要的校准强度就是它。
  pub magnitude: f32,                                        // prediction.rs:406-407
  ```
  ```rust
  super::world_model::record_observation(
      yunxi_core::world_model::WorldScope::Global,
      yunxi_core::world_model::ObservationKind::ToolResult,
      yunxi_core::world_model::ObservationSource::DerivedObservation,   // core_model.rs:6343
      &format!("工具 `{}` 没有按预期收场（{}）", evidence.operation, evidence.outcome.as_str()),
      None,
  );
  ```
- **因果链**：每次工具落空 → `tool_expectation_evidence(error)`（`prediction.rs:413-423`）折出四个字段 → 宿主只读
  `operation` 与 `outcome`（`:6337/6346/6347`），`magnitude` 与 `observed_at` **从未被读**（全仓 `tool_expectation_evidence`
  只有这一处调用）→ `record_observation`（`plugins/model/src/yunxi/world_model.rs:266-290`）用固定 `0.85` 的 draft 置信度与
  `DerivedObservation`（权重固定 0.5，`world_model/observation.rs:74`）记账。
- **后果**："工具晚了一小时"与"工具彻底失败"在世界模型那一侧产生**完全相同**的一条观测；`magnitude` 这个字段与它上面的
  那句承诺都是空的。通道本身是通的（观测确实写进去了），丢的是分辨率。
- **建议**：把 `magnitude` 折进观测（例如按它调 draft 置信度，或作为数值写进 payload），或者删掉这个字段与那句文档。

---

### [low] `memory_trace.rs` 两处公开面在生产里零调用：`MemoryTraceStore::delete_scopes` 与 `source_traces`（新发现）

- **位置**：`crates/yunxi-core/src/memory_trace.rs:1075-1084`（`delete_scopes`）、`:963-982`（`source_traces`）；
  真正跑的擦除路径 `plugins/model/src/yunxi/identity_store.rs:154`（`delete_memory_traces_for`，调用点 `:1014`、`:1068`、`:1289`）
- **原文**：
  ```rust
  /// 按作用域**批量**丢掉——**这是数据擦除走的那一条**。      // memory_trace.rs:1075
  fn delete_scopes<'a>(&'a self, scopes: &'a [MemoryScope]) -> MemoryTraceStoreFuture<'a, usize>;
  ```
  ```rust
  /// 这条链必须留着：归纳是一次语言压缩，压错了要能回到原始那句话去核对，
  /// 否则长期记忆就成了无法追溯的"模型幻觉事实"。               // :966-968
  pub fn source_traces(traces: &[MemoryTrace], memory: MemoryId) -> Vec<MemoryTrace> {   // :970
  ```
- **因果链**：擦除走的是 `identity_store::delete_memory_traces_for`（自己执行 `DELETE_TRACES_BY_SCOPES`），**不经过端口** →
  全仓 `delete_scopes` 只有三处定义（trait `memory_trace.rs:1084`、`ports.rs:639`、宿主实现 `memory_trace_store.rs:306`）
  与两个测试替身（`runtime/mod.rs:13825`、`:13985`），**零调用**；`source_traces` 只有定义、自己测试模块里的两次调用、
  `lib.rs:266` 的 re-export、以及宿主 `mind_runtime.rs:2865` 的一句注释——`promoted_memory_id` 一路写库（
  `memory_trace_store.rs:169/214/225/244`，还有 `:79` 的索引），**反向查这条链的代码在整仓不存在**。
- **为什么算问题**：两处都写着"这是那条路"（擦除面 / 追溯面），而那条路在生产里走的是别的东西。这也是门禁的两个已知盲区：
  `ci-check-wired.sh:44` 的正则只认 `pub fn`，trait 方法没有 `pub`（`delete_scopes` 看不见）；`source_traces` 则被
  `lib.rs:266` 的 re-export 计成"已接线"（脚本第 72 行把任何非定义文件的出现都算命中）。
- **建议**：擦除路径改走端口（那就真的只有一条路）；`source_traces` 要么在宿主的诊断/回顾路径里接上，要么撤成私有。

---

### [low] `ConversationPhase` / `ConversationLifecycle::set_topic` / `current_topic()` 全仓零读者零调用（新发现）

- **位置**：`crates/yunxi-core/src/conversation.rs:16-23`（枚举）、`:103-118`（字段）、`:161-169`（两个 getter）、`:216-222`（`set_topic`）、
  写入点 `:240`、`:264`、`:286`、`:418-423`
- **原文**：
  ```rust
  pub fn set_topic(&mut self, topic: impl Into<String>) -> Result<(), ConversationLifecycleError> {
      self.current_topic = Some(topic.into());
      self.bump_version()
  }                                                          // conversation.rs:216-222
  ```
- **因果链**：全仓 `grep "\.set_topic("` **零命中**（`SetTopic` 提案走的是 `StateUpdateProposal` → `StateInput::SetTopic`
  → `CognitiveState`，见 `state/transition.rs:99-107`，与本类型无关）→ `current_topic` 只能由 serde 反序列化写进来，
  而 `ConversationLifecycle` 没有任何落库路径（宿主把它放在内存注册表里，`plugins/model/src/yunxi/autonomous.rs:118`；
  CLI 在 `Mutex` 里，`apps/yunxi-cli/src/lib.rs:540`）→ `current_topic` 恒为 `None`，getter `:166-169` 也没有调用者。
  同一文件里 `phase` 被 6 处维护，但全仓 `.phase()` 的命中全部落在 `plugins/model/src/qq_call/` 的 **`CallPhase`**（另一个类型），
  `ConversationPhase` 除 `lib.rs:221` 的 re-export 外**一次都没被读过**。
- **后果**：会话生命周期里"话题"这一整条是死的；`ConversationPhase` 的四个状态没有任何消费者，所以"状态机是否拒绝非法转移"
  今天没有可观测答案——实现上也不拒绝（`Ended` 之后一次 `observe_inbound` 就回到 `Active`，`:240`，没有守卫）。因为无人读，
  这一条现在只是死面，不是行为缺陷。
- **建议**：撤下这三处公开面（`phase` 字段可以留作 serde 载荷但要在文档里说明无人读），或让宿主真的读一次。

---

### [low] `ExpectationOutcome::Withdrawn` 在生产里不可达：唯一生产者被 `from_resolved` 当场丢弃（新发现）

- **位置**：`crates/yunxi-core/src/prediction.rs:65-66`（变体）、`:87-95`（`from_status`）、`:443`（唯一调用）、`:446`、`:453`（两条 `return None`）、`:537`（匹配臂）
- **原文**：
  ```rust
  ExpectationStatus::Cancelled => Some(Self::Withdrawn),      // :93 —— 只有这一处产出它
  ...
  let outcome = ExpectationOutcome::from_status(resolved.status)?;   // :443
  let direction = match outcome {
      ExpectationOutcome::Withdrawn => return None,           // :446
  ```
- **因果链**：`from_status` 全仓只有 `:443` 一个调用点 → `Cancelled` 折出的 `Withdrawn` 在 `:446`（`direction`）与 `:453`
  （`magnitude`）两处都直接 `return None` → `PredictionError` 没有别的生产构造点（全仓字面构造只在 `thought.rs:770` 与
  `executive/plan.rs:1901` 两个**测试夹具**里；账本是纯内存的，`runtime/mod.rs:716`，不落库、不反序列化）→ 任何值都带不出
  `Withdrawn`。于是 `as_str()` 的 `"withdrawn"`（`:76`）、`reality()` 的 `Confirmed | Withdrawn` 臂（`:537`）、
  `ToolExpectationEvidence.outcome.as_str()`（`core_model.rs:6347`）里的这一档全是死的。
- **为什么算问题**：枚举变体确实映射了一个真实状态（`Cancelled`），但它在生产调用路径上从来没有被写入过任何对外值——
  正是简报点名的"机制存在、文档齐、测试绿、没有生产者"那一类（`:1155-1166` 的用例只证明了"撤回不产生误差"）。
- **建议**：把 `Withdrawn` 的语义写进 `from_status` 的文档并说明它一产出就被丢弃（或让 `from_status` 直接返回 `None` 去掉这一档），
  避免下一个人以为账本里会出现 `withdrawn`。

---

### [low] `CalibrationLedger` 运行期淘汰是"首次插入序"（FIFO），而 `restore` 保留"最后更新的那些"、文档声称两者同一条 LRU 口径（重报，已验证）

- **位置**：`crates/yunxi-core/src/calibration.rs:461-464`（文档）、`:466-480`（`restore`）、`:513-521`（运行期）
- **原文**：
  ```rust
  /// 超过 [`CalibrationTuning::max_scopes`] 的部分按**最后更新的那些**留下：
  /// 与内存里那条 LRU 淘汰同一条口径（最近在用的才值得留），而不是按读库顺序
  /// 随机截断。                                              // :462-464
  ```
  ```rust
  if !self.records.contains_key(&scope) {
      self.order.push_back(scope.clone());                    // :515 —— 只在首次见到时入队
      while self.order.len() > tuning.max_scopes {
          let Some(expired) = self.order.pop_front() else { break; };
          self.records.remove(&expired);                      // :520
      }
  ```
- **因果链**：`observe` 的更新分支（`:535-588`）从不动 `order` → 一个长期在用、一直在更新的作用域停在它**首次插入**的位置 →
  一旦见过超过 `max_scopes`（默认 256，`:197`）个不同作用域，它最先被 `pop_front` 淘汰，而很久以前碰过一次、之后再没出现的
  反而留着。被淘汰的 `hits/misses/confidence` 归零，下次观察按 `initial_confidence` 重新建档（`:522-532`），
  `is_unusable` 与 `self_assessment` 都读不回来。`restore`（`:470` `accepted.sort_by_key(|r| r.updated_at)` + `:471` 取末尾）
  确实是"保留最近更新的"，两者口径不同——所以"与内存里那条 LRU 同一条口径"这句对运行期不成立。
- **后果**：跨重启口径会变；长期在用的工具反而先丢证据。
- **建议**：二选一——`observe` 更新分支把 scope 移到队尾（真 LRU），或把文档改成 FIFO 并点明 `restore` 与运行期不同。

---

### [low] `ConfidenceRevision::of_step` 的 `prior_observations` 在 `calibration` 是"含本次"、在 `belief`/`self_model` 是"不含本次"（重报，已验证）

- **位置**：`crates/yunxi-core/src/confidence.rs:305-307`（共用词汇的定义）、`crates/yunxi-core/src/calibration.rs:553-558` 与 `:582-587`（含本次）、
  `crates/yunxi-core/src/mind/belief.rs:249`、`crates/yunxi-core/src/mind/self_model.rs:393`（不含本次）
- **原文**：
  ```rust
  /// `prior_observations` 是**这件事此前已经有多少条证据**——由各领域自己数   // confidence.rs:305
  ```
  ```rust
  record.misses = record.misses.saturating_add(1).min(saturation);   // calibration.rs:558
  ...
      record.observations(),                                        // :586 —— 已经含本次
  ```
  ```rust
  let prior_observations = self.evidence_refs.len()...;              // belief.rs:249 —— 追加之前取
  ```
- **因果链**：`calibration` 先自增 `hits`/`misses`（`:554`/`:558`）再在 `:586` 取 `record.observations()`；`belief`
  在 `:249` 取旧条数（追加在 `:270-278`），`self_model` 在 `:393` 取旧条数（push 在 `:415`）。三处对同一字段给出相差 1 的读数。
- **后果**：只影响落库/诊断那一行（`confidence.rs:445-465` 的 `prior=`），`of_step` 的 `push` 是从 old/new 反算的，行为不变。
- **建议**：先定口径（"此前"还是"含本次"），三处对齐；若刻意不同就在 `confidence.rs:305` 写明。**需要口径裁定，不要由实现者单方面改。**

---

## 2. 旧 finding 复核表

| 旧 finding（一句话） | 来源文件 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| 低于编码门槛的经历攒够激活后永远升不了格（`promoted_draft` 被单次门槛否掉，宿主静默 `continue`） | `2026-09-17/parts/memory.md` #1 [high] | **已修**：两条草稿路径改用 `apply_admitted`，而它只做 `with_importance`（`memory/mod.rs:1249-1251`），不会因 `admits` 失败 | 修在 `memory_trace.rs:1004-1010`、`:738-743`；宿主 `mind_runtime.rs:2925-2930`、`:2955-2957` 的 `continue` 仍在但不再可达 |
| person / conversation 擦除不碰 `yunxi_memory_traces` | `memory.md` #2 [high] | **已修**：擦除事务里显式删痕迹表（与端口实现共用同一条 SQL） | 删在 `identity_store.rs:154`（`delete_memory_traces_for`），调用点 `:1014`、`:1068`、`:1289`；SQL 在 `memory_trace_store.rs:32` |
| `plan_consolidations` 的每拍 4 群按 Debug 字典序挑，不是"最久没动静" | `memory.md` #3 [medium]（`mind-b.md` 同） | **仍在** | `memory_trace.rs:648`（文档 `:605-606`） |
| `MAX_CONSOLIDATION_MEMBERS` 截断 `members`，且用例够不到 32 | `memory.md` #4 [medium] | **仍在** | `memory_trace.rs:688-692`；用例 `:1888-1892` |
| `validate_consolidated_content` 的 `strip_quoted` 被 ASCII 双引号整段跳过 | `mind-b.md` [medium] | **仍在** | `memory_trace.rs:925-937`（调用 `:824`） |
| 标定键上限 64 与工具名 128 冲突 + `observe` 的 `Err` 被 `let _ =` 丢掉 | `cognition.md` [medium] | **仍在**（丢弃点从 3 处变 4 处） | `calibration.rs:57/96-104`；`runtime/mod.rs:1347`、`:1357`、`:1365`、`:1406` |
| `ExpectationLedger::salient` / `salient_for` 无次级判据，同权重取舍随 `HashMap` 迭代序 | `cognition.md` [low] | **已修**：先按 `expectation_id` 预排序，再按压力稳定排序；新增 12 轮可复现用例 | `prediction.rs:654-666`、`:690-702`；用例 `:1357-1393` |
| `CalibrationLedger` 运行期淘汰 FIFO vs `restore`/文档的 LRU | `cognition.md` [low] | **仍在** | `calibration.rs:461-464` vs `:513-521` |
| `weakest` 不过滤"观察 0 次"的记录 | `cognition.md` [low] | **仍在**（`is_unusable:606-612` 与 `self_assessment:651-653` 都有观察数门槛，`weakest` 没有） | `calibration.rs:549-551`、`:616-633` |
| `ConfidenceRevision::of_step` 的 `prior_observations` 三处口径不同 | `cognition.md` [low] | **仍在** | `calibration.rs:582-587` vs `belief.rs:249` vs `self_model.rs:393` |
| `ThoughtSet::insert` 替换不重排 / `strongest` 忽略参数 | `cognition.md` [low] | 不在本片（`thought.rs`） | — |
| `AttentionResult::salience` 文档与记忆编码权重不符 | `cognition.md` [medium] | 不在本片（`attention.rs`） | — |
| `MemoryQuery`/`MemoryDraft` Serialize 与手写 Deserialize 不对称 | `memory.md` [low] | 不在本片（`memory.rs`） | — |
| `EncodingTuning` 两处注释与算式不符 | `memory.md` [low] | 不在本片（`memory.rs`） | — |
| `MemoryStore::reinforce` 的 `Unavailable`/`Ok(false)` 三种情况在运行时不可观测（`let _ =`） | `identity-ports.md` [medium] | **仍在**：`absorb` 的 `Reinforced` 分支两处 `let _ =`（`reinforce` 与 `upsert`） | `runtime/mod.rs:2250-2258` |
| `restore_calibration` 在 `load()` 失败**之前**就置位"已装过"，一次瞬时故障后重试只拿到 `Ok(0)` | `runtime-1.md` [low] | **仍在** | `runtime/mod.rs:1083-1090`（`= true` 在 `:1086`，`load()` 在 `:1090`）——归 runtime 片，这里只记现状，不重复计入本片 |
| `identity.rs` 清白清单（无平台泄漏、id 是 v4、`external_id` 只拒 NUL、serde 走同一构造口） | `identity-ports.md` §3.8-3.9 | **结论不变**（见 §4） | `identity.rs:12-82`、`:489-525`、`:217-225`、`:262-277`、`:471-487` |
| `ConversationLifecycle` 状态机自洽、成员上限生效 | `identity-ports.md` §3.7 | **结论不变**（自动续的三条前提仍在） | `conversation.rs:339-371`、`:445-451` |
| `ConversationLifecycle::set_topic` 不收长度上限，"唯一调用路径来自 `StateUpdateProposal::SetTopic`" | `identity-ports.md` §5.4 线索 | **描述有误 + 升级为 finding**：那条提案走的是 `CognitiveState`，`set_topic` 零调用 | 见 §1 第 8 条；`state/transition.rs:99-107` |
| `ConversationLifecycle` 的 `Deserialize` 无读时校验（与 `ConversationMember` 不一致） | `identity-ports.md` §5.3 线索 | **仍在**（`deny_unknown_fields` 已有，但不校验 `phase`/`next_wake_at` 自洽性，也不校验 `active_people` 上限） | `conversation.rs:101-118`；今天仍无落库路径（`autonomous.rs:118`、`apps/yunxi-cli/src/lib.rs:540`） |
| `calibration` 的 `save`/`restore` 与 `dirty` 语义有一处不对称（新建作用域不置脏） | `cognition.md` §4.8 线索 | **仍在**：零幅度落空首次见到某作用域时，记录已建、`dirty` 仍为假 | `calibration.rs:514-533`（建记录）vs `:549-551`（早退）vs `:564`（置脏） |

---

## 3. 已修复确认

1. **升格路径不再被单次门槛否掉**（旧 `memory.md` [high] #1）。`promoted_draft`（`memory_trace.rs:1004-1010`）与
   `consolidated_draft`（`:738-743`）都用 `EncodingStrength::apply_admitted`，后者只做 `draft.with_importance(self.importance)`
   （`memory/mod.rs:1249-1251`），只有 `importance > MAX_MEMORY_IMPORTANCE` 才可能失败；而 `importance` 来自
   `EncodingTuning::max_importance`（≤ `MAX_MEMORY_IMPORTANCE`，`memory/mod.rs:1111` 校验）。宿主那两处 `continue`
   （`mind_runtime.rs:2925-2930`、`:2955-2957`）仍在，但已不可达。新增的用例
   `an_accumulated_light_experience_really_becomes_a_memory`（`memory_trace.rs:1246-1288`）先断言**前提**成立
   （`assert!(!trace.strongest().admits(), ...)`，`:1275-1278`，即"这条夹具确实够不着单次门槛"）再断言草稿写得出去——
   把实现改回 `apply` 它就红。
2. **痕迹表进入擦除事务**（旧 `memory.md` [high] #2）。`identity_store.rs:154` 的 `delete_memory_traces_for` 与端口实现
   共用同一条 `DELETE_TRACES_BY_SCOPES`（`memory_trace_store.rs:26-37`，用 `IS NOT DISTINCT FROM` 兜住 `Global` 的 NULL），
   三处擦除调用点（`:1014`、`:1068`、`:1289`）都接了，回执里累加 `deleted.memory_traces`（`:1068`），
   用例里也逐表核对了删除结果（`:3690`）。
3. **`salient`/`salient_for` 的并列取舍已可复现**（旧 `cognition.md` [low]）。两处都先按 `correlation.expectation_id`
   稳定预排序，再按 `pressure` 排序（`prediction.rs:654-666`、`:690-702`），并新增 `tied_prediction_errors_come_out_in_a_reproducible_order`
   （`:1357-1393`，12 轮各建一个全新账本，每轮断言取到的是 id 升序前三条）——这条用例**改错就红**（删掉预排序时约 50%/轮），
   符合本仓"回归测试必须带变异"的规矩。生产侧 `runtime/mod.rs:2318`、`:4145` 两个消费者也确认在。

---

## 4. 已确认不是问题（有价值的否定结论）

1. **`trace_key` 的构成是稳定的**（无时间、无浮动量）。`memory_trace.rs:1041-1046` 只做
   `crate::mind::normalized_key(summary)`（`mind/common.rs:215-221`：按空白折叠 + `to_lowercase`）再 `chars().take(128)`。
   同样的摘要永远给同样的键；生产侧的键来自 `trace_summary(event)`（`runtime/mod.rs:2198`）而不是时间戳。
2. **加固/吸收的每条公式都有界，反复加固不会溢出，饱和后行为也正常**（逐条重算过）：
   - `activation` 累加后 `.min(tuning.max_activation)`（`memory_trace.rs:496`，默认 1.5），读取时 `activation_at` 再
     `.clamp(0.0, max_activation)`（`:325`）；`max_activation` 由 `validate` 保证 `>= promotion_threshold` 且有限（`:124-126`），
     而 `promotion_threshold ∈ (0,1]`（`:117-123`）——所以"饱和"只到 1.5，永远不会溢出，也不会出现"饱和后每次都被判 ripe"
     的反常（升格后 `promoted.is_some()` 让 `is_ripe`/`settle` 直接返回假/`None`，`:334`、`:518`）。
   - `reinforcements` 用 `saturating_add`（`:480`）、`version` 用 `saturating_add`（`:476`、`:354`、`:363`）。
   - `reinforcement_gain = (strength × 20).round().clamp(1,20) as u8` → 值域恰为 `1..=20`（`memory/decay.rs:19-23`），
     `MAX_REINFORCEMENT_GAIN = 20`（`memory_trace.rs:55`）不是孤儿常量（被 `decay.rs:20/22` 消费）。
   - `reinforced_strength = importance.saturating_add(gain).min(MAX_MEMORY_IMPORTANCE = 100)`（`decay.rs:63-67`）——撞顶后稳定停在 100。
   - `decayed_strength` 对 `importance >= MEMORY_PROTECTED_IMPORTANCE(70)` 原样返回（`decay.rs:49-51`），其余走
     `exponential_retention`（`executive/plan.rs:149-154`，非有限或 ≤0 的半衰期直接返回 0）再 `round().clamp(0,100)`；
     时钟回拨走 `to_std().unwrap_or_default()` → 时长为 0 → 保留率 1.0（偏保守）。
   - 数值与仓内用例一致：`decayed_strength(60, 一个半衰期) == 30`（`memory_trace.rs:1476-1480`）。
3. **`Owner::parts()` 确实是唯一拼写表。** 写侧：`goal_store.rs:449-451` 与 `open_loop_store.rs:896-898` 的 `owner_parts`
   都只有一行 `owner.parts()`；读侧三处都走 `Owner::from_parts`（`goal_store.rs:486`、`open_loop_store.rs:1056`、
   `identity_store.rs:2736`、`:2856`），形状不对就报 `invalid_stored`。宿主里的 `DurableOwner`（`owner_lock.rs:15-27`）
   不是第二份拼写表：它是另一套类型（Redis 锁键），拼写规则不同、用途不同。`identity.rs:557-579` 的往返用例两侧都覆盖
   （含 `person` 缺 id、`global` 带 id、未知拼写三种拒绝）。
4. **ID 类型的构造校验与 `ExternalReferenceError` 的边界是完备的。** 7 个 `domain_id!`（`identity.rs:12-82`）是 UUID newtype：
   `Display` 固定 36 字符、`FromStr` 走 `Uuid::parse_str`、`Serialize` 是 `#[serde(transparent)]`，没有字符集/长度面可被外部撑爆
   （runtime 的幂等键长度结论也依赖这一点）。`PlatformId` 限 `[a-z][a-z0-9_-]*` 且 ≤64 字节（`:489-509`），
   `external_id` 限 ≤512 字节并拒 NUL（`:511-525`），`role` 的字节上限 128 与字符上限 64 **两条都可达**（`:412`、`:419`）；
   `PlatformId`/`ExternalIdentity`/`ExternalConversation`/`ConversationMember` 的 `Deserialize` 全部手写并复用同一个构造口
   （`:217-225`、`:262-277`、`:471-487`、`:373-391`），伪造字段被 `deny_unknown_fields` 挡住（用例 `:782-785`）。
   唯一的"只拒 NUL"取舍（`\n`/`\r` 放行）我在本片的六个文件里找不到会原样打印它的消费者，未升级。
5. **`AutonomyPolicy` 在生产里有两个真读者。** `plugins/model/src/yunxi/autonomous.rs:517-530` 从宿主配置建一份并逐次传给
   `claim_autonomous`/`record_outbound`/`finish_autonomous_claim`；`apps/yunxi-cli/src/main.rs:135-150` 从环境变量建一份
   （`lib.rs:685-693` 还有 setter/getter）。它的 `validate`（`conversation.rs:55-71`）在 `autonomous_due`（`:344`）与
   `record_outbound`（`:303`）里都真的被调用——不是"声明了没人校验"。
6. **`ConversationLifecycle` 的自动续条件仍然封死"同一会话两个自主回合"**（复核 `identity-ports.md` §3.7）：
   `autonomous_due` 要求 `in_flight == false`、`last_outbound >= last_inbound`、`autonomous_turns < max`（`conversation.rs:345-361`），
   新入站清 `in_flight` 并把 `last_inbound` 推到 `last_outbound` 之后（`:236-245`）；`finish_autonomous_claim` 无 claim 时早退
   （`:389-391`）；`End` 必然 `next_wake_at = None`（`:427-432`）。成员上限 `MAX_LIFECYCLE_PARTICIPANTS = 256` 在
   `push_person` 里真的生效（`:445-451`，去重后 FIFO）。
7. **`confidence.rs` 的四要素在每个修订入口都同时在场，痕迹淘汰不会吃掉最近一次。**
   `revise`（`:309-331`）与 `of_step`（`:340-368`）都同时写 `old / new / source + reliability + magnitude + observations /
   prior_observations / push / supports / at`（`at` 取 `evidence.observed_at`），`describe()` 把四段拼一行（`:445-465`）；
   `ConfidenceTrail::record` 是"先 `pop_front` 再 `push_back`"（`:481-486`），`latest()` 取 `back()`（`:490-492`），
   用例 `:697-715` 钉住"最新的那条必须还在"。`clamp_unit` 对非有限值归 0（`:540-546`），`sample_damping` 的分母
   `1 + n×inertia ≥ 1`（`:535-538`），`batch_quality` 的 `powi` 有 `min(i32::MAX)` 钳位（`:279`）——无除零、无 NaN 入口、无溢出。
8. **`ExpectationLedger` 的两道上界都真的在执行。** 每作用域 `max_entries_per_scope`（默认 8）在 `record` 的 `while` 里
   先 `pop_front` 再 `push_back`（`prediction.rs:610-613`）；每账本 `max_scopes`（默认 256）在 `:601-608` 的
   `order`/`entries` 双删里执行；`tuning==0` 被 `validate` 拒（`:195-204`）。用例 `:1219-1244` 两侧都断言。
9. **`prediction.rs` 的对账方向与"零误差不算一次"的口径自洽**（复核 `cognition.md` §3.5）：`from_resolved` 对
   `Withdrawn` 与 `magnitude <= 0` 都返回 `None`（`:446`、`:453`、`:475-478`），`Confirmed` 的 magnitude 是
   `confirmation_floor × (1-confidence)`（`:454-456`），`Overdue` 用 `confidence × (1 + overdue_gain × 迟到比)` 且
   迟到比按 `overdue_full_scale` 夹在 `0..=1`（`:458-473`）；方向符号与 `planner`/`cognitive_state` 的消费一致。
10. **本片六个文件的生产区没有内部时钟、没有随机数、没有 `HashMap` 迭代序泄漏到排序结果的地方**（除已报的
    `weakest` 残余并列）：`grep Utc::now()` 的命中全部落在各自的 `#[cfg(test)]` 之后；`prediction.rs:571` 与
    `calibration.rs:426` 两个 `HashMap` 的读取路径都已排序（`prediction.rs:654-666`、`:690-702` /
    `calibration.rs:626-630`），`memory_trace.rs` 的三处排序都是稳定排序且带 `(primary, key/时间)` 兜底
    （`:634-638`、`:672-677`、`:976-980`）。

---

## 5. 未决线索

1. **`absorb` 的 `Reinforced` 分支对一次"证据不合法"的经历仍会给 +1**（`memory_trace.rs:484-491` →
   `memory/decay.rs:22` 的 `clamp` 下界是 1.0）：`EncodingStrength::compute` 早退（strength 0、admits false）时
   `reinforcement_gain` 仍返回 1。旧 `memory.md` §4.3 就记过这一条，我没有找到"发生了就 +1"的口径注释，
   也没有找到能证明它是缺陷或本意的证据——需要产品口径裁定，不升级。
2. **`calibration` 的 `dirty` 不对称**（复核 `cognition.md` §4.8，仍在）：零幅度落空首次见到某作用域时，记录已建
   （`calibration.rs:514-533`）却在 `:549-551` 早退，不置 `dirty`（`:564` 在早退之后），于是宿主不会落库这条新记录。
   我没有找到可证的用户可见后果（真正有读数时 `:564` 会置脏），只记线索。
3. **`MemoryTrace::restore` 不做上界校验**（`memory_trace.rs:222-252`）：`activation` 只归零/有限化，不夹到
   `max_activation`；`strongest`/`version`/`promoted` 原样收下。读取侧 `activation_at`（`:325`）会再夹一次，
   `settled_at` 会把夹过的值写回，所以今天没有坏值通路；要定性需要一份越界的落库载荷，我没有。
4. **`consolidated_draft` 的内容长度上限与 `MemoryDraft` 的上限相差一个量级**：归纳句子被
   `MAX_CONSOLIDATION_CONTENT_CHARS = 120`（`memory_trace.rs:750`）限住，而 `MemoryDraft` 允许 4096 字符
   （`memory/mod.rs:34`），痕迹摘要允许 512（`memory_trace.rs:51`）。三个上界各自有理由，我没有找到"哪一个才是提示词里
   该有的长度"的依据——属于口径问题，不升级。
5. **`plan_consolidations` 的输入边界**（复核 `memory.md` §4.2）：宿主 `list` 是 `ORDER BY last_seen DESC LIMIT 256`
   （`memory_trace_store.rs:158-169`）+ 60 天回看，而 Core 的 `MemoryTraceStore::list` 契约不规定排序。超出一拍能看到的
   痕迹既升不了格也删不掉。要定性需要真库上的痕迹行数证据，我没有。
6. **`weakest` 的残余并列**（回应 §1 第 5 条）：它现在的次级判据只到 `scope.name()`（`calibration.rs:626-630`），
   `Tool{"x"}` 与 `Domain{"x"}` 同名同分时仍由 `HashMap` 迭代序决定先后，而 `truncate(16)` 会让"哪 16 条"随之变化。
   触发需要"一个工具名恰好等于一个领域名"（域键是 `social`/`host`/`action` 或宿主声明的标签），我在仓内找不到这样的实例，
   且整份输出今天没有读者——所以不升级为 finding；若将来宿主真的渲染 `tool_reliability`，这一格要按 `prediction.rs`
   的同一条规矩补上（`(level, name)` 全键定序）。
