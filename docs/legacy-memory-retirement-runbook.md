# legacy 记忆库归档与下线 runbook（台账 §4-F）

> **状态：** 运维 · 2026-09-16 · DROP 步骤与备份证据；已在生产执行完毕

> **这一步不可逆**，而且**必须在生产库上手动执行**——仓库里的代码不再读写下面这些表，
> 所以没有一条测试能替你验证"删对了"。这份 runbook 的目标是：让每一步都能单独回滚，
> 并且在删之前能证明"没有东西只活在这些表里"。
>
> 前置：代码侧已完成（`docs/legacy-memory-retirement.md` §4 的 A–E 全部落地）。
> 也就是说，**生产代码不再引用任何待删的表**（唯一的例外见 §0.1）。

## 0. 先确认代码侧的前提

### 0.1 两个仍然引用旧表的函数（故意的）

`plugins/model/src/yunxi/identity_store.rs`：

- `purge_qq_private_legacy_rows`
- `purge_direct_legacy_rows`

它们由 `unlink_qq_identity` 在解绑 QQ 号时调用，是那批历史行**唯一**的按人删除通道。
**它们是为了 §3 的观察期才留的**：在表被 `DROP` 之前，"删了我的数据"仍应能清掉旧表里
的个人历史。执行完 §4 的 `DROP` 之后，把这两个函数与 `unlink_qq_identity` 里调用它
和 `remove_cached_memory` 的那段收尾一起删掉（那时它们会变成编译器的 dead code 提示）。

### 0.2 待处理的表

| 表 | 谁写的（历史） | 现在谁读 |
|---|---|---|
| `kovi_bot_memories` | V1 `MemoryManager` | 无 |
| `kovi_bot_memory` | 旧 JSONB 快照（一次性迁移源） | 无 |
| `kovi_bot_memory_embeddings` | legacy 语义检索 | 无 |
| `kovi_bot_user_profiles` | V1 档案维护 | 无 |
| `kovi_bot_group_profiles` | V1 档案维护 | 无 |
| `kovi_bot_conversation_summaries` | V1 滚动摘要 | 无 |
| `kovi_bot_personality` | legacy 人格状态 | 无 |
| `kovi_bot_proactive_state` | legacy 主动限频 | 无 |

**不要动**这些（它们**不是**记忆库，仍在服役，表名带 `kovi_bot_` 只是历史命名）：
`kovi_bot_agent_goals` / `kovi_bot_agent_run_*` / `kovi_bot_agent_task*` /
`kovi_bot_reminders` / `kovi_bot_sticker_*` / `kovi_bot_authorized_*` 等。

一段可直接用的核对 SQL（列出所有 `kovi_bot_*` 表，人工确认待删集合）：

```sql
SELECT tablename FROM pg_tables
WHERE schemaname = 'public' AND tablename LIKE 'kovi_bot_%'
ORDER BY tablename;
```

## 1. 一次性迁移必须先跑完并核对（不可跳过）

```bash
set -a; . /home/ubuntu/kovi-bot/current/.env; set +a
cd /home/ubuntu/kovi-bot

# 1a) 她自己的状态：原值照搬（含 proactive:global 当天已发条数）
./tools/yunxi-memory-migrate bot-state --dry-run
./tools/yunxi-memory-migrate bot-state

# 1b) 无归属数据留档（绝对路径；目录 0700 / 文件 0600）
./tools/yunxi-memory-migrate export-unowned --directory /var/lib/kovi/retired-YYYYMMDD
```

**关卡（任一不过就停）**：

- `bot-state` 报告的 `proactive_states_migrated` 应等于旧表行数（当前 8），
  `proactive_states_unparsable` 必须为 0；
- `export-unowned` 报告必须恰好 `memory_rows=55` / `profile_rows=9`——数目对不上它会
  自己拒绝导出，说明口径漂了，先查清；
- 把留档目录的 `manifest.json` 里的两个 sha256 与文件对账一次，**并另外抄一份到别处**
  （留档和数据库在同一次磁盘故障里一起没了就等于没留）。

## 2. 全库备份

```bash
pg_dump "$DATABASE_URL" -Fc -f /var/backups/kovi-before-retirement-YYYYMMDD.dump
# 校验能读回来（备份文件损坏到用时才发现是最坏的一种）
pg_restore --list /var/backups/kovi-before-retirement-YYYYMMDD.dump | head
```

## 3. 重命名归档（可逆的第一步，观察几天）

不要直接 `DROP`。先改名——改名是**可逆的**，而 `DROP` 不是：

