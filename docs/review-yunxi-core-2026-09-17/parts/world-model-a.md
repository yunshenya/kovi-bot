# 分片：world-model-a

**覆盖**：

- `crates/yunxi-core/src/world_model/mod.rs` 1–1041（生产码逐行）+ 1043–1840（测试抽查）
- `crates/yunxi-core/src/world_model/observation.rs` 1–765（生产码逐行）+ 767–1023（测试）
- `crates/yunxi-core/src/world_model/snapshot.rs` 1–1209（全部逐行）
- `crates/yunxi-core/src/world_model/situation.rs` 1–585（生产码逐行）+ 587–895（测试）
- `crates/yunxi-core/src/world_model/update.rs` 1–169（全部）
- `crates/yunxi-core/src/world_model/ids.rs` 1–12
- 判据所必需的旁证（非本片文件，只读不改）：`crates/yunxi-core/src/world_model/{causal,entity}.rs`、
  `crates/yunxi-core/src/mind/relevance.rs`、`plugins/model/src/yunxi/{world_model,world_model_store,identity_store,core_model}.rs`

**基线**：d130798

## 1. findings

### [high] `expire_stale_situations` 的候选集把真正会卡住的状态排除在外，"修好的"那条路仍走不通 —— （重报，已验证）

- **位置**：`crates/yunxi-core/src/world_model/mod.rs:870-896`（另见 `situation.rs:437-443`、`situation.rs:82-96`）
- **证据**（原文引用）：

  ```rust
  // mod.rs:873-881
  .filter(|situation| {
      situation.kind() == kind
          && situation.is_active()
          && matches!(
              situation.state(),
              situation::SituationState::Planned | situation::SituationState::Unknown
          )
          && now - situation.updated_at() > max_age
  })
  ```
  ```rust
  // mod.rs:886-890
  if let Some(situation) = self.situations.iter_mut().find(|s| s.id() == id)
      && situation.expire(now).is_ok()
  {
      expired += 1;
  }
  ```
  ```rust
  // situation.rs:438-443 —— 守卫改用转换表
  if !can_transition(self.state, SituationState::Expired) {
      return Err(WorldValidationError::InvalidTransition { .. });
  }
  ```
  转换表（`situation.rs:82-96`）里只有 `(Planned, Expired)` 与 `(OutcomeUnknown, Expired)`，
  **没有 `(Unknown, Expired)`**。

- **触发条件**：一条情境进入 `OutcomeUnknown`（生产路径：`plugins/model/src/yunxi/world_model.rs:775-787`，
  会话闲置 > 10 分钟时把 `InProgress` 转成 `OutcomeUnknown`），然后调用唯一的维护入口
  `expire_stale_situations`（仓内唯一调用点 `plugins/model/src/yunxi/world_model.rs:660-661`）。
- **后果**：三件事同时成立，且互不补偿：
  1. `OutcomeUnknown` **永远不被选中**——候选集里没有它，而它恰恰是转换表支持的、生产上真会出现的那个状态。
     候选集里那个 `Unknown` 分支则是**死代码**：`can_transition(Unknown, Expired) == false`，`expire()` 必返回 `Err`。
  2. `OutcomeUnknown` 不是终态、`ended_at` 为空 ⇒ `is_active()` 为真（`situation.rs:376-378`），
     `status()` 仍是 `Active`（`situation.rs:370-373`），于是它永久占着该会话的一个活跃名额
     （`add_situation` 按作用域计数，`mod.rs:689-701`），也永久留在快照的"活动情境"里。
  3. 它会被渲染进回复提示词：`plugins/model/src/yunxi/world_model.rs:1372-1385` 取 `status() == Active`
     的情境 detail 并原样入提示。会话早就散了，"单聊正好聊着/当前是有来有回的群讨论"却一直挂在世界里。
  （更正上一轮的量级判断：宿主对每个会话按 kind 去重，所以"8 个名额被占满后 `add_situation` 永久
  返回 TooManyItems"这条不再容易发生；**但"永不过期 + 永久进提示词"这一半是真的**，
  且 `expire_stale_situations` 在仓内**一条测试都没有**——上一轮新加的
  `outcome_unknown_can_expire_like_the_transition_table_says`（`situation.rs:753-784`）直接调 `expire()`，
  没有经过这个函数，所以没盖住这条缝。）
