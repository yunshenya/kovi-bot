# 分片：mind

**覆盖**（逐行读完；基线 `536ee99349241e82de7a445534c7710df07f92b3`，行号为当前文件）
- `crates/yunxi-core/src/mind/mod.rs` 1–179（全）
- `crates/yunxi-core/src/mind/ports.rs` 1–278（全，10 个 trait / 27 个方法逐个核对生产调用点）
- `crates/yunxi-core/src/mind/in_memory.rs` 1–880（全）
- `crates/yunxi-core/src/mind/agenda.rs` 1–648（全）
- `crates/yunxi-core/src/mind/belief.rs` 1–530（全）
- `crates/yunxi-core/src/mind/common.rs` 1–240（全）
- `crates/yunxi-core/src/mind/curiosity.rs` 1–249（全）
- `crates/yunxi-core/src/mind/decision.rs` 1–284（全）
- `crates/yunxi-core/src/mind/episode.rs` 1–169（全）
- `crates/yunxi-core/src/mind/interest.rs` 1–246（全）
- `crates/yunxi-core/src/mind/open_question.rs` 1–223（全）
- `crates/yunxi-core/src/mind/preference.rs` 1–179（全）
- `crates/yunxi-core/src/mind/reflection.rs` 1–289（全）
- `crates/yunxi-core/src/mind/relevance.rs` 1–303（全，含 `mod tests`）
- `crates/yunxi-core/src/mind/self_evidence.rs` 1–326（全，含 `mod tests`）
- `crates/yunxi-core/src/mind/self_model.rs` 1–1618（全，含 `learned_limitation_tests`）
- `crates/yunxi-core/src/mind/snapshot.rs` 1–1000（全，含 `mod tests`）
- `crates/yunxi-core/src/mind/reliability_tests.rs` 1–72（全）
- `crates/yunxi-core/src/mind/tests.rs` 1–2285（**抽查**，见 §4.8：`:112-152`、`:273-340`、`:497-700`、`:762-880`、`:891-1180`、`:1291-1373`、`:1376-1470`、`:1572-1700`、`:1770-1840`、`:1912-2130`、`:2253-2285`）
- 跨文件取证（只读，均标行号）：`plugins/model/src/yunxi/{mind_runtime.rs, mind_store.rs, mod.rs, bridge.rs}`、`crates/yunxi-core/src/{runtime/mod.rs, memory/consolidation.rs, calibration.rs, expression_drive.rs, thought.rs, motivation/open_loop.rs, world_model/observation.rs}`
- 只读探针（**未改动仓库任何文件**，写在 `/tmp/mindprobe/`，用 `target/debug/deps/libyunxi_core-fad4256b4a75e835.rlib` 编译）：finding 1 的两条触发路径均实测复现。

## 1. findings

### [high] 自我看法的两条"攒满就报错"上限会把**整次反思永久打死**，且不自愈（新发现，已实测复现）

- **位置**：`crates/yunxi-core/src/mind/self_model.rs:385-391`（证据上限，硬错误）、`self_model.rs:226-236`（新建路径**没有** 16 条上限的前置检查）、`self_model.rs:937-943`（装配时按 16 条拒绝）、`crates/yunxi-core/src/mind/self_evidence.rs:134-146`（每次反思都会为同一句话产生一条观察）、`self_evidence.rs:120-130`（文档承诺的 `limit` 参数在签名里**不存在**）、`plugins/model/src/yunxi/mind_runtime.rs:3545-3557` → `:2693`（`advance_self_model(..)?` 的收尾）→ `:2380` → `:1428-1433`（错误一路 `?` 上抛）、`mind_runtime.rs:2411/:2415`（成功收尾被跳过）
- **原文**：
  ```rust
  // self_model.rs:385-391（第 17 条证据直接报错，没有淘汰、没有截断）
  if self.evidence.len() >= MAX_SELF_BELIEF_EVIDENCE {
      return Err(MindValidationError::TooManyItems {
          field: "self belief evidence",
          length: self.evidence.len() + 1,
          maximum: MAX_SELF_BELIEF_EVIDENCE,
      });
  }
  ```
  ```rust
  // self_evidence.rs:120-130：文档说的 limit 在实现里没有——那道"别一次摊十几条"的闸门不存在
  /// `limit` 是每轮最多产出几条——**防止一次反思把一整张标定表摊成十几条自我看法**。
  #[must_use]
  pub fn self_belief_observations(
      calibration: &CalibrationLedger,
      efficacy: SelfEfficacyEvidence,
      now: DateTime<Utc>,
      tuning: SelfEvidenceTuning,
  ) -> Vec<SelfBeliefObservation> {
  ```
  ```rust
  // mind_runtime.rs:2379-2381：这一行的 `?` 把错误抛出 process_reflection
  if should_create_episode {
      self.consolidate_self_model(&input).await?;
  }
  ```
