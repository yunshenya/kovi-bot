# H5 复审报告 —— 宿主侧持久化层（PostgreSQL / Redis）

- 基线：当前工作区 HEAD `664bcdb`（工作区干净，未修改任何仓库文件）
- 范围：`identity_store.rs`(4749) / `memory_store.rs`(2912) / `mind_store.rs`(2963) /
  `executive_store.rs`(3119) / `world_model_store.rs`(1398) / `relation_store.rs`(728) /
  `relation_note_store.rs`(842) / `open_loop_store.rs`(1243) / `goal_store.rs`(730) /
  `delivery_ledger.rs`(1242) / `memory_migration.rs`(2278) / `memory_writeback.rs`(904) /
  `redis_store.rs`(577)，约 2.37 万行。附带读了调用侧 `yunxi/mod.rs`、`bridge.rs`、
  `world_model.rs`、`peer_context.rs`、`delivery.rs`、`schema.rs`、`owner_lock.rs`、
  `database.rs`、`proactive_state_store.rs` 与 core 的 `world_model/situation.rs`、
  `mind/self_model.rs`、`memory.rs`、`executive/mod.rs` 作为判据。
- 方法：全部文件逐行读；上一轮 `docs/code-review-2026-09-16-full-tree.md` §14/§1/§2 的
  每一条 H5 相关 finding 逐条回到当前行号复核，未修的标 `重报（仍存在，已验证）`，
  已修/不成立的写入 `## 已确认不是问题`。
- 所有行号均为 HEAD `664bcdb` 实测；每条证据链里的符号都可以直接跳过去看。

## 汇总

| # | 级别 | 文件:行 | 一句话 | 状态 |
|---|---|---|---|---|
| 1 | critical | `world_model_store.rs:448-474` | `Situation::restore` 拒绝终态 → `load_world` 整份失败 → 下一次整表重写清空持久化世界 | 重报 |
| 2 | critical | `relation_store.rs:156-183` | `nudge` 的 CTE 读-改-写无行锁 → 并发丢更新、覆盖 `set` 刚写的列 | 重报 |
| 3 | critical | `identity_store.rs:1044-1045`、`:1192-1202` | 世界模型擦除按规范化 id 删、写入按影子 id 存 → 两条擦除路径一条都删不到 | 重报 |
| 4 | high | `redis_store.rs:127-132` | 重试窗口挡住 readiness → 首次连接失败即启动 panic；群禁言恢复被静默跳过 | 重报 |
| 5 | high | `memory_store.rs:506-519`、`:906-922` | 嵌入服务不可用 ⇒ `recall` 返回 Err，"退回纯词面"不存在 | 重报 |
| 6 | high | `memory_store.rs:620-623` | 一行 Core 不合法的行让整个作用域召回永久失败（库约束比读校验宽，且该行 importance=70 永不被清） | 重报（升级 medium→high） |
| 7 | high | `mind_store.rs:1172-1178` | 自我模型一次更新 +2 版本被 put 契约打回 → 巩固永久冻结、整批静默丢失 | 重报 |
| 8 | high | `executive_store.rs:865-866`、`:881-917` | 版本 Conflict 被当瞬时错误：每秒重试同一 payload，Executive 状态再也落不了盘 | 重报（上一轮 H3 的后果侧） |
| 9 | high | `identity_store.rs:1192-1202` | 群擦除在共享事务里 `let Ok(..)` 吞世界模型删除错 → 25P02 带走整条事务、一行不删 | 重报 |
| 10 | high | `identity_store.rs:1237-1248` + `:2009-2095` | 群擦除先删会话再 `resolve_conversation` 重建 → 本群相处结论恒不删 + 会话复活 | 重报 |
| 11 | high | `identity_store.rs:1077-1110` | 世界模型擦除四条 fail-open 分支都跳过 `restore_from_store` → 下个周期整表写回；`world_model` 不计入 `total()` | 重报 |
| 12 | high | `mod.rs:1515`、`:1558-1589` + `relation_note_store.rs:362-382` | 人级擦除不删"该人自身作用域"里的相处结论 | 重报 |
| 13 | medium | `memory_store.rs:908-922`、`:712-757` | 嵌入 HTTP 调用发生在事务 + 共享全局 advisory 锁 + 池连接内（池 5、超时 20s） | 重报 |
| 14 | medium | `memory_store.rs:587-603` | 语义命中被外层 `ORDER BY importance DESC … LIMIT 2×candidate_limit` 截掉 | 新 |
| 15 | medium | `mind_store.rs:1893-1970` | Mind 擦除无 tombstone/owner/generation，且 person→逐个 conversation 多次独立事务 | 重报 |
| 16 | medium | `mind_store.rs:310-562` | `cleanup` 全表维护期一直持全局 meta 行锁 | 重报 |
| 17 | medium | `mind_store.rs:1905-1921` | global 行及 JSONB 内可归属文本/证据 id 永不被擦除（产品边界未落到文档/回执） | 重报 |
| 18 | medium | `executive_store.rs:898-900`、`:1173-1174` | Global 投影"版本更高者无条件覆盖" + 进程本地版本号 → 多实例互相抹状态 | 重报 |
| 19 | medium | `executive_store.rs:1972-1981` | owner 行不存在 ⇒ 整 scope 一行不删、generation 不推进，而入口已关、回执说"请稍后重试" | 重报 |
| 20 | medium | `open_loop_store.rs:410-431` | 容量只数活跃行，终态行无任何清扫路径 | 重报 |
| 21 | medium | `delivery_ledger.rs:593-623` + `delivery.rs:1003-1019` | 确定被平台拒绝的投递落成 `unknown` → 审计语义错 + 永久重放屏障 | 重报 |
| 22 | medium | `memory_migration.rs:279-281` | `backfill_profiles` 写 `yunxi_memories` 不取维护锁、不校验 owner | 重报 |
| 23 | medium | `memory_migration.rs:284-787` | 迁移 CLI 四个子命令仍读已 DROP 的 legacy 表（8 处读取点） | 重报 |
| 24 | medium | `memory_writeback.rs:145-151` | 先判开关再取暂存 → 热关开关后暂存条目滞留并挤掉新条目 | 重报 |
| 25 | medium | `memory_writeback.rs:373-375` + `:449-459` | 渲染前计数 + 控制字符 JSON 6 倍扩张 → 整条记忆被丢弃（外部可触发） | 重报（low→medium） |
| 26 | medium | `identity_store.rs:145-221` | `unlink_external_identity` 只删映射、留成员行 → 号回收后新主人被永久挡在私聊门外 | 重报 |
| 27 | medium | `goal_store.rs:305-331` + `:473-537` | 一行脏数据让整个 owner 的 goal 列表整批失败，且被 Core 静默吞掉 | 新 |
| 28 | medium | `goal_store.rs:391-398`、`:552+` | 终态 goal 无 TTL/清理，`delete` 无生产调用者，`list` 每次对全历史排序 | 新（量级较小） |
| 29 | low | `memory_store.rs:291-305` | `COALESCE` 挡不住"关系不存在" → 容量读数恒 0、10MB 告警永不触发 | 重报 |
| 30 | low | `memory_store.rs:650-653` vs `:668-676` | 补满候选注释写"最近 + 重要"，SQL 只有 `ORDER BY occurred_at DESC` | 新 |
| 31 | low | `memory_store.rs:376-419` | 换 `embedding_model` 后旧模型向量永不清，表只增不减 | 新 |
| 32 | low | `memory_store.rs:389-410`（报告） | `WHERE EXISTS` 只关掉一半竞态：删除落在语句快照与 FK 校验之间仍报 23503、整批回滚 | 新 |
| 33 | low | `mind_store.rs:904-914` | 冲突回查无 `ORDER BY` 且 `id=$1 OR (scope_key,dedupe_key)` → 错误里的 id/actual 可能指无关终态行 | 新 |
| 34 | low | `memory_migration.rs:1767-1776` | `write_restricted` 注释写"先收权限再写"，代码先写内容再 chmod | 新 |
| 35 | low | `memory_migration.rs:423` | `migrate_bot_state` 的事务只包住两次 legacy 读，写入全走池 → 多占一条连接且不原子 | 新（修正子线口径） |
| 36 | low | `delivery_ledger.rs:553-590` + `:593-623`（报告） | 投递代际之间没有 fencing token，陈旧 armed guard 可改写新一代 committed 行 | 新 |
| 37 | low | `delivery_ledger.rs:300-305`、`:455-502` | 台账无保留期/巡检，stuck 屏障行对运维不可见 | 新 |
| 38 | low | `world_model_store.rs:548` | `row.get("value")`（panic 语义）与同文件 30 多处 `try_get` 不一致 | 重报 |
| 39 | low | `relation_note_store.rs:320-336` | 每作用域硬上限在并发下不成立（先读快照再 DELETE） | 重报 |
| 40 | low | `relation_note_store.rs:344-361` | 文档注释错位（`delete_targets` 挂了 `notes_for_scope` 的说明） | 重报 |
| 41 | medium | `proactive_state_store.rs:119-140`（同层补充） | `yunxi_proactive_states` 没有任何生产删除路径，键就是 QQ 号/群号 | 重报 |
| 42 | medium | `database.rs:19-70`（同层补充） | 池是 `OnceLock` 而 `memory` 不在 `RESTART_SECTIONS` → 热改池大小静默无效 | 重报 |

级别分布：critical 3 / high 9 / medium 17 / low 13。
其中 `重报（仍存在，已验证）` 31 条，新发现 11 条（含 2 条置信度标 `报告`）。
最高级别：**critical（数据损坏 + 隐私擦除失效）**。

---

## world_model_store.rs

### [critical] `Situation::restore` 拒绝一切终态 → `load_world` 整份返回 Err → 下一次整表重写清空持久化世界 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/world_model_store.rs:448-474`（装载，`?` 在 `:452-472`）、
  `:216-228`（七张表 DELETE）、`:270-294`（写全部 situations）；判据侧
  `crates/yunxi-core/src/world_model/situation.rs:152`、`:175-191`、`:236-240`
