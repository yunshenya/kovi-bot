# 分片：mind-a

**覆盖**（逐行读完，含各自文件内的 `#[cfg(test)]` 段；跨文件只读追踪见括注）
- `crates/yunxi-core/src/mind/mod.rs:1-149`（全）
- `crates/yunxi-core/src/mind/self_model.rs:1-1276`（全；跨文件追到 `plugins/model/src/yunxi/mind_runtime.rs:2290-2400/2668-2702/2787-2829/3005-3037/3418-3440/3497-3542/4300-4399`、`mind_store.rs:35-50/246-278/1150-1200`、`crates/yunxi-core/src/runtime.rs:145-175/2525-2563`、`mind/in_memory.rs:145-189`、`mind/snapshot.rs:88-160`、`core_model.rs:2613-2654`、`mind/reflection.rs:123-153`）
- `crates/yunxi-core/src/mind/belief.rs:1-530`（全；跨文件追到 `confidence.rs:40-70/460-520/690-740`、`consolidation.rs:555-660`）
- `crates/yunxi-core/src/mind/promotion.rs:1-709`（全；跨文件追到 `memory.rs:1000-1215`、`mind_runtime.rs:2318-2336/2755-2829`、`memory_store.rs:696-845/1125-1151/1205-1280/1242-1300`）
- `crates/yunxi-core/src/mind/decision.rs:1-284`（全；跨文件追到 `planner.rs:1620-1705/2985-3001`、`relevance.rs:87-140`、`snapshot.rs:355-400/885-944`、`core_model.rs:2955-3260`）
- `crates/yunxi-core/src/mind/common.rs:1-240`（全）
- `crates/yunxi-core/src/mind/agenda.rs:1-648`（全；跨文件追到 `tests.rs:1320-1360`、`in_memory.rs:602-621`、`mind_runtime.rs:2360-2375/3320-3429`）
- `crates/yunxi-core/src/mind/reliability_tests.rs:1-68`（全）

**基线**：d130798

## 1. findings

### [high] 自我模型一次巩固自增 2 版、存储只接受 `expected + 1` ⇒ 跨过阈值后自我模型永久冻结（重报，已验证）

- **位置**：`crates/yunxi-core/src/mind/self_model.rs:671-711`（`with_consolidated`，自增在 `:705-709`）、`self_model.rs:722-755`（`with_learned_limitation`，自增在 `:749-753`）；生产串联点 `plugins/model/src/yunxi/mind_runtime.rs:3512-3525`（`:3518` +`:3519-3523`）与 `mind_runtime.rs:2677-2687`（`put` 在 `:2686`）
- **证据**（原文引用）：
  ```rust
  // mind_runtime.rs:3518-3524
  let mut model = current.with_consolidated(now, weight)?;
  for learned in learned_limitations(evidence) {
      model = model.with_learned_limitation(now, learned)?;
  }
  Ok(model)
  ```
  ```rust
  // mind_runtime.rs:2686（同一批 put 只用 current 的版本做期望）
  .put(&consolidated, Some(current.version()))
  ```
  ```rust
  // crates/yunxi-core/src/mind/in_memory.rs:160-161（Postgres 同形：mind_store.rs:1172-1179）
  (Some(existing), Some(expected))
      if existing.version() == expected && model.version() == expected + 1 => {}
  ```