- **因果链（触发 a：同一条看法攒满 16 条证据）**：`unfinished_tasks >= 3` 之后（计数是**单调**的：宿主 `fetch_max`，`mind_runtime.rs:589-595`；core `saturating_add`，`runtime/mod.rs:2557-2561`）→ 每一次反思 `self_belief_observations` 都产出同一条固定陈述（`self_evidence.rs:134-146`，`UNFINISHED_STATEMENT` 是常量）→ `apply_self_belief_observation` 按 key 命中已有看法并 `revise`（`self_model.rs:218-222`）→ 第 17 次 `revise` 在第 385 行返回 `Err` → `with_consolidated_limitations_and_beliefs`（`:780-782` 的 `?`）→ `advance_self_model`（`mind_runtime.rs:3551`）→ `consolidate_self_model` 里那次调用的 `?`（`:2693`）→ `process_reflection` 的 `?`（`:2380`）→ `process_next_reflection` 只记 `reflection_failures` 与一条 warn（`:1428-1433`）。因为返回的是 `Err`，**`:2411 record_reflection_success` 与 `:2415 recent_events.remove_through` 都不执行** ⇒ `last_reflections` 不更新（`reflection_due` 恒真）⇒ 同一个作用域、同一批事件在下一个 tick 再次入队 ⇒ 再次在第 385 行失败。库里那条看法停在 16 条证据上（第 17 次 `put` 根本没走到），所以**重启也救不回来**（进程重启只让计数回零，攒到 3 之后照旧）。
- **实测**（只读探针，`/tmp/mindprobe/probe.rs`，`efficacy.unfinished_tasks = 3`，连续跑 20 轮）：
  ```
  round 16: OK   version=17 beliefs=1 first_evidence=16
  round 17: ERR  self belief evidence contains too many items: 17, maximum 16
  round 18: ERR  ... round 20: ERR   ← 永不恢复
  ```
- **触发 b（一次反思产出 >16 条不同陈述）**：`self_belief_observations` 对 `CalibrationLedger` 的**每一个**作用域各产出一条 `我在「X」上判断得准`（`self_evidence.rs:165-194`），而实现里没有任何条数上限（见上引 120-130）；`apply_self_belief_observation` 在 push 前**没有** `MAX_SELF_BELIEFS` 检查（对比 `with_self_belief` 的 `:1014-1020` 是有检查的），于是第 17 条在 `validate` 处炸掉。实测（`/tmp/mindprobe/probe2.rs`，20 个作用域读数 0.95）：
  ```
  restored = 20 / observations = 20
  ERR  self beliefs contains too many items: 20, maximum 16
  ```
