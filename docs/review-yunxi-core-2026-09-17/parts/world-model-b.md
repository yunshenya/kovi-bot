# 分片：world-model-b

**覆盖**（逐文件逐行读过；行段为当前 HEAD）：
- `world_model/causal.rs` 1–506（生产）、508–679（测试）；含 `matches_scope` :189-205、`promote_candidate` :302-339、`CausalKnowledge` :349-506
- `world_model/entity.rs` 1–578（生产）、580–776（测试）；含 `EntityState::apply` :238-273、`EntityStateIndex::apply` :463-491、`create_or_merge` :493-560
- `world_model/environment.rs` 1–557（生产）、559–720（测试）；含 `HostState` :79-154、`ToolHealth` :156-255、`RuntimeLoad` :257-332、`EnvironmentState` :405-557
- `world_model/simulation.rs` 1–443（生产）、445–559（测试）；含 `SimulationInput` :72-158、`SimulationResult` :162-250、`SimulationBudget` :252-310、`SimulationCache` :312-395、`SimulationBatch` :397-443
- `world_model/social_scene.rs` 1–380（生产）、382–477（测试）；含 `floor_interruption_cost` :36-62、`SocialSceneUpdate` :64-176、`SocialSceneState` :178-380
- `world_model/temporal.rs` 1–325（生产）、327–458（测试）；含 `freshness_at` :27-48、`TimeInterval` :60-146、`relation_between` :164-197、`TimelineState` :261-325
- `world_model/prediction.rs` 1–454（生产）、456–562（测试）；含 `ProbabilityBand` :40-79、`quantize_probability` :82-88、`PredictedOutcome` :109-204、`Prediction` :206-351、`PredictionCalibration` :425-454
- `world_model/common.rs` 全文 1–197
- 交叉取证（只读，用于判定生产可达性）：`world_model/mod.rs:100-170,379-450,530-600,638-700,700-850,900-960,1120-1145`、`world_model/update.rs` 全文、`plugins/model/src/yunxi/world_model.rs:300-460,850-1062,1120-1250,1270-1330,1500-1626`、`plugins/model/src/yunxi/world_model_store.rs:580-620,975-1000`、`plugins/model/src/yunxi/delivery.rs:1930-1950`、`plugins/model/src/model/group.rs:650-690`、`plugins/model/src/world_sensors.rs:265-280`

**基线**：d130798

## 1. findings

### [low] `environment` 的 `hosts` 与 `load` 是两个"零生产者"字段：主机健康恒 `Unknown`，可用率恒 0% ——（新发现）
- **位置**：`crates/yunxi-core/src/world_model/environment.rs:481-501`（唯一读点）、`:325-331`（`availability_fraction`）、`:415-425`（`Default`）；生产者证据 `plugins/model/src/yunxi/world_model.rs:902`、`:938-942`
- **证据**（原文引用）：
  ```rust
  // environment.rs:483-490（唯一读点）
  pub fn host_health_at(&self, host: &HostId, now: DateTime<Utc>) -> ServiceHealth {
      self.hosts
          .iter()
          .find(|state| state.host() == host)
          .map_or(ServiceHealth::Unknown, |state| {
              state.effective_health_at(now)
          })
  }

  // plugins/model/src/yunxi/world_model.rs:938-943（生产唯一带 tools 的那处 EnvironmentUpdate）
  let update = match yunxi_core::EnvironmentUpdate::new(
      vec![],
      vec![tool],
      yunxi_core::ServiceHealth::Healthy,
      world.environment().load(),
  ) {
  ```
