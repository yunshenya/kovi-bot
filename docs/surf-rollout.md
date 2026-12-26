> **状态：** 历史归档 · 2026-12-27 · 本文仅适用于已移除的 Surf。当前桥接忽略 stage，停发请见[项目首页](../README.md)。

# surf 灰度与运行开关（P8）

`engine` 只接受 `"surf"`（缺省）。legacy 社交引擎已于 2026-11-03 整体删除，旧的
`engine = "legacy"` 现在会在加载配置时直接解析失败，不会静默退回一条不存在的链路。

`engine = "surf"` 之外还要看 `[surf] stage`：**`stage = "off"` 时没有任何会话被接手**，
入站只记录不回复。阶段不会自己升级。

## 配置

写在 `bot.conf.toml` 或运行时覆盖 `bot.conf.override.toml`。保存走管理后台时，如果文件在本进程读入之后被别人改过，保存会以 `CONFIG_STALE` 拒绝（409），不会整份盖回去。先重新加载磁盘上的配置，再改。

```toml
engine = "surf"

[surf]
stage = "full"             # off | owner | group | full
pilot_group = 0            # 仅 stage = "group" 时的那一个群
purpose_enabled = true     # 主动找主人
greetings_enabled = false  # 早安，默认关
history_enabled = true     # 历史补读
slang_auto_apply = false   # 只写黑话释义，不把候选标成已确认
ignore_spam_commands = true # 群友的 #短指令 不唤醒/不回复（默认开）

# 按 QQ 号的称呼：只对私聊当前对方注入，不把别人的称呼带进别的会话。
# [surf.aliases]
# "10001" = "小明"
```

| stage | 谁走 surf | 其余会话 |
|---|---|---|
| `off` | 没有 | 无人接手：消息只记录，不回复 |
| `owner` | 仅 `private:<主管理员 QQ>` | 不回复 |
| `group` | 主人私聊，加上 `pilot_group` 这一个群 | 不回复。pilot 群若在黑名单里，surf 同样拒掉 |
| `full` | 全部入站交给 surf，再由黑名单排除 | 被拉黑的会话被 surf 丢掉 |

访问名单是**黑名单**（`surf_block_list`，后台「访问」页维护）：空名单 = 所有人都能说话，只有拉黑的群/私聊被挡。`stage = "group"` 时，pilot 群如果同时在黑名单里，照样会安静：日志是 `[surf] group:<id> drop (blocked)`。

## 四个独立开关

`purpose_enabled`、`greetings_enabled`、`history_enabled`、`slang_auto_apply` 各自独立；
阶段只决定谁能进 surf，不代替这四个开关。`ignore_spam_commands` 只影响群友发的
`#sl` 这类纯 `#` 短指令（主人、@、引用放行）。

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

## 主动私聊的静默退避

主动找主人有三个来源：08:00 早安（`greetings_enabled`）、10:30 / 15:30 / 20:30 的自查（只排事，不再向主人汇报）、purpose 引擎。三套共用主人私聊会话里的 `outreachUnanswered` 计数：

- 每真的发出一条主动私聊 `+1`；主人发来任何消息清零（历史补读不算，`append_picked` 不碰 `lastIncomingAt`）。
- `1` 条没回：purpose 下一次间隔 ×2；`2` 条：×4；`>= 3` 条：purpose 与早安全部停下，每 6 小时重扫一次（不叫醒模型），直到主人开口。
- 主人自己设的提醒（`surf_reminders`）、群里 @ 她、私聊找她都不受影响。

常量在 `plugins/surf/src/outreach.rs`（`MAX_UNANSWERED` / `DORMANT_RETRY_MS`）。查当前状态：

```sql
SELECT key, runtime->>'outreachUnanswered' AS unanswered,
       runtime->>'lastOutreachAt' AS last_sent
FROM surf_conversations
WHERE key = 'private:<主人QQ>';
```
