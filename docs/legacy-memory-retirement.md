# legacy 记忆库退役台账（2026-09-16 开，同日两轮完成）

> **状态：** 台账 · 2026-09-16 · 已关闭：A–F 全部完成

> **已全部完成（§4 的 A–F）。** 生产上那八张 `kovi_bot_*` 记忆表已于
> 2026-09-16 **归档并 `DROP`**，`MemoryManager` 与 `memory/` 整目录已删除，
> 生产代码不再引用任何 legacy 记忆表。离线迁移器（`legacy_payload`、
> `memory_migration`、`yunxi-memory-migrate`）在 DROP 之后也已从仓库删除。
>
> 执行记录见 **[`docs/legacy-memory-retirement-runbook.md`](legacy-memory-retirement-runbook.md)**
> 的"执行结果"一节：部署版本、备份路径与 sha256、留档路径与 hash、每步实测数字。
> 在本文件里，§2 的消费者清单是**历史记录**（记录退役前谁读写了什么），
> 不再是待办清单——现状看 §2.7 / §2.8 / §2.9。

> 这是一份**给新会话的交接文档**：它假设读者没有上一轮的对话记忆，所以把事实、证据、
> 清单和口径都写全了。看完这份就能直接开工，不必重新调查。
>
> 姊妹文档：`docs/core-abstractions-ledger.md`（主台账，§18–§24 是这次事件的来龙去脉）、
> `docs/privacy.md`（隐私删除的数据面，退役时必须同步更新）、`docs/qq-call.md`（通话记忆）。

## 0. 一句话目标

把 **`MemoryManager`（legacy 记忆库）彻底退役**：让"记忆"只有 Core 的 `yunxi_memories`
一份，然后归档并删除 `kovi_bot_*` 那批表。

**注意**：这不是"清理废数据"。legacy 库仍被若干**活路径**读写，删表会打断它们——所以它
是一个**功能迁移 + 代码退役**项目，不是一次 DROP。

## 1. 现状（2026-09-16 晚的实测基线）

### 1.1 两套存储

| | Core | legacy |
|---|---|---|
| 表 | `yunxi_memories`（+ 各 `yunxi_*` 领域表） | `kovi_bot_memories` / `_user_profiles` / `_group_profiles` / `_conversation_summaries` / `_personality` / `_proactive_state` / `_memory_embeddings` |
| 谁写 | 生产回复路径（`yunxi::memory_store::PostgresMemoryStore`）+ `memory_writeback` | V1 `memory::MemoryManager`（被 `proactive_chat`、`topic_generator`、旧版聊天路径、隐私删除、后台页读写） |
| 谁读 | 生产回复路径（**唯一**） | 上面那批宿主子系统 |
| 召回方式 | **只有词面排序**（`memory_store.rs` 的 `memory_rank` → `text_relevance`；无 embedding 步骤） | 词面 + **embedding 语义检索**（`memory/embedding.rs`、`backfill_embeddings`） |

### 1.2 规模（迁移与部署之后的实测）

| 表 | 行数 |
|---|---|
| `yunxi_memories`（Core） | 3625 |
| `kovi_bot_memories` | 3594 |
| `kovi_bot_user_profiles` | 139 |
| `kovi_bot_group_profiles` | 5 |
| `kovi_bot_conversation_summaries` | 5 |
| `kovi_bot_personality` | 1 |
| `kovi_bot_proactive_state` | 8 |
| `kovi_bot_memory_embeddings` | 3494 |

### 1.3 已经做完的（不要重做）

1. **数据迁移**（幂等、可回滚，离线二进制 `yunxi-memory-migrate`）：
   - `backfill`：`kovi_bot_memories` → `yunxi_memories`，**新插入 2494 条**，两批 `validate`
     均 `missing_rows: 0`；
   - `profiles`：**130 份用户档案 + 5 群档案 + 5 会话摘要**迁入（tag `legacy_user_profile` /
     `legacy_group_profile` / `legacy_summary`，重要度 80/70，高于保护阈值 70）；
   - 生产上二进制已放在 `/home/ubuntu/kovi-bot/tools/yunxi-memory-migrate`；跑法见 §5.3。