- **触发条件**：进程内累计 3 件"用光步数且没说出话"的任务（`crates/yunxi-core/src/runtime.rs:171` `MIN_UNFINISHED_TASKS_FOR_LIMITATION = 3`；计数 `runtime.rs:2539-2547`，宿主侧 `mind_runtime.rs:591-594` 只做 `fetch_max` 单调抬高），此后**任意一次** `should_create_episode` 的反思（`mind_runtime.rs:2378-2379`）都会走 `learned_limitations`（`:3533-3542`）返回非空，从而 `with_consolidated`(+1) 之上再叠一条 `with_learned_limitation`(+1)。
- **后果**：写出值版本是 `current+2`（两条模式同时命中就是 `+3`），`put` 必然 `VersionConflict`（`in_memory.rs:162-168` / `mind_store.rs:1172-1179`）。因为那条局限**永远进不了** `limitations`，去重分支（`self_model.rs:728-734`）永远不会命中 ⇒ 每一批反思都再次 +2、再次被拒：**不可自愈**。丢掉的不只是"学到的局限"，而是整次 `put`：traits 稳定度漂移、values 凝聚（`self_model.rs:677-695`）一起进不去，自我模型从此冻结在旧版本。失败只在 `mind_runtime.rs:2695-2699` 记 `debug`（默认日志级别看不见）。
- **同类先例（同一 bug 已在 belief 那条路上修过）**：`crates/yunxi-core/src/mind/tests.rs:1666-1671` 的注释记着 2026-09-15 的线上故障——"`apply_delta` 与 `retired_at` 各加一次版本，落库时就成了 `expected + 2`，存储层按契约拒绝，整批反思一起回滚"。那条路已由 `Belief::apply_update` 收成一次自增（本片 §3.4 复核）；自我模型这条**形状完全相同**却没收。
- **建议修法**：把"巩固 + 学到的局限"合成**一次**只自增一版的核心方法（例如 `SelfModel::with_consolidation(now, weight, &[String])`），`advance_self_model` 只调它一次；同时把 `put` 冲突的日志从 `debug` 提到 `warn`（这一条是静默失败得以长期存在的原因）。
- **确定性**：`已复核`（版本自增链、存储判据、失败分支逐行读通；`mind_runtime.rs:4349` 那条单测只断言 `limitations` 增长、从不经过 store，所以掩盖了冲突——可直接对照）

### [medium] `SelfBelief` 这半边"动态自我认知"在生产里零构造点、快照字段零读者（新发现）

- **位置**：`crates/yunxi-core/src/mind/self_model.rs:853-877`（`with_self_belief`）、`self_model.rs:883-898`（`revise_self_belief`）、`self_model.rs:564-569`（字段）、`crates/yunxi-core/src/mind/snapshot.rs:90-124`（快照字段与访问器）；宿主唯一读自己模型的地方 `plugins/model/src/yunxi/core_model.rs:2629-2654`
- **证据**（原文引用）：
  ```rust
  // core_model.rs:2648-2653 —— 宿主渲染自我模型时读了 traits / values / limitations，没有 beliefs
  // 她的局限此前从未被渲染进任何提示词——`limitations` 是 Mind 里一个
  // 没人读的字段。取**最后一条**（学习到的那条排在最末），只说一句：
  if let Some(limitation) = model.limitations().last() {
      persona.push(format!("我知道自己{}", limitation.trim_end_matches('。')));
  }
  ```
  ```rust
  // self_model.rs:594（SelfModel::new 的唯一装配入口）
  Vec::new(),      // ← beliefs
  ```
  全仓 grep：`with_self_belief` / `revise_self_belief` / `SelfBeliefEvidence` 的构造点只在 `self_model.rs` 自己的测试里；`SelfModel.beliefs` 的所有来源（`seed_yunxi` `:632-663`、`SelfModel::new` `:588-598`、`with_consolidated`/`rebuilt` 的 `.clone()`、宿主迁移 `mind_store.rs:39-49`）要么传空、要么保持空。反思提案的词汇里也没有自我看法这一项（`mind/reflection.rs:123-135` 只有 episodes / belief / preference / interest / open_question / agenda）。
- **触发条件**：不需要触发——任何生产路径都不会创建或修订一条 `SelfBelief`。
- **后果**：`SelfModel.beliefs` 恒为空 ⇒ `SelfModelSnapshot.beliefs` 恒为空数组 ⇒ "她觉得自己是什么样"永远不进提示词、永不随证据改。`e2a4819` / `8bb1806` 两个 commit 声称"把握一起给出去""带上它就等于真的到了"，实际两头都断：没有写者，也没有读者。这一片的"动态那一半"目前只是 core 内部的类型与测试。
- **建议修法**：二选一，需要你拍板——① 接线：给反思提案加一条自我看法通道（或由 `EpisodicReflection` 的归因结果折出 `SelfBeliefSource`），并在 `affect_tone_guidance` 里渲染（带上 confidence）；② 按 `38630bb` 删 `Hypothesis` 的同一判据（"production 零构造点的认知抽象"）删掉这半边。
- **确定性**：`已复核`（全仓 grep + 唯二构造入口 + 宿主唯一读者逐行确认）

### [low] `with_self_belief` 命中同一句话时整体替换：已有证据与置信度痕迹一起丢（新发现）