- **后果**：到达任一上限后，这个作用域的反思**永久失败**——自我模型（traits/values/limitations/看法）冻结、`form_stances`（`:2394`，在 2380 之后）从此不再执行、指标不再增长；同时每次失败仍会做一遍写库工作（`:2358-2360` 的记忆巩固与 `:2361-2376` 的议程衰减都在这行之前；每次 `consolidate_retry` 还会用新 `EpisodeId` 再插一条同内容 episode，`:2319-2337`），形成 tick 级的持续写入。
- **为什么算问题**：`SelfBelief::revise` 的注释（`self_model.rs:366-373`）承诺的是"低置信度看法更容易被修正"，但代码把它实现成"证据攒到 16 就永久拒收"；这与 `6c8fa27` / 昨天修的 `put` 版本账是同一形态——**一个不可自愈的静默冻结**，而且失败只在 `mind_runtime.rs:2709` 记 `debug`（那是 `put` 失败分支），真正的失败在 `:1432` 只有一条 warn。
- **建议**：① 证据到顶时**淘汰最旧的一条再收新的**（或按可靠度淘汰），不要报错——报错等于把"她对自己的看法"钉死；② `apply_self_belief_observation` 在 push 前补 `MAX_SELF_BELIEFS` 检查，满了就按"离门槛最远优先"丢尾部，别让 `validate` 兜底；③ 把 `self_belief_observations` 文档里承诺的 `limit` 真的实现出来并让调用方传入；④ `process_reflection` 里把自我模型巩固与整轮成败解耦（它有自己的 `put` 失败兜底，不该用 `?` 拖垮整轮）。
- **确定性**：`已复核 + 实测`（两条触发路径都跑出 Err，且第 17 轮之后不再恢复；逐行链：自增/上限/上抛/收尾跳过）

### [medium] `EpisodeStore` 在生产里**零调用**：情节只有写侧、没有任何读者（新发现）

- **位置**：`crates/yunxi-core/src/mind/ports.rs:201-210`（trait 全部两个方法）、实现 `in_memory.rs:660-708` / `plugins/model/src/yunxi/mind_store.rs:1754`；唯一调用点都在测试里：`mind_store.rs:2945`（该文件 `#[cfg(test)]` 起点在 `:1976`）、`mind_runtime.rs:5850/:6029/:7059`（该文件 `mod tests` 起点在 `:4256`）
- **原文**：
  ```rust
  pub trait EpisodeStore: Send + Sync {
      fn put<'a>(&'a self, episode: &'a Episode) -> MindStoreFuture<'a, Episode>;

      fn list_recent<'a>(
          &'a self,
          scopes: &'a [MindScope],
          since: DateTime<Utc>,
          limit: usize,
      ) -> MindStoreFuture<'a, Vec<Episode>>;
  ```
- **因果链**：生产写入情节的唯一路径是 `proposal.episodes` → `MindConsolidationStore::apply` 的事务（`mind_store.rs:1857-1866` 自己插表，不经过 `EpisodeStore::put`）；宿主的升格用的是**同一批内存里那份** `proposal.episodes.clone()`（`mind_runtime.rs:2768` → `:2820 promote_episodes_into`）。读侧：`list_recent` 在生产里没有任何调用者，`MindSnapshot` 也没有 episodes 字段（`snapshot.rs:402-424` 只有 self_model/beliefs/preferences/interests/open_questions/agenda/reason_tags/…），表里的读只有清理任务（`mind_store.rs:346-395` 的 DELETE）与测试。于是 `yunxi_episodes` 是**只写不读**的：她"经历过什么"的持久副本没有任何消费者，`mod.rs:1-4` 宣称的"durable, retrieved as a bounded snapshot"对情节这一域不成立。
- **同类（同一性质，一并列出）**：`BeliefStore::put`、`PreferenceStore::put`、`InterestStore::put`、`OpenQuestionStore::put`、`EpisodeStore::put` 这 5 个单记录写口在全仓生产代码里**零调用**（逐个核对：按字段名 `.beliefs/.preferences/.interests/.open_questions/.episodes` 的多行/单行调用点全部落在 `#[cfg(test)]` 段；UFCS 形式 `Trait::put` 在生产只出现在 `mind_store.rs:2486-2917`，也在测试段内）。写侧实际全部走 `MindConsolidationStore::apply`。对比之下 `AgendaStore::put`（`mind_runtime.rs:2373/3433`）、`CuriosityStore::put`（`:3192`）、`SelfModelStore::put`（`:2696`）有真实生产调用者。
- **为什么算问题**：这是简报 §3 点名的最高产形态——端口/机制齐全、实现与测试都齐、生产上没有消费者。它还不是纯"死代码"：`port` 是宿主必须实现的面，没有人调用就没人能发现某个后端在这几个方法上写错了。
- **建议**：二选一并写清楚口径——① 让"跨批记得发生过什么"真的接上（`list_recent` 进某个读取路径，或给 `MindSnapshot` 一个情节域）；② 明确 `EpisodeStore` 只是测试/迁移口，删掉 trait 与两处实现（或文档里标注"生产不经过"），别让它看起来是活的。
- **确定性**：`已复核`（全仓 grep：`list_recent`、`EpisodeStore::`、六类 `put` 的字段式与 UFCS 式调用点逐个回到其所在文件的测试起点核对过）