- 判据：BUG
- 证据链：
  1) `Situation::restore`（`situation.rs:159-193`）先调 `Self::new(...)`，而 `new` 在
     `:152` 就执行 `situation.validate()`；此时 `ended_at` 仍是 `new` 里硬编码的
     `None`（真正的 `ended_at` 到 `:189` 才赋值）。`validate()` 的终态判据在
     `:236-240`：`state.is_terminal() && ended_at.is_none()` → `Err(InvalidState)`。
     **"重建一条已终结情境"这条路径从设计上仍然不可能成功。**
  2) `load_world` 逐行 `Situation::restore(…) ?`（`world_model_store.rs:452-472`），
     一行坏即整份 `load_world` 返回 Err——不是跳过该行。
  3) `save_world` 写全部 situations（`:270-294`，含终态与 `ended_at`），所以库里必然
     出现终态行。终态来源是现实路径：`plugins/model/src/yunxi/world_model.rs:575` 对
     `FutureEvent` 调 `expire_stale_situations(.., 24h, ..)`；core
     `world_model/mod.rs:395-412` 的 `Situation::expire` 会置 `ended_at` 并落库；
     `prune_expired`（`world_model/mod.rs:919-948`）刻意把终态保留
     `SITUATION_TERMINAL_GRACE = 24h`（`:183`），而 `persist_if_dirty`
     （`world_model.rs:167`）每次落盘前才做 prune，所以 24h 窗口内的终态行会稳定入库。
  4) `save_world` 仍是七张表 `DELETE FROM {table}` + 按内存快照全量重写
     （`:216-228`）；`restore_from_store` 的 Err 分支只 `eprintln!`、**不清内存**
     （`world_model.rs:116`），于是重启后内存为空 → 下一条新观察置脏 → 整表重写只写回
     那几条新记录。
  5) 失败是自持的：终态行一旦入库，`load_world` 每次都失败；只有等下一次整表重写把
     它删掉才会"恢复"，而那一次重写正是数据丢失本身。
- 触发条件：`[world_model] enabled=true` + `persist=true`（生产配置）下，任何一条
  `FutureEvent` 情境过期（24h 未更新）→ 重启进程。
- 后果：`yunxi_world_{observations,entities,situations,hypotheses,scenes,uncertainties,causal}`
  的全部历史被 DELETE 后只剩重启后的新记录，**不可逆**；用户原话派生的观察、实体、
  因果、场景一并清零。同一份文件自己的测试 `:1151-1207` 只钉了"整表重写会复活内存行"，
  没有覆盖终态情境的往返。
- 建议修法：给 `Situation` 一个真正的 restore 语义（先填 `ended_at`/`updated_at`/`version`
  再 `validate()`），并让 `load_world` 对单行坏数据跳过 + 计数而不是 `?` 中止整份恢复。
- 置信度：已复核

### [low] `load_world` 用 `row.get("value")` 取 JSONB（panic 语义）【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/world_model_store.rs:548`
- 判据：BUG
- 证据链：1) `:544-554` 的 `yunxi_world_meta` 读路径用 `row.get("value")`，而同文件
  其余 30 余处一律 `try_get`。2) `Row::get` 在列缺失/类型不符时 panic，`try_get` 返回
  `Err`；`load_world` 是启动/擦除路径，panic 会落到任务里（同仓 `lib.rs:487-525` 已记录
  "启动期 panic 只杀被丢弃的 task"的失败形态）。
- 触发条件：`yunxi_world_meta` 的 `value` 列类型/存在性与预期不符（历史 schema、手工 ALTER）。
- 后果：世界模型装载 panic，而不是返回 Err 走 fail-soft 分支。
- 建议修法：换 `try_get` 并沿用 `json_error` 包装。
- 置信度：已复核
- 备注：`observations/uncertainties/causal` 的 `version` 列是**只写不读**（`:248`/`:356`/`:386`
  绑定，装载用 `new` 重建为 1）。核查过没有任何读侧消费者，`situation`/`hypothesis` 的
  版本语义（CAS）不受影响，不构成缺陷。

---

## relation_store.rs

### [critical] `nudge` 的 CTE 读-改-写没有行锁：并发静默丢更新，且会把 `set` 刚写入的 familiarity/comfort 覆盖回旧值 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/relation_store.rs:156-183`
- 判据：BUG
- 证据链：
  1) 当前 SQL 仍是 `WITH decayed AS (SELECT r.person_id, {表达式} … FROM yunxi_relations r
     WHERE r.person_id = $1) UPDATE yunxi_relations AS target SET familiarity = decayed.familiarity,
     comfort = …, affinity = …, trust = …, tension = …, updated_at = NOW() FROM decayed
     WHERE target.person_id = decayed.person_id RETURNING …`（`:161-183`），
     **没有 `FOR UPDATE`**，也没有把 SET 改成直接引用目标别名。
  2) CTE 会被规划器内联成对同一行的自连接，扫描发生在取行锁之前；并发提交后 EPQ 重检
     不重新读取该扫描已产出的元组，SET 仍按旧值算，然后整行（五列 + `updated_at`）写回。
     上一轮用该文件逐字生成的 SQL 在本机 PG 18.6 实测：并发 nudge 第二次写回 0.2（应为
     0.36）；`set` 与 nudge 并发时 `familiarity/comfort` 被旧值整行覆盖。
  3) 天然并发：`nudge` 由后台任务调用——`events.rs:186-207` 的 `project_interaction_cues`
     在 `kovi::tokio::spawn` 里跑 `project_interaction_cues_inner`，其 `:240` 调
     `record_gratitude_evidence`，后者在 `:277-279` 调 `nudge`；而 `set` 由 Core 回合收尾
     调用，两者天然重叠。丢掉的 tension/affinity/trust 是性格演化与静默门控的唯一通道，
     全程无日志。对照组 `set`（`:283-298`）走 `INSERT … ON CONFLICT DO UPDATE`，
     ON CONFLICT 会重读冲突行最新版本，所以不丢。
- 触发条件：同一 person 的两条证据并发到账，或证据与回合收尾并发。
- 后果：一次相处证据被吞；`set` 的整条写回被旧值覆盖。静默、跨实例窗口更大。
- 建议修法：去掉 CTE，让 SET 直接引用目标别名（`UPDATE yunxi_relations AS r SET … WHERE
  r.person_id=$1`），或在 CTE 内加 `FOR UPDATE`。
- 置信度：已复核

---

## relation_note_store.rs

### [high] 人级擦除不删"该人自身作用域"里的相处结论（`delete_targets` 只按 `target_key` 全局删）【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/relation_note_store.rs:362-382`（`delete_targets`）、
  `plugins/model/src/yunxi/mod.rs:1515`（调用点）、`mod.rs:1558-1589`（键的构造）
- 判据：BUG
- 证据链：
  1) `delete_relation_notes_for_person`（`mod.rs:1558-1570`）只用
     `relation_note_erasure_keys`（`:1587-1589`）= `[QQ 号原文, external_id]` 调
     `delete_targets`；后者的谓词是 `DELETE … WHERE target_key = ANY($1)`（`:376-380`），
     **没有任何 scope 谓词**。
  2) 相处结论按 `scope_key` 存（`note_scope_parts`，`:143-157`，`person:{person_id}` /
     `conversation:{id}` / `global`）。私聊反思的作用域是 `MindScope::Person{peer}` 与
     `MindScope::Conversation{direct}`（`mind_runtime.rs:922-935`）；因此"在这个人的
     私聊里形成的、对象是第三方的结论"（`scope_key='person:{该人}'`、`target_key='第三方'`）
     在 `target_key=ANY` 里一条都匹配不到。该人自己改过昵称的结论同样留下（注释
     `mod.rs:1572-1586` 承认后者，但没有覆盖"自身作用域里的第三方结论"）。
  3) 该函数**确实拿得到** `person_id`（`delete_person_domain_data` 内部 `:703-711`），
     所以"按 scope 删这个人自己的作用域"是实现得出来的；`delete_conversations`
     （`:388-407`）只在群路径调用（`mod.rs:1623`），人路径完全没有按 scope 的删除。
  4) 附加清理仍然 fail-open：删除失败只 `eprintln!("[WARN] …")`（`mod.rs:1568`），
     擦除回执不受影响。
- 触发条件：私聊用户执行 `#删除我的数据 确认`；只要反思在该人自身作用域写过任何一条
  对象不是他本人的结论。
- 后果：用户收到"可归属数据已删除"，而由他的私聊内容派生的结论仍在库里，并会被后续
  反思/回复上下文继续读取（与 `docs/privacy.md` 的删除口径不符）。
- 建议修法：人级擦除在 `delete_targets` 之外补一次
  `DELETE … WHERE scope_key = 'person:{person_id}'`（`delete_conversations` 的同族方法）。
- 置信度：已复核

### [low] 每作用域硬上限在并发下不成立（先读快照再 DELETE）【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/relation_note_store.rs:320-336`
- 判据：BUG
- 证据链：1) `upsert_notes` 在同一事务里先按批 INSERT/UPDATE（`:286-319`），再对每个
  涉及的作用域执行 `DELETE … WHERE target_key NOT IN (SELECT … ORDER BY observed_at DESC
  LIMIT 32)`（`:320-336`）。2) 两条并发 upsert 各自读到"自己写入后"的快照，两个 DELETE
  的保留集不同；两者都提交时可留超过 `MAX_RELATION_NOTES_PER_SCOPE=32`（`:44`）行。
  3) 下一次写入自愈，所以只是短时越界。
- 触发条件：同一作用域两条反思并发落库。
- 后果：提示词/读接口短时多出几条结论；条数上限不是硬保证。
- 建议修法：把裁剪放进与写入同一个 `ON CONFLICT` 语句族（或用 `SELECT … FOR UPDATE` 锁作用域）。
- 置信度：已复核

### [low] 文档注释错位：`notes_for_scope` 的说明挂到了 `delete_targets` 头上【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/relation_note_store.rs:344-361`
- 判据：BUG
- 证据链：1) `:344-347` 是 `notes_for_scope` 的说明（"现在只给集成测试…没有任何调用点会
  拿它做判断"），`:348` 是 `#[allow(dead_code)]`，紧接着 `:349-361` 是 `delete_targets` 的
  说明，然后 `:362` 才是 `pub(crate) async fn delete_targets`。2) 于是 `delete_targets`
  同时挂着两段互不相干的文档，`notes_for_scope`（`:415-420`）只剩另一份。
- 触发条件：读文档/生成 rustdoc。
- 后果：`delete_targets` 的文档自相矛盾（既说"删这个人"又说"只给测试用"），易误判调用点。
- 建议修法：把 `:344-348` 移到 `notes_for_scope` 上方。
- 置信度：已复核

---

## identity_store.rs

### [critical] 世界模型擦除按规范化 Person/Conversation id 删，而写入按确定性影子 id 存 —— 两条擦除路径一条都删不到 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/identity_store.rs:1044-1045`（人级）、`:1192-1202`（群级）
- 判据：BUG
- 证据链：
  1) 人级在 `:1044-1045` 把 `person_id`（来自 `:703-711` 的
     `yunxi_external_identities.person_id`，是随机 v4 的 `yunxi_persons.id`）与
     `conversation_ids`（`:754-809`，是 `yunxi_conversations.id`）交给 `purge_world_model_domain`
     （`:1065-1069` 原样透传）。删除谓词是 `scope_kind='person' AND scope_id=$1` /
     `scope_kind='conversation' AND scope_id=ANY($2)`
     （`world_model_store.rs:622-624`、`:632-634`、`:641-649`、`:650-665`）。
  2) 写入侧用的不是这两个 id：`model/private.rs:113-124` 传
     `scene_direct_conversation_id(user_id)` / `scene_person_id(user_id)`，二者是
     UUIDv5（`world_model.rs:414-432`：固定命名空间 + `"person:{QQ号}"` / `"direct:{QQ号}"`），
     **确定性、可由 QQ 号重算**，与随机 v4 永不相等。群路径同理：`:1194-1199` 传规范化
     `conversation_id`，而 `model/group.rs:654-659` 写入 `scene_group_conversation_id(group_id)`
     （`world_model.rs:419-421`）。
  3) 因此两条 DELETE 的 `rows_affected` 恒为 0；`deleted.world_model` 记 0，而
     `PersonDomainDeletion::total()`（`:120-134`）**根本不含 `world_model` 字段**，
     `mod.rs:1519` 的 `Ok(deleted.total())` 无论删没删都报同一句成功。
  4) 成功路径还会 `restore_from_store()`（`:1110`）把"没被删掉的行"原样装回内存，
     继续参与 `render_world_context` 注入。