- **建议修法**：候选集与守卫共用同一个判据——把 filter 改成 `can_transition(state, Expired)`
  （即 `Planned | OutcomeUnknown`，并去掉 `Unknown`），或让转换表补上 `(Unknown, Expired)`（产品口径：
  `Unknown` 是"从来没能确定过"，该不该自动过期，需要拍板）。
- **确定性**：`已复核`（候选集 → `expire` 守卫 → 转换表 → 宿主唯一调用点 → 渲染路径，逐段读过）

### [high] 生产侧从不构造带 `person_ids` 的快照上下文 ⇒ 人级观察/不确定项/因果永远进不了任何快照 —— （新发现）

- **位置**：`crates/yunxi-core/src/world_model/snapshot.rs:242-250`（裁剪谓词）、`snapshot.rs:1081-1088`（观察过滤）
- **证据**（原文引用）：

  ```rust
  // snapshot.rs:242-250
  fn matches_scope(&self, scope: WorldScope) -> bool {
      match scope {
          WorldScope::Global => true,
          WorldScope::Person { person_id } => self.person_ids.contains(&person_id),
          WorldScope::Conversation { conversation_id } => {
              self.conversation_id == Some(conversation_id)
          }
      }
  }
  ```
  ```rust
  // snapshot.rs:1084-1087
  .filter(|observation| {
      context.matches_scope(observation.scope())
          && observation.freshness_at(now) != Freshness::Expired
  })
  ```
  生产侧构造上下文时**只带会话**，从不带人：
  ```rust
  // plugins/model/src/yunxi/world_model.rs:1332-1334（回复注入的唯一入口）
  let context = yunxi_core::WorldSnapshotContext::new(chrono::Utc::now())
      .with_conversation(conversation_id);
  world.snapshot_for(&context).ok()
  ```
  而私聊消息正文记的正是 **Person 作用域**：
  ```rust
  // plugins/model/src/yunxi/world_model.rs:673-679
  record_observation(
      WorldScope::Person { person_id },
      ObservationKind::MessageReceived,
      ObservationSource::DirectUserStatement,
      content,
      None,
  );
  ```
  `with_person(` 在全仓的非测试调用点为 **0 处**（只有 `snapshot.rs:162` 的定义与 core 的两条测试
  `mod.rs:1560-1562`、`mod.rs:1785-1787`）。

- **触发条件**：任何一次真实的私聊回复（`core_model.rs:2865-2869` → `render_world_context`）。
- **后果**：`recent_observations()`（"她刚看到了什么 + 有没有相反的说法"，上一个 commit `4b555d7`
  专门接回决策回路的那条链）对**私聊消息、按人记忆摘要、人级不确定项、PersonSpecific 因果**全部为空；
  只有 `WorldScope::Global` 的观察（工具失败、预测落空、world 传感器、agent_run 事实）能进提示词。
  连带影响：`mod.rs:1528-1569` 那条"上下文里每个参与者都带出自己的因果知识"的用例守的是一条
  生产上永不执行的路径（`person_ids` 恒为空）。
- **建议修法**：两条路，需产品口径拍板——(a) 宿主在私聊上下文里补 `.with_person(sender)`（最小改动，
  但要把"人级数据只在本人的会话里可见"写进注释）；(b) core 把 `Person` 作用域也按"该人在本会话里"
  匹配（core 拿不到这层关系，得给上下文加显式映射）。推荐 (a)。
- **确定性**：`已复核`（写入作用域 → 上下文构造 → 过滤谓词 → 渲染入口，四处都读过；`with_person` 全仓 grep 为 0）

### [medium] 观察账本到上限时拒收**新**的、留住**最旧**的 —— （新发现）