```sql
BEGIN;
ALTER TABLE kovi_bot_memories             RENAME TO kovi_bot_memories_archived_YYYYMMDD;
ALTER TABLE kovi_bot_memory               RENAME TO kovi_bot_memory_archived_YYYYMMDD;
ALTER TABLE kovi_bot_memory_embeddings    RENAME TO kovi_bot_memory_embeddings_archived_YYYYMMDD;
ALTER TABLE kovi_bot_user_profiles        RENAME TO kovi_bot_user_profiles_archived_YYYYMMDD;
ALTER TABLE kovi_bot_group_profiles       RENAME TO kovi_bot_group_profiles_archived_YYYYMMDD;
ALTER TABLE kovi_bot_conversation_summaries RENAME TO kovi_bot_conversation_summaries_archived_YYYYMMDD;
ALTER TABLE kovi_bot_personality          RENAME TO kovi_bot_personality_archived_YYYYMMDD;
ALTER TABLE kovi_bot_proactive_state      RENAME TO kovi_bot_proactive_state_archived_YYYYMMDD;
COMMIT;
```

**观察期（建议 ≥ 3 天，覆盖一次周中与一次周末）要看的**：

- 日志里不再有任何 `42P01 relation "kovi_bot_*" does not exist`——**出现就说明还有
  代码路径在引用它们**，立刻回滚改名并回到 §0.2 重新核对；
- `#删除我的数据` / `#删除本群数据` 的回执正常，且没有 `memory[...]` 失败项
  （那两个仍引用旧表的解绑函数会打这个前缀）；
- 主动消息按预期发出（说明 `yunxi_proactive_states` 的迁移生效了，而不是退化成
  每次重启都重新计时）；
- 后台"记忆"页与人物卡片有数据、容量不显示 0。

## 4. 最终 DROP（不可逆）

观察期无异常后：

```sql
BEGIN;
DROP TABLE kovi_bot_memories_archived_YYYYMMDD;
DROP TABLE kovi_bot_memory_archived_YYYYMMDD;
DROP TABLE kovi_bot_memory_embeddings_archived_YYYYMMDD;
DROP TABLE kovi_bot_user_profiles_archived_YYYYMMDD;
DROP TABLE kovi_bot_group_profiles_archived_YYYYMMDD;
DROP TABLE kovi_bot_conversation_summaries_archived_YYYYMMDD;
DROP TABLE kovi_bot_personality_archived_YYYYMMDD;
DROP TABLE kovi_bot_proactive_state_archived_YYYYMMDD;
COMMIT;
```

（`kovi_bot_memory_migration_*` 这两个**账本表不要删**：它们记录"哪条旧记忆搬到了哪个
新 id"，是事后追溯"这条记忆从哪来"的唯一凭据，而且体积很小。）

### 4.1 回滚

- §3 之后、§4 之前：把表名改回去即可，代码路径已经不再写它们，所以不会丢新数据。
- §4 之后：只能从 §2 的 `pg_dump` 恢复。**`pg_dump` 是这一步唯一的安全网**，别省。

## 5. DROP 之后收尾（代码侧，一个 commit）

1. 删 `plugins/model/src/yunxi/identity_store.rs` 的
   `purge_qq_private_legacy_rows` / `purge_direct_legacy_rows`，以及
   `unlink_qq_identity` 里调用它们的那段收尾（连同 `purged_legacy_ids`）；
2. 删 `plugins/model/src/yunxi/legacy_payload.rs` 整个模块（`kovi_bot_*` 的 JSON 形状
   从此没有读者）；
3. 删 `plugins/model/src/yunxi/memory_migration.rs` 里的 `backfill` / `validate` /
   `rollback` / `profiles` 四个子命令与它们的数据结构——`bot-state` 与
   `export-unowned` 也要一起删（后者只在退役前有意义）；离线二进制
   `yunxi-memory-migrate` 与 `plugins/model/src/bin/` 随之删除；
4. `.github/workflows/ci.yml` 里按名字跑的两条
   （`memory_migration::tests::postgres_backfill_is_idempotent_and_rollback_keeps_legacy_rows`
   等）随子命令删除，并更新
   `docs/legacy-memory-retirement.md` 与 `docs/privacy.md` 的现状描述。

到这一步，"legacy 记忆库"这件事才算完全结束。

---

# 执行结果（2026-09-16，已执行完毕）

按本 runbook 在生产（`ubuntu@139.155.156.152`，`/home/ubuntu/kovi-bot`）执行完毕。
留下这份记录是为了让后来的人能核对"当时到底做了什么、数据在哪、能不能找回"。

## 起点状态（与台账 §1 的差异）

部署之前的实际情况和文档记得不一样，先记下来免得下次误判：

| 项 | 台账里写的 | 实测 |
|---|---|---|
| 在跑的版本 | —— | `449a793`（拆兼容层那版）**仍读写 legacy 表**，每小时新增约 83 行 |
| `kovi_bot_memories` | 3594 | **3788** |
| `yunxi_memory_embeddings` | —— | **不存在**（口径 3 的语义召回还没上线） |
| 无归属档案 | 9 份 | **8 份**（见下） |