### [low] `MindServices.data_erasure` 零读者：唯一的读者是 core 自己的测试（新发现）

- **位置**：字段 `crates/yunxi-core/src/mind/ports.rs:238`（构造 `:275`、约束 `:262`）；唯一读点 `crates/yunxi-core/src/mind/tests.rs:1827-1831`
- **原文**：
  ```rust
  pub consolidation: Arc<dyn MindConsolidationStore>,
  pub data_erasure: Arc<dyn MindDataErasure>,
  ```
  ```rust
  // tests.rs:1827-1831 —— 全仓唯一一处经由 bundle 调擦除的代码
  services
      .data_erasure
      .erase_person(person)
      .await
      .expect("erase person");
  ```
- **因果链**：生产擦除走宿主全局句柄 `MIND_STORE`（`plugins/model/src/yunxi/mod.rs:1414-1427`：`MindDataErasure::erase_person(store.as_ref(), ..)`），从不经 `MindServices`。全仓 grep `\.data_erasure` 只有上面那一处（在测试文件里）。后果：`MindServices::from_store`（`ports.rs:251-277`）要求每个后端都实现 `MindDataErasure`，但这个"配对服务"在运行时永远用不到；换一个装饰过的 store 塞进 bundle，擦除仍会打到全局那个句柄上，而 bundle 的字段对此毫无约束。今天两个句柄指向同一个 `Arc`，所以不产生错误结果，属一致性缺口。
- **建议**：要么让宿主的擦除走 `MindServices.data_erasure`（那才是 bundle 的语义），要么把这个字段与 `from_store` 的对应约束去掉。
- **确定性**：`已复核`（全仓 grep `\.data_erasure` + 生产擦除路径逐行）

### [low] `MindSnapshot.reason_tags` 既没有生产者也没有读者（新发现）

- **位置**：字段 `crates/yunxi-core/src/mind/snapshot.rs:416-417`、装配处 `snapshot.rs:905-909`、访问器 `:567-570`、上限校验 `:502-506`
- **原文**：
  ```rust
  // snapshot.rs:905-909 —— 生产唯一的 MindSnapshot::new（:901）在这里恒传空
                  interests,
                  open_questions,
                  agenda,
                  Vec::new(),
                  request.influence_mode,
  ```
- **因果链**：`MindSnapshotStoreProvider::snapshot`（`:821-915`）把 `reason_tags` 写死成 `Vec::new()`，宿主 `MindRuntime` 也没有别的构造点（`MindSnapshot::new` 的生产调用点全仓只有 `snapshot.rs:901`，其余命中在 `runtime/mod.rs` 的测试段与 `mind/tests.rs`）。读侧同样为零：`.reason_tags()` 的命中全是 `MindDecisionProjection::reason_tags`（另一个类型，`decision.rs:217`）与宿主对它的渲染（`mind_runtime.rs:731/:867`、`core_model.rs:3020/:3058`），没有一处读 `MindSnapshot::reason_tags`。于是 `MAX_SNAPSHOT_REASON_TAGS`（`:21`）与 `:502-506` 那段校验是死判据，`MindReasonTag` 这条通道在快照里从不出现。
- **建议**：把宿主已有的 `MindReasonSnapshot`（`mind_runtime.rs:368/:632/:693`）接进快照，或删掉 `MindSnapshot` 的这个字段（理由词表本身在投影里是活的，不必删）。
- **确定性**：`已复核`（构造点与读点双向 grep）

### [low] `decision.rs` 的五个"多容易开口"门槛与打分权重是私有常量，不在任何参数表里（新发现，契约 6）