- **位置**：`crates/yunxi-core/src/world_model/mod.rs:624-633`
- **证据**（原文引用）：

  ```rust
  if self.observations.len() >= observation::MAX_RUNTIME_OBSERVATIONS {
      return Err(WorldValidationError::TooManyItems {
          field: "observations",
          length: self.observations.len(),
          maximum: observation::MAX_RUNTIME_OBSERVATIONS,
      });
  }
  ```
- **触发条件**：一个 TTL 窗口内累积到 `MAX_RUNTIME_OBSERVATIONS = 4096`（`observation.rs:23`）条未过期观察。
  宿主给每条观察都设了 TTL（默认 24h，`config/world_model.rs:53`），所以窗口最长一天；私聊消息、
  消息碰撞、工具失败、world 传感器、记忆摘要都各算一条。
- **后果**：与同文件其它集合的淘汰策略相反——情境（`mod.rs:948-977`）、不确定项（`mod.rs:778-786`）、
  场景（`mod.rs:723-731`）、预测（`mod.rs:572-574`）都是"淘汰最旧的、收下新的"，只有观察是反的：
  满了之后新观察一律 `Err`，被留下的全是窗口里最旧的那批（`prune_expired` 只清已过期的，
  `mod.rs:912-913`）。调用方是 `println!` 级日志（`plugins/model/src/yunxi/world_model.rs:306-312`），
  "她刚看到的"会静默地在最需要的时候停止更新。
- **建议修法**：与其它集合统一——到上限时按 `observed_at`（或 `effective_confidence × 新鲜度`）
  淘汰最旧的一条再收新的；`MAX_RUNTIME_OBSERVATIONS` 保持为硬上限。
- **确定性**：`已复核`（上限常量 → 拒收分支 → 宿主日志路径；触发门槛较高，量级判断为"中等"）

### [low] `WorldModelSnapshot::is_empty()` 漏了 `recent_observations` —— （新发现）

- **位置**：`crates/yunxi-core/src/world_model/snapshot.rs:1001-1010`
- **证据**（原文引用）：

  ```rust
  pub fn is_empty(&self) -> bool {
      self.entities.is_empty()
          && self.situations.is_empty()
          && self.causal.is_empty()
          && self.social_scene.is_none()
          && self.temporal.is_empty()
          && self.uncertainties.is_empty()
          && self.environment.hosts().is_empty()
          && self.environment.tools().is_empty()
  }
  ```
- **触发条件**：世界模型里只有观察（`observe` 一条 Global 观察 → `snapshot_for`）。
- **后果**：函数注释自己写着"调用方（世界模型的持久化判断与测试）靠它回答'这次有没有东西要落盘'"
  （`snapshot.rs:996-1000`），而只有观察的世界会被判成"什么都没有"。上一轮刚为 `causal` 补过一次同类
  漏项（`mod.rs:1487-1525` 的回归用例），`recent_observations` 是同一类漏项。当前仓内 `is_empty()`
  的非测试调用点为 0（宿主用脏标记，`plugins/model/src/yunxi/world_model.rs:202-205`），所以定 low。
- **建议修法**：把 `self.recent_observations.is_empty()` 加进判据，并照 `causal` 那条补一个回归用例。
- **确定性**：`已复核`（判据字段逐条对过；调用方 grep 过全仓）

### [low] `WorldSnapshotLimits` 的 `observations` 既不校验、也管不住 `validate()` ⇒ 传大了必然报错 —— （新发现）