- **位置**：`crates/yunxi-core/src/mind/self_model.rs:859-875`（替换在 `:864`）、`self_model.rs:196-217`（`SelfBelief::new` 造出零证据的看法）
- **证据**（原文引用）：
  ```rust
  // self_model.rs:860-864
  match beliefs
      .iter()
      .position(|current| current.key() == belief.key())
  {
      Some(index) => beliefs[index] = belief,
  ```
  ```rust
  // self_model.rs:209-213：new 造出来的看法 evidence 为空、痕迹为空
  evidence: Vec::new(),
  created_at: now,
  updated_at: now,
  version: 1,
  confidence_trail: ConfidenceTrail::new(),
  ```
- **触发条件**：任何调用方用 `SelfBelief::new(...)` 造一条与已有看法同 key 的看法再 `with_self_belief`（这是该入口唯一的使用方式）。
- **后果**：一条最多挂 16 条证据、带若干步 `confidence_trail` 的看法被整体换成零证据的新看法；value/confidence 变了而 evidence 清空 —— 正是 brief §2.4 要防的"没有出处的分数"（快照 `snapshot.rs:151-155` 只校验 statement/value/confidence，不要求 evidence 在场）。当前无生产调用者（见上一条），所以是**潜伏**缺陷：接线时才会兑现。
- **建议修法**：替换分支保留原 `evidence` 与 `confidence_trail`（或只允许通过 `revise` 改 value/confidence，`with_self_belief` 只负责首次形成）。
- **确定性**：`已复核`

### [low] 生产情节的 `emotional_weight` 恒为 0、`source` 恒为 Reflection ⇒ 晋级判据里"这件事有多响"那一维永不参与（新发现）

- **位置**：`crates/yunxi-core/src/mind/promotion.rs:146-169`（`episode_evidence`，映射表文档在 `:129-144`）；唯一的生产构造点 `plugins/model/src/yunxi/mind_runtime.rs:2318-2336`
- **证据**（原文引用）：
  ```rust
  // mind_runtime.rs:2324-2330 —— 生产里唯一的 Episode::new
  max_event_salience,
  0.0,
  !input.mind.open_questions().is_empty() || ...,
  MindSource::Reflection,
  ```
  ```rust
  // promotion.rs:156
  emotional_intensity: episode.emotional_weight().abs().clamp(0.0, 1.0),
  ```
- **触发条件**：每一次情节升格（`promote_reflected_episodes` → `promote_episodes`）。
- **后果**：`emotional_intensity` 项（权重 0.2，六项里第二重）在生产恒为 0，`novelty` 恒为 `DERIVED_EPISODE_NOVELTY = 0.5`（`promotion.rs:151-155`，因为 source 恒为 Reflection）。于是"什么被记住"实际只由 `salience` / `unresolved` / `relationship_weight` 三项决定，而模块文档 `promotion.rs:129-136` 的表把 `emotional_weight` 与 `source` 列为前两项输入 —— 文档描述的数据流在生产里没有供给方。全仓 grep：`Episode::new` 的生产构造点只有 `mind_runtime.rs:2318` 一处（`mind_store.rs:2026` 在 `#[cfg(test)]` 内）。
- **建议修法**：在情节构造处把事件侧已有的情绪读数带进来（或把 `episode_evidence` 的这行与文档表标注成"当前无供给"，避免读代码的人以为它在起作用）。
- **确定性**：`已复核`

### [low] `InnerAgenda` 零生产构造点：它声明的条数上限 / 淘汰 / 排序在生产里完全不生效（新发现）

- **位置**：`crates/yunxi-core/src/mind/agenda.rs:458-632`（`InnerAgenda`：`upsert` `:549-580`、`decay` `:582-601`、`prune_to_limits` `:603-632`、`InnerAgendaLimits::default` `:428-436`）；导出 `crates/yunxi-core/src/mind/mod.rs:100-103`
- **证据**（原文引用）：
  ```rust
  // agenda.rs:428-435
  Self { max_total: 24, max_per_person: 12, max_per_conversation: 12 }
  ```
  ```rust
  // agenda.rs:603-610（这一段是唯一实现"有界议程"的地方）
  fn prune_to_limits(&mut self, limits: InnerAgendaLimits) {
      self.items.sort_by(|left, right| { ... });
  ```
  全仓 grep：`InnerAgenda` 的构造点只有 `crates/yunxi-core/src/mind/tests.rs:1330`（`plugins/`、`apps/` 零命中）；生产读议程走 `AgendaStore::list_active` → `AgendaItemSnapshot`（`snapshot.rs:885-927`），快照上限是 `MindSnapshotLimits::agenda_items = 8`（`snapshot.rs:29/39`），写侧没有任何 prune。