- **位置**：`crates/yunxi-core/src/mind/decision.rs:7-11`（五个门槛）、`:60`（`confidence >= 0.7 && stability >= 0.5` 与 `:67` 的 `take(3)`）、`:270-272`（`agenda_score` 权重）；同类还有 `agenda.rs:328`（`* 0.25` 保护底线）、`agenda.rs:416-418`（`rank_score` 权重）、`in_memory.rs:853-870`（四个打分函数）
- **原文**：
  ```rust
  const MIN_QUESTION_SALIENCE: f32 = 0.65;
  const MIN_AGENDA_RESUME_SCORE: f32 = 0.62;
  const MIN_DUE_AGENDA_SCORE: f32 = 0.45;
  const MIN_INTEREST_ACTIVATION: f32 = 0.72;
  const MIN_INTEREST_AFFINITY: f32 = 0.45;
  ```
- **因果链**：这五个数直接决定 `MindDecisionProjection::for_input` 把 disposition 抬成 `AskQuestion`/`ResumeAgenda`/`ChangeTopic`（`:122/:148/:174`）——也就是**她要不要开口、开哪个话头**，与 `CognitiveParameters::expression_threshold` 是同一类判据。但 `decision` 是私有 `mod`（`mod.rs:110`），这些常量既没有参数表、也不可配置：宿主把 `cognitive` 调一遍完全影响不到它们。同一 crate 里 `expression_drive.rs:14` 与 `lib.rs:85` 都写着"所有'她多容易开口'的数字集中在 `CognitiveParameters`"，两条判据表因此分居两处、互不影响。
- **为什么算问题**：契约 6 的正面违反，且不是"看起来可疑"——`InterestTuning`/`SelfEvidenceTuning`/`MindSnapshotLimits` 证明这个仓库在 mind 域里是会为这类数字建表的，唯独决定 disposition 的这五个没有 owner。
- **建议**：给 mind 侧决策建一张 `MindDecisionTuning`（默认值就是现在这五个数），挂进 `MindConfig`／`CognitiveParameters`；打分权重（`agenda_score` 0.55/0.45、`rank_score` 0.45/0.4/0.15）一并收进去。
- **确定性**：`已复核`（五个常量的每个使用点 + `decision` 模块的可见性 + `CognitiveParameters` 字段表）

### [low] `list_recent` 的并列次序仍由 `HashMap` 迭代序决定——7 处里唯一漏掉的一处（重报，已验证）

- **位置**：`crates/yunxi-core/src/mind/in_memory.rs:703`
- **原文**：
  ```rust
  values.sort_by_key(|episode| std::cmp::Reverse(episode.occurred_at()));
  values.truncate(limit);
  ```
- **因果链**：同一批反思写下的多条 episode 共用 `occurred_at`（`mind_runtime.rs:2332-2335` 用 `recent_events.last()` 的时刻），排序键完全并列；`values` 来自 `HashMap::values()`（`:694-702`），进程级随机种子 ⇒ 两次运行留下不同的前 N 条。昨天报的 7 处里，另外 6 处本轮都已加上"先按 id 排一遍"（`:263`、`:339`、`:411`、`:494`、`:575`、`:652`，注释都写着"2026-09-18 第 5 项"），只有这一处没跟着改。影响面：`list_recent` 在生产没有调用者（见 finding 2），所以只在测试/参考实现上兑现。
- **建议**：与另外 6 处同形补一行 `values.sort_by_key(|episode| episode.id());`，或按 finding 2 的决定删掉这个方法。
- **确定性**：`已复核`（6 处已修点与这一处的原文对比）

### [low] 测试 `scenario_j_self_identity_is_identical_across_host_contexts` 仍是恒等式（重报，已验证）

- **位置**：`crates/yunxi-core/src/mind/tests.rs:789-798`
- **原文**：
  ```rust
  fn scenario_j_self_identity_is_identical_across_host_contexts() {
      let kovi_host = active_snapshot(&[], &[], &[], &[], &[]);
      let cli_host = active_snapshot(&[], &[], &[], &[], &[]);
      let kovi_identity = kovi_host.self_model().expect("Kovi self model").identity();
      let cli_identity = cli_host.self_model().expect("CLI self model").identity();

      assert_eq!(kovi_identity, cli_identity);
  ```