- **触发条件**：`[world_model] enabled=true` 下的任何路径。全仓 grep：`HostState::new` 的生产调用点为 **0**——`plugins/model/src/yunxi/world_model.rs:1734/1890` 都在 `#[cfg(test)]`（该 `mod tests` 从 `:1627` 起），`crates/.../world_model/mod.rs:1815` 同样是测试；两处生产 `EnvironmentUpdate::new`（`:902`、`:938`）的第一个实参恒为 `vec![]`。`RuntimeLoad::new` 的生产调用点只有 `environment.rs:421`（全零），`:902/:942` 都把 `world.environment().load()` 原样回传，从没有任何代码写入非零的队列深度/延迟/主机数。
- **后果**：`hosts` 恒空 ⇒ `host_health_at` 恒 `Unknown` ⇒ `simulate_delivery`（`world_model.rs:1221`）取到 `Unknown`，`delivery_outcome` 的 `(Unknown, SendNow)=0.30`、`(Unknown, Defer)=0.40`（`:1183-1184`）全 `< 0.5`，于是 `success=false`、`utility=-0.3`——**"现在发/延后"的影子模拟无论现实如何都判 Failure**；`load` 恒零 ⇒ `availability_fraction()` 恒 `0.0`，`#world-status` 的 `render_world_status` 每次都打印"主机 0 个…可用率 0%"（`:1580-1610`），快照 `availability_fraction` 也恒 0（`snapshot.rs:670`）。
- **建议修法**：二选一——(a) 给宿主补一条 host-health 生产者（发送/连接成败回写 `HostState`，`RuntimeLoad` 至少写 `available/total`），让这两个字段有真实来源；(b) 认账删掉：`EnvironmentState.hosts`/`host_health_at`/`RuntimeLoad` 的非零语义从 core 移除，`simulate_delivery` 显式声明"主机健康不可知"而不是算出一个假的 Failure。属产品取舍，建议先拍板。
- **确定性**：`已复核`（grep 全仓 + `#[cfg(test)]` 边界 + 算术逐项走通）

### [low] `simulation` 的预算/缓存与 `prediction` 的 `PredictionCalibration` 全是零构造死类型；v4 §61/§137 的候选预算没有任何执行点 ——（新发现）
- **位置**：`crates/yunxi-core/src/world_model/simulation.rs:252-310`（`SimulationBudget`）、`:312-395`（`SimulationCache` + `SimulationCacheEntry`）、`crates/yunxi-core/src/world_model/prediction.rs:425-454`（`PredictionCalibration`）
- **证据**（原文引用）：
  ```rust
  // simulation.rs:260-267
  impl Default for SimulationBudget {
      fn default() -> Self {
          Self {
              max_candidates: MAX_SIMULATION_CANDIDATES,
              max_per_root_trace: MAX_SIMULATIONS_PER_ROOT_TRACE,
          }
      }
  }
  ```
  全仓 grep（`crates/` `plugins/` `apps/`）：`SimulationCache`、`SimulationBudget`、`PredictionCalibration` 三个名字在 core 之外**只出现在 `world_model/mod.rs:137-143` 的 re-export 行**，没有任何构造点、没有 `.get(/.insert(/.observe(` 调用；宿主直接建 `SimulationBatch::new`（`plugins/model/src/yunxi/world_model.rs:1238`、`:1302`）并硬编码 2 个候选。
- **触发条件**：不触发——它们从不运行。`MAX_SIMULATION_CANDIDATES=3` 的唯一读者是 `SimulationBudget::validate`（`simulation.rs:283`），而该类型无人构造；真正生效的只有 `SimulationBatch::validate` 的 ≤2（`:419-425`）。
- **后果**：约 200 行类型学（缓存 TTL/淘汰、候选预算、滚动校准）是死代码；"每次决策 1–3 个候选、每 root trace ≤2"这条 v4 预算在实现里只剩 ≤2 一半；`WorldModel::calibration_accuracy()`（`mod.rs:596`）自带一份与 `PredictionCalibration` 等价的实现，两份定义只有一份活着。
- **建议修法**：按本仓"删零构造点抽象"的既有口径删除 `SimulationBudget`/`SimulationCache`/`SimulationCacheEntry`/`PredictionCalibration`；若打算真接上，则应在宿主的 `simulate_delivery`/`simulate_tool_recovery` 里用 `SimulationBudget` 选候选、用 `SimulationCache` 缓存（当前每轮重算）。
- **确定性**：`已复核`（grep 全仓）