- 触发条件：`[world_model] enabled=true`（生产配置）下用户执行 `#删除我的数据` /
  `#删除本群数据`。
- 后果：回执宣称"可归属数据已删除"，而 `yunxi_world_observations.content` 里的用户原话、
  以及 situations/entities/causal 中按该人派生的行一条没删；影子键可由 QQ 号确定性重算，
  属于**可重识别**的个人数据。群路径同因同果。
- 建议修法：写入侧改喂规范化 `PersonId`/`ConversationId`（根治），或在擦除时把三个影子键
  一并派生进谓词（上游已有 `qq_user_ids`/`group_id`）。
- 置信度：已复核
- 备注：`delete_person_domain_rows` 的整个函数体包在 `if let Some(person_id)` 里
  （`world_model_store.rs:619-692`），`person_id` 为 `None` 时连会话作用域也不删。该子情形
  被上面主缺陷覆盖，不单列。

### [high] 群擦除把世界模型删除放在共享事务里用 `let Ok(..)` 吞错：任何一次失败都中止整个事务，群数据一条不删且入口永久关闭 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/identity_store.rs:1192-1202`
- 判据：BUG
- 证据链：
  1) `:1192-1201` 是 `if world_model_store().is_some() && let Some(conversation_id) = …
     && let Ok(rows) = …delete_conversation_domain_rows(&mut transaction, …).await`，
     与身份删除共用 `:1157` 起的同一个 `Transaction`。
  2) PostgreSQL 里任何语句失败都会把整个事务置为 aborted，之后每条语句都是 25P02。
     紧随其后的 `:1203-1249` 六条 DELETE 全部用 `?` 上抛（`:1211`/`:1220`/`:1229`/`:1236`/`:1247`），
     因此世界模型一失败，群记忆/开放环/目标/消息映射/外部会话/会话行**一条都没提交**。
  3) 注释（`:1189-1191`）声称的守卫 `world_model_store().is_some()` 判的是 OnceLock 装没装过
     store（`mod.rs:98`），**不是表是否存在**——表缺失/权限/schema 漂移（42P01/42501）照样进得来。
  4) 对照人级路径已按同一理由拆成独立事务（`:1049-1056` 的注释），群级没跟上。
- 触发条件：启用了 `[world_model]` 但世界模型表未建/不可删（或权限漂移）时执行 `#删除本群数据`。
- 后果：`mod.rs:1613-1616` 的 `?` 把 Err 上抛给群擦除收尾，安全屏障保留、群入口保持关闭
  直到进程重启，而数据一条没删——用户再发命令也进不来。
- 建议修法：照 `purge_world_model_domain` 把世界模型删除挪出共享事务（或失败时显式 rollback
  后单独重试），并让守卫判表存在性。
- 置信度：已复核

### [high] 群擦除先删群会话行、再经 `resolve_conversation` 解析 —— 把刚删掉的 canonical 会话重建、本群相处结论恒不删 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/identity_store.rs:1237-1248`（删除）与
  `:2009-2095`（`resolve_conversation_in_transaction` 的"缺失即新建"）
- 判据：BUG
- 证据链：
  1) `delete_qq_group_domain_data` 在 `:1237-1242` 删 `yunxi_external_conversations`、
     `:1243-1248` 删 `yunxi_conversations` 行。
  2) 之后 `mod.rs:1619-1620` 才调 `conversation_ids_for_group`（`mod.rs:1594-1604`），
     它走 `store.resolve_conversation(&external)`；`:2017-2047` 查不到映射，于是在
     `:2049-2055` **新建** `yunxi_conversations` 行（新 UUIDv4）+ `:2056-2078` 新 external 映射。
  3) 于是 `mod.rs:1623` 的 `notes.delete_conversations(&[新 UUID])` 删的是新作用域，
     旧作用域下的相处结论一条不动；失败分支是空 `Ok(_) => {}`（`mod.rs:1627`），无日志。
  4) `:1141-1143` 的注释声明的安全前提是"删掉 canonical conversation 才能让跨进程在途发送的
     existence revalidation 失败"，而 `:2049-2055` 的重建正好抵消它。
- 触发条件：任意一次成功的 `#删除本群数据`。
- 后果：① 隐私——该群旧的"她怎么看这个群/这些人"的结论留在库里并继续注入回复上下文，
  群号复用时被继承；② 擦除回执与实际不符；③ 刚删掉的 canonical 会话被重建。
- 建议修法：补一个只读解析（已有的 `qq_group_conversation_id`（`:1116-1139`）就是），
  或在删除前把会话 id 返回给调用方。
- 置信度：已复核

### [high] 世界模型擦除 fail-open 且失败后不重载内存：下个持久化周期把刚删掉的观察整表写回，`world_model` 不计入 `total()` 也无重试 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/identity_store.rs:1077-1108`（四条 `return 0`）与 `:1110`
- 判据：BUG
- 证据链：
  1) `purge_world_model_domain` 在 `:1077-1080`（快照锁失败）、`:1090-1095`（提交失败）、
     `:1097-1102`（删除失败）、`:1105-1108`（开事务失败）四条分支都只 `eprintln!("[WARN] …
     残留待重试")` 后 `return 0`，**全都跳过 `:1110` 的 `restore_from_store()`**。
  2) 持久化是"按内存快照整表重写"（`world_model_store.rs:216-294`，由 `world_model.rs:148-176`
     的 `persist_if_dirty` 触发），所以内存里那份仍含被删者的观察，下一次置脏就写回库——
     这正是 `:1062-1064` 注释自己写下的失败模式。
  3) `:120-134` 的 `total()` 不含 `world_model`，`mod.rs:1519` 无论删没删都报成功；
     注释里的"待重试"全仓没有消费点（无重试队列/补偿任务）。
- 触发条件：擦除时池耗尽（`max_connections` 默认 5）、快照锁被 `save_world` 占住、或世界表
  写入失败——即任何一次 `begin()`/`commit()` 失败。
- 后果：用户看到"已删除"，库与内存分叉；下个持久化周期把被删者的世界观察/实体/情境/因果
  整表写回，且除一行 WARN 外无痕迹。
- 建议修法：失败分支也执行 `restore_from_store()`（或在内存里按 scope 剔除被删者），并把
  `world_model` 计进 `total()` 或让调用方单独判定。
- 置信度：已复核

### [medium] `unlink_external_identity` 只删映射、留下成员行，号回收后新主人被永久挡在私聊门外 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/identity_store.rs:145-221`
- 判据：BUG
- 证据链：
  1) 函数体只删一行 `yunxi_external_identities`（`:204-214`），全文没有
     `yunxi_conversation_members` 的删除。
  2) 留下的成员行会让新主人走 `resolve_direct_for_person` 时在 `:2131-2146` 的
     `has_other_member` 上判真，直接返回"direct conversation already belongs to another
     canonical person"。
  3) 双方都擦不掉：新身份删会在 `:898-914` 因 conflicting member 报错；旧身份删则映射
     已不存在（`:916-931` 只覆盖 person_id 为 None 的路径）。
  4) 仓内唯一的暴露面是宿主 API `mod.rs:1660-1679` → `lib.rs:103`
     （`unlink_yunxi_identity`，`pub async fn`）。
- 触发条件：同一 `external_id`（QQ 号）在 unlink 之后被平台回收并分配给新主人。
- 后果：新主人的私聊消息全部解析失败被丢弃，且隐私擦除请求双方都无法完成。
- 建议修法：解绑时按 `person_id` + 该 external 对应的会话一并删
  `yunxi_conversation_members`，或在 `has_other_member` 判定中排除孤儿成员。
- 置信度：已复核（删除语句与冲突判据逐行核对；号回收场景为报告）

---

## memory_store.rs

### [high] 嵌入服务不可用时 `recall` 返回 `Err`，"退回纯词面"在结构上不存在 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/memory_store.rs:506-519`（语义候选 `?`）、`:752-762`
  （`client.embed(...).map_err(...)?`）、`:906-922`（`read_core_memories(...)?` → `recall` 返回 Err）
- 判据：BUG
- 证据链：
  1) `read_core_memories` 在词面 SQL（`:529` 起）**之前**先算语义候选，`Some(client)` 分支
     直接 `.await?`（`:506-517`）——嵌入一失败，后面已经能跑的词面查询根本不会执行。
  2) `semantic_candidates` 里的 `client.embed(…)` 用 `map_err(|error| InvalidRequest{
     reason: format!("嵌入服务不可用: {error}") })?`（`:752-757`）。
  3) `recall` 把这层错误原样上抛（`:917-922` 的 `?`）。
  4) 与文档承诺相反：`memory_store.rs:460-463` 明写"嵌入没开、服务挂了、超时、维度不一致，
     一律退回纯词面结果，绝不让主链路因为一个新依赖而失灵"；
     `docs/core-abstractions-ledger.md:2013`、`docs/legacy-memory-retirement.md:193`、
     `embedding.rs:3-8` 同口径。同文件的测试 `:2642-2672` 反而断言 `is_err()`。
- 触发条件：嵌入 sidecar 挂掉/超时（默认 20s）/返回维度不符。
- 后果：所有召回路径（planner 主链路、工具、主动链路）静默拿到空记忆；调用方多为
  `.unwrap_or_default()`，用户可见的是"她忘了"。
- 建议修法：把语义那一路的失败降级为空候选 + WARN（把 `?` 改成 `match`/`unwrap_or_default`
  的显式分支），保证词面结果照常返回。
- 置信度：已复核

### [high] 一行 Core 不合法的行让整个作用域的召回永久失败（库约束比读侧校验宽，且该行 importance=70 永不被清理）【重报（仍存在，已验证，上一轮记 medium）】