- **因果链**：两个变量是同一次函数调用、同一组实参，没有任何宿主维度进入 `active_snapshot` ⇒ 即便哪天 `seed_yunxi` 真按宿主返回不同身份（正是用例名声明要守的事），这条断言照样绿。本轮唯一的变化是末尾多了一行 `assert_eq!(kovi_identity.name(), "芸汐")`（`:797`）——那是真断言，但与 `:876-890` 的 `self_model_identity_carries_no_technical_claims` 重复，没有补上"跨宿主"这一维。
- **建议**：给 fixture 加一个真实来源维度，或删掉这条、把 `name` 断言并进 `:876` 那条。
- **确定性**：`已复核`（读通 fixture `active_snapshot` 的定义与两个调用点的实参）

### [low] `with_self_belief` 命中同一句话时整体替换，已有证据与修订痕迹一起丢（重报，已验证；当前零生产调用者）

- **位置**：`crates/yunxi-core/src/mind/self_model.rs:1001-1025`（替换在 `:1012`）、`self_model.rs:281-285`（`SelfBelief::new` 造出零证据看法）
- **原文**：
  ```rust
  match beliefs
      .iter()
      .position(|current| current.key() == belief.key())
  {
      Some(index) => beliefs[index] = belief,
  ```
- **因果链**：任何调用方用 `SelfBelief::new(..)` 造一条与已有看法同 key 的看法再 `with_self_belief`，就把一条最多 16 条证据、带 `confidence_trail` 的看法换成零证据的新看法——正是契约 4 要防的"没有出处的分数"（快照 `snapshot.rs:151-155` 只校验 statement/value/confidence，不要求证据在场）。**新事实**：该入口现在在全仓生产代码里**零构造点**（`with_self_belief`/`revise_self_belief`/`SelfBelief::new` 的命中只有 `self_model.rs` 自己的测试），生产走的是 `apply_self_belief_observation`（`:211-237`，两条路径都先 `revise` 再落），所以是潜伏缺陷，接线时才兑现。
- **建议**：让 `with_self_belief` 只负责首次形成（已有同 key 时返回 Err 或转 `revise`），或在替换分支保留原 `evidence` 与 `confidence_trail`。
- **确定性**：`已复核`（替换分支 + 全仓构造点 grep）

## 2. 旧 finding 复核表

| 旧 finding（一句话） | 来源文件 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| 自我模型一次巩固自增 2~3 版 ⇒ traits/values 与"学到的局限"永久无法落库 | `mind-a.md` §1 / P3 §44 | **已修** | `self_model.rs:765-784`（单次 `assembled_with`）、`self_model.rs:836-859`；宿主单次调用 `mind_runtime.rs:3551`；测试 `self_model.rs:1358`、`:1577` |
| `SelfBelief` 零构造点、快照字段零读者（动态那一半两头都断） | `mind-a.md` §2 | **已修** | 生产者 `self_evidence.rs:125`、`self_model.rs:765-784`；宿主 `mind_runtime.rs:3545-3557`；快照 `snapshot.rs:89-90` + `:106-116` |
| `with_self_belief` 整体替换会清空证据与修订痕迹 | `mind-a.md` §3 | **仍在**（零生产调用者） | `self_model.rs:1008-1012`（见 finding 8） |
| 生产情节 `emotional_weight` 恒 0、`source` 恒 Reflection | `mind-a.md` §4 | **仍在** | `mind_runtime.rs:2326`（`0.0`）、`:2331`（`MindSource::Reflection`） |
| `InnerAgenda` 零生产构造点（上限/淘汰/排序都不生效） | `mind-a.md` §5 | **仍在** | `agenda.rs:458-632`；全仓唯一构造 `mind/tests.rs:1334`，导出 `mod.rs:142-145` |
| core 硬编码宿主命令前缀 `#` | `mind-a.md` §2 / P-C | **已修** | `decision.rs:81-90` 只剩说明注释；判据测试 `tests.rs:112-152` |
| `InMemoryMindStore` 缺 Postgres 的 `(scope_key, dedupe_key)` 唯一性 | `mind-b.md` §2 / P3 §158 | **仍在** | `in_memory.rs:793-832`（只按 id 判） |
| `InMemoryMindStore` 检索排序与生产 Postgres 不是同一条 | `mind-b.md` §1 | **仍在** | `in_memory.rs:853-870`（加权和）vs `mind_store.rs` 的 `ORDER BY` |
| 并列分数处"取前 N"由 `HashMap` 迭代序决定 | `mind-b.md` §1 | **部分已修**（6/7） | 已修 `in_memory.rs:263/339/411/494/575/652`；未修 `:703`（见 finding 6） |
| `MindSnapshotRequest::for_person` 在 core 内读系统时钟并生成随机 id | `mind-b.md` §1 | **已修** | 该函数已不存在；`mind/` 生产代码零 `Utc::now()` |
| 测试 `scenario_j_...` 是恒等式 | `mind-b.md` §1 | **仍在** | `tests.rs:789-798`（见 finding 7） |
| `in_memory` 容量上限被巩固路径绕过（`apply` 只对 episodes 查） | `mind-b.md` §2 | **仍在** | `in_memory.rs:59-142`（只有 `:120-126` 查 episodes）、`:834-842` |
| `curiosity.rs expire_if_due` 零调用者、两后端都不看 TTL 于 `find_open_by_key` | `mind-b.md` §2 | **仍在**（且 `CuriosityStatus::Expired`/`Dropped` 在生产零生产者） | `curiosity.rs:181-187`；唯一调用 `mind/tests.rs:1303`；生产转态只有 `mind_runtime.rs:2076`(Resolved)、`:3345`(Asked) |
| 巩固计划无批内去重 / `memory_trace` 两处 | `mind-b.md` §1 | **不在本片**（`memory/consolidation.rs`、`memory_trace.rs`） | — |