2. **兼容层拆除**（commit `449a793`，已上线）：`PostgresMemoryStore` 的 `remember`
   （不再写 legacy 副本）、`recall`（不再合并 legacy 行）、`forget`/`cleanup`（不再删双胞胎）
   全部只对 Core 生效；随之删掉了 `legacy_scope*`、`delete_legacy_copy`、`to_core_memory`、
   `legacy_kind`、`importance_to_legacy`、`matches_text` 等一整套辅助与 `MemoryManager` 的
   六个投影专用方法。
3. 通话记录（34 条）已在 Core；`archive_call` 不再写 legacy。

### 1.4 还没处置的数据（**删表前必须逐项决定**）

- **55 条 legacy 记忆没有归属**：40 条 `group_chat` 无群号、13 条 `private_chat` 无 QQ、
  1 条 `private` 的 QQ 在 `yunxi_external_identities` 里查不到人、1 条 `yunxi_global:` fact。
  迁移器的口径是"解析不出归属就不编造"，所以它们**只在 legacy 里**。
- **8 份用户档案**同样没有 person 身份映射。（文档原文写的是 9 份；2026-09-16 生产实测为
  8——迁移器、`profiles --dry-run` 的 `user_profiles_unresolved`、直接查库三条路径一致，
  且 8 个 QQ 号都没有 `yunxi_external_identities` 映射。多半是写下之后又有一份补上了映射。）
- **口径已定（2026-09-16，用户）：导出留档 → 确认无误后再丢弃。** 工具已就位：

  ```bash
  # 只读、幂等、fail-closed；目录必须是绝对路径，落盘 0700/0600
  DATABASE_URL=... ./tools/yunxi-memory-migrate export-unowned --directory /var/lib/kovi/retired-20260916
  ```

  产出 `unowned_memories.jsonl`（55 条）/ `unowned_user_profiles.jsonl`（8 份）/
  `manifest.json`（计数 + 两批 sha256 + 生成时间）。"没有归属"用的是与
  `backfill`/`profiles` **逐字同一套**判定，所以导出集就是迁移时没能搬过去的那一批；
  条数不等于 55/9 会**整次拒绝**（宁可不出档，也不留一份看起来完整、实际缺项的档）。
  正文只进文件、不进日志；确认留档无误之后再走第 F 步的归档与 DROP。

## 2. 消费者清单（精确 file:line，2026-09-16 核对）

> 退役 = 把下面每一处改成读 Core、或明确不再需要。**没有捷径**：DROP 之前这些都必须落地，
> 否则线上直接报错。

### 2.1 写 legacy（不改就会继续长）

- ~~`proactive_chat/mod.rs`~~：**已完成**（此前是 `587` `856` `916` `990` 写对话记忆、
  `974`/`1002` 写用户档案）
- ~~`topic_generator/mod.rs`~~：**已完成**（此前是 `1062` 写记忆）
- `agent_runtime.rs:383`（`add_conversation_memory`）
- `model/group.rs:1057`/`3049`（`update_group_profile`）、`1326`（`add_conversation_memory_with_hints`）
- `model/memory_repository.rs:24`（`add_conversation_memory_with_hints`，旧版聊天路径共用）

### 2.2 读 legacy（**`proactive_chat` / `topic_generator` 已迁完，见 §2.7**）

- ~~`proactive_chat/mod.rs`~~：**已完成**（此前是 `304` `420` `732` 人格、`417` `639` `947`
  用户档案、`423` `672` 最近记忆、`318` `609` `610` `613` `663` `934` 主动状态）
- ~~`topic_generator/mod.rs`~~：**已完成**（此前是 `213` `315` 人格、`347` `590` 群档案、
  `366` `599` 用户档案、`243` `330` `339` `572` 最近记忆）
- `model/utils.rs:635` `4230` `4232`（旧版群聊 `control_model` / 私聊 `private_chat_inner`）
- `model/memory_repository.rs:28/36`（`contextual_memories` → `MemoryManager::get_contextual_memories`）