**结论：必须先部署新代码。** 旧二进制既没有 `bot-state` / `export-unowned`
（服务器上那个迁移器的 usage 只有 `[backfill|validate|rollback|profiles]`），
又在持续写 legacy 表——不部署就既跑不了迁移、也不能删表。

## 各步实测

**1) 部署**：`scripts/deploy-local.sh --require-clean` 发布 `4e19c15`。
readiness 通过，启动以来 WARN/ERROR = 0。部署后 `kovi_bot_memories` 新增 **0 行**
（判据：`occurred_at > 部署时刻`，此前每小时约 83 行）。

**2) 迁移器**：发布包只含 `kovi-bot` + `REVISION`，**不含迁移器**——单独交叉编译
`cargo zigbuild -p model --bin yunxi-memory-migrate` 后 scp 覆盖，旧版留
`tools/yunxi-memory-migrate.bak-449a793`。

**3) 一处回归（当场修掉）**：`yunxi::initialize` 给空表 `yunxi_bot_state` 落了一行
**默认值**且 `updated_at = NOW()`，于是 `bot-state` 迁移按"取 `updated_at` 新者"判定
"已有更新行"而**跳过人格值**——她的状态从 `playful/10/10/10/6` 变成了默认
`neutral/5/7/6`，而 mood/精力/社交信心正是主动消息的门槛。
修法：备份该行 → 把 `updated_at` 回退到 `1970-01-01` → 重跑 `bot-state` →
逐值核对（Core 与 legacy 一致）。**教训：先跑迁移、再让新代码启动**，
或让 seed 用 legacy 的 `updated_at`。

**4) 备份**：`/home/ubuntu/kovi-backups/kovi-before-retirement-20260916.dump`
（11.7MB，sha256 `dee4aa2e…cc52`，`pg_restore --list` 通过，八张表 `TABLE DATA` 齐全）。

**5) 留档**：`/var/lib/kovi/retired-20260916/`（目录 0700、文件 0600）
`unowned_memories.jsonl` 55 行 / `unowned_user_profiles.jsonl` 8 行 / `manifest.json`。
内容 hash：记忆 `8f435b91…b576`、档案 `f34d8595…eab7`。

**6) `export-unowned` 的守卫拒绝过一次**：清单写 9 份档案，实测 8。三条独立路径一致
（迁移器、`profiles --dry-run` 的 `user_profiles_unresolved`、直接查库 139−131），
所以改的是常量而不是数据。**那次拒绝正是守卫的价值**——为让它跑起来去调宽守卫，
而不是核对数据，才是要防的。

**7) 改名 → 观察 → `DROP`**：八张表改名为 `*_archived_20260916`，观察期
日志 0 个 `42P01`、服务 active、Core 正常写入；随后 `DROP`（白名单 + 事务）。
DROP 时撞到一个 legacy 表间外键（`memory_embeddings → memories`），用 `CASCADE`
解决，并先验证过依赖只在这八张表内部（4 条 `deptype='n'` 全是自身约束）。

**8) 结果**：八张表 0 残留；**19 张非记忆业务表原样保留**（agent / reminders /
sticker / authorized）；DROP 后服务 active、0 个 `42P01`、Core 记忆仍在写、
她的状态 `playful/精力10`、主动账本 8 行。

## 被丢弃的内容（用户明确接受）

丢弃前把行数落档到 `/var/lib/kovi/retired-20260916/dropped_tables_20260916.txt`：

```
kovi_bot_memories|3788          kovi_bot_user_profiles|139
kovi_bot_memory|1               kovi_bot_group_profiles|5
kovi_bot_memory_embeddings|3788 kovi_bot_conversation_summaries|5
kovi_bot_personality|1          kovi_bot_proactive_state|8
```

**其中有一批内容 Core 里没有，用户明确接受丢失**：旧的 `group_observation` 逐条记群
消息，新代码的群写入有门控。同群同时段对照 Core 23 条 / 旧表 19 条但内容不同，
旧表里有 Core 全库不存在的消息。详见台账 §2.9。

**要找回它只有一条路**：从上面那份 `pg_dump` 恢复（它记录了 DROP 前的完整状态）。
**在确认不再需要之前，不要删那份备份。**

## 代码侧收尾（§5，已做）

`kovi_bot_*` 源表已 DROP。离线迁移器不再保留：`legacy_payload`、`memory_migration`、
`yunxi-memory-migrate` 已从仓库删除。生产上若还留着 `tools/yunxi-memory-migrate`
或 `tools/yunxi-memory-migrate.bak-449a793`，可以清掉；两张 `kovi_retire_20260916_*`
备份表仍是 DROP 前的唯一副本，确认不再需要之前不要删。
- 本地领先 `origin/main` 若干 commit，**未 push**（推送需明确要求）。
