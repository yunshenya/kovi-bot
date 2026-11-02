> **状态：** 运维 · 2026-11-02 · surf 灰度开关与配置戳。不改线上 engine，不删 legacy

# surf 灰度（P8）

`engine = "legacy"` 仍是总开关，默认就是它。legacy 时 surf 的 60 秒循环在拿会话锁之前返回，也不经 OneBot 发消息。现有入站链路不进入 `surf_entry`。

把 `engine` 改成 `surf` **不会**自动全量切换。还要设 `[surf] stage`。`stage = "off"`（缺省）时，消息继续走 legacy。阶段不会自己升级。

## 配置

写在 `bot.conf.toml` 或运行时覆盖 `bot.conf.override.toml`。保存走管理后台时，如果文件在本进程读入之后被别人改过，保存会以 `CONFIG_STALE` 拒绝（409），不会整份盖回去。先重新加载磁盘上的配置，再改。

```toml
engine = "legacy"

[surf]
stage = "off"             # off | owner | group | full
pilot_group = 0           # 仅 stage = "group" 时的那一个群号
purpose_enabled = true    # 主动找主人。和 stage 无关，安静试运行建议 false
greetings_enabled = false # 早安。默认关
history_enabled = true    # 历史补读。安静试运行建议 false
slang_auto_apply = false  # 只写黑话释义，不把候选标成已确认
```

| stage | 谁走 surf | 其余会话 |
|---|---|---|
| `off` | 没有 | legacy |
| `owner` | 仅 `private:<主管理员 QQ>` | legacy |
| `group` | 主人私聊，加上 `pilot_group` 这一个群 | 其它会话 legacy。这个群还必须在访问名单里，否则 surf 拒掉且**不会**退回 legacy |
| `full` | 全部入站交给 surf，再由 allow-list 决定 | 不在名单里的会话被 surf 丢掉，不退回 legacy |

四个开关各自独立：`purpose_enabled`、`greetings_enabled`、`history_enabled`、`slang_auto_apply`。阶段只决定谁能进 surf，不代替这四个开关。

`stage = "group"` 之前先把该群写入访问名单（`surf_access_list`，或 kovi 已有的群白名单，surf 启动时会读）。顺序反了的话，这个群会安静：日志是 `[surf] group:<id> drop (unauth)`。

## 干跑迁移

默认不写库。不要加 `--apply`，除非明确要在非生产库落 `surf_*` 表。

```text
cargo run -p surf --bin surf-migrate-legacy -- --source-url "$DATABASE_URL" --dry-run
```

报告是 JSON，只有计数和有损字段。`--apply` 会跑 surf 的 sqlx migration 并 upsert。这一步不切换 `engine`。

## 只开主人私聊

同一份配置里一起改，避免只改 `engine`：

```toml
engine = "surf"

[surf]
stage = "owner"
purpose_enabled = false
history_enabled = false
greetings_enabled = false
slang_auto_apply = false
```

主人私聊走 surf。群和其它私聊仍走 legacy。目的机制、历史补读、早安都关着，避免后台先开口。

## 看发送失败

surf 发送失败写在 `surf_audit_events`（`stream = 'sends'`，`payload.status = 'failed'`）。连续 3 次通道失败会把该会话 `send_failure_streak` 加上去，并暂停唤醒 30 分钟（`wake_suspended_until`）。

```sql
SELECT at, payload->>'key' AS key, payload->>'detail' AS detail
FROM surf_audit_events
WHERE stream = 'sends' AND payload->>'status' = 'failed'
ORDER BY at DESC
LIMIT 20;

SELECT key, send_failure_streak, wake_suspended_until
FROM surf_conversations
WHERE send_failure_streak > 0;
```

进程日志里的 `surf:` 警告（落库失败、补历史失败、配置戳冲突）和上面的表一起看。`CONFIG_STALE` 表示配置文件比内存新，保存被拒，聊天不会因此被盖写。

## 退回 legacy

把 `engine` 改回 `"legacy"` 并重新加载配置（管理后台的重新加载，或重启进程）。`[surf]` 可以留着，legacy 不读它来发消息。不要删 `surf_*` 表，不要删 legacy，不要删 `yunxi-core`。删那些是以后单独的 P9，而且只能在 surf 稳定之后。