### 2.3 删 legacy（隐私命令的 legacy 一半）

- `model/private.rs:1078` `1130`（`#删除我的数据` → `MEMORY_MANAGER.delete_user_data`）
- `model/group.rs:1622` `1630`（`#删除本群数据` → `delete_group_data`）
- Core 侧有对应的 erasure（`data_erasure` / `yunxi` 的域删除）。**必须核对**：legacy 那一半删掉
  之后，`#删除我的数据` 覆盖的数据面是否仍完整；`docs/privacy.md` 要同步改。

### 2.4 启动与自维护

- `lib.rs:481`（`MEMORY_MANAGER.initialize_database()`，会 `CREATE TABLE IF NOT EXISTS`）
- `lib.rs:1021` 附近（健康检查 `HealthChecker`）、`1045`（legacy 的 `backfill_embeddings`）、
  `1067`（`compact_memories`）
- **新增**：Core 侧也有一条向量回填循环（`PostgresMemoryStore::backfill_embeddings`，
  每 5 分钟一批、带 120 秒看门狗），口径见 §2.7。legacy 表归档后只留 Core 这一条。

### 2.5 管理后台

- `admin/memory_api.rs` 的四个 `RecordKind`：`旧版记忆(kovi_bot_memories)`、`用户档案`、
  `群档案`、`会话摘要`——**Core 的记忆已经在同一页展示**（`yunxi_memories` 那个 kind），
  所以这四项可以直接删。
- `admin/status_api.rs:165/169`、`admin/memory_api.rs:1439`（`check_storage_health` /
  `storage_size_bytes`，健康与容量显示）。

### 2.6 复查项（不是必须改，但要想清楚）

- `yunxi/memory_store.rs:134`（`cleanup`）与 `:376`（`remember`）还在取
  `MemoryManager::acquire_save_lock()`。它原本是"两个库要一起改"的串行化；兼容层拆掉后
  还剩多少价值（Core 侧已有 `owner_lock::lock_memory_maintenance` 的 PG 咨询锁）值得复查。
- `yunxi/identity_store.rs:171` `828` `1293` 也取同一把锁。
- ~~`memory/embedding.rs` 只有 `memory/mod.rs` 在用~~：**已解决**——模块搬到
  `yunxi/embedding.rs`，Core 的召回与回填用的就是它（见 §2.7）；`memory` 侧改为
  re-export，两条路径共用同一份协议实现，退役时删掉 legacy 的调用点即可。

### 2.7 已完成：口径 2 与口径 3 的落地位置（2026-09-16，第二轮）

三处新代码。要复查或继续退役时，从这里入手。

**① 她自己的状态独占给 Core**
- 新表 `yunxi_bot_state`（单行）+ `plugins/model/src/yunxi/bot_state.rs`：
  mood / mood_intensity / energy_level / social_confidence / curiosity_level /
  last_mood_change / personality_traits。
- 为什么不放配置、不放 `affect`、不放 `self_model`：这几个数被 `mood_system` 每次
  情绪变化 ±1/±2 地驱动（线上 playful 那行就是这么累加到 9/9/6 的），写进配置会冻住
  动态性；`yunxi_affect_states` 是 **per-person** 的，问不出"读谁的"；
  `yunxi_self_model` 是 Mind 的 traits/values 领域对象。静态人格不迁——Core 早已在读
  `prompt.persona`。
- 写者：`mood_system`（`mutate` 走 `SELECT ... FOR UPDATE`，多进程不再互相覆盖）。
  读者：`proactive_chat`、`topic_generator`、`yunxi::proactive`（经
  `bot_state::bot_state()`）。读侧失败回落默认人格；写侧失败如实上抛。

**② 主动限频账本照搬**
- 新表 `yunxi_proactive_states`（`(scope, scope_id)` 主键）+ `proactive_state_store.rs`。
  列与 `kovi_bot_proactive_state` 逐列对应，只把 `proactive:<scope>[:<id>]` 拆成两列。