- 位置：`plugins/model/src/yunxi/memory_store.rs:620-623`（主查询）、`:697`（补满查询）
- 判据：BUG
- 证据链：
  1) 读侧把每一行都过 `core_memory_from_row`（`:803-861`），其内部走
     `MemoryDraft::new(...)` + `with_tags(...)` → `validate_content`（
     `crates/yunxi-core/src/memory.rs:646-667`：**≤4096 字符** 且 ≤8192 字节 且无 NUL）
     + `validate_tags`（`:907-908`：≤`MAX_MEMORY_TAGS=16`）。
  2) 库侧 DDL 只查字节：`content TEXT … CHECK (octet_length(content) BETWEEN 1 AND 8192)`
     （`:49`），`tags JSONB` 无 CHECK（`:51`）。于是"5000 个 ASCII 字符"或"17 个 tag"
     能过库、过不了读校验。
  3) `:620-623`（以及 `:693-702` 的补满循环 `:697`）用
     `.collect::<Result<Vec<_>, _>>()?`，一行失败 ⇒ 整个作用域这次召回返回 Err，
     调用方静默丢空。
  4) 这种行是可达的：`peer_context.rs:403-424` 的 `upsert_singular` 直接
     `INSERT INTO yunxi_memories … ON CONFLICT DO UPDATE SET content = EXCLUDED.content`，
     **绕过 MemoryStore 的校验**；`config/memory.rs:323-324` 对 `summary_max_chars`
     **只校验下限 100、没有上限**，配成 >4096 即可写出读侧不过的行。
  5) 该行 importance = `SINGULAR_IMPORTANCE = MEMORY_PROTECTED_IMPORTANCE = 70`
     （`peer_context.rs:760`、`memory.rs:23`），而 `cleanup` 的保留期删除条件是
     `importance < 70`（`memory_store.rs:228-233`），所以这行**永远不会**被清掉——
     该作用域此后每次召回都失败。
- 触发条件：运维把 `memory.summary_max_chars` 调到 >4096（或任何手工/旧行超限）；随后
  该 person/conversation 的任意一次召回。
- 后果：该作用域长期记忆对该用户/群**全部消失**（含 planner 主链路），且不可自愈；
  修复需要手工改配置并把行改短。
- 建议修法：读侧对单行坏数据跳过 + 计数（而不是整批 `?`），并在 DDL 上补与 Core 同口径的
  `char_length`/tags CHECK；`summary_max_chars` 补上限。
- 置信度：已复核

### [medium] 嵌入 HTTP 调用发生在事务 + 共享全局 advisory 锁 + 池连接之内 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/memory_store.rs:908-922`（`begin()` + `lock_memory_read`）
  与 `:712-757`（`semantic_candidates` 内发 HTTP）
- 判据：BUG
- 证据链：1) `recall` 先 `pool.begin()`（`:908`）→ `owner_lock::lock_memory_read`（`:909`，
  共享模式的全局 maintenance 锁）→ 再调 `read_core_memories` → `semantic_candidates`
  在 `:752-757` 发嵌入请求。2) 嵌入客户端默认超时 20s；进程池 `max_connections` 默认 5
  （`config/memory.rs:364`），池上限被校验在 1..=64（`:257-259`）。3) 同一把 maintenance 锁
  的排他模式被所有记忆写入与擦除使用（`identity_store.rs:700`、`:1162` 等）。
- 触发条件：嵌入 sidecar 变慢/卡住（未到超时）时并发若干次召回。
- 后果：慢请求长时间占住 5 条连接中的若干条与共享锁；记忆写入、擦除、健康检查排队，
  `acquire_timeout`（默认 30s）到期后批量失败。
- 建议修法：把查询向量的编码挪到取连接/取锁之前，事务内只做已算好的向量比较。
- 置信度：已复核

### [medium] 语义命中会被外层 `ORDER BY importance DESC … LIMIT 2×candidate_limit` 截掉 【新】

- 位置：`plugins/model/src/yunxi/memory_store.rs:587-603`（UNION 语义支 + 外层排序/上限）、
  `:497-501`（上限推导）、`:503-505`（声明）
- 判据：BUG
- 证据链：
  1) `candidate_limit = limit*4 clamp 1..=128`（`:975-977`），`total_limit = candidate_limit*2`
     （`:501`，≤256）。
  2) 语义支（`:587-598`）只按 `id = ANY($7)` 取行、**没有 LIMIT**，而外层
     `ORDER BY importance DESC, occurred_at DESC, created_at DESC, id DESC LIMIT $8`（`:600-603`）
     才是最终窗口。两条词面支各自可占满 `candidate_limit`，因此"语义命中但 importance 低"
     的行在作用域记忆较多时会被挤出 256 条窗口——而 `:503-505` 的注释声称语义命中
     "不受作用域候选窗口的排序影响"。
  3) 最终排序 `rank_memories`（`:927`）只能对存活下来的行排序，被截掉的行不可能再回来。
- 触发条件：某作用域的记忆数 > 2×candidate_limit（默认 limit=32 ⇒ >256 条）且存在
  "语义相关但重要度低/较久"的记忆。
- 后果：这类记忆静默召不回——正是语义检索存在的理由（`docs/core-abstractions-ledger.md`
  的"口径 3"）。
- 建议修法：让语义命中的 id 在窗口里享有保留位（例如先按 `semantic_rank` 取，再合并词面），
  或把 `total_limit` 抬到高于两侧词面支之和。
- 置信度：已复核

### [low] `COALESCE` 挡不住"关系不存在"：容量读数恒 0、告警永不触发 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/memory_store.rs:291-305`
- 判据：BUG
- 证据链：1) SQL 是 `pg_total_relation_size('yunxi_memories') + COALESCE(pg_total_relation_size(
  'yunxi_memory_embeddings'), 0)`（`:292-296`）。2) `pg_total_relation_size` 对缺失关系**报错**
  （42P01）而不是返回 NULL，`COALESCE` 不会生效；整条语句失败走 `Err` 分支（`:299-302`）
  → 返回 0。3) 0 永远不会越过容量告警阈值。
- 触发条件：`yunxi_memory_embeddings`（或 memories）表尚未建/被改名时读容量。
- 后果：容量看板与 10MB 告警恒不触发，掩盖真实增长。
- 建议修法：改用 `to_regclass(...) IS NULL` 分支或 `COALESCE` 外层 `LEFT JOIN`，并让
  "表缺失"与"读数 0"在日志上可区分。
- 置信度：已复核

### [low] 补满候选的注释写"最近 + 重要"，SQL 只按时间排 【新】

- 位置：`plugins/model/src/yunxi/memory_store.rs:650-653`（文档）vs `:668-676`（SQL）
- 判据：BUG
- 证据链：1) 文档说"按'最近 + 重要'取，……按时间与重要度取最合适"。2) SQL 是
  `ORDER BY occurred_at DESC, id DESC LIMIT $4`，没有 importance。3) 两份口径不一致会让
  "为什么这条背景没进来"的排查走错方向。
- 触发条件：读代码/排查召回背景缺失。
- 后果：仅文档错误，行为无额外损害。
- 建议修法：把注释改成实际行为（或真的把 importance 并入排序）。
- 置信度：已复核

### [low] 换 `embedding_model` 后旧模型向量永不清除，向量表只增不减 【新】

- 位置：`plugins/model/src/yunxi/memory_store.rs:69-71`（表注释）、`:171-186`（DDL）、
  `:376-419`（唯一写入）、`:731-738`（只按当前 `model` 读）
- 判据：BUG
- 证据链：1) 主键 `(memory_id, model)`，读路径只认 `embedding.model = $4`（`:736`）。
  2) 全仓搜 `DELETE FROM yunxi_memory_embeddings` / `{EMBEDDING_TABLE}`：只有按记忆
   CASCADE（擦除）与测试，**没有任何按 model 的清理**（`:171-186` 之外无 DELETE 语句）。
  3) `storage_size_bytes` 的注释自己承认"换一次模型就多一整份，是这张库最容易悄悄长大的一部分"
   （`:288-290`）。
- 触发条件：`embedding_model` 改过至少一次。
- 后果：旧模型向量永久占空间，表只增不减；容量告警又因上一条恒不触发。
- 建议修法：确认新模型回填完成后按 `model <> current` 清理，或给出显式运维命令。
- 置信度：已复核

### [low] `WHERE EXISTS` 只关掉一半竞态：删除落在语句快照与 FK 校验之间仍报 23503、整批回填回滚 【新，报告】

- 位置：`plugins/model/src/yunxi/memory_store.rs:389-410`
- 判据：BUG
- 证据链：1) 回填用
  `INSERT INTO {EMBEDDING_TABLE} … SELECT $1… WHERE EXISTS (SELECT 1 FROM yunxi_memories WHERE id = $1)`
  （`:392-402`），注释说这是为了把"并发的保留期清理"变成跳过这条（`:389-391`）。
  2) 在 READ COMMITTED 下 EXISTS 子查询用语句快照；若删除在快照之后、外键检查之前提交，
   INSERT 仍会撞 23503，`:409` 直接上抛，整批回填回滚。
- 触发条件：回填与记忆保留期清理并发。
- 后果：一次回填批次失败（可重试）；不会写坏数据。窗口很小。
- 建议修法：`ON CONFLICT` 之外再吞掉 23503/`ForeignKeyViolation` 并按行跳过。
- 置信度：报告（代码因果链已核实，未用两事务复现）

---

## mind_store.rs

### [high] 自我模型一次更新自增两格版本 → 学到的局限永不落库、巩固永久静默冻结 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/mind_store.rs:1172-1178`（store 契约）；
  `plugins/model/src/yunxi/mind_runtime.rs:3142-3146`、`:2575`、`:2584-2588`；判据侧
  `crates/yunxi-core/src/mind/self_model.rs:317-318`、`:360-361`
- 判据：BUG
- 证据链：
  1) `put` 的契约：`Some(expected) if model.version() != expected.saturating_add(1)` ⇒
     `VersionConflict`（`mind_store.rs:1172-1178`）。
  2) `advance_self_model` 先 `current.with_consolidated(...)`（core `self_model.rs:309-322`
     做 `version.checked_add(1)`），再对每个 `learned_limitations(evidence)` 调
     `with_learned_limitation`（`mind_runtime.rs:3143-3146`；core `:352-365` 再做一次
     `checked_add(1)`）。只要有新局限要学，`model.version = current + 2`。
  3) 调用点传 `Some(current.version())`（`mind_runtime.rs:2575`）⇒ 契约要求 `current+1`
     ⇒ `VersionConflict`。
  4) 失败分支只 `kovi::log::debug!("… consolidation skipped: {error}")` 后 `Ok(())`
     （`:2584-2590`）⇒ 静默；而证据计数是 `fetch_max` 单调、阈值 3 且到阈值后永远 ≥3，
     于是每次反思都重复同样的一次 +2、每次冲突 ⇒ **整个进程生命周期内永久冻结**。
- 触发条件：有任一局限达到阈值（`unfinished_tasks`/`stuck_tasks` ≥
  `MIN_UNFINISHED_TASKS_FOR_LIMITATION`）。
- 后果：整份自我模型巩固（含同批 trait/value）被丢弃且只留 debug 日志；`#自我` 永不更新。
- 建议修法：把"巩固"与"学局限"合并为一次版本自增；回归测试断言 `put` 的 `expected`
  恰为 `current.version() + 1`。
- 置信度：已复核

