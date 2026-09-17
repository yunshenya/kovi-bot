# 分片：mind-b

**覆盖**（逐行读完，行号为 HEAD `d130798`）：

| 文件 | 行段 |
|---|---|
| `crates/yunxi-core/src/mind/consolidation.rs` | 1–1166（全文） |
| `crates/yunxi-core/src/mind/snapshot.rs` | 1–1027（全文，含 `mod tests`） |
| `crates/yunxi-core/src/mind/in_memory.rs` | 1–844（全文） |
| `crates/yunxi-core/src/mind/ports.rs` | 1–278（全文） |
| `crates/yunxi-core/src/mind/relevance.rs` | 1–303（全文） |
| `crates/yunxi-core/src/mind/reflection.rs` | 1–289（全文） |
| `crates/yunxi-core/src/mind/interest.rs` | 1–246（全文） |
| `crates/yunxi-core/src/mind/curiosity.rs` | 1–249（全文） |
| `crates/yunxi-core/src/mind/preference.rs` | 1–179（全文） |
| `crates/yunxi-core/src/mind/episode.rs` | 1–169（全文） |
| `crates/yunxi-core/src/mind/tests.rs` | 1–2243（全文） |
| `crates/yunxi-core/src/mind/common.rs` | 1–240（判据需要，全文） |
| 交叉核对（不在本片清单，为回答问题 1/3/5 必读） | `memory_trace.rs:590-1008`、`plugins/model/src/yunxi/mind_store.rs:180-230/690-800/960-1200/1260-1580/1640-1990`、`plugins/model/src/yunxi/mind_runtime.rs:750-880/2540-2700/2750-2790/3420-3600/3800-4030`、`mind/decision.rs:40-130`、`mind/self_model.rs:665-756`、`mind/agenda.rs:100-120/405-420` |

**基线**：`d130798`（只读评审，未改动任何仓库文件）

## 1. findings

### [medium] 巩固计划仍无"批内去重"：同批两条提案打同一记录 ⇒ 整批回滚（含同批 episodes 与全部合法更新）——（重报，已验证）

- **位置**：`crates/yunxi-core/src/mind/consolidation.rs:445-460`（beliefs 循环，`:476-487`/`:507-520` 同形）；判据缺口在 `consolidation.rs:343-379`；存储判据 `in_memory.rs:774-779`、事务边界 `in_memory.rs:690-694`；**生产可达性的证据**在 `plugins/model/src/yunxi/mind_runtime.rs:3833-3847` 与 `:4003-4026`
- **证据**（原文引用）：
  ```rust
  for update in &proposal.belief_updates {
      let existing = if let Some(id) = update.belief_id {
          services.beliefs.get(id).await?
      } else {
          services.beliefs.find_by_key(update.scope, &super::common::normalized_key(&update.proposition)).await?
      };
      let upsert = self.prepare_belief(update, existing, proposal.proposed_at)?;
  ```
  ```rust
  (Some(existing), Some(expected))
      if version(existing) == expected && version(value) == expected.saturating_add(1) =>
  ```
  ```rust
  // mind_runtime.rs:3833-3847：两条 Form 候选被判为"与同一条已有看法重复"时，
  // 各自折成对**同一个 target** 的 Reinforce
  if let Some(duplicate) = duplicates.get(&index)
      && let Some(target) = find_stance(existing, duplicate)
  { ... updates.push(stance_update(BeliefOperation::Reinforce, target.proposition().to_string(), delta, ..., Some(target))); continue; }
  ```
