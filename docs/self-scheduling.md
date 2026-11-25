# 自我调度：她自己的一份安排（`plans`）

> **状态：** 现状 · 2026-11-25 · 一张表 + 一个 60s tick；生产尚未发布

**这份文档回答什么：** 她怎么给自己排事、到点怎么被叫醒、怎么算做完、出问题
看哪里。契约以 `plugins/surf/src/plan.rs`、`plugins/surf/src/pg/plan.rs` 与
`plugins/surf/src/tools.rs` 的 `plans_tool` 为准。

## 0. 一句话

她有一张自己的表，每条 = **什么时候做什么 + 怎么算做完**。60 秒的
`background_once` 到点叫醒她（主人私聊），回合结束**必须回执**；她说做完了还要
跑 `verify`，退出码 0 才算完。

## 1. 与已有机制的分工

| 机制 | 管什么 | 存储 |
|---|---|---|
| `scheduled_tasks`（早安 / 续火花） | 每天固定的两个后台动作，时刻与名单可改 | `surf_task_overrides` |
| `qq_set_reminder` | 到点发一句话（提醒，不花模型） | `surf_reminders` |
| 工坊后台任务 | 长任务跑完叫醒她 | `runtime/workshop-watch/*.json` |
| **`plans`** | **她自己排的「到点做一件事」，带可执行判据** | **`surf_plans`** |

主动开口（`purpose` / `pacing`）**不在这张表里**：它回答的是「现在要不要说话」，
不是「哪件事什么时候做完」。两者共用同一条唤醒通道（`DriveTurn`）。

## 2. 数据与状态

`surf_plans` 一行：

| 字段 | 含义 |
|---|---|
| `id` / `key` | `plan-<uuid>`；在哪个会话做、向谁交代（`task` 固定主人私聊） |
| `source` | `self`（她自己排的）/ `owner` / `system` |
| `kind` | 目前只有 `task`；`watch` / `routine` 留给后续迁移 |
| `title` / `goal` | 一句话标题；到点时给她的完整指令 |
| `done_when` | 自然语言判据（给她看的，不是机器判据） |
| `verify` | **可执行判据**：一条命令，退出码 0 才算通过 |
| `due_at` / `repeat_kind` / `repeat_hhmm` | 什么时候；`none` / `daily`（每天同一时刻） |
| `status` | 见下 |
| `attempts` / `last_error` / `last_result` | 跑过几次、上次卡在哪 / 上次结果 |

```text
planned --到点--> running --plans done--> done
   ^                  |--plans fail--> failed
   |                  `--回合结束没有回执--> planned（attempts+1，10 分钟后重试）
   `-- attempts >= 3 --> blocked
```

- `paused` / `cancelled` 是人工闸门；`blocked` 需要她（或主人）处理。
- `daily` 的条目在**验证通过**之后才滚到第二天的同一时刻，`attempts` 归零；
  验证没过就还在当天重试（先滚走会丢掉这一天的重做机会）。

## 3. 一次闭环

1. 她在主人私聊里 `plans add`：`title` + `goal` + `dueAt`（或 `dueInMinutes`）+
   `verify`。**没有 `verify` 的 `task` 会被拒绝**——没法用命令验证的事，用
   `qq_set_reminder` 提醒自己。
2. `background_once` 每 60 秒扫一次：挑出最早到点的一条，先 `mark_running`
   （`attempts + 1`），把提示词连同会话令牌交给 `DriveTurn` 叫醒她。这一拍要是
   没真正开跑（会话正忙 / tick 关着），`attempts` 会还回去——没叫醒不算失败。
3. 她在回合里用工具做事（读代码、`workshop_agent`、`computer_run`、查资料…），
   结束时调 `plans done`（附一句结果）或 `plans fail`（附卡点）。
4. `finish_plan_turn` 落账：
   - 状态仍是 `running` ⇒ 按「没有回执」重试；
   - 说做完了 ⇒ 在 workshopd 上跑 `verify`（`open` 一次、`run` 一条命令，
     超时 300 s）。**通过才算做完**；不通过就带着输出重试，连续 3 次进 `blocked`。
5. `blocked` 的条数会出现在她主人私聊的常驻提示里（`plans list` 里 `status=blocked`），
   她下一次面对主人时会提一句。

## 4. 闸门（2026-11-25 与主人确认）

- **全权自主**：没有人工审批；她能自己新建安排，也能在安排里使用工坊、电脑、
  部署这些工具。边界只剩下面两道闸门 + 验证。
- **每日预算**：`[plans] max_self_runs_per_day`（默认 20）。按「今天开始跑过的
  计划」计，重试同一件事不重复计数。
- **安静时段**：`[plans] quiet_start` / `quiet_end`（默认 `01:00`–`07:00`）。
  这段时间不启动她自己排的新回合；主人安排的事不受影响。
- **连续失败**：`MAX_ATTEMPTS = 3` 后 `blocked`，不再自动重试。
- **同时挂着**：`MAX_ACTIVE = 50`，挡住模型一次生成几十条。

## 5. 排障

- 日志：`[plans]` 前缀（叫醒、回执、验证结果、验证跑不了）。
- 表：

  ```sql
  SELECT id, title, status, due_at, attempts, last_error
    FROM surf_plans ORDER BY updated_at DESC LIMIT 20;
  ```

- 「到点没叫醒她」依次查：`status` 是否 `planned`；`due_at` 是否到了；是否在
  安静时段 / 当天预算用光；`private:<owner>` 的会话是否已从 `surf_sessions` 载入
  （没有 `agentToken` 时那一拍会跳过，不新建空白状态）。
- 「她说做完了但验证一直不过」：`last_error` 里有验证输出尾部；确认命令在她的
  工作副本（`/home/ubuntu/kovi-bot/workshop/chat/self`）里真能跑。

## 6. 还没做

- 把 `qq_set_reminder`、工坊 watch、早安 / 续火花并进同一张表（当前并存，
  但已经在同一个 tick 里排队）。
- 后台面板上的「她今天在做什么」视图。
- 生产发布：代码已落地，尚未发布。