### [medium] Mind 擦除没有持久化 tombstone/owner 校验，且 person→逐个 conversation 是多次独立事务 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/mind_store.rs:1893-1970`；编排 `mod.rs:1412-1434`
- 判据：BUG
- 证据链：
  1) `erase_person`（`:1893-1931`）与 `erase_conversation`（`:1933-1970`）都只
     `lock_meta(&mut transaction)`，不取 owner/generation、不写持久化 tombstone；
     屏障是纯内存的（`mind_runtime.rs:1580-1609` + `bridge.rs` 的 HashSet），崩溃即丢。
  2) `delete_mind_person_domain_data`（`mod.rs:1412-1434`）先 `erase_person`、再
     `for conversation_id … erase_conversation`，每次调用各自开事务（store 内
     `pool.begin`）；崩在中间只留半删状态（`retry_mind_erasure` 只覆盖同一次调用内的重试）。
  3) 跨进程：另一实例的 `curiosities.put` 无版本守卫（`mind_runtime.rs:2805`），可在擦除
     提交后重新插入该人的行。
- 触发条件：擦除过程中进程崩溃/数据库抖动；或第二实例与擦除并发写入。
- 后果：部分擦除无痕迹、无进度可续；已删数据可能复活。
- 建议修法：擦除入参固定为单事务（或写持久化进度行），并让写入路径校验 owner/代际。
- 置信度：已复核

### [medium] `cleanup` 在全表维护期间一直持着全局 meta 行锁 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/mind_store.rs:310-312`（取锁）→ `:324-549`（全部删除）→
  `:559-562`（提交）
- 判据：BUG
- 证据链：1) `lock_meta` 在事务开头取（`:311`），之后所有 window function/`NOT EXISTS`
   删除都在锁内，直到 `:559-562` 才 commit。2) 所有 mind 写路径都要 `lock_meta` ⇒ 全部排队。
   3) 进程池默认 5（`config/memory.rs:364`），无 `statement_timeout`；mind 快照预算仅 75ms
   （`config/mind.rs:51`）。
- 触发条件：维护循环执行（大表时耗时长）与用户对话重叠。
- 后果：5 条连接被维护事务 + 排队的写者占满时，读（快照/召回）acquire 超时降级。
- 建议修法：分批删除并让出锁（或在维护期间改用 `NOWAIT`/短事务分片）。
- 置信度：已复核

### [medium] Mind 的 global 行及其 JSONB 内可归属文本/证据 id 永不被擦除 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/mind_store.rs:1905-1921`
- 判据：BUG
- 证据链：1) 擦除谓词是 `person_id = $1 OR $1 = ANY(participant_ids)`
   （`:1905-1919`），global 行的 `person_id` 为 NULL、`participant_ids` 为空，两者皆不匹配。
   2) 写入侧只有 16 词黑名单（`mind_runtime.rs:3694-3711`）。3) 仓库用例 `:2717-2723`
   明确要求 person 擦除**保留** global 状态 ⇒ 这是产品边界。
   （备注：会话作用域 episode 的 `participant_ids` 为空这一子情形不构成独立缺陷——
   `mod.rs:1427-1429` 会按 conversation_id 再擦一遍把它删掉；核查后不单列。）
- 触发条件：任何一次人级擦除。
- 后果：global 行 JSONB 里由该人对话派生的文本/证据 id 仍留在库，与回执口径不符。
- 建议修法：要么按证据引用清洗 global 行，要么在 `privacy.md` 与回执文案里把"可归属数据"
  的边界写清。
- 置信度：已复核

### [low] 冲突回查无 `ORDER BY` 且用 `OR` 谓词，错误里的 id/actual 可能指无关终态行 【新】

- 位置：`plugins/model/src/yunxi/mind_store.rs:904-914`
- 判据：BUG
- 证据链：1) 回查 SQL 是
  `SELECT id, version FROM {table} WHERE id = $1 OR (scope_key = $2 AND dedupe_key = $3) LIMIT 1`
  （`:904-907`），无 `ORDER BY`（`LIMIT 1` 取哪行不定）。2) curiosities/open_questions/agenda
  的唯一索引是**部分**唯一索引（`:200-202`），同键可以同时存在终态行与活跃行；
  `id=$1 OR (scope,key)` 可能命中那条无关的终态行，于是 `VersionConflict{id, actual}`
  给出误导信息。3) 当前没有调用方消费这两个字段（`:915-930` 只用于构造错误）。
- 触发条件：上述三张表在版本冲突时存在同键的另一行。
- 后果：错误信息误导排查；无数据后果。
- 建议修法：回查加上 `ORDER BY (id = $1) DESC` 或按状态过滤。
- 置信度：已复核

---

## executive_store.rs

### [high] 版本冲突被当成可重试错误：worker 每秒重试同一 payload，冲突可永久自持，Executive 状态再也落不了盘 【重报（仍存在，已验证；上一轮 H3 的后果侧）】

- 位置：`plugins/model/src/yunxi/executive_store.rs:865-866`、`:881-917`；触发侧
  `plugins/model/src/yunxi/mod.rs:701-792`；判据侧 `crates/yunxi-core/src/executive/mod.rs:688-692`、
  `:781`；`bridge.rs:1124-1131`
- 判据：BUG
- 证据链：
  1) `save_runtime_snapshot_for_scope` 先 `SELECT version … FOR UPDATE`，`stored > version`
     立刻 `return Err(Conflict)`（`:858-867`）；同版本不同内容也走 `written == 0 → Conflict`
     （`:887-917`）。两条都是**确定性**失败。
  2) 落盘 worker 把 `Ok(Err(error))` 一律当瞬时错误：`state.dirty = true` → warn →
     `wait_for_executive_save_retry()`（`EXECUTIVE_SAVE_RETRY_DELAY = 1s`）→ `continue`
     （`mod.rs:762-769`、`:787-792`）；循环里 `controller.snapshot()` 拿到的还是同一版本
     （`:722-725`），`:915` 注释声称的"让上层重新取版本"从未实现。
  3) 版本是进程本地计数器，只有 restore 成功才与库对齐：`restore_snapshot` 末尾
     `state.version = snapshot.version.max(1)`（core `executive/mod.rs:781`）；而
     restore 可被 policy 校验收拒（core `:688-692` 的预算超限），`bridge.rs:1124-1131` 只打
     warn、**不清版本**；bootstrap 也可能被 `load_bootstrap` 的 Err 丢弃。
     新控制器在 `set_capability` 后版本为 1（core `:269-280` + `:939-941`）。
  4) 于是库里有 N、进程恒 1：每 1s 一次 Conflict → warn → 重试，直到重启；期间 plan /
     expectations / decisions / conflicts **全部不落盘**。
- 触发条件：库中存在 Global 快照版本 N，而当前进程控制器版本 < N 且不再变化（restore 被
  拒绝、bootstrap 被丢弃、或首次落盘在 restore 之前失败后重启）。
- 后果：Executive 持久化永久失效 + 每秒一条 warn（自持重试）；重启后 plan/expectations 与
  库不一致，计划推进与预期兑现丢失；只能人工解除。
- 建议修法：把 `Conflict` 与瞬时存储错误分开——冲突时回传/采纳库中版本，不要用同一 payload
  无限重试。
- 置信度：已复核
- 备注：CAS 判据本身正确（`stored > version` 一律 Conflict、同版本不同内容也 Conflict，
  测试 `:2481-2527` 钉住）；`stored_reencodes_to` 放行的"旧编码同版本重存"是有意语义。
  上一轮 H3 说的"CAS 放行了更低版本"不成立，成立的是它的后果。

### [medium] Global 投影"版本更高者无条件覆盖" + 版本号是进程本地计数器：多实例互相抹掉对方状态 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/executive_store.rs:898-900`、`:1173-1174`
- 判据：BUG
- 证据链：
  1) upsert 的更新谓词是 `stored.version < EXCLUDED.version OR stored.snapshot = EXCLUDED.snapshot
     OR $6`（`:898-900`，`save` 侧 `:1173-1175` 同形）。"版本更高"这一支不看 scope 归属、
     不看 generation、不看写者身份，直接**整体覆盖** `snapshot`（payload 是
     `controller.snapshot()` 的完整投影）。
  2) 版本号来自进程内 `bump()`（core `executive/mod.rs:939-941`），且只在启动时通过
     `restore_snapshot` 从库里取一次。
  3) 仓库按多实例设计：`owner_lock.rs:7-13`、`schema.rs:5-10`、`docs/reminders.md:4`；
     `yunxi_executive_erasure_barriers` 的存在本身就是为了跨进程对齐。
- 触发条件：同一数据库上两个进程实例（或重启后与另一实例并存）都推进过 Executive 状态。
- 后果：Global 快照静默丢更新；落后一侧按上一条陷入每秒冲突，其状态从未落盘。
- 建议修法：版本仲裁以库为权威（写入前重读并采纳库版本，或冲突时由上层合并）。
- 置信度：已复核

### [medium] owner 行不存在 ⇒ 整个 scope 一行不删、generation 不推进，而入口已关、回执说"请稍后重试" 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/executive_store.rs:1972-1981` → `:2063`（`erase_scope_rows`）
- 判据：BUG
- 证据链：
  1) `erase` 对非 Global scope 调 `lock_scope_owner_for_write`（`:1214`），后者走
     `owner_lock::lock_and_owner_exists`（`:1972-1974`），owner 不存在返回
     `Err(InvalidRequest)`（`:1976-1981`）——此时 `erase_scope_rows`（`:2063`）尚未执行，
     snapshots/plans/plan_steps/expectations/decision_records 一行都不会删；Global 分支
     才会 `advance_global_generation`，所以 generation 也不推进。
  2) 屏障在擦除之前就已登记（`bridge.rs:3000` 的 `alias_handler_barriers.insert`、
     `:3211` 的 `active.insert`），失败后不回滚入口
     （`bridge.rs:2792` 与 `:2871` 的 `if result.is_err() && !…contains_key(..)` 恒假，
     注释写 "barrier is intentionally retained closed"）。
  3) 回执与状态相反：`model/private.rs:1028-1034` 在擦除返回 Err 时说"未开始删除；请稍后重试"，
     但用户已被入口屏障挡住，无法再发出删除命令。
  4) 可达态存在：`qq_person_domain_targets` 直接取 `yunxi_external_identities.person_id`
     而不校验 `yunxi_persons`（`identity_store.rs:599-607`），同文件 `:175-177` 自己就把
     "external identity points to a missing canonical person"当成既有状态处理；群路径还会
     用内存 `purge_group_routes` 的 conversation id。
- 触发条件：Person/Conversation scope 的 owner 行在擦除时已不存在（悬挂映射、外部删行、
  上一次部分擦除）。
- 后果：该 scope 的 Executive 数据（含用户原话派生的 plan 文本）一条不删且入口永久关闭，
  隐私删除请求无法完成也无法重试。
- 建议修法：新增只取 advisory lock、不做 EXISTS 的擦除专用加锁函数，owner 缺失时按"已删"
  处理并降级回执。
- 置信度：已复核

---

## open_loop_store.rs