- **触发条件**：一批模型回复里有两条候选落在同一条已有 belief 上。两条路径都常规可达：① 两条 `Form` 候选被 `duplicates` 折叠到同一条目标（`mind_runtime.rs:2547-2570` 的查重循环对每个 index 独立判定，可以都命中同一条，`:3833-3847` 就各自 push 一条 Reinforce）；② 同一批里一条 `Reinforce`/`Challenge`（`mind_runtime.rs:3857-3882`）与另一条 `Challenge`/`Change`（`Change` 的 Retract 支打同一目标，`:3883-3912`）指向同一条。`stance_update`（`:4003-4026`）把 `belief_id = target.map(Belief::id)`、`expected_version = target.map(Belief::version)` 直接写成两条一模一样的期望版本。
- **后果**：`prepare` 对两条都算出 `expected = v`、写值 `v+1`；`apply` 第一条落库、第二条 `put_versioned` 落进 `(Some(existing), _)` 分支 → `VersionConflict` → `apply_plan_to_state` 返回 Err → `in_memory.rs:690-694` 的 `*state = next` 不执行（Postgres 是单事务，`mind_store.rs:1790+`）。**这是整批回滚**：同一批的其它合法 belief/偏好/兴趣/议程更新与 `plan.episodes` 一起丢，`consolidate_retry`（`mind_runtime.rs:2753-2785`）只对 `StaleSnapshot` 重试一次，`VersionConflict` 直接向上返回，宿主侧只留日志。**没有半巩固状态**（两个后端都是全有或全无）——这一点是好消息，代价是"一条重复提案杀死整批"。
- **建议修法**：在 `prepare` 组计划时按 `(kind, id)` 去重（同 id 只保留后一条，或把两条增量合并）；或让 `ConsolidationPlan::validate` 对重复目标报明确校验错。注意同文件已有同形的防御先例（`consolidation.rs:831-833`、`:906-908` 对"已满足的 transition"返回 `None` 跳过），缺的只是"同一目标出现两次"这一种。
- **确定性**：`已复核`（链：宿主两条同目标提案 → `prepare` 各自算 v → `put_versioned` 第二条必失败 → 整批不落）

### [medium] `InMemoryMindStore` 的检索排序规则与生产 Postgres 不是同一条：参考实现选出的快照内容与生产不同（新发现）

- **位置**：`crates/yunxi-core/src/mind/in_memory.rs:817-834`（本地的 `*_score`）vs `plugins/model/src/yunxi/mind_store.rs:736-751`（`ORDER BY`）+ `:999-1000` 等记录分数映射
- **证据**（原文引用）：
  ```rust
  fn belief_score(belief: &Belief, query: &str, now: DateTime<Utc>) -> f32 {
      lexical_score(belief.proposition(), query) * 0.45
          + belief.confidence() * 0.25
          + belief.stability() * 0.15
          + recency_score(belief.updated_at(), now) * 0.15
  }
  ```
  ```sql
  ORDER BY
    CASE WHEN NOT $4::BOOLEAN THEN 0 ELSE ( SELECT COUNT(*) FROM unnest($5::TEXT[]) AS search_term WHERE ... ) END DESC,
    primary_score DESC, secondary_score DESC, updated_at DESC, id
  ```
  （`primary_score` = `belief.confidence()`，`secondary_score` = `belief.stability()`，`mind_store.rs:999-1000`；匹配对象是 `dedupe_key`（`:723-733`），而 in-memory 匹配的是 `belief.proposition()` 原文，`in_memory.rs:254`）
- **触发条件**：任何一次走 `InMemoryMindStore` 的检索与任何一次走 Postgres 的检索，只要"词面命中的条数"与"confidence/stability/updated_at"的排序不一致，或存在旧但高置信 / 新但低置信的候选。
- **后果**：同一份数据、同一个请求，两个后端返回**不同的集合与不同的顺序**（Postgres 先按命中词数、再按 confidence；in-memory 按"词面权重 + 置信度 + 稳定性 + **新鲜度**"的加权和）。`MindSnapshotStoreProvider::snapshot`（`snapshot.rs:869-884`）直接把这个结果当快照内容，宿主侧 `mind_snapshot_signature`（`mind_runtime.rs:3544-3587`）又按这份选择算指纹、用它决定"这一轮还能不能发出去"（`:803`/`:856`）。**因此 `mind/tests.rs` 里所有对快照内容/顺序的断言（如 `:1372-1464`、`:1466-1570`）只证明了 in-memory 自己那套规则，对生产行为零证明力**——这正是"参考实现分叉让测试失去证明力"的形态。
- **建议修法**：把排序规则收敛成一处（例如在 core 里定义 `retrieval_score(record)`，写记录时算好并存进 Postgres 的 `primary_score/secondary_score`，两个后端都按同一序列比较）；或反过来让 in-memory 明确声明"只保证集合语义、不保证顺序"，并把依赖顺序的断言从测试里去掉。
- **确定性**：`已复核`（两侧代码逐行核对；`primary_score/secondary_score` 的映射与 `ORDER BY` 的次序均已打开确认）