- **位置**：`crates/yunxi-core/src/world_model/snapshot.rs:64-101`、`snapshot.rs:882-889`、`snapshot.rs:1019,1097-1099`
- **证据**（原文引用）：

  ```rust
  // snapshot.rs:65-91 —— 五项各查一次上限，observations 不在其中
  for (field, value, maximum) in [
      ("snapshot entities", self.entities, limits::MAX_ENTITIES_PER_SNAPSHOT),
      ("snapshot situations", self.situations, limits::MAX_SITUATIONS_PER_SNAPSHOT),
      ("snapshot causal", self.causal, limits::MAX_CAUSAL_PER_SNAPSHOT),
      ("snapshot temporal", self.temporal, limits::MAX_TEMPORAL_PER_SNAPSHOT),
      ("snapshot uncertainties", self.uncertainties, limits::MAX_UNCERTAINTIES_PER_SNAPSHOT),
  ] {
  ```
  ```rust
  // snapshot.rs:882-889 —— 组装用上下文上限、校验却用默认上限
  let limits = WorldSnapshotLimits::default();
  if self.recent_observations.len() > limits.observations() { return Err(..); }
  ```
- **触发条件**：`WorldSnapshotContext::with_limits(WorldSnapshotLimits::new(4, 16, 8, 8, 12, 8))`
  （`observations` 无上限检查，`new` 会接受），且当前作用域内有 4 条未过期观察。
- **后果**：`build_snapshot` 按上下文上限取了 4 条（`snapshot.rs:1097-1099`），随即
  `snapshot.validate()`（`snapshot.rs:1207`）按默认上限 3 判为越界 ⇒ `snapshot_for` 返回
  `Err(TooManyItems)`，调用方拿到的是"世界模型整个不可用"（宿主的 `.ok()?` 会静默降级）。
  仓内目前无人调用 `with_limits`，所以定 low，但这是个只有踩上去才会发现的坑。
- **建议修法**：给 `observations` 补上 `MAX_OBSERVATIONS_PER_SNAPSHOT` 校验；并让
  `WorldModelSnapshot::validate()` 能拿到本次组装用的 limits（把 limits 存进快照，或让
  `validate_with_limits(&limits)` 成为唯一入口）。
- **确定性**：`已复核`（两处 limits 来源 + 组装/校验顺序逐行对过）

### [low] 实体与不确定项的 `version` 列仍是只写不读，重启后版本回退 —— （重报，已验证）

- **位置**：`plugins/model/src/yunxi/world_model_store.rs:297-306`（实体写）、`455-475`（实体读）、`362-372`（不确定项写）、`537-547`（不确定项读）
- **证据**（原文引用）：

  ```rust
  // 写：.bind(entity.version() as i64)   （store:306）
  // 读：完全没读 version，靠 new + 逐条 apply 重新累加
  let mut entity = EntityState::new(
      yunxi_core::EntityId::from_uuid(row.try_get("id")?), .. )?;
  for property in properties {
      entity.apply(&yunxi_core::world_model::EntityUpdateAction::Set(property),
                   entity.last_observed_at())?;
  }
  ```
  ```rust
  // 不确定项读：走 WorldUncertainty::new（version 被重置为 1）
  Ok(WorldUncertainty::new( .. row.try_get("note")?, row.try_get("observed_at")?, .. )?)
  ```
  对照已修好的两张表：观察走 `Observation::restore`（读 `version`，store:449）、情境走 `Situation::restore`（store:499）。
- **触发条件**：任何一次重启（`load_world` → `restore_from_parts`）。
- **后果**：`EntityStateSnapshot::version()`（`snapshot.rs:323,378-380`）报的是一个每次重启都被重算成
  "1 + 已应用属性数"的值；不确定项的 `version()` 则恒为 1。目前没有任何比较这两个版本的路径
  （`EntityUpdateProposal` 不带 `expected_version`，见 `entity.rs:314-322`），所以是契约/一致性缺陷而非功能错误。
- **建议修法**：给 `EntityState::restore(.., version)` 与 `WorldUncertainty::restore(.., version)` 各加一个
  恢复入口（与 `Observation::restore` 同形），`load_world` 改用它们。
