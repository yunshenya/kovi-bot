# 分片：memory

**覆盖**：
- `crates/yunxi-core/src/memory.rs` 1–2045（生产 1–1216，测试 1217–2045）逐行
- `crates/yunxi-core/src/memory_trace.rs` 1–2090（生产 1–1125，测试 1127–2090）逐行
- 为定因果链另外读的仓内代码（只读，不改）：`planner.rs:1126-1131`（`exponential_retention`）、
  `mind/common.rs:215-221`（`normalized_key`）、`expression.rs:495/539/614-616`（`memory_encoding` 的校验）、
  `runtime.rs:1823-1878/2056-2110/2181-2265`（痕迹吸收与结算的调用点）、
  `ports.rs:527-574`（`MemoryStore`）、宿主 `plugins/model/src/yunxi/mind_runtime.rs:2860-2990`、
  `memory_trace_store.rs`（list/upsert/delete/DDL）、`memory_store.rs`（recall/cleanup/reinforce）、
  `identity_store.rs:935-1030/1195-1245`（擦除事务）

**基线**：d130798

---

## 1. findings

### [high] 低于编码门槛的经历攒够激活后**永远升不了格**：`promoted_draft` / `consolidated_draft` 把"这一条不该记"的 `Ok(None)` 当成错误，宿主静默 `continue`，痕迹每拍重来一次（新发现）

- **位置**：`crates/yunxi-core/src/memory_trace.rs:497-498`、`:1005-1018`（Direct）、`:728-743`（Group）；
  配合 `crates/yunxi-core/src/memory.rs:1209-1214`；宿主侧 `plugins/model/src/yunxi/mind_runtime.rs:2913-2917`、`:2945-2946`
- **证据**（原文引用）：
  ```rust
  // memory_trace.rs:497-498（升格时继承的"最强那一次"只比数值，不看 admits）
  if strength.strength() > trace.strongest.strength() {
      trace.strongest = strength;
  ```
  ```rust
  // memory_trace.rs:1014-1017（升格草稿）
  strength
      .apply(draft)
      .map_err(|_| TraceError::InvalidSummary)?
      .ok_or(TraceError::InvalidSummary)
  ```
  ```rust
  // memory.rs:1210-1212（apply：判不值得记 → Ok(None)）
  if !self.admits {
      return Ok(None);
  }
  ```
  ```rust
  // 宿主 mind_runtime.rs:2913-2917（拿到 Err 直接跳过，无日志、不标记）
  let Ok(draft) =
      yunxi_core::promoted_draft(trace, trace.summary(), trace.last_seen())
  else {
      continue;
  };
  ```
- **触发条件**：同一条痕迹反复吸收**单次强度低于 `encoding_threshold`（默认 0.34）但 > 0** 的经历，
  累计到 `activation ≥ promotion_threshold`（0.9）。这不是理论情形——**仓内自己的夹具就是**：
  `mundane()`（`memory_trace.rs:1160-1170`）按默认权重折出 **0.329 < 0.34 → `admits=false`**，
  而 `light_experiences_accumulate_until_they_are_ripe`（`:1220-1259`，绿）用它在第 4 天断言
  `is_ripe` 为真并断言 `settle(..)` 返回 `Promoted`。生产侧同一形态可达：`runtime.rs:2073-2110`
  折出的 `attention 0.5 / relevance 0.5 / 其余 0` 只有 0.185，同一句重复消息（同 key）每隔
  十几分钟来一次，一小时左右就过 0.9。
- **后果**：`plan_consolidations` 按 `is_ripe` 把它算作该升格的一条（与 `settle` 的 `Promoted`
  判据同一条，`:521-524`）→ 宿主造草稿得到 `Err(InvalidSummary)` → **静默跳过**：库里的痕迹
  不写、`promoted` 不标。下一次反思节拍它**仍然是 ripe 且未升格**，于是再次进计划。三个连带后果：
  ① 只要同类事件不断（`last_seen` 每次刷新，`is_ripe` 永远为真，`Dropped` 又排在 `Promoted` 之后
  —— `:518-533` 永不返回它），这条痕迹**永久**留在计划里；② 它每拍占掉
  `MAX_CONSOLIDATIONS_PER_BEAT = 4` 里的一个名额（`:652`），真正能落的痕迹被挤掉；
  ③ Group 分支（`:728-743` → 宿主 `:2927-2946`）是**先调模型再失败**，等于每拍白烧一次模型调用、
  且这一群痕迹一条都不会被标记。
  这条与模块自己的口径直接冲突：`:29-31`「轻的经历才需要攒」——攒是本意，攒到过线却写不出来。