### [medium] 并列分数处"取前 N"由 `HashMap` 迭代序决定：同一份数据两次运行选出不同的 N 条（新发现；与上轮已报的 `find_by_key` 排序问题同源但不同点）

- **位置**：`crates/yunxi-core/src/mind/in_memory.rs:247-265`（beliefs `relevant`）、`:656-670`（episodes `list_recent`）、`:458-477`（curiosities `list_open`）、`:536-552`（open questions `list_open`）、`:610-620`（agenda `list_active`）；数据在 `HashMap` 里：`in_memory.rs:21-27`
- **证据**（原文引用）：
  ```rust
  let mut values = self.read().beliefs.values()
      .filter(...).cloned().collect::<Vec<_>>();
  values.sort_by(|left, right| score_cmp(belief_score(right, query, now), belief_score(left, query, now)));
  values.truncate(limit);
  ```
  ```rust
  values.sort_by_key(|episode| std::cmp::Reverse(episode.occurred_at()));
  values.truncate(limit);
  ```
  ```rust
  fn score_cmp(left: f32, right: f32) -> Ordering { left.partial_cmp(&right).unwrap_or(Ordering::Equal) }
  ```
- **触发条件**：候选数 > `limit` 且出现并列。（a）`list_recent`：同一批反思写下的多条 episode 共用 `occurred_at`，排序键完全并列；（b）两个 `list_open` 的次序键是"salience → updated_at"，同一批创建、同一 salience 的条目并列；（c）beliefs 的加权和需要 confidence/stability/updated_at/词面全等，只要有两条种子记录同样成立。`HashMap` 用进程级随机种子，`values()` 的顺序逐进程不同，`sort_by` 是稳定排序 ⇒ **并列项的相对次序在两次运行间变化，`truncate(limit)` 因此留下不同的子集**。
- **后果**：`InMemoryMindStore` 上的"取前 N 条"在两次运行/两个进程里给出不同结果（测试可因此时绿时红，或换台机器就变），而 Postgres 有 `id` 作为末位 tiebreak（`mind_store.rs:748-751`、`:1687`、`:1770`）→ 生产是"任意但稳定"，参考实现是"任意且不稳定"，两者又构成一条分叉。
- **建议修法**：给每个 `sort_by` 补一个确定性 tiebreak（`id` 或 `key`），与 Postgres 的 `..., id` 对齐；`score_cmp` 在并列时也应落到 tiebreak 而不是 `Equal`。
- **确定性**：`已复核`（机制与代码链路已走通；**未**做两进程探针实测，见"未决线索"）

### [medium] `validate_consolidated_content` 的两道判据被一个 ASCII 双引号整段跳过（新发现；文件不在本片清单，父 agent 请与 memory_trace 片去重）

- **位置**：`crates/yunxi-core/src/memory_trace.rs:924-936`（`strip_quoted`）、消费点 `:824-837`
- **证据**（原文引用）：
  ```rust
  for character in content.chars() {
      match character {
          '"' | '“' | '「' => depth += 1,
          '”' | '」' => depth = depth.saturating_sub(1),
          _ if depth == 0 => out.push(character),
          _ => {}
      }
  }
  ```
  ASCII `"` 只在**加**的那一支里出现，减的那一支只有 `”`/`」`——`depth` 一旦加上去就再也回不到 0，`unquoted` 从第一个 `"` 起全部丢弃；而 `PersonaVoice`（`:824-831`）与 `RelativeTime`（`:832-837`）两道判据都只看 `unquoted`。