- **全局行用 `GLOBAL_SCOPE_ID`（`i64::MIN`）占位而不是 NULL**：PG 的唯一约束默认把
  NULL 当互不相同，`(global, NULL)` 能插无数行、`ON CONFLICT` 也匹配不上——"全局只有
  一个账本"这条不变量根本不被数据库保证（第一次试就是这个报错）。QQ 号恒为正，
  所以负数占位撞不上真实用户。
- 迁移：`yunxi-memory-migrate bot-state`（**原值照搬**，含 `day_key` /
  `daily_sent_count` / `last_sent_at`；冲突按 `updated_at` 取新者，幂等）。

**③ 档案改成"结构化记录是唯一真相"**
- 新模块 `plugins/model/src/yunxi/peer_context.rs`：主动链路读 Core 的唯一入口。
- 逐字段来源：关系等级 → `yunxi_relations.trust` 反投影（候选门限取 legacy
  `level > 2` 的**等价阈值** `2/9 - ε`，筛选结果不变）；`last_private_interaction` /
  `interaction_count` → **事实推导**（person 作用域对话记忆的最近时间与条数）；
  群活跃度 → `yunxi_world_scenes.activity_level`（门限 `> 0.35`，**语义从"曾经活跃过"
  改成"此刻活跃"**，这是有意且用户已接受的变化）；昵称/群名 → 记忆行上的
  `nickname_qq:` / `group_name:` 标签；群性格/常聊话题 → `Profile` 记忆散文（只给模型读，
  **不再反解**）；会话摘要 → Core 记忆（确定性 id + `ON CONFLICT`）。
- `yunxi::proactive::project_private_opportunity` 改吃 `PeerSignals` + `MessageAnchor`。
- 顺带删掉的死代码：话题模板库（13 个模板 + `TopicTemplate`/`TopicCategory`/
  `generate_topic`/`adapt_topic_to_time`/`select_best_template`/
  `generate_personalized_topic`，全仓 `grep` 确认无读者）、`Topic` 的四个无读者字段、
  `should_initiate_conversation` 里那条永远为假的 `activity_level < 3` 旁路。

**④ 语义检索并进 Core 的召回（口径 3）**
- 新表 `yunxi_memory_embeddings`，主键 `(memory_id, model)`（按 `(记忆, 模型)` 而不是只按
  记忆：换模型回填到一半时两种维度的向量能共存，读取侧只认当前模型）。
- `memory_store::read_core_memories` 的候选集多一支 `UNION`（语义那一路只带 id，
  作用域与重要度谓词与词面两支**逐字一致**）；词面过滤对语义候选放行；
  **`rank_memories` 不动**——语义是候选发现，排序仍是"词面相关性 > 重要度 > 新鲜度"。
- 回填：`PostgresMemoryStore::backfill_embeddings` + `lib.rs` 里 5 分钟一批的循环。
  迁移进来的 3600 多条历史记忆一条向量都没有，不回填就永远只有新记忆能被语义召回。
- `memory/embedding.rs` → `yunxi/embedding.rs`（Core 与 legacy 共用同一份实现）。
- 嵌入服务不可用时逐级降级（编码失败 → 退回纯词面；未启用 → 不发起语义那一路）。

**验证**：`cargo test --workspace` 全绿；`clippy` 0 警告；本机 PG 上 `#[ignore]` 集成
测试全绿，其中 `core_recall_folds_semantic_candidates_into_the_lexical_result` 专门造出
"词面一个字符都不重合、只有向量能命中"的记忆并断言它出现在最终召回结果里。

### 2.8 最终状态（2026-09-16 收尾）

`MemoryManager` 与 `plugins/model/src/memory/`（约 4700 行）已整体删除。删除前每一处
活路径都先搬到了 Core，逐条对应：