### [low] `SimulationInput::validate_at` 仍然零调用者：未来时间戳校验至今没有执行点 ——（重报，已验证）
- **位置**：`crates/yunxi-core/src/world_model/simulation.rs:113-127`
- **证据**（原文引用）：
  ```rust
  /// 的模拟混进快照，而这一层没有任何办法发现它；`validate_at` 让调用方（手上
  /// 才有真正的 now）能问出这个问题。
  pub fn validate_at(&self, now: DateTime<Utc>) -> Result<(), WorldValidationError> {
      self.validate()?;
      if self.generated_at > now {
  ```
  全仓 grep `validate_at`：`simulation.rs:119` 定义处 + `crates/yunxi-core/src/arbiter.rs` 的同名无关方法；`SimulationInput::new` 的生产调用点 `plugins/model/src/yunxi/world_model.rs:1239`、`:1309` 构造后都不调它。
- **触发条件**：不触发（没有任何调用点）。`0120eae` 把永假的 `generated_at < DateTime::MIN_UTC` 换成这个方法，注释承诺"调用方手上才有真正的 now 能问出这个问题"，但调用方从未问过。
- **后果**：`WorldModelSnapshot`/`SimulationInput` 的"生成时刻不能来自未来"这条契约在实现里依旧无人执行；`world()` 那份快照会被塞进 input 并参与 `world_version` 一致性检查（`:1243-1245`、`:1314-1316`），但时钟异常时不会有任何一处报错。旧账（`docs/code-review-2026-09-16-full-tree.md` §8）把它列为"完全无引用的死函数"，现状未变。
- **建议修法**：在 `simulate_delivery`/`simulate_tool_recovery` 构造 `SimulationInput` 后紧跟 `input.validate_at(now)?`（`now` 就在手边，两行改动）；否则删掉这个方法，别留一个"看起来有校验"的假象。
- **确定性**：`已复核`（grep 全仓）

### [low] `TimeInterval::overlaps` 对"单端开放且互不相交"的区间返回 `true`，与自己的注释相反 ——（重报，已验证）
- **位置**：`crates/yunxi-core/src/world_model/temporal.rs:128-136`
- **证据**（原文引用）：
  ```rust
  /// Does this interval overlap `other`?
  #[must_use]
  pub fn overlaps(&self, other: &TimeInterval) -> bool {
      match (self.start, self.end, other.start, other.end) {
          (Some(a1), Some(a2), Some(b1), Some(b2)) => a1 <= b2 && b1 <= a2,
          // open intervals overlap everything except strictly-before/after.
          _ => true,
      }
  }
  ```
- **触发条件**：`a = [10:00, None)`、`b = (None, 09:00]`（或反向）时走 `_ => true`；两者交集为空，注释明说要排除"strictly-before/after"，代码没有实现这个例外。
- **后果**：任何按 `overlaps` 做时间筛选的调用方会把明确不相交的两段判成重叠。当前**零调用者**（全仓 grep `overlaps` 只有定义处），所以是潜在 API 缺陷而非现网错误。
- **建议修法**：把 `_` 拆成可判定的组合：`(Some(a1), _, _, Some(b2)) if a1 > b2 => false`、`(_, Some(a2), Some(b1), _) if a2 < b1 => false`，其余才 `true`；并给该函数补一条两断言用例。
- **确定性**：`已复核`（代码路径 + 反例构造），影响面 `报告`（无调用者）

### [low] `relation_between` 的 `_ => Overlaps` 默认臂吞掉多种**不相交**组合，给出错误的时间关系 ——（新发现）
- **位置**：`crates/yunxi-core/src/world_model/temporal.rs:164-197`（默认臂在 `:195`）
- **证据**（原文引用）：
  ```rust
  // temporal.rs:190-195（默认臂）
  (Some(point), None, Some(anchor), Some(anchor_end))
      if anchor <= point && point <= anchor_end =>
  {
      ExpectedAt
  }
  _ => Overlaps,
  ```