- **触发条件**：模型给的归纳句里出现任意一个 ASCII `"`（引用别人的话是提示词明确鼓励的写法）。
- **后果**：我用逐字复制该函数的只读探针实测（`/tmp/probe_mt`，std-only，未改动仓库）：
  `他说"我会回来"，今天他又提了这件事` → `unquoted = "他说"` → `RelativeTime命中=false`、`PersonaVoice命中=false`，**整句照样落库**；而 `他今天又提了这件事`（无引号）会被 `RelativeTime` 拒掉。即"今天/最近"这类会让记忆过期的措辞、以及"我慢慢发现"这类人格口吻，只要前面挂一个引号就全部放行；而设计文档（`:751-755`"提示词只是请求，模型不照做的时候，落库前必须有人拦"）正是靠这两条兜底。
- **建议修法**：把 ASCII `"` 也当成闭合标记（按出现次序配对，或直接删掉该分支只保留中文引号配对），并补一条"引号之后仍受检"的用例（现有用例 `:1956-1991` 只覆盖了引号**内**的 ASCII 名字）。
- **确定性**：`已复核`（探针实测 + 消费点逐行核对）

### [medium] `MAX_CONSOLIDATIONS_PER_BEAT` 的截断顺序与它自己的文档相反：按"类别名 + 作用域"排序取前 4，最久没动静的反而排在后面（新发现；文件不在本片清单，请与 memory_trace 片去重）

- **位置**：`crates/yunxi-core/src/memory_trace.rs:648`（致命的一行）、`:605-606`/`:633-638`（被它推翻的文档与排序）、`:650-654`（截断）
- **证据**（原文引用）：
  ```rust
  // `:633-638`：先按"最久没动静"排好，注释写明"一条反思节拍的处理量有上限，等的就是它"
  ripen.sort_by(|left, right| left.last_seen.cmp(&right.last_seen).then_with(|| left.key.cmp(&right.key)));
  ...
  // `:648`：分组后**重新按槽位名排序**，上面那次排序对截断不再有任何影响
  groups.sort_by(|left, right| left.0.cmp(&right.0));
  ...
  // `:651-654`
  for (_, scope, kind, mut members) in groups {
      if planned.len() >= MAX_CONSOLIDATIONS_PER_BEAT { break; }
  ```
  槽位键是 `format!("{:?}|{:?}", trace.kind(), trace.scope())`（`:642`），即先按 `MemoryKind` 的枚举名（Conversation/Emotion/Event/Fact/Preference/Profile，`memory.rs:135-142`）再按作用域调试串（含 UUID）排序。
- **触发条件**：某一拍同时成熟的槽位 ≥5 个（多类别或多人群作用域并存时的常态）。
- **后果**：`MAX_CONSOLIDATIONS_PER_BEAT = 4` 的四个名额永远给"槽位名字典序最小"的那几组，文档承诺的"最久没动静先来"没有实现。被挤掉的组**不会一直等着**：痕迹的激活度随时间衰减（`is_ripe` = `activation_at(now) >= promotion_threshold`，`:333-335`），衰减到门槛以下后 `settle`（`:526-532`）在 `idle >= trace_retention` 时返回 `Dropped` —— 这些经历在**从没变成记忆之前就被丢掉**（"她经历过但永远想不起来"）。另外两类顺序漂移也一并落在这条上：`Dropped` 与 `last_seen` 的先后关系完全是 UUID 决定的。
- **建议修法**：`groups` 按"组内最早 `last_seen`（再按槽位键兜底确定性）"排序，与 `:633-638` 的注释同源；把 `:605-606` 的承诺与实现对齐（二者留一个）。
- **确定性**：`已复核`（截断顺序与丢失路径两段代码均已打开核对；"≥5 槽位同时成熟"是生产频率问题，见"未决线索"）

### [low] `MindSnapshotRequest::for_person` 在 core 内部读系统时钟并生成随机 id（新发现）