| 原来的活路径 | 现在的落点 |
|---|---|
| V1 对话记忆读写 / 参考召回 / 滚动摘要 | `PeerContext::{append_conversation, recall_related, summary, update_summary}` |
| V1 人格读数 | `yunxi::bot_state::bot_state()` |
| V1 用户档案维护 | 关系从 `yunxi_relations` 反投影；熟悉度/最近互动从事实推导；兴趣性情留作记忆标签 |
| V1 群档案维护 | 群印象记忆（活跃度看 `yunxi_world_scenes`，群名看记忆行标签） |
| 跨群动作 / 群观察 / 来电者背景 | 对话记忆（Core） |
| 隐私删除 | Core 域删除（跨进程记忆锁 + owner 锁） |
| 健康检查 / 后台容量 / 人物计数 | `PostgresMemoryStore::{memory_count, storage_size_bytes}` |
| 启动初始化 | 只剩 `yunxi::database::initialize()`（建连接池） |
| 定期维护 / 向量回填 | 各只剩 Core 一条 |

**两个模块拆出来而不是删掉**：

- `yunxi/legacy_payload.rs`：`kovi_bot_*` 的 JSON 形状，降级成**离线迁移器的只读格式**
  （字段一个字都没现代化——改一个类型就会让整批旧行解析失败）。旧表 `DROP` 后整段删除。
- `yunxi/memory_lookup.rs`：模型能提交的受限查询参数。它是**协议**，与存储无关；
  顺手让 `memory_types` / `min_importance` / `since_days` 三个过滤器真正生效
  （Core 接管的路径上曾经被丢掉）。

**仍然引用旧表的两处**（故意的，见 runbook §0.1）：`identity_store` 的
`purge_qq_private_legacy_rows` / `purge_direct_legacy_rows`——它们是那批历史行唯一的
按人删除通道，随 `DROP` 一起删。

**CI 门禁没有降级**：`memory::tests::postgres_direct_conversation_delete_removes_only_exact_contexts`
随模块消失，但它保护的**性质**（擦除一个人的私聊数据不能碰到别人的直连会话）被原断言
移植到 `yunxi::identity_store::tests::postgres_person_erasure_spares_another_persons_direct_conversation`
并更新了 `.github/workflows/ci.yml`——门禁仍是 41 条、缺失 0（用仓库自带脚本核对）。

### 2.9 `DROP` 的执行账与一处**明确接受的丢失**

2026-09-16 在生产执行（用户逐次授权）。被 `DROP` 的八张表与当时的行数：

| 表 | 行数 |
|---|---|
| `kovi_bot_memories` | 3788 |
| `kovi_bot_memory`（旧 JSONB 快照） | 1 |
| `kovi_bot_memory_embeddings` | 3788 |
| `kovi_bot_user_profiles` | 139 |
| `kovi_bot_group_profiles` | 5 |
| `kovi_bot_conversation_summaries` | 5 |
| `kovi_bot_personality` | 1 |
| `kovi_bot_proactive_state` | 8 |

**已知且用户明确接受的一处内容丢失。** `DROP` 之前做过"有没有东西只活在归档表里"
的核对，结论是**有**：

- `group_observation`（旧代码**逐条**记群消息）与新代码的群写入（有门控，未被回应/
  未进投递回合的消息不落 Core）不是同一批内容。同一群同时段对照：
  Core 记 23 条、旧表 19 条，**但内容不同**——旧表里有 Core 全库都不存在的消息
  （例：`[17:45:17] 念期: 更好奇-70的好感怎么做到的了`）。
- 另有约 1434 条 `group_observation` 的群号在 Core 里没有 conversation 映射。
- 通话记录（35/35）、档案、群档案、摘要、人格、主动状态**全部能对上**；
  "无归属"那批（记忆 55 / 档案 8）另有留档。

用户在接受"这批丢失"后授权执行 `DROP`。留档与备份仍在生产：

- 全库备份：`/home/ubuntu/kovi-backups/kovi-before-retirement-20260916.dump`
  （含八张表的 `TABLE DATA`，`pg_restore --list` 通过）；
- 无归属留档：`/var/lib/kovi/retired-20260916/`（55 + 8 行，0700/0600）；
- 丢弃前的行数清单：同目录 `dropped_tables_20260916.txt`。