## 3. 已修复确认

1. **自我模型的版本账**（昨天唯一的高危）：现在只有一个 `assembled_with` 自增点，宿主 `advance_self_model` 也只调一次 `with_consolidated_limitations_and_beliefs`（`mind_runtime.rs:3551-3557`）。探针实测每轮 `version` 恰好 +1（16 轮里 `2..=17`），与 `put` 的 `expected + 1` 契约一致。
2. **`SelfBelief` 的断链**：生产已有生产者（`self_evidence.rs` 的两路读数 + `mind_runtime.rs:3545`）、有快照出口（`snapshot.rs:106-116`）、宿主有读者（`mind_runtime.rs:3448` 那条通道与 `:2689` 的 self-efficacy cell）。昨天报的"整条是断的"不再成立。
3. **`MindSnapshotRequest` 里的时钟**：`for_person` 与它的 `Utc::now()`/`EventId::new()` 已随该函数一起消失，两个现存构造口都用 `event.occurred_at()`（`snapshot.rs:689`）。
4. **core 的 `#` 前缀**：`decision.rs` 里只剩解释性注释（`:81-86`），判据改由 `visible_reply_allowed` 表达，并有正反两条断言钉住（`tests.rs:125-151`）。

## 4. 已确认不是问题（有价值的否定结论）