- **位置**：`crates/yunxi-core/src/mind/snapshot.rs:708-721`（关键两行 `:709`、`:715`）；唯一调用者 `crates/yunxi-core/src/runtime.rs:1153-1164`
- **证据**（原文引用）：
  ```rust
  Ok(Self {
      event_id: EventId::new(),
      event_scope: EventScope::Person { person_id },
      person_id: Some(person_id),
      conversation_id: None,
      query: String::new(),
      topic: None,
      at: Utc::now(),
  ```
  `EventId::new()` = `Uuid::new_v4()`（`identity.rs:12-24`、`:79`）。
- **触发条件**：任何一次"她主动想找某人说话"的判定（`runtime.rs:1156` 传 `mind.influence_mode != Disabled`）。
- **后果**：违反简报 §2.7 的"时间由调用方传入、core 内不读系统时钟/不用随机数"契约，也与同文件 `for_event`（`:689` 用 `event.occurred_at()`）的口径不一致：同一个请求构造两次会得到不同的 `at`，而 `at` 是 `is_active_at`/`is_available_at`/`recency_score` 的输入。**今天影响有限**：唯一调用者只读 `snapshot.self_model()`（`runtime.rs:1161-1163`，`PersonalityFactors` 是 7 个 f32，不吃 `at`），所以定级 low；但它是"core 里第二处时钟源"，任何新调用者都会立刻继承这份不确定性。
- **建议修法**：`for_person(person_id, at, limits, influence_mode)` 让调用方传 `at`；`event_id` 同理应由调用方给或改成显式的占位标识。
- **确定性**：`已复核`

### [low] 测试 `scenario_j_self_identity_is_identical_across_host_contexts` 是恒等式：它守的那个回归它测不到（新发现，测试质量）

- **位置**：`crates/yunxi-core/src/mind/tests.rs:789-798`
- **证据**（原文引用）：
  ```rust
  fn scenario_j_self_identity_is_identical_across_host_contexts() {
      let kovi_host = active_snapshot(&[], &[], &[], &[], &[]);
      let cli_host = active_snapshot(&[], &[], &[], &[], &[]);
      let kovi_identity = kovi_host.self_model().expect("Kovi self model").identity();
      let cli_identity = cli_host.self_model().expect("CLI self model").identity();
      assert_eq!(kovi_identity, cli_identity);
  ```
  两个变量是**同一次调用、同一组实参**，没有任何宿主上下文进入 `active_snapshot`。