- **建议修法**：二选一，属产品口径，需要拍板：
  (a) 认定"攒够就该记"，升格/归纳时用 `EncodingStrength::restore(strength, importance, true)`
  （或等价地把 admits 判为真）——与模块文档一致；
  (b) 认定"单次都没过门槛就不该记"，那么 (i) `activation` 只累加 `admits` 的经历，且
  (ii) 升格路径拿到 `None` 时必须**显式**把痕迹标成不可升格/丢弃，绝不允许"每拍重试"。
  无论选哪个，宿主 `mind_runtime.rs:2913-2917`、`:2945-2946` 的 `else { continue; }` 都该至少 WARN
  （现在连一行日志都没有）。
- **确定性**：`已复核`（吸收 → strongest → is_ripe → settle → 宿主 continue 的整条链逐行走通；
  0.329 与 0.9 两个数用 f32 逐项重算过，并与仓内绿测试 `:1220-1259` 的"第 4 天 ripe"一致）

---

### [high] person / conversation 擦除**不碰 `yunxi_memory_traces`**：被删用户的痕迹行（含 `summary` 原文与作用域 UUID）留在库里（新发现，跨 Core 端口与宿主擦除）

- **位置**：Core 端口 `crates/yunxi-core/src/memory_trace.rs:1123-1124`；
  宿主擦除事务 `plugins/model/src/yunxi/identity_store.rs:958`、`:1008`、`:1221`；
  全仓对痕迹表的 DELETE 只有 `plugins/model/src/yunxi/memory_trace_store.rs:271`（`delete(scope,key)`）、
  `:294`（容量淘汰）、`:577`（测试）
- **证据**（原文引用）：
  ```rust
  // memory_trace.rs:1123-1124（擦除面只有"一条"，没有按作用域批量删）
  /// 丢掉一条（数据擦除用）。
  fn delete(&self, scope: MemoryScope, key: &str) -> MemoryTraceStoreFuture<'_, bool>;
  ```
  ```rust
  // identity_store.rs:958（擦除只删记忆行；下面 :1008/:1221 同样只有 yunxi_memories）
  query("DELETE FROM yunxi_memories WHERE scope_kind = 'person' AND scope_id = $1")
  ```
  ```sql
  -- memory_trace_store.rs:339-363（痕迹表 DDL：scope_id UUID 无 REFERENCES，删 person 不会级联）
  scope_id UUID,
  ```
  ```rust
  // memory_trace_store.rs:271 是唯一的生产删除入口，而它只被"过期丢弃"那一支调用
  // plugins/model/src/yunxi/mind_runtime.rs:2898
  let _ = yunxi_core::MemoryTraceStore::delete(
  ```
- **触发条件**：任何一次 `delete_person_domain_data` / 群擦除（`identity_store.rs:682` 起的事务）
  成功提交之后，用同一个 person/conversation UUID 去查 `yunxi_memory_traces`。
- **后果**：擦除后仍留在库里的行包含 `trace_key`、`summary`（"这件事在她眼前出现时的那句话"，
  `memory_trace.rs:545`）、`activation`/`reinforcements`/`first_seen`/`last_seen` 与 `scope_id`
  （= 已删除的人的 UUID）；`promoted_memory_id` 还会**悬空指向已被删掉的记忆**。擦除事务之外没有
  任何补偿路径（`prune_to_capacity` 只在超 4096 行时按 `last_seen` 淘汰，不认擦除）。用户/管理侧
  看到的是"数据已删除"，实际影子还在。
  级别说明：按简报 §3，"擦除不完整"落在隐私一类，若父 agent 采"隐私"口径可上 `critical`；
  我按"没有第三方泄漏、但用户数据未按其请求删除"记 `high`。