### [medium] 容量只数活跃行，终态行没有任何清扫路径 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/open_loop_store.rs:410-431`
- 判据：BUG
- 证据链：
  1) `create_inner` 的容量判据是
     `SELECT COUNT(*) … WHERE owner_kind=$1 AND owner_id IS NOT DISTINCT FROM $2
     AND status IN ('open','triggered') AND (expires_at IS NULL OR expires_at > $3)`
     （`:410-425`），`CapacityExceeded` 只约束活跃行（`:426-431`）。
  2) 三条收尾路径都只改状态、不删行：`transition_inner`（`SET status = $2`，`:784`）、
     `expire_owner_rows`（`:930`）、`expire_rows`（`:963`）、`recover_stale_inner`（`:1036`）。
  3) 全仓 `DELETE FROM yunxi_open_loops` 只有按 person/conversation 的擦除
     （`identity_store.rs:947`、`:999`、`:1214`）与 `:1230` 的单条删除；**`owner_kind='global'`
     的行不在任何擦除谓词里**。
  4) 参考实现 `apps/yunxi-cli/src/state.rs:507-520` 会淘汰最旧终态行，PostgreSQL store 没有。
- 触发条件：正常运行；open 到期或被 resolve 后容量计数立刻 -1，同一 owner 可继续创建。
- 后果：`yunxi_open_loops` 单调增长（每行带 `summary`，含用户原话派生文本），
  `owner_status_idx` 随之膨胀；用户原话片段超出 `privacy.md` 声明的保留期仍在库。
- 建议修法：加按 `resolved_at/updated_at` 的保留清扫，并把 global 终态行纳入清扫/擦除。
- 置信度：已复核

---

## goal_store.rs

### [medium] 一行无法解析的行让整个 owner 的 goal 列表整批失败，且失败被 Core 静默吞掉 【新】

- 位置：`plugins/model/src/yunxi/goal_store.rs:305-331`（`list_inner`）、`:473-537`
  （`row_to_goal`）；消费侧 `crates/yunxi-core/src/runtime.rs:3165`
- 判据：BUG
- 证据链：
  1) `list_inner` 对结果 `.map(row_to_goal).collect()`（`:327-331`），`row_to_goal`
     逐列 `try_get` 并做 Rust 侧校验（`:515-520`：`updated_at >= created_at`、
     `(state == Completed) == completed_at.is_some()` 等），任何一行失败即整批 Err。
  2) `list` 的错误被包成端口错误，而消费者是
     `if let Ok(listed) = store.list(&owner, limit).await { … }`（core `runtime.rs:3165`）
     ——**没有 else 分支、没有日志**，失败与"没有目标"不可区分。
  3) 表 CHECK 与 core 的 `as_str` 字面量各写一份（`goal_store.rs:32`/`:35`/`:44` vs
     `crates/yunxi-core/src/goal.rs:59-67`/`:99-107`），没有绑定测试；
     `completed_at < created_at` 只有 Rust 侧查。
- 触发条件：存在本进程读不懂的行——最现实的是 `deploy-local.sh` 自动回滚到旧二进制后，
  旧进程读到新版本写入的 state/kind 取值。
- 后果：该 owner 的**全部**目标从 planner 上下文消失（静默），用户可见的是"她忘了目标"。
- 建议修法：`list_inner` 对单行失败跳过 + WARN；consumer 的 `if let Ok` 补 else 日志。
- 置信度：已复核

### [low] 终态 goal 无 TTL/清理，`delete` 无生产调用者 【新】

- 位置：`plugins/model/src/yunxi/goal_store.rs:87-174`（外部链接 get-or-create）、
  `:391-398`（`delete_inner`）、`:552`（`mod tests` 起）
- 判据：BUG
- 证据链：
  1) 全文件唯一 DELETE 是 `delete_inner`（`:392`）；其调用者只有测试（`:640`/`:660`/`:710`，
     均在 `:552` 之后的测试模块里）。没有按年龄/状态的清理，没有 `CapacityExceeded` 构造。
  2) `get_or_create_external_person_goal` 的 `source_key` 就是 agent 任务号
     （`plugins/model/src/yunxi/events.rs:337` 的 `task_id.to_string()`）⇒ 每个外部任务一行，
     终态后不删。
  3) `list_inner` 每次对 owner 全历史排序（`:304-325`，`LIMIT` 无 `OFFSET`）。
     （更正：排序把 `active` 排在第一位（`CASE state WHEN 'active' THEN 0 …`），所以终态行
     **不会**把活跃目标挤出 list；本条只按"表无界增长 + 每次全历史排序"计。）
- 触发条件：长期运行 + 有过外部任务链接。
- 后果：`yunxi_goals`/`yunxi_goal_external_links` 单调增长，list 成本随历史线性上升。
- 建议修法：补终态保留清扫，并在 list 上按 `updated_at` 加窗口。
- 置信度：已复核
- 另：`initialize_schema`（`:24-85`）只有 `CREATE TABLE IF NOT EXISTS`，
  `grep -c 'ALTER TABLE' = 0`（对照 `executive_store.rs:203-277` 的 ADD COLUMN +
  pg_constraint 探测）。当前没有已发布的旧形状，故**不单列**，仅记为潜在演进风险。

---

## delivery_ledger.rs

### [medium] 确定被平台拒绝的投递在台账里落成 `unknown`，审计语义错且该行成为永久重放屏障 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/delivery_ledger.rs:593-623`（`Drop for DurableCommittedDelivery`）
  + `plugins/model/src/yunxi/delivery.rs:1003-1008`、`:1010-1019`
- 判据：BUG
- 证据链：
  1) 两条早退都是 `!indeterminate`（确定被平台拒绝）：`is_group_send_denied()` 的本地退避
     （`delivery.rs:1003-1008`）与 `qq_rejection_looks_muted()` 的禁言/风控（`:1010-1019`），
     都只 `return Err(ActionPortError::new(..., false))`，**没有**调
     `durable_committed.mark_failed(...)`。
  2) 此时 `durable_committed` 仍 `armed = true`（只有 `transition()` 在 `delivery_ledger.rs:588`
     置 false），函数以 `return Err` 退出时 guard 被 drop，执行 `:593-623`：spawn 一条
     `SET status='unknown', unknown_at=NOW() WHERE … AND status='committed'`（`:605-613`）。
  3) `commit_attempt` 对已存在行只要 `status != Failed` 就返回 `AlreadyRecorded`
     （`:394-402`）；`recorded_delivery_outcome`（`delivery.rs:1772-1777`）把 `Unknown` 映射成
     `DeliveryIndeterminate`，**不是**可重试的 `Failed`。`unknown` 没有超时收敛路径
     （表内 DELETE 只在 `:461-478`/`:487-502` 的按人/群擦除）。
- 触发条件：群内被禁言/风控时发出一批回复（普通回复就会走到 `:1010-1019`）。
- 后果：① 审计无法区分"平台明确拒绝"与"超时不确定"；② 该 `(delivery_key, fingerprint)`
  永远返回 `DeliveryIndeterminate`，在重放语义上与 `sent` 同级——同一幂等键再也发不出去。
- 建议修法：两条早退在 `return Err` 之前显式 `mark_failed("qq_send_denied")` /
  `mark_failed("qq_rejection_muted")`。
- 置信度：已复核

### [low] 投递代际之间没有 fencing token：陈旧的 armed guard 在 Drop 时能改写新一代刚拿到的 `committed` 行 【新，报告】

- 位置：`plugins/model/src/yunxi/delivery_ledger.rs:553-590`（`transition`）、`:593-623`（Drop）、
  `:419-434`（failed 行用同一 fingerprint 重新获取）
- 判据：BUG
- 证据链：
  1) `armed` 只在 `ensure!(rows_affected == 1)` 通过后清（`:584-588`）；"终态 UPDATE 服务端
     已提交、客户端却拿到错误"（连接在写后断开）会留下 `armed = true` 的旧 guard。
  2) `commit_attempt` 支持把 `failed` 行用**相同**的 `(delivery_key, envelope_fingerprint)`
     重新升为 `committed`（`:419-434`，`attempt_count` 只自增、不进任何 WHERE）。
  3) 旧 guard 的 Drop 谓词只有 `delivery_key + fingerprint + status='committed'`（`:605-613`），
     因此可命中第 N+1 代刚拿到的 committed 行并改成 `unknown`；随后第 N+1 代的
     `mark_sent`/`mark_failed`（`:567-575` 带 `AND status='committed'`）`rows_affected == 0`
     ⇒ `:584-587` 的 `ensure!` 报错。
- 触发条件：终态 UPDATE 写后断连 + 同一幂等键被重新投递，且旧 guard 的存活期与新一代的
  获取重叠。**持仓与重试的时序要求较窄，未构造复现。**
- 后果：已成功发出的消息被记成 `unknown`（永久屏障），或确定失败落不成 `failed`。
- 建议修法：把读回的 `attempt_count` 作为 fencing 值放进 `transition` 与 Drop UPDATE 的 WHERE。
- 置信度：报告（代码因果链逐行核实；重叠时序未证实）

### [low] 台账没有保留期/巡检路径，终态行与 stuck 屏障只增不减、对运维不可见 【新】

- 位置：`plugins/model/src/yunxi/delivery_ledger.rs:300-305`（`(status, updated_at)` 索引）、
  `:455-502`（全文件唯一的 DELETE）
- 判据：BUG
- 证据链：1) 全仓检索 `yunxi_action_delivery_ledger`：本文件只有单行读写，`identity_store.rs:935`/
   `:1186` 走两条擦除，测试若干断言；**没有任何按 status 的扫描/清理/分页**。2) 除测试外唯一
   整表扫描在仓库外脚本 `scripts/verify-chat-shape.sh:94`（按 `created_at` 24h 过滤，不走这条
   索引）。3) `Drop`（`:598-600`）无运行时时直接 return、`:619` 只 warn，崩溃会留下 stuck 行。
- 触发条件：长期运行；崩溃或数据库抖动留下 stuck 行之后。
- 后果：表随出站动作单调增长（无 TTL）；stuck 屏障只能手工 SQL 排查，而它对该 delivery_key
  是永久静默拦截。
- 建议修法：补一个只读的 stuck/终态巡检入口，并明确 `sent` 行的保留策略。
- 置信度：已复核

---

## memory_migration.rs

### [medium] `backfill_profiles` 写 `yunxi_memories` 却不取记忆维护锁、不校验 owner 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/memory_migration.rs:279-281`（begin）与写入
  `upsert_profile_memory(&mut transaction, …)`（`:297`/`:332`/`:383`）；对照 `:753-755`
- 判据：BUG
- 证据链：
  1) `backfill_profiles` 的事务开头只有 `self.pool.begin()`，没有 `schema::lock`、
     没有 `owner_lock::lock_memory_maintenance`。对照同文件 `backfill`（`:753-755`）两者都取。
  2) `lock_memory_maintenance`（`owner_lock.rs:45-52`）正是擦除路径靠它与被删数据串行化的锁
     （`identity_store.rs:700` 等）。3) `resolve_scope`（`:1520-1528`）只查
     `yunxi_external_identities` 的当前行，不校验 person/conversation 是否仍存在。