- **触发条件**：不必触发——这条断言在结构上恒真。
- **后果**：把"改坏成 X 它还会绿"落到具体一处：如果哪天 `SelfModel::seed_yunxi` 改成按宿主返回不同身份（`if host == Host::Cli { ... }`，正是用例名声明要守的那件事），这条测试**依旧全绿**，因为两侧走的是同一个函数、同一组参数。它现在实际钉住的只有 `SelfIdentity: PartialEq` 与 `name() == "芸汐"`。
- **建议修法**：让 fixture 真的带上宿主维度（`active_snapshot` 加一个来源参数，或分别用两个宿主的快照构造路径），否则删掉这条用例、把 `name` 的断言并进 `self_model_identity_carries_no_technical_claims`（`:876-888`）。
- **确定性**：`已复核`

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P3-[high] | 自我模型一次巩固自增 2~3 版 → `put` 契约要求恰好 +1 → traits/values 巩固与"学到的局限"永久无法落库（不可自愈） | **仍在** | 自增两处 `mind/self_model.rs:671-711`（`checked_add(1)` 在 `:705-709`）、`:722-755`（`:749-753`）；串联 `mind_runtime.rs:3512-3525`（`:3518` 巩固 + `:3522` 逐条局限）；落库 `mind_runtime.rs:2683-2688` `put(&consolidated, Some(current.version()))`；契约 `in_memory.rs:158-162`、`mind_store.rs:1172` |
| P3-[medium] | 巩固计划没有批内去重 ⇒ 同批两条提案打同一记录即整批回滚 | **仍在**（升级为可复现的生产路径，见 finding 1） | `consolidation.rs:445-460`、`:343-379`；`in_memory.rs:774-779` |
| P3-[low] | `InMemoryMindStore` 缺少 Postgres 的 `(scope_key, dedupe_key)` 唯一性 | **仍在** | `in_memory.rs:757-796`（只按 id 判）vs `mind_store.rs:199-214`（唯一索引，beliefs/preferences/interests/episodes 无部分条件） |
| P3-[medium] | core 硬编码宿主命令前缀 `#`（`decision.rs`、`intrinsic/mod.rs`） | **已修** ✅ | `mind/decision.rs:76-95` 只剩 `stop_requested`/`visible_reply_allowed`；`model/intrinsic/mod.rs:90-100` 同；`tests.rs:112-152` 钉住（唯一残留是注释里提到 `#`） |
| 上轮（P3 不再重复项） | `in_memory.rs` 容量上限被巩固路径绕过 | **仍在** | 单条 `put` 走 `enforce_capacity`（`:221-224`/`:294-297`/…），但 `apply_plan_to_state`（`:59-142`）只对 episodes 查容量（`:120-126`），beliefs/preferences/interests/open_questions/agenda 六类无检查 |
| 上轮（P3 不再重复项） | `curiosity.rs:181 expire_if_due` 零调用者、`find_open_by_key` 两个后端都不看 TTL | **仍在**（但两后端彼此一致，见 §3） | `curiosity.rs:181-187`；`in_memory.rs:408-425`、`mind_store.rs:1478-1492`（`Some(&["open","asked"])`，不看 `expires_at`） |

## 3. 已确认不是问题（专门查过，列出来省下一轮）

**快照的越权面（question 2 的 critical 候选）——干净**
- `MindSnapshotRequest::for_event`（`snapshot.rs:634-656`）只在 `conversation_kind == Direct` 时置 `include_private_person_state`；`for_autonomous_conversation`（`:728-741`）用宿主解析出的 person，而它的唯一调用点 `runtime.rs:4185-4193` 走 `autonomous_direct_person`（`runtime.rs:4953-4974`），后者在 `ConversationKind` 不是 `Direct`（含"读不出来"）时返回 `None`——**群/未知会话拿不到 person 作用域**。
- `InteractionCuesObserved` 分支（`:641-646`）虽然把 `person_id` 设成 `cues.person_id`，但 `include_private_person_state` 只在事件作用域本身是 `Person` 时为真 ⇒ 群里不会带上这个人。`scopes()`（`:743-755`）也只由这三个条件拼。
- 两个后端都按 scope 过滤：`in_memory.rs:251`（`scopes.contains(&belief.scope())`）、`mind_store.rs:713`（`scope_key = ANY($1)`）。preferences/interests 是 `MindScope::Global` 且被 `Preference::validate` 强制（`preference.rs:69-73`"must be global self state"），不带人/会话维度 ⇒ 不构成跨人泄漏。
- 反向也查了：`tests.rs:1372-1464` 那条"群不泄漏 person belief"的用例是真断言（两个 scope 各放一条、对 group 请求断言无 person 条目），可用。

**擦除后快照里是否还留着被删者的文本（question 2）——这条路上没有**
- `MindSnapshotStoreProvider::snapshot`（`snapshot.rs:848-942`）每次调用都现查 store，快照不落盘、不缓存；`MindRuntime::snapshot`（`mind_runtime.rs:3432-3467`）在擦除屏障生效时直接返回 `MindSnapshot::empty()`（`:3438-3449`）。这跟上一轮 `expectation_notes` 那条（executive 侧的内存副本不参与擦除）**不同源**，mind 侧没有等价残留。
- 两个后端的擦除覆盖面也一致：`in_memory.rs:708-754` 与 `mind_store.rs:1894-1970` 都是 beliefs/curiosities/open_questions/agenda/episodes 五张表，都**不含** preferences/interests（后两者本就是全局自身状态，`preference.rs:69-73`）。`erase_person` 对 episodes 用 scope-or-participants、对 curiosities 用 subject-or-scope，与 Postgres 的 `person_id = $1 OR $1 = ANY(participant_ids)` 语义对齐（`curiosity_record` 把 subject 写进 `person_id`，`mind_store.rs:1047-1072`）。

