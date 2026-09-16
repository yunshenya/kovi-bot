# legacy 记忆库归档与下线 runbook（台账 §4-F）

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