- **建议修法**：端口补一个按作用域的删除（`delete_scope(scope)` 或 `delete_scopes(&[MemoryScope])`），
  并在 `identity_store` 的擦除事务里与 `yunxi_memories` **同事务**删 `yunxi_memory_traces`
  （canonical person/conversation id，不需要影子 id——见 §3.4）；擦除清单里补这一张表。
- **确定性**：`已复核`（read 了全仓该表的所有 DELETE 语句 + DDL + 端口实现 + 调用点；
  记忆行确实被删，痕迹行确实没有）

---

### [medium] `plan_consolidations` 的"每拍最多 4 群"按 `(kind, scope)` 的 **Debug 字符串字典序**挑，而不是文档承诺的"最久没动静先来"——排在后面的 `(kind, scope)` 会长期升不了格（新发现）

- **位置**：`crates/yunxi-core/src/memory_trace.rs:605-606`（承诺）、`:633-638`（按 last_seen 排序）、
  `:642`（组键）、`:648`（重排）、`:651-654`（截断）
- **证据**（原文引用）：
  ```rust
  /// 一次反思节拍上最多处理几群（含 Direct）。超出按"最久没动静"先来。
  pub const MAX_CONSOLIDATIONS_PER_BEAT: usize = 4;
  ```
  ```rust
  // :642 组键 = kind 与 scope 的 Debug 拼串
  let slot = format!("{:?}|{:?}", trace.kind(), trace.scope());
  ...
  groups.sort_by(|left, right| left.0.cmp(&right.0));   // :648 ← 把 :634 的 last_seen 顺序抹掉
  ...
  if planned.len() >= MAX_CONSOLIDATIONS_PER_BEAT { break; }   // :652-654
  ```
- **触发条件**：一拍里成熟且未升格的组 ≥ 5。挑中的 4 组是**字典序最小的 4 个 slot**；
  `MemoryKind` 的 Debug 是变体名，于是排序由类别名主导：
  `Conversation < Emotion < Event < Fact < Preference < Profile`，同类内再按
  `MemoryScope` 的 Debug（含 `PersonId` 的 UUID 串）排。宿主一拍列取多个作用域的痕迹
  （`mind_runtime.rs:2865-2883` 用 `last_reflections` 的 scope 集合），≥5 组是常态。
- **后果**：只要每拍都有 4 个 slot 更小的组成熟，`Preference`/`Profile` 这些排在后面的类别
  （以及 UUID 串更大的某些人）**一次都轮不到**，它们的痕迹一直 ripe、一直不升格；而 `:633-634`
  的注释「最久没动静的先处理：一条反思节拍的处理量有上限，等的就是它」正是被 `:648` 推翻的那件事。
  更糟的是它与 finding 1 叠加：被饿死的痕迹长期留在池子里，还会把 `MAX_CONSOLIDATION_MEMBERS`
  那一档（见 finding 3）撑爆。
- **建议修法**：`groups` 带上"组内最早 `last_seen`"（或直接保留 `:634` 的出现顺序：`ripen` 已按
  `(last_seen, key)` 升序，组按首次出现顺序收集即为"最久没动静优先"），再套 4 群上限。
- **确定性**：`已复核`（排序键与文档承诺都逐字核过；后果由"每拍重新计算同一排序"直接推出）

---

### [medium] `MAX_CONSOLIDATION_MEMBERS` 截断 `members`，与注释和测试钉住的"覆盖范围不能跟着证据一起被截断"相反：第 33 条起不被标记，下一拍另起一组、同一次归纳写第二遍（新发现）

- **位置**：`crates/yunxi-core/src/memory_trace.rs:688-692`（截断）、`:576-579`（承诺）、
  `:1867-1873`（钉住该承诺的测试）；宿主标记循环 `plugins/model/src/yunxi/mind_runtime.rs:2953-2968`