- **触发条件**（两个区间只要不是"两端都闭"就走 `_`）：① `a = [t, None)`、`b = [b1, b2]` 且 `b2 < t`——实际是 `After`，返回 `Overlaps`；② `a = (None, x]`、`b = [b1, b2]` 且 `x < b1`——实际是 `Before`，返回 `Overlaps`；③ `b` 单端开放（如 `b = (None, b2]`）时，`a` 是落在 `b` 里的点也拿不到 `ExpectedAt`（`:190` 的分支要求 `b` 两端都 `Some`）。反过来说，两端都闭的那条臂本身是**完备**的：Before/After/During/Starts/Ends/Overlaps 六种组合都被覆盖，不会落进默认臂。
- **后果**：对单端开放区间（"从现在起""到某时刻为止"，正是 `TimeInterval` 允许的形状）返回的关系标签是错的；下游若按 `Before/After` 做"这件事发生在那件事之前"的判断会得到相反答案。当前**零调用者**（全仓 grep `relation_between` 只有 `world_model/mod.rs:162` 的重导出），故为潜在缺陷。
- **建议修法**：把默认臂换成显式枚举：先判"有一端是点且落在对方内 ⇒ ExpectedAt"，再判 `a` 的已知端与 `b` 的已知端定 Before/After，剩下才 `Overlaps`；或直接规定"任一区间缺端点即返回 `Overlaps`"并把注释与文档改成这个口径（但那要说明为什么单端区间不参与时序判断）。
- **确定性**：`已复核`（代码路径 + 反例构造），影响面 `报告`（无调用者）

### [low] 实体"按链接合并"分支仍非原子：`0c98387` 只改了固定 id 那一支 ——（重报，已验证，形态变化）
- **位置**：`crates/yunxi-core/src/world_model/entity.rs:509-516`（未修）对比 `:474-485`（已修）
- **证据**（原文引用）：
  ```rust
  // entity.rs:509-516 create_or_merge 的按链接命中分支——直接改 entity
  Some(entity) => {
      entity.set_confidence(proposal.confidence(), proposal.observed_at())?;
      for action in proposal.actions() {
          entity.apply(action, proposal.observed_at())?;
      }
      Ok(entity.id())
  }
  ```
  ```rust
  // entity.rs:475-477 同一文件里另一支（已改成副本-提交）
  // 一次更新里的多条动作要么全成、要么一条都不落：直接改
  // `entity` 时，第 2 条动作失败会把第 1 条已经写进去的改动
  // 留在实体上（`WorldModel::validate()` 随后可能恒假）。
  ```
- **触发条件**：`proposal.entity_id() == None`（`:498-508` 只有这种情形才可能命中 `existing`）且同 `(kind, linked_person, linked_conversation)` 实体已存在，其中有动作失败（`EntityState::apply` 的 `property.validate()` `:245` / `Clear` 的 key 校验 `:264` / 属性到顶 `:253-259`）。`set_confidence`（`:275-286`）恒 `Ok` 且先执行，所以**哪怕只失败一条动作**，`confidence`、`last_observed_at`、实体 `version` 也都已经落进去了。
- **后果**：宿主收到 `Err`（`record_entity_property` 只打一行日志，`world_sensors.rs:270` → `world_model.rs:364`），但实体的置信度/新鲜度/版本已经被推进到本次"被拒"的更新上——与同文件另一支的承诺（"要么全成、要么一条都不落"）不一致。当前生产唯一调用点是 `world_sensors.rs:270` 的**单动作** `Set`（`EntityKind::Resource, None, None`），故实际不可达，属潜伏。
- **建议修法**：把 `:509-516` 与 `:474-485` 统一成同一个"克隆 → 全部动作 → 提交"辅助函数（一处实现，两个分支都调），这样以后加多动作调用点不会再踩。
- **确定性**：`已复核`（代码链 + git `0c98387` 只覆盖 `apply()` 的 fixed-id 分支）