- 触发条件：`profiles` 子命令与任一擦除并发；擦除在 `resolve_scope` 之后、`commit` 之前提交。
- 后果：迁移把已删 person/conversation 的档案记忆重新插回 `yunxi_memories`，而擦除回执
  已报成功——**擦除被迁移器撤销**。（可达性受部署状态限制：需仍有 legacy 档案表。）
- 建议修法：在 `backfill_profiles` 事务开头补 `schema::lock` + `lock_memory_maintenance`。
- 置信度：已复核

### [medium] 迁移 CLI 的四个子命令仍读已被 DROP 的 legacy 表 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/memory_migration.rs:284-287`、`:319-322`、`:355-358`、
  `:426-430`、`:466-472`、`:568-574`、`:617-622`、`:776-787`（8 处非测试读取）
- 判据：BUG
- 证据链：1) 模块文档 `:3` 自己写明"生产上那批 `kovi_bot_*` 记忆表已经归档并 `DROP`"。
  2) `docs/legacy-memory-retirement-runbook.md:86-93`（RENAME）→ `:113-120`（DROP）→ `:152`
   给出"已执行完毕"的记录。3) 代码读的是**原名**（`kovi_bot_user_profiles`/`group_profiles`/
  `conversation_summaries`/`personality`/`proactive_state`/`memories`），`run_cli` 把它们暴露成
  `backfill`/`profiles`/`bot-state`/`export-unowned` 四个子命令。4) runbook `:139-142` 第 5 步
   要求删掉这四个子命令但没有执行。
- 触发条件：在已执行过 DROP 的部署上运行上述任一子命令。
- 后果：`42P01 relation "kovi_bot_*" does not exist`，命令以 Err 退出（不写坏数据）；
  但代码/文档口径不一致，且这些命令仍是运维文档里的收尾步骤。
- 建议修法：按 runbook §5 删掉四个读 legacy 的子命令（保留 `validate`/`rollback`）。
- 置信度：已复核

### [low] `migrate_bot_state` 的事务只包住两次 legacy 读，写入全走池：多占一条池连接且不原子 【新】

- 位置：`plugins/model/src/yunxi/memory_migration.rs:423`（begin）与 `:428`/`:470`（事务内读）、
  `:508`/`:510`（rollback/commit）、`:519`/`:535`（池读）、`:451-455`（走 store 的池写）
- 判据：BUG
- 证据链：1) `:423` 开了事务，`:428` 读 `kovi_bot_personality`、`:470` 读
   `kovi_bot_proactive_state` —— 这两处**在事务内**（更正子线"事务完全未使用"的说法）。
  2) 但两处写入都不在事务里：`self.bot_state_store.upsert_from_legacy(...)`（`:453-455`）
   与 proactive 的 `upsert_from_legacy`（`:537` 一带）各自从池取连接；dry-run 分支的
   `bot_state_would_overwrite`（`:519`）/`proactive_state_would_overwrite`（`:535`）也是 `&self.pool`。
  3) 事务在整个迁移期间持有一条连接却只读两行，而 `run_cli` 里其他 store 的初始化也要连接
   （池默认 5）。
- 触发条件：迁移器运行时连接吃紧。
- 后果：① 白占一条连接（极端下 acquire 超时）；② 人格已写、主动状态写一半失败会留下
  半迁移状态（各写有 `ON CONFLICT`/`updated_at` 守卫，重跑可补齐，所以按 low）。
- 建议修法：把两次 legacy 读移到池上并删掉这个事务，或反过来让所有读写都走它。
- 置信度：已复核

### [low] `write_restricted` 注释声称"先收权限再写内容"，代码相反 【新】

- 位置：`plugins/model/src/yunxi/memory_migration.rs:1764-1776`
- 判据：BUG
- 证据链：1) `:1766-1767` 的注释写"先建后收权限再写内容：反过来的话，内容会在一个权限更宽的
  文件里短暂存在过"。2) 代码是 `:1768 fs::write(path, contents)?` 先写内容，`:1772`
  才 `fs::set_permissions(..., 0o600)`。3) 父目录已被 `restrict_directory` 收到 0700
  （`:673-674`），所以实际暴露窗口有限；但 `set_permissions` 失败时 `?` 会把 0644 的用户
  数据文件留在盘上。
- 触发条件：`export-unowned`（不带 `--dry-run`）落盘。
- 后果：导出文件（无归属用户的记忆/档案原文）在窗口内权限过宽；注释与实现相反。
- 建议修法：用 `OpenOptions::new().create(true).mode(0o600)` 建文件后写，失败时删除已建文件。
- 置信度：已复核

---

## memory_writeback.rs

### [medium] `record_delivered_turn` 先判开关再取暂存 → 热关开关后暂存条目滞留并挤掉新条目 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/memory_writeback.rs:145-151`；对照 `:190-196`
- 判据：BUG
- 证据链：1) `:146-148` 先 `if !crate::config::get().memory().core_writeback_enabled() { return; }`，
   `:149` 才 `take_pending(event_id)`。2) 对照同文件 silent 路径 `:190-196` 的注释明写
   "先取再判开关：入口已经关闭时暂存里不会有新条目，而已有的条目不该因为开关被关掉就永远
   留在暂存里"——两条路径次序相反。3) 暂存容量 `MAX_PENDING_TURNS = 256`（`:37`），
   `stash_inbound`（`:119-127`）按 `sequence` 淘汰最旧。
- 触发条件：热加载把 `memory.core_writeback_enabled` 从 true 改成 false。
- 后果：关开关前入站的条目永远留在 pending，占满 256 槽后**新的入站行一开始就被淘汰**；
  即使把开关开回来，被挤掉的回合已不可恢复（暂存是唯一副本）。
- 建议修法：与 silent 路径对齐，先 `take_pending` 再判开关。
- 置信度：已复核

### [medium] 按渲染前字符数卡的限额挡不住 JSON 渲染后的 6 倍扩张 → 整条记忆被丢弃（外部可触发）【重报（仍存在，已验证；上一轮记 low）】

- 位置：`plugins/model/src/yunxi/memory_writeback.rs:373-375` + `:328-335` + `:309-323`
  + 守卫 `:449-459`
- 判据：BUG
- 证据链：1) `MAX_TEXT_CHARS = 1_000`（`:61`）；`bounded_text` 在**渲染前**截断到 1000 字符
   （`:373-375`）。2) `private_inbound_line`（`:328-335`）随后把这 1000 字符塞进
   `serde_json::json!` 再 `.to_string()`；serde_json 把控制字符渲染成 `\u00XX`，1 字符 → 6 字符。
   实测（复刻同一段渲染）`U+0001 × 1000` → chars=6055 / bytes=6087，昵称再带控制字符
   chars=6071。`group_inbound_line`（`:309-323`）把两张名字过 `serde_json::Value::String`，
   同样可到 ~6100。3) `write_memory` 的守卫 `:449-451` 拿**渲染后**的
   `content.chars().count()` 与 `content.len()` 比 `MAX_MEMORY_CONTENT_CHARS = 4096` /
   `MAX_MEMORY_CONTENT_BYTES = 8192`（`crates/yunxi-core/src/memory.rs:10-11`），字符数必然越界
   ⇒ `:452-458` 返回 InvalidRequest，记忆一条都不写。
- 触发条件：任何用户发一条由控制字符（`\u0000`-`\u001f`）组成的长消息（约 700 字符起越界），
  私聊与群聊都行，无需权限。
- 后果：该回合入站记忆被静默丢弃——`record_delivered_turn`（`:174-177`）只打一行 WARN；
  `record_silent_turn`（`:235-238`）打 WARN 时已经吃掉一个每小时名额（`:212`）。
- 建议修法：把渲染后的正文按限额**再截断一次**（而不是整条拒绝），或把 `MAX_TEXT_CHARS`
  收紧到 `MAX_MEMORY_CONTENT_CHARS / 6`。
- 置信度：已复核

---

## redis_store.rs

### [high] readiness 的重试窗口把自己挡住了：首次连接失败后 `check_readiness()` 必然失败并 `panic!`，群禁言恢复在同一窗口被静默跳过 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/redis_store.rs:127-132`（配合 `:44-48`、`:142-145`、`:214-225`）；
  启动顺序 `plugins/model/src/lib.rs:540`、`:543`、`:552-553`
- 判据：BUG
- 证据链：
  1) `initialize()`（`:73-87`）只调一次 `get()`；连接失败时 `get()` 在 `:142-145` 走
     `schedule_retry(now)`，把 `retry_after = now + retry_delay`（首轮 1s）。
  2) `get()` 在 `:127-132` 对**所有**调用者一律 `if retry_after > now { return None; }`。
  3) 启动顺序是 `redis_store::initialize()`（`lib.rs:540`）→
     `model::utils::restore_group_pause_state()`（`:543`）→ `check_readiness()`（`:552`），
     后两次与 `schedule_retry` 相距远小于 1s，因此都拿到 `None`。
  4) `check_readiness`（`:221-223`）`ok_or_else(|| anyhow!("REDIS_URL 已配置但 Redis 尚未连接"))?`
     ⇒ Err ⇒ `lib.rs:553 panic!("Redis readiness 检查失败…")`。
  5) 同一窗口里 `restore_group_pause_state`（`model/utils.rs:3873-3876`）的
     `let Some(store) = get().await else { return }` 直接返回，群禁言不恢复；
     1→2→4…60s 的退避（`:44-48`）从未有机会生效。
- 触发条件：`REDIS_URL` 已配置且启动时 Redis 不可达一次（重启时 Redis 比 bot 晚起、网络抖动、
  密码/ACL 改动）。
- 后果：`initialize()` 打印的"Redis 不可用，运行态回退本地内存"是假的——12 行之后的
  `check_readiness` 直接 panic，bot 起不来；同时群禁言状态在该次启动里不会恢复。
- 建议修法：让 readiness 与禁言恢复走绕过 `retry_after` 短路的路径（或给 `get()` 加
  `force` 参数），并把 readiness 失败降级成 WARN 而不是启动期 panic。
- 置信度：已复核

---

## 同层补充（不在指定文件清单内，供父 agent 去重）

### [medium] `yunxi_proactive_states` 没有任何生产删除路径，键就是 QQ 号/群号 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/proactive_state_store.rs:119-140`（DDL）、`:142-261`（读写）
- 判据：BUG
- 证据链：1) 全仓 `DELETE FROM yunxi_proactive_states` 只出现在 `memory_migration.rs:2075`/
   `:2124` 的**测试**清理里；store 只有 `load`/`record`/`upsert_from_legacy`。
  2) `scope_id` 就是 QQ 号/群号（`ProactiveStateKey`，`:59-63`；测试 `:284-294` 给出线上真实
   键形状 `proactive:private:3052405886`/`proactive:group:641996763`）。3) 两条擦除路径
   （`identity_store.rs` 的 person/group）都不碰它，回执仍报成功；它也不在 `docs/privacy.md`
   的数据清单里。