- **证据**（原文引用）：
  ```rust
  /// 与 `evidence` 分开是必须的，不是冗余：升格时每一条参与的痕迹都要被记上
  /// 这条记忆的 id，**包括那些因为预算没进提示词的**。漏掉一条，它就不是
  /// `promoted`，下一拍又成熟、又独立成组，于是同一次归纳被写第二遍。
  ```
  ```rust
  // :688-692 —— 同一段注释下面正在做的事
  let all_keys = members
      .iter()
      .take(MAX_CONSOLIDATION_MEMBERS)   // = 32
      .map(|trace| trace.key().to_owned())
      .collect::<Vec<_>>();
  ```
  ```rust
  // :1867-1873 测试只覆盖到 MAX_CONSOLIDATION_EVIDENCE + 4 = 12 条，够不到 32
  assert_eq!(
      only_group(&planned).members.len(),
      MAX_CONSOLIDATION_EVIDENCE + 4,
      "没进提示词的那几条也要算在这次归纳头上"
  );
  ```
- **触发条件**：同一 `(scope, kind)` 组里成熟且未升格的痕迹 > 32 条。输入上限是宿主的
  `list(.., MAX_MEMORY_TRACE_LIST = 256)`（`memory_trace_store.rs:161-169`），所以一条组最多
  256 条成员——**完全够得着**（finding 2 的饿死正好会制造这种堆积）。
- **后果**：第 33 条往前（按 `:672-677` 的 `last_seen` 倒序，即**最久没动静的那批**）不会进
  `members`，宿主的 `for key in &group.members`（`:2953`）自然也不会给它们标 `promoted`。它们下一拍
  重新成熟、组成同一个 `(scope, kind)` 的新组、再调一次模型、再写一条长期记忆——同一次归纳被拆成
  若干条重复记忆，且每条都要一次模型调用。
- **建议修法**：`members` 不做 `.take()`（它只是键，输入本身已被 `MAX_MEMORY_TRACE_LIST` 限死），
  或把超出 32 条的痕迹**显式**留在池子里并让调用方知道（现在是把它们静默留在"未覆盖"状态）。
- **确定性**：`已复核`（截断点、组内排序、宿主只标记 `members` 三处都读过）

---

### [low] `MemoryQuery` / `MemoryDraft` 的 `Serialize` 与手写 `Deserialize` 不对称——自己序列化的产物读不回来（重报，已验证）

- **位置**：`crates/yunxi-core/src/memory.rs:450-460`（`MemoryQuery` Serialize）vs `:601-623`
  （手写 Deserialize，`Wire` 在 `:606-613`，`deny_unknown_fields` 在 `:607`）；
  `:232-243`（`MemoryDraft` Serialize，`subject` 在 `:241`）vs `:625-647`（`Wire` 在 `:630-639`，
  `deny_unknown_fields` 在 `:631`，**没有 `subject`**）