### [low] 因果"候选"通路在生产路径零生产者；`MAX_EVIDENCE_REFS` 是零读者常量，`evidence_refs` 无上限 ——（新发现）
- **位置**：`crates/yunxi-core/src/world_model/causal.rs:422-453`（`add_proposal`）、`:231` 与 `:432-441`（证据合并，无长度校验）、`crates/yunxi-core/src/world_model/common.rs:11`
- **证据**（原文引用）：
  ```rust
  // causal.rs:432-434（只去重，不设上限）
  let mut evidence = existing.evidence_refs.to_vec();
  evidence.extend(proposal.evidence_refs.to_vec());
  evidence = dedupe(evidence, "causal evidence", true)?;
  ```
  ```rust
  // common.rs:11
  pub const MAX_EVIDENCE_REFS: usize = 32;
  ```
  生产路径：`plugins/model/src/yunxi/world_model.rs:1027` 建 proposal（`evidence_refs: vec![]`）→ `:1042 promote_candidate` → `:1050 add_causal_relation`，**从不经过 `add_proposal`**；全仓 grep `add_causal_proposal` 只有 `world_model/mod.rs:542` 的定义处。`MAX_EVIDENCE_REFS` 全仓读者只有 `mind/belief.rs`（用的是 `mind/common.rs` 自己的同名常量 16），`world_model` 侧零读者。
- **触发条件**：任何未来/宿主侧调用 `CausalKnowledge::add_proposal` 的路径；每次同 fingerprint 提案合并都会把新证据追加进去。
- **后果**：① `MAX_CAUSAL_CANDIDATES=128` 与整套 candidate 去重/合并/证据累积机制在生产中永不运行（`candidates` 恒空），"反复观察才升级"这条 v4 §98 的记账实际由宿主的 `count_tool_failure` 承担；② 一旦接上，`evidence_refs` 无上限增长且每次合并做一次 O(n²) 的 `dedupe`，而声明里的 32 条上限没有任何执行点；③ `common.rs:11` 的常量是死常量。
- **建议修法**：在 `CausalRelationProposal::validate`（`:238-241`）里加 `evidence_refs.len() > MAX_EVIDENCE_REFS ⇒ TooManyItems`；同时按实际取向决定 candidate 通路是接上（宿主在证据不足时先 `add_proposal`）还是删除。
- **确定性**：`已复核`（grep 全仓 + 生产调用链）

### [low] `CausalRelation::matches_scope` 把 `ToolSpecific`/`HostSpecific` 当 `Global`：作用域谓词不自洽 ——（重报，已验证）
- **位置**：`crates/yunxi-core/src/world_model/causal.rs:187-205`（恒真臂在 `:195-197`）
- **证据**（原文引用）：
  ```rust
  match self.scope {
      CausalScope::Global
      | CausalScope::ToolSpecific { .. }
      | CausalScope::HostSpecific { .. } => true,
  ```