**如果要找回那批 group_observation**，唯一的途径是从上面那份 `pg_dump` 里恢复——
它记录了 `DROP` 之前的完整状态。除非真的需要，不要把它删掉。

## 3. 开工前必须先定的三个口径（问用户，别自己拍）——**已全部拍板**

| # | 口径 | 状态 |
|---|---|---|
| 1 | §1.4 那 64 项无归属数据 | **导出留档，确认无误后再丢弃** → `export-unowned`，见 §1.4 |
| 2 | `proactive_chat` + `topic_generator` 的迁移目标 | **功能迁移到 Core**，落地位置见 §2.7 |
| 3 | 语义检索（embedding）的去留 | **补进 Core 的召回**（新表 + 候选集 + 回填），见 §2.7 ④ |

原文（三选一的取舍）如下，保留以便理解为什么这么定：



1. **§1.4 那 64 项无归属数据**：导出留档还是接受丢弃？
2. **`proactive_chat` + `topic_generator` 的迁移目标**：它们的档案/人格/最近记忆/主动状态
   改成读 Core 的等价物（`person`/`conversation` 作用域的 `MemoryKind::Profile`/`Conversation`、
   以及 `yunxi_*` 领域表），还是改造它们不再依赖这些数据？**这是功能迁移，影响主动消息的质量。**
3. **语义检索（embedding）能力的去留**：Core 的召回**目前只有词面排序**。legacy 退役后，
   要么接受"语义召回消失"，要么先把 embedding 检索移进 Core 的 `recall`（那是一处**新增
   能力**，不是清理）。这条必须让用户明确选择。

## 4. 建议的执行顺序（每步独立 commit、可单独回滚）

| 步 | 内容 | 状态 |
|---|---|---|
| A | 删后台页的四个 legacy 项（2.5）；复查 2.6 的锁是否还需要 | **已完成**（commit `51f1cd9`） |
| B | 按口径 2 迁移 `proactive_chat` / `topic_generator` | **已完成**（§2.7 ①②③，commit `0183a40`） |
| B2 | 口径 3：语义检索并进 Core 召回 | **已完成**（§2.7 ④，commit `974b0b7`） |
| B3 | 口径 1 + 她自己的状态迁移：`export-unowned` / `bot-state` | **已完成**（工具已就位并实测，commit `e3f719c`）；生产上尚未跑 |
| C | 隐私删除只留 Core 一半（2.3），并核对 `docs/privacy.md` 的数据面表述 | **已完成**（commit `58bdf23` / `435ff1c`） |
| D | 停掉 `lib.rs` 的三条自维护任务与启动初始化（2.4） | **已完成**（commit `58bdf23`） |
| E | 删 `MemoryManager` 本体与 `memory/` 整个目录，并按编译器清理死代码 | **已完成**（commit `8f11f74`） |
| F | `pg_dump` 备份 → `ALTER TABLE … RENAME TO *_archived_YYYYMMDD` → 观察 → `DROP` | **已完成**（2026-09-16，用户明确授权；见 runbook 执行结果） |

**下一步只有一件事**：跑 [runbook](legacy-memory-retirement-runbook.md)。

顺序是**先生产跑两条迁移/留档子命令，再归档，观察几天，最后 `DROP`**。三条要点：

- `bot-state` 不跑不会让她变个人（Core 侧只在空表时落一行默认值），但会丢掉 legacy 的
  `updated_at` 精度，影响一次自然漂移判定；**主动限频那 8 行则是必须搬的**——不搬就等于
  重启后当天上限与全局冷却归零。
- `export-unowned` 只在退役前跑一次；它自己会用 §1.4 的 55/9 数量守卫卡住口径漂移。
- **改名前先 `pg_dump`**：`DROP` 之后那是唯一的安全网。

## 5. 验证与红线

### 5.1 每步都要做

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets          # 0 警告
cargo test --workspace                          # model / core / CLI / 验收 全绿
```

### 5.2 被 `#[ignore]` 的 store 集成测试（本机有 PG，能跑就一定要跑）