**快照注入面（question 2）——不存在，因为快照从不变成提示词文本**
- `MindSnapshot` 是结构化类型；全仓 grep `\.beliefs()` 的非测试消费点只有三处：`mind/decision.rs:58`（与来信正文做 `explicitly_opposes` 比对，产出 reason tag / reference，不回写文本）、`mind/self_model.rs:1156`（→ `PersonalityFactors`，7 个 f32，见 `runtime.rs:1161-1163`）、`plugins/model/src/yunxi/core_model.rs:3019`（只取 `.len()`）。**没有任何一处把 belief/preference/interest 的正文拼进提示词**，所以 `mind/snapshot.rs` 本身没有"外部消息原文 + 定界/转义"的注入面。（真想找这一面应去 `model/intrinsic/completion.rs` 与宿主侧的 persona 拼装，那不在本片。）

**每个集合的上限（question 2）——都生效**
- 三道：`MindSnapshotLimits::validate`（`snapshot.rs:44-75`，>32 直接拒）→ 请求把 limits 交给 store（`snapshot.rs:869-923`）→ `MindSnapshot::validate`（`:474-535`）再按 `MAX_SNAPSHOT_*` 复核。两个后端都真截断（`in_memory.rs:264`/`:334`/`:397`/`:550`/`:618`、Postgres `LIMIT $6`）。议程→兴趣的补位（`snapshot.rs:890-911`）在每次 push 前检查 `interest_values.len() == request.limits.interests` 就 `break`，**不会超额**；它也不挤掉已选中的兴趣（只填空位）。

**`ports.rs` 的 trait 契约（question 4）——干净**
- 错误类型把"没找到"与"存储坏了"分开：`MindStoreError::{NotFound, Storage, Validation, VersionConflict, InvalidRequest, Unavailable}`（`ports.rs:19-41`），`MindDataErasureError::{Storage, Unavailable}`（`:51-60`）。
- 八个 Store trait **没有任何默认实现**（`:70-224` 逐个方法都是声明），不存在"默认空转"。
- 全部 future 带 `Send`：`MindStoreFuture`/`MindDataErasureFuture`（`:14-17`）、`MindSnapshotFuture`（`snapshot.rs:816-817`）。

**确定性（question 5）——四个打分/触发函数本身是纯的**
- `relevance.rs:91-106`：`HashSet` 只用于 `contains` 成员判定（`:100-105`），重合计数遍历的是 `query_terms`（Vec，顺序确定）⇒ 与 `HashMap` 迭代序无关；`lexical_terms`（`:45-85`）用 Vec + `contains` 去重，也是确定的。
- `reflection.rs:104-119 should_reflect`、`curiosity.rs:181-187 expire_if_due`、`interest.rs:129-190 activate/decay`：只读入参与 `now`，无时钟、无随机数、无 map 迭代序。（`decay` 的 `(now - updated_at).to_std().unwrap_or_default()` 对时间倒流退化成 0 而不是 panic，已有 `now < updated_at` 前置拒绝。）
- 不纯的地方只有 finding 6（`for_person` 的 `Utc::now()`），以及 finding 3（在 store 层，不在函数里）。

**其它两处"看起来会分叉但实际一致"**
- Agenda 的可用性：in-memory `is_available_at`（`agenda.rs:411-413`，`Active && cooldown_until <= now`）≡ Postgres `status='active' AND (expires_at IS NULL OR expires_at <= $2)`（`mind_store.rs:1682-1687`，`expires_at` 存的是 `cooldown_until`，`agenda_record:1094-1112`）。
- belief 的"还活着"：`is_active_at`（`belief.rs:384-386`，`valid_until > now`）≡ Postgres `status='active' AND (expires_at IS NULL OR expires_at > now)`（`belief_record` 把 `valid_until` 写进 `expires_at`，`mind_store.rs:989-1007`）。