- **触发条件**：`CausalKnowledge::relevant(person_id, conversation_id, limit)`（`:490-505`）由 `snapshot.rs:1182` 以 `(person_id, conversation_id, limits.causal())` 调用——签名里根本没有 tool/host 参数，判不了。
- **后果**：宿主按工具写入的 `ToolSpecific { tool: tool_name }` 关系（`plugins/model/src/yunxi/world_model.rs:1032-1034`）在检索时对**任何**对象都返回，与 `Global` 无差别；"工具专属"这个区分在检索语义上是空的。与上一轮 P3 的结论一致：今天没有功能后果，因为 effect label 自带工具名（`format!("immediate_retry_of_{tool_name}")`，`:1020`），且工具恢复判定直接读 tool health 而不是因果表。`HostSpecific` 更彻底——宿主从不写这个作用域（同文件 grep：只有 `decode_causal_scope` 的反序列化分支），配合恒真臂等于双重死。
- **建议修法**：给 `matches_scope` 加 `tool: Option<&str>`/`host: Option<&HostId>` 两个参数（`None` 表示不筛），或把 `ToolSpecific`/`HostSpecific` 关系在入库时就折成 effect label 而删掉这两个变体——二选一需要产品口径，建议先拍板。
- **确定性**：`已复核`（代码 + 调用点 grep）

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| full-tree §3 尾（`temporal.rs:128-136`） | `TimeInterval::overlaps` 任一端点 `None` 即 `true`（与注释不符，无调用者） | **仍在**（本片复核：注释未改、`_ => true` 未改、仍零调用者）→ 见 finding 4 | `temporal.rs:130-136` |
| full-tree §3（`entity.rs:238-273` / `:509-516`） | 实体 merge 分支非原子（返回 Err 但 confidence/last_observed/version 已改） | **部分修复**：`EntityStateIndex::apply` 的固定 id 分支已改成副本-提交（`0c98387`），按链接分支仍非原子 → 见 finding 6 | 已修 `:474-485`；未修 `:509-516` |
| full-tree §3（`entity.rs:238-273`）后半 | `StateProperty::Set` 无时间单调性（迟到旧值可回退状态） | **仍在**：`Set` 无条件覆盖同 key 属性（`valid_from` 不比较），仅 `last_observed_at` 取 max | `entity.rs:244-262`、`:268-270` |
| full-tree §8 死代码清单 | `world_model/simulation.rs:113 validate_at` 零引用 | **仍在**（行号位移到 119）→ 见 finding 3 | `simulation.rs:119-127` |
| full-tree §3（`world_model/mod.rs:166-169`） | `TimePrecision` 未随 `world_model` 重导出 ⇒ 外部 crate 造不出 `TimeInterval`，timeline 生产恒空 | **仍在**（`pub use temporal::{...}` 仍无 `TimePrecision`）。但"生产恒空"这句我要修正：`WorldUpdate`/`TimelineEntry` 都派生 `Deserialize`，JSON 路径可以绕过类型名造出 timeline 项；实际为零生产的原因见 finding 2/§4——宿主从不构造 `WorldUpdateProposal` | `mod.rs:160-163` |
| P3 §(causal) | `matches_scope` 对 `ToolSpecific`/`HostSpecific` 恒真，"现状无功能后果" | **仍在**，结论复核一致 → 见 finding 8 | `causal.rs:195-197` |
| P3 §219 | `HostId` 是不透明标识，`"qq"` 只在举例注释与测试夹具 → 不算平台泄漏 | **仍在，判据不变**（本片独立复跑同一 grep，结论相同） | `environment.rs:18-19`、测试 `:577/654/682/692/694` |

## 3. 已确认不是问题（有价值的否定结论）

