# legacy 记忆库退役台账（2026-09-16 开）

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
- **9 份用户档案**同样没有 person 身份映射（例：`1494647550 白天不白给`，2026-08-20）。
- 选项：导出留档（注意这属于用户数据，别落进日志/仓库）／接受随表一起丢弃。**要用户拍板。**

## 2. 消费者清单（精确 file:line，2026-09-16 核对）

> 退役 = 把下面每一处改成读 Core、或明确不再需要。**没有捷径**：DROP 之前这些都必须落地，
> 否则线上直接报错。

### 2.1 写 legacy（不改就会继续长）

- `proactive_chat/mod.rs`：`587` `856` `916` `990`（`add_conversation_memory(_with_hints)`）、
  `974`/`1002`（`update_user_profile`）
- `topic_generator/mod.rs`：`1062`（`add_memory`）
- `agent_runtime.rs:383`（`add_conversation_memory`）
- `model/group.rs:1057`/`3049`（`update_group_profile`）、`1326`（`add_conversation_memory_with_hints`）
- `model/memory_repository.rs:24`（`add_conversation_memory_with_hints`，旧版聊天路径共用）

### 2.2 读 legacy（差的就是这些子系统）

- `proactive_chat/mod.rs`：`304` `420` `732`（`get_bot_personality`）、`417` `639` `947`
  （`get_user_profile`）、`423` `672`（`get_recent_memories_for_subject`）、
  `318` `609` `610` `613` `663` `934`（`get_proactive_state`）
- `topic_generator/mod.rs`：`213` `315`（人格）、`347` `590`（群档案）、`366` `599`（用户档案）、
  `243` `330` `339` `572`（最近记忆）
- `model/utils.rs:635` `4230` `4232`（旧版群聊 `control_model` / 私聊 `private_chat_inner`）
- `model/memory_repository.rs:28/36`（`contextual_memories` → `MemoryManager::get_contextual_memories`）

### 2.3 删 legacy（隐私命令的 legacy 一半）

- `model/private.rs:1078` `1130`（`#删除我的数据` → `MEMORY_MANAGER.delete_user_data`）
- `model/group.rs:1622` `1630`（`#删除本群数据` → `delete_group_data`）
- Core 侧有对应的 erasure（`data_erasure` / `yunxi` 的域删除）。**必须核对**：legacy 那一半删掉
  之后，`#删除我的数据` 覆盖的数据面是否仍完整；`docs/privacy.md` 要同步改。

### 2.4 启动与自维护

- `lib.rs:481`（`MEMORY_MANAGER.initialize_database()`，会 `CREATE TABLE IF NOT EXISTS`）
- `lib.rs:1021` 附近（健康检查 `HealthChecker`）、`1045`（`backfill_embeddings` 每 5 分钟）、
  `1067`（`compact_memories`）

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
- `memory/embedding.rs` 目前只有 `memory/mod.rs` 内部在用（`search_memories` 已无生产调用者）。

## 3. 开工前必须先定的三个口径（问用户，别自己拍）

1. **§1.4 那 64 项无归属数据**：导出留档还是接受丢弃？
2. **`proactive_chat` + `topic_generator` 的迁移目标**：它们的档案/人格/最近记忆/主动状态
   改成读 Core 的等价物（`person`/`conversation` 作用域的 `MemoryKind::Profile`/`Conversation`、
   以及 `yunxi_*` 领域表），还是改造它们不再依赖这些数据？**这是功能迁移，影响主动消息的质量。**
3. **语义检索（embedding）能力的去留**：Core 的召回**目前只有词面排序**。legacy 退役后，
   要么接受"语义召回消失"，要么先把 embedding 检索移进 Core 的 `recall`（那是一处**新增
   能力**，不是清理）。这条必须让用户明确选择。

## 4. 建议的执行顺序（每步独立 commit、可单独回滚）

| 步 | 内容 | 风险 |
|---|---|---|
| A | 删后台页的四个 legacy 项（2.5）；复查 2.6 的锁是否还需要 | 低，纯减法 |
| B | 按口径 2 迁移 `proactive_chat` / `topic_generator`（一条路径一条路径改，每改完一处跑一次测试） | 中，功能迁移 |
| C | 隐私删除只留 Core 一半（2.3），并核对 `docs/privacy.md` 的数据面表述 | 中，涉及删除语义 |
| D | 停掉 `lib.rs` 的三条自维护任务与启动初始化（2.4） | 低 |
| E | 删 `MemoryManager` 本体与 `memory/` 里只服务它的部分（`MemoryEntry`/`MemoryType`/profile 结构/`embedding.rs`/`MemoryRepository`），并按编译器清理死代码 | 中，收尾 |
| F | `pg_dump` 备份 → `ALTER TABLE … RENAME TO *_archived_YYYYMMDD` → 观察几天 → `DROP` | **不可逆，每步单独问用户** |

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
# 子命令：backfill | validate --batch-id UUID | rollback --batch-id UUID [--dry-run] | profiles [--dry-run]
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
