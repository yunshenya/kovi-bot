# legacy `yunxi_*` 数据面下线记录（2026-11-04）

> **状态：** 运维 · 2026-11-04 · 生产已执行（备份 + DROP）
>
> 本文只记录**已经发生的事实**与恢复方式；不要把它当成"下次也这么删"的通用 runbook，
> 通用脚本是 [`scripts/retire-legacy-db.sh`](../scripts/retire-legacy-db.sh)。

## 为什么删

2026-11-03 起唯一引擎是 surf，运行态只写 `surf_*`；`yunxi_*` 只剩管理后台的历史页、
离线导出与旧测试在用。2026-11-04 的评审把"后台记忆/指标数据面没有生产者"列为 P1，
处理方式是：**当前数据面改用 `surf_*`**（概览的「surf 运行态」），legacy 表整批下线。

## 执行证据

| 项 | 值 |
|---|---|
| 执行时间 | 2026-11-04 02:21 CST |
| 脚本 | `scripts/retire-legacy-db.sh --yes` |
| 全库备份 | `/var/backups/kovi-bot-full-20261104-022120.dump`（36 MB，root 0600） |
| 备份校验 | `pg_restore --list` 可读，94 个 `TABLE DATA` 条目 |
| 删除清单 | `/var/backups/kovi-bot-legacy-drop-20261104-022120.txt`（root 0600） |
| 表数 | 58 张 `public.yunxi_*` |
| 删除后 | `public.yunxi_* = 0`，`public.surf_* = 16` |
| 服务 | `kovi-bot.service` active；删除后 10 分钟日志无 `does not exist` / `ERROR` |

删除前检查过：没有引用 `yunxi_*` 的外部视图，也没有从非 yunxi 表指向 yunxi 表的外键；
`CASCADE` 只带走了 legacy 表之间的约束。

## 代码侧

- `35d660c9`：`yunxi::initialize_database()` 默认跳过 legacy store 建表；
  `metrics` 的表初始化与 flush 循环一并跳过。需要旧表时显式设 `KOVI_LEGACY_STORES=1`
  （离线导出/管理后台历史页）。
- 概览页删掉了 legacy 记忆计数与 Core 诊断环（都没有生产者），当前记忆/花费统一走
  `GET /api/surf/state`。
- 管理后台的「记忆」页保留为**历史归档视图**；表已删，列表为空、不会 500。

## 部署状态与"重启会回来"（已解决）

执行删除时生产运行的是 `5de41dc7`（未包含 `35d660c9` 的门禁）；删除后几分钟内已发布
`8a697d1e`（含门禁）。发布后再次验证：

- `revision = 8a697d1e`，`public.yunxi_* = 0`，`public.surf_* = 16`，服务 active；
- 启动日志有 `legacy yunxi_* 存储已退役` 与 `legacy 用量表已退役`，重启不会重建。
- 2026-11-04 03:06 工坊用自部署通道发布 `89b0ef7a`（同代码 + README 单行）；
  再次确认 `yunxi_* = 0`、`surf_* = 16`、服务 active。

如果将来**回滚到 `5de41dc7` 或更早**，那个版本启动时会在 `public` 重建以下 **14 张空表**
（只有结构、没有数据）；重跑 `scripts/retire-legacy-db.sh --yes` 即可再次清掉：

```text
yunxi_persons / yunxi_external_identities / yunxi_conversations /
yunxi_external_conversations / yunxi_conversation_members /
yunxi_message_mappings / yunxi_memories / yunxi_relations /
yunxi_dialogue_samples / yunxi_asset_versions / yunxi_asset_switches /
yunxi_task_entries / yunxi_verifier_verdicts / yunxi_metrics_daily
```

它们只有表结构、没有数据。当前 `89b0ef7a`（与 `8a697d1e` 同一代码）已包含门禁，正常重启不会建表。

## 恢复

备份是**整库** custom dump，不要直接往生产库上 restore。需要找回某张表时：

```bash
# 在服务器上恢复到临时库（示例；库名/角色按现场）
sudo createdb -h 127.0.0.1 -U <role> kovi_legacy_restore
sudo pg_restore -h 127.0.0.1 -U <role> -d kovi_legacy_restore \
  /var/backups/kovi-bot-full-20261104-022120.dump
# 只取需要的表：
psql -h 127.0.0.1 -U <role> -d kovi_legacy_restore \
  -c '\copy (select * from yunxi_memories) to stdout csv header'
```

恢复后不要把整库倒回生产：`surf_*` 里已有删除之后的新数据，整库回滚会丢新数据。
只按表/按行导出，再人工合并。

## 相关

- 设计：[`self-improvement-sandbox.md`](self-improvement-sandbox.md)
- 脚本：[`scripts/retire-legacy-db.sh`](../scripts/retire-legacy-db.sh)
- 旧 `kovi_bot_*` 记忆库的下线是另一件事，见
  [`legacy-memory-retirement-runbook.md`](legacy-memory-retirement-runbook.md)（2026-09 已执行）。