1. **契约 4 在生产路径上成立**：`SelfBelief` 的 `value/confidence/evidence/updated_at` 四要素只在 `revise` 一处同时改（`self_model.rs:410-419`：`value`、`confidence`、`evidence.push`、`confidence_trail.record`、`updated_at`、`version` 一次写全）；新建路径 `apply_self_belief_observation`（`:224-233`）先以中性值、零把握 `SelfBelief::new`，再走**同一个** `revise` 把证据落上——不存在"零证据却带着 value 的看法"（`revise` 是唯一入口）。唯一"只改 value 不带证据"的分支是 `with_self_belief` 的整体替换，而它零生产调用者（finding 8）。
2. **契约 7 在本片干净**：`mind/` 全部文件的 `Utc::now()` 命中都在 `#[cfg(test)]` 段（`self_model.rs:1153+`、`self_evidence.rs:240/272`、`snapshot.rs:942/978`、`reliability_tests.rs:34`、`tests.rs:274`），生产函数一律收 `now: DateTime<Utc>`；没有 `SystemTime`/`Instant::now()`/随机数。唯一的 `Uuid::new_v4` 在 `mind_id!`（`mod.rs:53`），是领域 id 生成，不参与判定。（宿主侧 `mind_runtime.rs:1377/1448/3416` 的 `Utc::now()` 是宿主，不在 core 契约内。）
3. **`MindSnapshotRequest.self_efficacy` 不是"写了没人读"**——我按简报 §3 的形态查过并排除了：`runtime/mod.rs:4223` 写入，宿主 `mind_runtime.rs:3448` 读取（`request.self_efficacy()` → `SelfEfficacyEvidenceCell::observe`），再由 `:2689` 交给 `advance_self_model`。这条通道是通的。
4. **擦除的作用域覆盖在两个后端一致，且都不静默丢域**：in-memory（`in_memory.rs:743-791`）与 Postgres（`mind_store.rs:1893-1970`）都覆盖 beliefs/curiosities/open_questions/agenda/episodes 五类，都不动 preferences/interests（`preference.rs:68-73` 强制 Global 自身状态）与 self_model；两边都在同一个事务/写锁里 `bump_meta`（`in_memory.rs:763/787`、`mind_store.rs:1922/1961`），所以"擦除把在飞的 `ConsolidationPlan` 作废"这条语义两端一致，没有"参考实现会拒、生产会接受"的分叉。
5. **快照没有"恢复"这一面**：`MindSnapshot` 是只读投影（`snapshot.rs:402-424` 全是 `#[serde(default)]` 的展示字段，没有任何 `TryFrom<MindSnapshot>` 回到领域类型的入口，宿主也不落盘它）。所以"恢复后某个域被静默丢弃"在这个设计里不存在——`#[serde(default)]` 的空缺省是旧载荷兼容，不是丢弃。
6. **`relevance.rs` 的导出面有真实生产消费者**：`explicitly_opposes` → `decision.rs:62` 与 `world_model/observation.rs:731`；`lexical_relevance` → `thought.rs:579/635`、`motivation/open_loop.rs:1035`；`lexical_terms` → `plugins/model/src/yunxi/memory_store.rs:20`。不是"导出即死"。
7. **`reliability_of` 那张表在生产里真的在用**：`mind_runtime.rs:1794/:1843/:1875/:4075`（都在 `mod tests` 起点 `:4256` 之前），`EvidenceRef.reliability` 随来源不同而不同，`relevance`/`confidence` 侧也确实参与修订（`belief.rs:433-476`）。
8. **`tests.rs` 抽查的几条关键不变式不是假测试**（按"改坏实现它会不会红"逐个看）：`agenda_dedupes_and_prunes_to_scope_limits`（`:1326-1373`）同时钉住"按 scope 淘汰"与"同 id 原地更新"，把 `prune_to_limits` 的 retain 去掉即红；`batch_timestamps_never_rewind_interest_or_agenda_state`（`:1912`）两侧都断言（裸用批次时间要 Err、套 `operation_time` 要 Ok）；`replaying_a_resolution_is_skipped_instead_of_failing_the_batch`（`:1965`）分三段断言写入/跳过/仍拒绝；`a_stance_does_not_move_without_evidence`（`:997`）对空证据断言 0。唯一确认的恒等式是 finding 7 那一条。

## 5. 未决线索（未升级为 finding）

1. **finding 1 触发 b 的生产频率**：需要"一次反思里 ≥17 条互不相同的观察"，取决于 `CalibrationLedger` 在生产能同时持有多少个作用域（`CalibrationTuning::max_scopes = 256`，`calibration.rs:197`）。我没有生产读数，也不知道宿主实际写了多少个 `CalibrationScope`（`plugins/model/src/yunxi/calibration_store.rs` 的写入点没有统计）。触发 a 不依赖这一点。
2. **反思的实际频率**：默认 `reflection_min_interval_minutes = 60`（`plugins/model/src/config/mind.rs:69`），按此推算触发 a 需要约 17 小时活跃期；没有生产日志可核。
3. **`MAX_CALIBRATION_RECORDS = 16`（`calibration.rs:55`）全仓只有定义处**，没有任何使用点——不在本片，交给 calibration 那一片定性。
4. **`MindSnapshotLimits::validate`（`snapshot.rs:44-75`）只查上界不查 0**：宿主把某一项配成 0 会得到该域恒空的快照且不报错。旧账里提过同类（limits 允许 0），本轮未重新定级，也未核对该配置项的 schema 上界。