```bash
DATABASE_URL="postgres://yunshen@localhost/kovi_bot_test" \
  cargo test -p model --lib yunxi::memory_store -- --ignored
```

`postgres_memory_v2_round_trips_person_and_conversation_scopes` 现在是**唯一**覆盖 store 契约的
集成测试（2026-09-16 已改成新契约：Core 写入后 legacy 表里**没有**那一行、错作用域 forget
删不掉 Core 行、畸形 QQ 映射不再挡住写/读/删）。

### 5.3 离线迁移器（生产）

```bash
# 二进制：/home/ubuntu/kovi-bot/tools/yunxi-memory-migrate（交叉编译后 scp 上去）
# 子命令：backfill | validate --batch-id UUID | rollback --batch-id UUID [--dry-run]
#         | profiles [--dry-run] | bot-state [--dry-run]
#         | export-unowned --directory ABS_PATH [--dry-run]
set -a; . /home/ubuntu/kovi-bot/current/.env; set +a     # 取 DATABASE_URL（别打印它）
cd /home/ubuntu/kovi-bot && DATABASE_URL="$DATABASE_URL" ./tools/yunxi-memory-migrate profiles --dry-run
```

### 5.4 红线（先问，不要自动做）

删除/迁移用户数据、数据库迁移与破坏性 SQL、`git` 破坏性操作与 push、部署与发版、
引入新的第三方依赖。归档与 `DROP` 属于第一、二类，**每次单独确认**。

### 5.5 CI 门禁会按名字跑测试

`.github/workflows/ci.yml` 里有 **41 条**按名字跑的测试（`scripts/ci-assert-tests-ran.sh`
断言"真的跑了"）。**删测试之前先 `grep` 这个文件**；顺手的核对方式：

```bash
python3 - <<'PY'
import re, subprocess
from pathlib import Path
ci = Path(".github/workflows/ci.yml").read_text(encoding="utf-8")
names = sorted(set(re.findall(r"^\s+((?:[a-z_]+::)+[a-z_0-9]+)\s*\\?$", ci, re.M)))
missing = [n for n in names if subprocess.run(["grep","-rq",f"fn {n.split('::')[-1]}(","plugins/model/src","crates"],capture_output=True).returncode]
print(f"{len(names)} 条门禁测试，缺失 {len(missing)}：{missing}")
PY
```

## 6. 已知的坑（上一轮踩过的）

- **`kovi_bot_memories.id` 与 Core 行同源**（历史投影用 Core 的 id）→ 迁移时大量
  `already_present`，且 `mismatched` **只记录不覆盖**（不会用旧内容盖新内容）。
- **迁移把重要度 ×10**（legacy 7 → Core 70），而 Core 的年龄清理只删 `importance < 70` 的行
  → legacy 里重要度 ≥7 的记录不会被清理掉；重要度 ≤6 的会在 30 天后自然过期，这是正常保留期。
- **不要为没有身份映射的数据编造归属**（55 条记忆 + 9 份档案就是这么留下的）。
- 改测试时**逐条看断言是否还有意义**：上一轮自动改写曾把一条测试改成恒真（空转断言），
  被自己发现后修掉——这类"绿而无效"的断言比红色更难发现。
- Core **没有日志依赖、也没有超时设施**：宿主端口不返回 = 整个认知循环停摆（主台账 §23）。
  动到工具链/端口时记得这条。
- 生产上 `yunxi_memories` 的写入路径已经**单库**（`449a793`），但 legacy 表仍被
  `group_observation`/`group_chat` 等旧路径写——看到 legacy 有新行不要以为兼容层没拆干净。

## 7. 参考

- `docs/core-abstractions-ledger.md`：§18（跨进程陈旧状态）、§19（外呼通话判据）、
  §22（通话记录 + 群聊召回口径）、§23（端口不返回）、§24（拆兼容层 + "legacy 库还不能删"的原因）
- `docs/privacy.md`：作用域隔离与删除命令的数据面（退役后必须同步）
- `docs/qq-call.md`：通话记录进 Core 记忆的口径