- **确定性**：`已复核`（写入/读取两侧逐行对过，并与观察、情境两处已修形态对照）

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| 1 | `Situation::restore` 拒绝一切终态 ⇒ 重启装载整份失败 | 已修 | `situation.rs:126-159`（`assemble` 不校验）、`situation.rs:201-235`（填回 `ended_at` 后再验）；回归用例 `situation.rs:814-866` |
| 2 | `load_world` 单行坏数据整份中止 | 已修（逐行 fail-soft + 计数） | `world_model_store.rs:412-421`（说明）、`427-451`（`collect_rows` 逐行）、`587-598` |
| 3 | 影子 id 让擦除失效 ⇒ 唯一派生入口 `ShadowScope` | 已修 | `plugins/model/src/yunxi/world_model.rs:470-519`（派生入口）、`identity_store.rs:836-847`（擦除侧同源派生）、`identity_store.rs:1062-1069` |
| 4 | 会话擦除 no-op + 重建会话写回 | 已修 | `identity_store.rs:1059-1076`（提交后独立事务擦除）、`1092-1141`（成功即 `restore_from_store()`）、群侧 `1283-1324` |
| 5 | 四张表 `version` 只写不读 / 实体、观测、不确定项版本回退 | **部分仍在**：观察、情境已读回；实体、不确定项仍只写不读 | 已修 `world_model_store.rs:433-450`、`480-500`；仍在 `297-306`/`455-475`、`362-372`/`537-547`（见 finding 6） |
| 6 | `expire_stale_situations` 候选集与转换表不一致 | **仍在（换了形态）**：`OutcomeUnknown` 从"能过期但选不中"变成"选不中"，`Unknown` 选得中但必被守卫拒绝 | `mod.rs:870-896` + `situation.rs:82-96`、`437-443`（见 finding 1） |
| 7 | `ToolSpecific` / `HostSpecific` 因果作用域在检索中等于 `Global` | 仍在（非本片文件，仅复核） | `causal.rs:194-204`：`CausalScope::Global \| ToolSpecific{..} \| HostSpecific{..} => true` |
| 8 | 人级世界模型擦除 fail-open（失败只 `[WARN]`、返回 0，回执不体现失败） | 仍在（宿主侧，且已写成有意约定） | `identity_store.rs:1088-1090`（约定说明）、`1108`、`1122`、`1129`、`1136`（各处 `[WARN]` + `return 0`）、`1070`（回执拿到的就是 0） |

## 3. 已确认不是问题（有价值的否定结论）

- **快照没有跨会话文本泄漏。** `matches_scope`（`snapshot.rs:242-250`）对 `Conversation` 要求 id 精确相等，
  对 `Person` 要求显式列在上下文里；`Global` 全局可见是有意设计（工具失败/系统状态这类无归属事实）。
  逐条走过观察（`snapshot.rs:1081-1088`）、不确定项（`1147-1154`）、实体（`1023-1031`）、
  因果（`1170-1190`）、情境（`1045-1071`）：A 会话的快照拿不到 B 会话作用域的内容。
  （代价见 finding 2：反方向"该进的进不来"。）
- **擦除之后快照没有内存残留。** `erase_person`/`erase_conversation`（`mod.rs:988-1028`）按作用域
  `retain` 掉了人/会话作用域的观察、不确定项、预测、情境、场景，并顺带清掉悬空预测误差
  （`mod.rs:1032-1040`）；快照本身不缓存，每次 `snapshot_for` 现算。生产擦除路径是"SQL 删行 +
  `restore_from_store()` 重建内存"（`identity_store.rs:1140`），比内存谓词更严。
- **`observation.rs` 的"相反说法"是对称的、且不会无界增长。** `explicitly_opposes`
  （`mind/relevance.rs:112-119`）显式匹配正/负两个方向；`lexical_relevance`（`relevance.rs:91-106`）
  分母取两侧词集较小者、分子是交集，交换实参结果不变。争议读数**没有独立的冲突账本**——
  `observation_support`（`observation.rs:717-740`）每次由同作用域的观察现算，
  冲突的代价就是那两条观察行本身，受 `MAX_RUNTIME_OBSERVATIONS` 约束。