1. **平台无关性（§2.5，本片最重点）：八个文件全部干净。** 对 `qq|kivi|onebot|napcat|表情包|语音|唱歌|sticker|sing|voice|prefix|群聊|好友|"#"` 逐个 grep：生产代码里唯一的平台词是 `environment.rs:18` 的举例注释 `"qq", "cli", "desktop"`，其余命中全在 `#[cfg(test)]` 夹具（`environment.rs:577/654/682/692/694`）——与 P3 §219 同判。没有命令前缀、没有媒介分类（"语音/表情包/唱歌"一个都没有）、没有平台专属长度常量：`MAX_HOST_ID_BYTES=64`/`MAX_TOOL_NAME_BYTES=128`/`MAX_SCENE_*` 都对任何宿主成立，`SocialSceneKind` 的 `Group/Direct/Rapid` 是会话形态而非平台词。
2. **`relation_between` 的"两端都闭"那条臂是完备的**：Before/After/During/Starts/Ends/Overlaps/ExpectedAt 七种都被覆盖，不存在"漏组合落进默认臂"的情形（默认臂只吞单端开放的组合，见 finding 5）。相同区间返回 `During`（没有 `Equals` 变体）是取舍，不是漏判。
3. **`freshness_at` 的算术是安全的**：`expires_at < observed_at` 时必然先命中 `now > expires_at ⇒ Expired` 或 `now < observed_at ⇒ Unknown`，所以 `window = expires_at - observed_at` 恒非负、`window/5` 不会反向；`stale_at = expires_at - window/5 ∈ [observed_at, expires_at]`，两侧都不可能越出 `DateTime` 量程（`(4·expires + observed)/5` 的界），**没有 K6 那种 chrono 加法 panic**。唯一边界是零长窗口（`expires == observed`）在那一刻被算作 `Stale` 而非 `Fresh`，无实际影响。这个函数是活路径（`mod.rs:913/915/917` 的 `prune_expired` 靠它）。
4. **`social_scene` 的不变量在所有入口都被查**：`active/floor/speakers` 三个上限与 `floor ⊆ active_participants` 在 `SocialSceneUpdate::validate`（`:125-132`）、`SocialSceneState::validate`（`:236-242`）、`new`（`:210`）、`restore`（`:277`）、`apply`（`:333` 先校验 update，`:358` 提交后再校验自身）五处都有；字段全是私有，本文件之外无法绕过构造器改状态。乱序判据 `update.now() < self.updated_at ⇒ InvalidTimestamp`（`:339-343`）+ `touch` 同判（`:371-375`）正确：严格更早才拒，同刻重放被接受（对同一批消息的多个更新是正确行为）。
5. **`floor_interruption_cost` 确定性/边界 OK**：纯函数、无浮点 `==`、`activity_level` 非有限时取 0、结果 `clamp(0.0,1.0)`（`IdleGroup` 的 `-0.10` 不会变负）。`apply` 里 `others_holding_floor = !current_floor.is_empty()`（`:350-355`）确实无法区分"她自己拿着话头"，但生产上 `current_floor` 只由 `record_group_scene` 写入**触发消息的发送者**（`group.rs:658-663` 的 `vec![shadow_member]`），恒是"别人"⇒ 该参数语义成立；`RapidGroupChat + 未点名` 的 cost 恒 `> 0.7` 从而总是触发 `interruption_guard`（`world_model.rs:1126-1149`）是**设计如此**（该分支注释明写"rapid unaddressed… stay silent"），且 `influence_mode` 默认 `disabled`、`reply_context` 默认 `disabled`（`config/world_model.rs:51-52`）。
6. **因果检索不可能因环而不终止**：`relevant`（`:490-505`）是对 `Vec<CausalRelation>` 的一次线性 filter + `sort_by(total_cmp)` + `truncate`，没有任何图遍历/递归/`while`，A→B→A 的环在数据结构上无法表达（`cause`/`effect` 只是两个 `WorldPattern` 标签）。上限：关系 ≤64、候选 ≤128（`:16-17`，`validate` 也查）。排序用 `total_cmp` 是全序、`Vec` 顺序确定 ⇒ **确定性成立**，不受 NaN 影响（`confidence` 经 `clamp_unit` 过滤非有限值）。
7. **实体身份规则是清楚的**：无 name 参与身份——固定 id 优先（`:468-473`），无 id 时按 `(kind, linked_person, linked_conversation)` 三元组合并（`:493-508`），所以"同名不同人"不可能互撞（名字只在 `StateProperty` 里），"同人不同名"按链接合并（`:703-739` 的测试即此形态）。`MAX_ACTIVE_ENTITIES=1024`/`MAX_ENTITIES_PER_SCOPE=64` 都在 `validate` 与 `create_or_merge` 双查（`:411-417`、`:520-543`）；生产唯一实体生产者 `world_sensors.rs:270` 恒传 `(Resource, None, None)`，全仓只有一个实体键空间，两道上限今天都够不着（故未报 saturated 类 finding）。
8. **模拟/预测都有真实生产调用者**（不是死抽象）：`simulate_tool_recovery` ← `world_model.rs:985`、`simulate_delivery` ← `delivery.rs:1940`、`Prediction::new` ← `world_model.rs:963`（工具失败时 3 条影子预测）、`record_prediction_error` ← `:1107`。三条结果的去向全是日志（`kovi::log::debug!`）/状态行——这是 v4 明文规定的 shadow 阶段，不是缺陷；上限也真的封了：`SimulationBatch::validate` 卡 ≤2（`simulation.rs:419-425`）、`WorldModel::record_prediction` 卡 64 并淘汰最旧（`mod.rs:572-576`）。
9. **概率量化自洽（数值验证过）**：`PredictedOutcome::validate` 的 `(quantize(p) - p).abs() > f32::EPSILON`（`prediction.rs:152`）不会拒绝 `new` 刚产出的值——用 float32 精确模拟在 [0,1] 上取 2,000,001 个采样点，`quantize(quantize(x)) == quantize(x)` 的最大偏差是 **0.0**（单精度 eps=1.19e-7）。`quantize_probability` 对 NaN/inf 返回 0.0、`clamp_unit` 对 NaN 返回 0.0、`ProbabilityBand::from_probability` 与 `contains` 的 0.35/0.70 边界在量化格点上一致（实测 0.35→Medium、0.70→High，无缝隙）。本片八个文件里**没有 `HashMap`/`HashSet`/`rand`/`SystemTime`/`Instant::now`**，唯一系统时钟读取是 finding 1 里点名的那一处 `Utc::now()`。
10. **`common.rs` 全文干净**：`validate_unit` 先挡非有限再判区间（NaN 不会漏），`clamp_unit(NaN)=0.0`，`dedupe` 保序，文本限长同时查字节与字符数。
11. **`TimelineState` 的容量/去重语义本身没坏，只是没数据**：`push` 的去重键是 `subject + interval.start + interval.end`（`:308-312`，忽略 `precision`/`confidence`），到 256 才 `Err`（`:314-319`）、无淘汰；`entry.validate()` 挡住 `version==0`。全仓 `TimelineEntry::new`/`push_timeline_entry` 的生产调用点为 0（宿主从不构造 `WorldUpdateProposal`，见 §4），所以"到顶后永远 Err"这条今天不可达，我没有把它升级成 finding。