- **证据**（原文引用）：
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, Serialize)]      // :450 MemoryQuery 全字段无 skip
  pub struct MemoryQuery {
      scope: MemoryScope, text: String, min_importance: Option<u8>,
      kinds: Vec<MemoryKind>, require_subject: bool, limit: usize,
  ```
  ```rust
  #[derive(Deserialize)]
  #[serde(deny_unknown_fields)]                          // :607
  struct Wire { scope: MemoryScope, text: String, min_importance: Option<u8>, limit: usize }
  ```
- **触发条件**：任何 `serde_json::from_value(serde_json::to_value(&query_or_draft))`。
  `MemoryQuery` 必然输出 `kinds`/`require_subject`（即使为空/false），`MemoryDraft` 必然输出
  `subject`（即使是 `null`），两者都被 `deny_unknown_fields` 拒成 unknown field → **100% 失败**。
- **后果**：core 公开类型的往返契约不成立。当前**无生产消费者**（唯一相关落盘是
  `apps/yunxi-cli/src/state.rs:102` 的 `Vec<Memory>`，那条能往返），故维持 `low`；但第二个宿主要
  落盘查询/草稿时会被静默绊倒。
- **建议修法**：`Wire` 补上 `kinds`/`require_subject`（`#[serde(default)]`）与 `subject`，
  或删掉这两个类型用不到的 `Serialize`（与 `Memory` 的 `Wire` 口径统一）。
- **确定性**：`已复核`

**同文件逐个复查结果（本片新增的完整性核对）**：两文件里"手写 `Deserialize` 或 `#[serde(default)]`"的
**全部**出现点是：`Memory` 的 `Wire`（`:420-434`，`#[serde(default)] subject` 在 `:430-431`，与
Serialize 对称，旧文档缺 `subject` 也能读——测试 `:1758-1765` 覆盖）、`MemoryQuery`、`MemoryDraft`
（上面这条），以及 `memory_trace.rs` 里 **0 处**（该文件没有手写 `Deserialize`、没有 `serde(default)`）。
`MemoryScope`/`MemoryScopeKind`/`MemoryKind` 双侧 derive，`PersonId` 是 `#[serde(transparent)]`
的 UUID（`identity.rs:12-17`），往返成立；`EncodingEvidence`/`EncodingTuning`/`EncodingStrength`/
`TraceTuning` 双侧 derive、对称（但 `EncodingStrength`/`MemoryTrace` 的 derive 会绕过手写
`restore` 的钳制，见 §4）。

---

### [low] `EncodingTuning` 两处注释与算式不符：`relationship_weight` 一项不可能"抬到 0.5 以上"，`min_importance` 也不是"刚好跨过门槛时"的重要度（新发现）

- **位置**：`crates/yunxi-core/src/memory.rs:1014-1022`（门槛注释）、`:1036-1037`（`min_importance` 注释）；
  算式 `:1134-1148`、默认值 `:1046-1057`
- **证据**（原文引用）：
  ```rust
  /// - 同一句话来自一个**她熟悉的人**时，`relationship_weight` 一项就把它
  ///   抬到 0.5 以上，稳稳通过。
  pub encoding_threshold: f32,          // 默认 0.34；relationship_weight 权重 0.1
  ```
  ```rust
  /// 强度刚好跨过门槛时对应的落库重要度。
  pub min_importance: u8,               // 默认 20
  ...
  let importance = tuning.min_importance
      .saturating_add((span as f32 * strength).round() as u8);
  ```
- **触发条件**：读注释去调参，或按注释推算落库重要度。
- **后果**：`relationship_weight` 的权重是 0.1，即使该项取 1.0 且 `attention`/`relevance` 也都取 1.0，
  强度上限只有 0.47（我按 f32 逐项重算：仓内 `close` 夹具 = 0.433）；默认门槛处的重要度是
  `20 + round(45 × 0.34) = 35`，而 20 只在强度 = 0 时出现——那种情况 `admits` 恒假、重要度
  （按 `:1198-1204` 自己的注释）"没有意义"。两处注释都会让调参的人算错。
- **建议修法**：改注释（0.5 → 实际区间；`min_importance` 描述改成"`strength = 0` 时的下界，
  门槛处约为 `min + span × threshold`"），或把 `min_importance` 的语义与算式对齐。
- **确定性**：`已复核`（默认权重与算式都逐项算过）

---

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P2 `[high]` | 同一 subject 的两条长期要求并发写入互相作废，两条都被删掉 | **仍在** | `memory.rs:846-873`（`remember` → `recall(profile,12)` → 逐条 `forget`；无原子操作） |
| P2 `[medium]` | "同 subject 只留最新一条"只在旧条落进档案窗口（12 条）内时成立 | **仍在** | `memory.rs:862-871`（`:863` 复用 `MAX_PERSON_PROFILE_FACTS` 当扫描器，`:866-870` 命中才删） |
| P2 `[medium]` | profile 正文写入上限 1000 字符、注入上限 200 字符，超出静默丢掉且无标记 | **仍在** | 写入 `memory.rs:809-815`（`take(MAX_MEMORY_REQUEST_CONTENT_CHARS)`，常量 `:43`）；注入 `:880-893`（`take(MAX_PERSON_PROFILE_LINE_CHARS)`，常量 `:37`，无省略号） |
| P2 `[low]` | `MemoryQuery`/`MemoryDraft` 的 Serialize 与手写 Deserialize 不对称 | **仍在** | 见 §1 第 5 条（当前行号） |
| P3 `[high]` | 固化批内不去重 ⇒ 同批两条打同一记录整批回滚 | **不在本片**（`mind/consolidation.rs`） | 本片对应物 `plan_consolidations` 已专门查过，**无同类缺陷**，见 §3.1 |

---

## 3. 已确认不是问题（有价值的否定结论）

1. **`plan_consolidations` 没有 P3 那种"批内重复目标"**：组键是 `(kind, scope)`（`:642`），一条痕迹
   只落进一个组，同批不可能有两个 step 打同一条记忆；宿主的每条记忆都是 `MemoryStore::remember`
   新写（新 `MemoryId`，没有 `expected_version` 守卫），因此也不存在"第二条撞唯一索引 ⇒ 整批回滚"
   的放大路径。
2. **计划与输入顺序无关，确定性成立**：`:634-638` 按 `(last_seen, key)` 排、`:648` 按 slot 排、
   `:672-677` 组内按 `(last_seen desc, key)` 排；相等只可能出现在同一 `(scope, key)` 的重复行，
   而那是表的主键（`memory_trace_store.rs:357`），不可能出现。测试 `:1899-1921` 覆盖。
   （注意：`plan_consolidations` 的**挑选**是确定的，但选出来的不是"最久没动静"——见 finding 2。）
3. **浮点与衰减的边界是稳的**：`exponential_retention`（`planner.rs:1126-1131`）对非有限或
   ≤ 0 的半衰期直接返回 0；`elapsed` 是 `Duration`，不能为负，极大值走 `exp` 下溢到 0；
   `activation_at`（`:316-326`）用 `signed_duration_since(..).to_std().unwrap_or_default()`，
   时钟回拨 → 0 时长 → 保留率 1.0（偏保守，不会放大）；`decayed_strength`（`:1043-1054`）
   在 `importance = 0` 时给 0、保护线以上原样返回；`reinforced_strength`（`:1058-1062`）
   用 `saturating_add` 再夹 `MAX_MEMORY_IMPORTANCE`；`reinforcement_gain`（`:988-992`）
   `clamp(1, 20)` 真的封顶（0.5 → 10、1.0 → 20、>1 → 20）。NaN 输入无通路：
   `compute` 的 `validate()` 拦、`restore`（`:1165-1176`）把非有限强度归 0。
4. **记忆侧没有"影子 id"问题（世界模型那种）**：`MemoryScope::Person/Conversation` 用的是
   identity store `resolve_external_*` 出来的 canonical UUID（`memory_writeback.rs:611-635`），
   区别于世界模型的 `ShadowScope` v5 派生 id（`identity_store.rs:831-840`）；擦除按 canonical id 删
   `yunxi_memories`（`:958`/`:1008`/`:1221`）确实打得中。**痕迹表是唯一的漏网**（finding 2）。
5. **`MAX_MEMORY_*` / `MAX_PERSON_PROFILE_*` / `MAX_CONSOLIDATION_*` / `MAX_MEMORY_TRACE_*` 逐个都有消费者**：
   `MAX_MEMORY_CONTENT_BYTES/CHARS`（`:656/:663`，超限**拒绝**）、`MAX_MEMORY_IMPORTANCE`
   （`:307/:938/:1173/:1061`，夹或拒）、`MAX_MEMORY_QUERY_BYTES`（`:527` 截断 / `:676` 拒绝）、
   `MAX_MEMORY_TAGS`/`MAX_MEMORY_TAG_BYTES`（`:909/:918`，拒绝）、`MEMORY_PROTECTED_IMPORTANCE`
   （`:28/:856/:1044`）、`MAX_MEMORY_SUBJECT_BYTES`（`:694` 拒绝 / `:752` 截断）、
   `MAX_MEMORY_REQUEST_CONTENT_CHARS`（`:813` **静默截断**）、`MAX_PERSON_PROFILE_LINE_CHARS`
   （`:889` **注入侧静默截断**）、`MAX_PERSON_PROFILE_FACTS`（`:503/:883` 夹与丢弃）、
   `MAX_MEMORY_TRACE_KEY_CHARS`（`:1066` 拒绝 / `:1095` 截断）、`MAX_MEMORY_TRACE_SUMMARY_CHARS`
   （`:1079` 静默截断）、`MAX_MEMORY_TRACE_LIST`（`:138` 宿主 + `runtime.rs:86`）、`MAX_REINFORCEMENT_GAIN`
   （`:989`）、`MAX_CONSOLIDATIONS_PER_BEAT`（`:652`）、`MAX_CONSOLIDATION_EVIDENCE`（`:695`）、
   `MAX_CONSOLIDATION_MEMBERS`（`:690`）、`MAX_CONSOLIDATION_CONTENT_CHARS`（`:819` 拒绝 / `:890` 截断）。
   **没有孤儿常量**；超限行为分三类，其中"静默截断/静默丢弃"的四处是：profile 正文（写入 1000 →
   注入 200，旧 finding）、痕迹摘要（`:1079`）、归纳成员归属（finding 3）、每拍 4 群（finding 2）。
6. **非法 `EncodingTuning` 不会静默废掉编码**：`CognitiveParameters::validate` 会
   `self.memory_encoding.validate()`（`expression.rs:614-616`），配置入口就拒；`EncodingStrength::compute`
   里那个"非法即拒"的分支（`:1127-1133`）只是防御。同样，生产侧 `EncodingEvidence` 的构造
   （`runtime.rs:2073-2110`）每个字段都 clamp 到 `0..=1`，不会整体踩进 `validate()` → 全拒。
7. **`settle` 的 Dropped / Promoted 次序是对的**：先 `promoted.is_some()` 返回 `None`，再
   `is_ripe` → `Promoted`，最后才按 `trace_retention` → `Dropped`（`:518-533`）；已经升格过的痕迹
   不会被重复升格。
8. **`absorb` 的版本推进契约自洽**：Debounced 分支也 `version + 1`（`:472-477`，注释与
   `memory_trace_store.rs:186-196` 的"必须正好是库里那个 + 1"一致），`marked_promoted`/`settled_at`
   都用 `saturating_add`。

---

## 4. 未决线索（未升级为 finding）

1. **`EncodingStrength` / `MemoryTrace` 的 derive `Deserialize` 绕过手写校验**：前者绕过
   `restore` 的 clamp（`memory.rs:1165-1176`），后者绕过 `MemoryTrace::restore` 的
   `activation.max(0.0)`/非有限归零与 `validate_key`/`validate_summary`（`memory_trace.rs:222-252`、
   `:1064-1085`）。今天**没有生产消费者**（`memory_trace_store.rs:99` 走 `restore`；JSON 也表达不了
   NaN），所以只记为潜在陷阱：谁加一个基于 serde 的痕迹存储，或把 `ConsolidationEvidence`
   （`:541-554`，含 `EncodingStrength`）落盘再读回，坏值就会原样进来。要定性需要先找到消费者。
2. **`plan_consolidations` 的输入边界**：宿主 `list` 是 `ORDER BY last_seen DESC LIMIT 256`
   （`memory_trace_store.rs:158-169`）+ 60 天回看（`mind_runtime.rs:42/2881`），而 Core 的
   `MemoryTraceStore::list` 契约**没有规定排序**。超出一拍能看到的痕迹既升不了格、也删不掉
   （`settle` 也只看列出来的那些）。到底是"表 4096 行上限 + `prune_to_capacity` 兜得住"还是真实
   泄漏，需要真库上的痕迹行数证据，我没有。
3. **`reinforcement_gain` 对 `strength = 0` 仍给 +1**（`:988-992` 的 `clamp` 下界是 1）：一次证据
   不合法（`compute` 早退，strength 0、admits false）却被吸收的事件，仍会把那条长期记忆抬 1。
   我找不到"发生了就 +1"这条口径的注释；是缺陷还是本意需要产品确认。
4. **`remember_standing_requirement` 的读回失败是静默的**（`memory.rs:862` 的 `if let Ok(..)`、
   `:868` 的 `let _ =`）：旧条作废失败时调用方仍拿到 `Ok(written)`。这与旧 finding（并发/窗口）
   是同一处的不同侧面，我没有单独升级——因为它需要"recall 或 forget 报错"的独立触发条件，
   而那属于宿主存储故障，我无法从 Core 侧判定频率。
5. **`profile_lines` 的 200 字符截断无省略号**（`:880-893`）：旧 finding 已报，这里只补充
   "本片核对过：core 只导出这一条注入路径，宿主 `core_model.rs` 直接消费它"，修法上属于
   要么抬写入侧上限、要么给标记的产品选择。