- **确定性：快照里没有哈希迭代序。** `CausalKnowledge` 用 `Vec` 存关系（`causal.rs:344-347`），
  `relevant()` 是对 `Vec` 过滤后 `sort_by`（`causal.rs:496-504`）；`build_snapshot` 里所有 `sort_by_key`
  都是稳定排序、键相等时保留插入序（`snapshot.rs:1032,1072,1137,1155`）；`HashSet` 只用于因果去重的
  成员判断，不决定顺序（`snapshot.rs:1171-1187`）。`evict_excess_situations` 的"降序删下标"
  写法也是确定的（`mod.rs:968-976`）。
- **`Situation::expire` 不会把时钟回拨的世界弄成非法状态。** `apply_transition` 在副本上改、
  验过再落（`situation.rs:416-426`），`expire` 则显式拒绝 `now < updated_at`（`situation.rs:444-448`）。
- **`observation_support` 不会把无关观察算成冲突**（`observation.rs:728-735`：只有正文相同算支持、
  `explicitly_opposes` 为真才算反对），`mod.rs:1688-1708` 有用例守着。
- **`reaffirm` 不会造出 `expires_at < observed_at`**：`later_expiry`（`observation.rs:743-751`）
  取两者较晚，而新的 `expires_at ≥ observed_at`，`validate()` 兜底（`observation.rs:374-380`）。
- **平台无关性（brief §2.5）：本片 6 个文件没有宿主词汇。** `mod.rs:6` 只是文档里写"不依赖 QQ/Kovi/OneBot"；
  `mod.rs:1810` 用 `HostId::new("qq")` 只出现在 `#[cfg(test)]` 里当样本串，`HostId` 本身是不透明标识
  （已判定不是问题）。没有命令前缀、没有媒介分类。

## 4. 未决线索（未升级为 finding）

- **被擦除者的内容可能以"会话作用域"存活。** core 的 `erase_person` 只按作用域删人级记录
  （`mod.rs:993-998`），`Conversation`/`Global` 作用域里"提到这个人"的文本不动；宿主的 SQL 谓词
  同样只带"该人的私聊会话"（`identity_store.rs:800-817` 只收 `kind = 'direct'`，`1064-1069` 拼谓词），
  群会话不在其中。要把它定性成隐私残留，还缺一条证据：**生产上能产生一条 `scope = Conversation(群)`、
  正文含被擦除者内容的世界模型观察行**。我查到的 `observe_world_fact` 两个调用点
  （`agent_runs.rs:500`、`world_sensors.rs:254`）传的都是 `MemoryScope::Global`，群消息根本不写观察
  （`record_private_message` 只服务私聊）。缺的证据：某条路径以 `MemoryScope::Conversation(群)` 调
  `observe_world_fact`，或别的写入者写会话作用域的自由文本（目前只有 `record_collision` 的固定文案）。
- **`WorldModel::apply` 的批次不是原子的。** 校验阶段全过、变更阶段却可能中途失败：
  `mod.rs:814-841` 对每个 update 用 `?`，容量类错误（`observe` 的 4096、`add_situation` 的作用域上限、
  实体上限）都发生在**变更期**，于是"前几条已落、后面的没落、整体返回 `Err`"。调用方若按"整批失败"
  重试，`Timeline`/`Uncertainty`/`SituationNew` 这类非幂等追加会翻倍。没有升级成 finding 的原因：
  全仓找不到 `WorldUpdateProposal` 的非测试调用点（`grep WorldUpdateProposal` 只命中定义与测试），
  今天的生产路径都是直接调单个 mutator。若将来接线，需要先定这条契约（要么先算容量、
  要么改成"先克隆再整体替换"）。
- **情绪/文本类淘汰的"口径"未验证。** `add_uncertainty` 淘汰 `observed_at` 最小的那条
  （`mod.rs:778-786`），而不确定项**没有去重、也没有"再确认"入口**（同一 scope+type+note 会重复入库，
  每次都算新的一条）。仓内 `add_uncertainty` 的非测试调用点为 0（只有 `world_model_store.rs:537` 的装载），
  所以我没有把它写成 finding；等宿主开始写不确定项时，需要先回答"同一条不确定项重复上报该不该合并"。