- **触发条件**：不需要触发——生产从不构造 `InnerAgenda`。
- **后果**：core 声明的那套"有限、会衰减的内部关注集合"（规格 `docs/yunxi-mind-v2-final-implementation-ready.md:1944-1970` 称其为 v2 最核心能力之一、`:4307-4320` Phase 5）没有任何生产路径在用；议程表的增长与淘汰完全落在 store/宿主侧，读侧只截断前 8 条 ⇒ 低价值项不会被淘汰、只是排不上号。
- **建议修法**：二选一（与上一条同一类决策）——① 让宿主改走 `InnerAgenda`（或把 `prune_to_limits` 的语义下沉到 store 的写路径）；② 按 `38630bb` 删 `Hypothesis` 的先例删掉这个零构造点的容器。
- **确定性**：`已复核`（构造点全仓 grep + 生产读写路径逐行确认）

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P3 §44 `[high]` | 自我模型一次巩固自增 2~3 版、存储只要 `expected+1` ⇒ traits/values 巩固与"学到的局限"永久无法落库 | **仍在**（并已把后果钉死到"整个自我模型永久冻结"，见 finding 1） | `self_model.rs:705-709`、`self_model.rs:749-753`、`mind_runtime.rs:3518`/`:3522`/`:2686`、`in_memory.rs:160-161`、`mind_store.rs:1172-1179` |
| P3 §73 `[medium]` | core 硬编码宿主的命令前缀 `#` | **已修**（core 两处字面判定都没了；`#` 收窄只剩宿主 `core_model.rs:2988-2992`，正是该在的那一侧） | `mind/decision.rs:81-90`（只剩说明注释）、`crates/yunxi-core/src/mind/tests.rs:112-118`（钉住这条判据的测试） |
| P3 §158 `[low]` | `InMemoryMindStore` 缺 Postgres 的 `(scope_key, dedupe_key)` 唯一性 | **不在本片**（`in_memory.rs` 不在分片清单，未复核） | — |
| 纯度评审 §4.8 | `mind/` 13 文件零宿主词汇 | **仍成立**（本片 8 个文件重扫一遍，唯一命中是注释里的"命令前缀"字样与 `tests.rs:791` 的测试局部变量名 `kovi_host`） | 见 §3 |

## 3. 已确认不是问题（有价值的否定结论）