**测试质量（question 6）——除 finding 7 外，本片测试是"行为断言"而非"抄实现"**
- 抽查了最容易退化成恒等式的几条，它们都真能红：`a_stance_does_not_move_without_evidence`（`:997-1030` 断言"没证据 ⇒ 0"，把 `evidence_push_of` 改成返回常数即红）、`being_challenged_shakes_a_stance_far_less_than_changing_your_mind`（`:1110-1148` 断言挑战 vs 改主意的**相对**幅度）、`batch_timestamps_never_rewind_interest_or_agenda_state`（`:1907-1958` 同时钉住"裸用批次时间会 Err"与"套 `operation_time` 会 Ok"，两侧都断言）、`storage_validation_bounds_never_undercut_the_policy_defaults`（`:1572-1583` 钉住存储界 ≥ 策略界这条不变量）、`replaying_a_resolution_is_skipped_instead_of_failing_the_batch`（`:1960-2117` 三段分别断言"写入/跳过/过期仍拒绝"）。
- 顺势修正一条容易误判的：`concurrent_updates_accept_only_one_expected_version`（`:1765-1794`）名叫并发，但在默认 current-thread runtime 上 `put` 的 future 体里没有任何 `.await`，`tokio::join!` 实际是顺序跑完两条——它**不是 flaky**，只是没有测到竞态（真正钉住的是"版本判据只有一条能过"）。不单独列为 finding。
- 没有发现 (c) 类"测试钉住与 `lib.rs` 顶部文档相反的契约"：本片测试与文档同向，唯一一处方向相反的历史契约（`#` 前缀）已经是修好之后的新断言（`tests.rs:112-129`）。

## 4. 未决线索（未升级为 finding）

1. **question 3 的"每个方法逐个对"还剩一小块没对完**：Postgres 的 `find_by_key`（belief/preference/interest）用 `payload_by_key(..., statuses: None)`，与 in-memory 的"不过滤状态"一致 ✅；`list_payloads` 的 `now` 参数在 preferences/interests 上传 `None`（`mind_store.rs:1379-1387`、`:1449-1456`）而 in-memory 的 `relevant` 也本来就不看时间 ✅。**没查**的是 Postgres 侧 `put_record_tx` 的 `ON CONFLICT` 分支在"撞唯一索引"与"撞版本"时的具体返回（`mind_store.rs:866-939`），只从上一轮报告转述了结论——若父 agent 要钉死 finding 1 的生产形态，那里是最后一段。
2. **finding 5 的严重度**取决于"同一拍 ≥5 个槽位同时成熟"在生产里的频率。仓库里没有可查的痕迹计数（`settle_memory_traces` 只写日志/指标，`:2857-2900` 未见分布统计），所以"成熟痕迹被等到衰败后 `Dropped`"我给了 medium 而不是 high。要定性需要一次生产 `yunxi_memory_traces` 的 `(kind, scope)` 分布 + `promotion_threshold` 对照。
3. **finding 3 未做两进程实测**：机制是 `HashMap` 随机种子 + 稳定排序 + `truncate`，我用代码链判定，没有像上轮那样编译探针跑两次比对（本片时间预算优先给了 tests.rs 全文）。要补证：一个用 `InMemoryMindStore` 写 3 条同 `occurred_at` episode、跑两次 `list_recent(limit=2)` 的探针，两次输出应不同。
4. **`MindSnapshotLimits` 来自宿主配置**（`bridge.rs:1168 set_mind_snapshot_limits(mind_config.snapshot_limits())`）：若用户把某一项配成 >32，`limits.validate()` 会让 `for_event` 返回 Err、调用方 fail-soft 成空快照（静默）。这属于"配置侧、上轮已报过的同类（limits 允许 0 ⇒ 快照恒空）"，我**没有**重复上报，也未核对该配置项的 schema 上界。