## 4. 未决线索（未升级为 finding）

1. **timeline 的去重键缺少时间单调性**：`:308-312` 命中同 subject+区间的旧项时直接 `*existing = entry`，晚到的旧观测（`observed_at` 更早）会覆盖新值，且 `TimelineEntry.version` 全仓没有任何自增点（恒为 `new` 写的 1）。与已报的 `observation.rs:403-421 replace_with 无时间单调性` 同形，但 timeline 零生产者 ⇒ 缺"一个真实调用方"才能定性。
2. **宿主把 `floor` 同时当成 `active_participants`**：`world_model.rs:388` 的 `let participants = floor.clone();` 与 `:395` 的 `floor` 是同一个 `vec![sender]`，于是"在场的人"= "刚说话的人"，`floor ⊆ participants` 这条不变量在该路径上恒真（形同虚设），场景快照里的 `active_participants` 语义与 core 文档（"谁在场"）不符。这是宿主调用点的口径问题，core 侧无法判对错，留给 H 片。
3. **`EnvironmentUpdate` 的去重按整结构相等**（`environment.rs:351-352`，`dedupe(..., false)`）：同一个 host/tool id、不同健康度的两条记录不算重复，`apply` 会顺序覆盖（`:507-529`）而不是拒绝；`EnvironmentState::validate` 也不查 id 唯一性。今天 `hosts` 零生产者、`tools` 每次只写一个，故不可达；一旦补上生产者需要一并决定"重复 id 是拒还是合并"。
4. **`HostState::effective_health_at` / `ToolHealth::effective_health_at` 的 `now > self.observed_at + self.ttl`（`:149`、`:250`）在 `ttl` 极大时会 chrono 溢出 panic**：构造函数只要求 `ttl > 0`（`:107-111`、`:204-208`），没有上界；生产调用点只传 `Duration::minutes(5)`，所以今天打不响。若将来 ttl 来自配置/外部输入，需要先 clamp。
5. **`[world_model]` 段在跟踪的 `bot.conf.toml` 里根本不存在**（`grep "\[world_model\]" bot.conf.toml` 无命中），即默认 `enabled=false`；`bot.conf.example.toml:664-678` 是 `enabled=true`。按 AGENTS.md，线上配置由上一版 release 继承、不在仓库里，所以本片所有"生产可达"的判断都可能随部署配置变化；要把上面几条 low 升级，先拿到线上 `[world_model]` 段（`enabled`/`reply_context`/`influence_mode`）与一次 `POST /api/config/reload` 的返回。