- 触发条件：任何一次 `#删除我的数据` / `#删除本群数据`。
- 后果：以 QQ 号/群号为键的限频行（含最后决策/发送时间）永久留存，可跨号复用被继承；
  与擦除回执口径不符。
- 建议修法：把 `(scope, scope_id)` 纳入两条擦除路径，并补进 `privacy.md` 的数据清单。
- 置信度：已复核

### [medium] 连接池是 `OnceLock` 而 `memory` 不在 `RESTART_SECTIONS`：热改池大小静默无效 【重报（仍存在，已验证）】

- 位置：`plugins/model/src/yunxi/database.rs:19`、`:45-70`；`plugins/model/src/admin/config_api.rs:61-67`
- 判据：BUG
- 证据链：1) `static POOL: OnceLock<PgPool>`（`database.rs:19`），`initialize()` 幂等，
  池大小只在第一次建池时读配置（`:60-64`）。2) `RESTART_SECTIONS` 只有
  `admin`/`tools`/`model.intrinsic`/`model.fallback`/`model.turn_gate`（`config_api.rs:61-67`），
  不含 `memory`。3) 因此 `POST /api/config` 改 `memory.database_pool_max_connections` 会返回
  成功、不会提示需要重启，但实际不生效。
- 触发条件：管理后台热改 `memory.database_pool_*`。
- 后果：运维以为池已扩容而实际仍是旧值（或反之），排障时口径错。
- 建议修法：把 `memory.database_pool_max_connections`/`database_acquire_timeout_secs` 加进
  `RESTART_SECTIONS`，或在保存响应里明确标"需重启"。
- 置信度：已复核

---

## 已确认不是问题

以下疑点都核查过，判定**不是缺陷**（含上一轮报过但已修/不成立的），父 agent 可跳过：

### 上一轮 finding 的"已修/不成立"裁决

- **§14 批 C1 的"`save_world` 整表 DELETE + 全量重写"本身**：机制仍在
  （`world_model_store.rs:216-228`），但它是文件自身注释与测试
  （`:1051-1059`、`:1151-1207`）明确钉住的**有意设计**（"擦除必须连带让内存态重新对齐"）。
  真正的缺陷是它的**后果**——终态情境让 `load_world` 整份失败（见 finding 1）与擦除
  失败不重载（见 finding 11），这两条已单列。
- **§14.5 的 `executive_store.rs:935` `expect`**：不可达。`plan_value` 由
  `normalized.active_plan.as_ref().map(...)`（`:817-821`）在同一作用域产生，`:919` 的
  `if let Some(plan)` 与 `:935` 消费的是同一个 `Option`，中途无赋值/可变借用。
- **§14.3 的 Goal 作用域 Executive 孤儿行**：**不成立**。`ExecutiveScope::Goal` 存在
  （`executive_store.rs:1941-1949`、`:2151-2153`，并可由 `EventScope::Goal` 经
  `persistence.rs:35-40` 的 `for_event` 派生），但唯一的**生产**写入入口
  `save_runtime_snapshot` 硬编码 `ExecutiveScope::Global`（`:794-799`，生产调用点
  `mod.rs:729`），`erase_scope_data` 的两个调用点只传 Person/Conversation
  （`bridge.rs:3020-3029`、`:3215-3219`），能写 Goal scope 的
  `save_runtime_snapshot_for_scope` 只有测试调用者（`:2681`/`:2685`/`:2915`），
  `PlanStore::create`/`ExpectationStore::create` 固定 Global（`:1230-1233`/`:1368`）。
  `DurableOwner::Global` 不做 generation 校验是事实，但没有生产行 ⇒ 无孤儿数据。
  （上一轮两批都报过这条，本次两个独立子线都得出"不可达"，请以此为准。）
- **§2 H4（`restore_from_store` 的 Err 分支不清内存）**：代码仍在
  （`world_model.rs:116` 只 `eprintln!`），但它的**触发点**是 finding 1 的 `load_world`
  失败 + finding 11 的擦除失败，已并入那两条的证据链，不另计。
- **§2 H3 的 CAS 判据本身**：正确（`stored > version` 一律 Conflict、同版本不同内容也
  Conflict，测试 `executive_store.rs:2481-2527` 钉住；"更低版本"只在 `version > stored` 时
  写入）。成立的是它的后果，见 finding 8。
- **§14.3 H6 的 `mind_store.rs:665-693` `LIMIT 1` 无 `ORDER BY`**：不是缺陷。各调用者
  传入的状态集合与部分唯一索引谓词完全一致（`mind_store.rs:200-202`；
  beliefs/preferences/interests/episodes 是无条件唯一索引），且 `BeliefId::default()` 是新 v4，
  两条同键提案会走 INSERT 冲突整批回滚，不可能存在两行。H6 真正的"批内去重"缺口在 core
  `consolidation.rs:374-389`/`:520-534`，不属于本层。
- **`memory_migration.rs:1553` 的 `expect`**：现位于 `:1567-1572`
  （`postgres_timestamp_precision`）。`DateTime::nanosecond()` 值域是 `0..1_000_000_000`，
  `nanoseconds - nanoseconds % 1_000` 恒在域内 ⇒ 逻辑上不可达。
- **§13.4 的"启动日志是否会把带密码的 `DATABASE_URL`/`REDIS_URL` 打进日志"**：
  `database.rs:66` 与 `redis_store.rs:163` 打印的都是底层错误 Display（`sqlx`/`redis` 的
  连接错误文案），仓库自己的错误串不含 URL；未能确证第三方 Display 是否含凭据，故维持
  上一轮的"存疑"，不作为 finding。
- **§14.3 的 `export_person` 静默截断猜想**：**不成立**。`:247-288` 用
  `portable_probe_limit(MAX)`（`:2360-2362` = `MAX+1`）配事后 `ensure_portable_bound`
  （`:2364-2375`，`actual > maximum` 即 Err）；≤MAX 正常返回、≥MAX+1 报错，不存在
  "截断却返回 Ok"的窗口。开放环/目标同理。

### 本层各文件的干净面（均已核查，带行号）

- **SQL 注入：全片未发现。** `relations_store`/`mind_store`/`executive_store`/
  `world_model_store`/`delivery_ledger`/`goal_store`/`memory_migration`/`memory_writeback` 里
  所有 `format!` 进 SQL 的地方，插值来源都是 `&'static str` 常量、本文件静态数组或
  `match` 出来的列名（`relation_store.rs:24-49`、`memory_store.rs:728` 的 `EMBEDDING_TABLE`、
  `delivery_ledger.rs:22`、`mind_store.rs:656`/`:675` 的 `table.name()`、
  `world_model_store.rs:216-225` 的常量表名、`memory_migration.rs:693-733` 的静态数组）；
  所有用户数据一律 `.bind()`。`executive_store.rs` 的 `validate_schema` 内诊断 SQL 同理。
- **锁序无死锁环**：全片一致为 `lock_memory_maintenance` → `Person owner` → route advisory
  → `Conversation owner`（`identity_store.rs:700/869-873/1179`、`owner_lock.rs:35-63`）；
  `executive_store.rs` 是 `scope owner` → 行锁；`mind_store.rs` 是 `meta` → 全表。
  未见任何反序路径。
- **`database.rs` 建池正确**：`OnceLock` + 双重检查 + `init_lock` 串行化，池上限被配置校验
  限在 1..=64（`config/memory.rs:257-259`），不存在"并发建多个池把连接数翻倍"。
- **`relation_note_store.rs`**：`upsert_notes` 的"覆盖 + 有界"用 `ON CONFLICT DO UPDATE` 与
  同事务裁剪（`:286-340`）；`delete_targets` 用与写入同源的 `normalized_key`（`:366-380`）；
  内存替身与真库语义一致（测试 `:763-841`）。除上面三条外无问题。
- **`memory_store.rs`**：`forget` 的谓词是 `id + scope_kind + scope_id`（`:944-947`）正确；
  向量表随记忆 CASCADE，两条擦除路径覆盖 person/conversation；`core_memory_from_row`
  对 tags/subject/importance 的容错分支（`:826-843`）是有意设计。
- **`executive_store.rs`**：擦除五表同事务、`plan_steps` 先按 `plan_id IN` 删（`:2063-2127`），
  计数用 `checked_add`；Global 擦除的 generation 用 `WHERE generation = $3` 做 CAS
  （`:2046-2059`）；`recent_*` 排序与写路径一致（`:1038-1061`、`:1534-1548`）；
  `yunxi_decision_records` 有 7 天 TTL（`:969-973`、`:1513-1516`、`:1559-1562`）；
  所有 list 查询 `LIMIT` 且 clamp 到 `MAX_LIST_LIMIT = 128`；错误文案不含 plan 正文/QQ 号。
- **`mind_store.rs`**：`put` 的 `expected+1` CAS 本身正确（`:1170-1178`）；写读校验对称；
  `LEGACY_SELF_IDENTITY_DESCRIPTION` 的一次性迁移是幂等的（旧 payload 多余字段被 serde 忽略、
  `SCHEMA_VERSION` 未抬，真库幂等用例 `:2777-2847`）。
- **`delivery_ledger.rs`**：`status='prepared'` 不可能留在已提交数据里（INSERT 与
  UPDATE 到 committed 同事务 + `SELECT … FOR UPDATE`，`:350-441`），`delivery.rs:1772`
  的 `Prepared` 分支不可达；exactly-once（`ON CONFLICT DO NOTHING` + `FOR UPDATE`）在
  READ COMMITTED 下正确；`DELIVERY_LEDGER_TABLE` 是 `const &str`；不存消息正文，只存
  SHA-256 与有界的失败分类（`:191-203`、`:625-634`）。
- **`goal_store.rs`**：`get_or_create_external_person_goal` 的同 key 并发由
  `lock_external_link` advisory 锁 + `FOR UPDATE OF goals` + 同事务 INSERT 保证
  （`:99-172`、`:423-436`），不会静默改归属；`row_to_goal` 逐列 `try_get` 并校验
  `(state == Completed) == completed_at.is_some()`（`:515-520`）。
- **`memory_migration.rs`**：单批一事务、账本与数据同事务、源表零删除、`rollback` 按
  `target_hash` 跳过被改行、`rolled_back` 幂等短路、TEXT 主键键集分页稳定（`:753-947`、
  `:1026-1060`、`:776-787`）；未发现反例。
- **`memory_writeback.rs`**：`MAX_MEMORY_CONTENT_CHARS/BYTES` 的守卫本身是有意设计
  （`:447-448` 注释），缺陷只在"按渲染前计数"（见 finding 25）。
- **`redis_store.rs`**：除 finding 4 外，`MULTI/EXEC` 与脚本路径未发现正确性缺陷。
- **`proactive_state_store.rs`**：全局行用 `GLOBAL_SCOPE_ID = i64::MIN` 而不是 NULL
  （`:44-53`），绕开了 `(scope, scope_id)` 主键里 NULL 互不相同的坑，`ON CONFLICT` 可靠。