1. **`SelfIdentity` 不可被证据改写——不变量是真的。** 唯一能产生新 `SelfModel` 的路径是 `with_consolidated`(`self_model.rs:696-710`)、`with_learned_limitation`(`:740-754`)、`rebuilt`(`:906-920`)，三处都是 `self.identity.clone()`；`SelfBelief` 是另一个字段，`revise`(`:338-347`) 只碰 value/confidence/evidence/trail/updated_at/version。全仓没有第二个 `SelfIdentity` 构造点（宿主只用 `SelfIdentity::yunxi()`，`mind_store.rs:40`）。身份的唯一改写者是宿主那次一次性迁移 `migrate_self_identity`（`mind_store.rs:35-50`），与外部证据无关。
2. **`ConfidenceTrail` 的淘汰不会吃掉"最近一次修订"。** `confidence.rs:481-486` 是 `pop_front()` 再 `push_back()`，`latest()` 取 `back()`（`:490-492`）；`MAX_CONFIDENCE_HISTORY = 4` 淘汰的是最旧那条。
3. **`SelfBelief::revise` 四要素齐全。** `self_model.rs:338-346` 在同一个 `updated` 里写 value / confidence / `evidence.push` / `confidence_trail.record` / `updated_at` / version；没有"只改 value 不改 evidence"的分支（唯一的证据缺失路径是 `with_self_belief` 的整体替换，见 finding 3）。
4. **`Belief::apply_update` 一次业务更新只自增一次版本**（`belief.rs:298-316`：`apply_delta` 负责 +1，补 `valid_until` 时不再动版本）。这正是 `belief.rs:287-297` 注释里记的那次线上故障的修法，现在是对的；`consolidation.rs:569-579` 也确实只调 `apply_update`。
5. **本片生产代码没有 panic 面。** `self_model.rs`/`belief.rs`/`promotion.rs`/`decision.rs`/`common.rs`/`agenda.rs` 的 `expect` 全部落在 `#[cfg(test)]` 段或字面量种子（`self_model.rs:397/535/643/648/662`）；计数一律 `saturating_add`，浮点一律 `clamp`/`is_finite` 先判，切片无裸索引。
6. **`decision.rs` 的谓词没有恒真/恒假分支，键也对得上。** `has_available_agenda_reference`(`decision.rs:274-284`) 比较的 `item.summary_key` 就是 `AgendaSubject::dedupe_key()`（`snapshot.rs:382` ← `agenda.rs:62-73`），`format!("open_question:{}"/"interest:{}", id)` 与之逐字一致；快照里的议程项已被 `list_active` 的 `is_available_at`（Active 且过冷却）与 `AgendaItemSnapshot::try_from` 的"只收 Active"（`snapshot.rs:373-377`）双重收窄，所以"引用还在不在"这一关不会因为 Deferred/终态项而误判。
7. **排序确定性：问题里的前提不成立。** `agenda.rs:604` 与 `promotion.rs:243-249` 用的是 `sort_by`（**稳定排序**，不是 `sort_unstable_by`），`promotion` 还额外用 `episode_id` 兜底；`prune_to_limits` 的第二键是 `updated_at`。相等键只保留输入顺序，输入顺序来自 store 的查询结果，不引入 core 内部的不确定性。
8. **晋级不会被外部消息自持放大。** 一次反思最多升格 `MAX_EPISODE_PROMOTIONS = 4` 条（`promotion.rs:225/250`），批内按摘要去重（`:255-274`），跨批在写前查重（`:293-327`，`already_remembered` 用同正文查询，宿主的词面分支 `STRPOS(LOWER(content), LOWER($4)) > 0` 必然命中同正文记忆，候选窗口 `candidate_limit = limit*4`，`memory_store.rs:716/758-776`），且反思有最小间隔（`mind_runtime.rs:2704-2713`）。情节本身也只在 `should_create_episode` 时产生一条（`:2287-2336`）。
9. **本片 8 个文件仍零宿主词汇**（brief §2.5）：`qq`/`kovi`/`onebot`/`napcat`/`sticker`/`语音`/`表情包`/`群号`/`好友` 全零命中，唯一命中是 `decision.rs:81-86` 说明"平台自己的命令前缀不在这里"的注释，以及 `tests.rs` 里的测试局部变量名。

## 4. 未决线索（未升级为 finding）

1. **议程表的实际增长没有上限**：`InnerAgenda` 的界不生效（finding 5），而宿主侧 `AgendaStore` 的写路径我没找到条数上限（`mind_store.rs` 的建表只有 `(scope_key, dedupe_key)` 唯一索引，没有条数约束）。旧文档里有一条生产快照：3 天窗口 `yunxi_agenda` 55 行（`docs/known-issues-log-review-2026-09-15.md:301`），但那是 2026-09-15 的读数、且当时的写入路径已变过多次，**不足以定性**。要定性需要：一次对当前生产库 `SELECT status, count(*) FROM yunxi_agenda GROUP BY status` 的实测，加上"终态项有没有清理任务"的确认。若两者都缺，这条应升级为 medium。
2. **`emotional_weight` 是否有别的供给方**：我按 `Episode::new` 的全仓构造点判定"生产恒 0"（finding 4）。如果宿主的 `Episode` 还可能从 JSON（比如旧库载荷或后台脚本）反序列化进来，结论要放宽成"新产生的恒 0"——我没找到那条路径，但也没能证明它不存在。
3. **`belief_conflicts` 的注入面**：`decision.rs:52-74` 把"用户消息明确反对的、高置信高稳定的信念命题"交给宿主（`core_model.rs:2973-2982` 进 `mind_candidates`）。命题文本来自她自己的 belief store（不是消息原文），但要判定"用户能否用一条精心构造的消息把自己的文本送进那个通道"，需要追完 `mind_candidates → 提示词` 整条渲染路径（在宿主分片里，本片只读到 `core_model.rs:2977-2982` 为止），所以先记为线索。
