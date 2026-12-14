# 自我调度：她自己的一份安排（`plans`）

> **状态：** 现状 · 2026-12-14 · 一张表 + 一个 60s tick；`task` / 提醒 / 工坊通知 / routine 均已上线（`347a864a`），概览页可看「她今天在做什么」（`5d79b4b8`），自查窗口已接上（见 §3.1）

**这份文档回答什么：** 她怎么给自己排事、到点怎么被叫醒、怎么算做完、出问题
看哪里。契约以 `plugins/surf/src/plan.rs`、`plugins/surf/src/pg/plan.rs` 与
`plugins/surf/src/tools.rs` 的 `plans_tool` 为准。

## 0. 一句话

每条安排都写明什么时候做、做什么、怎么算完成。后台每 60 秒检查一次。
普通任务需要执行回执和命令验证。自查排的探索与游戏只认当次指定工具的实际成果。

## 1. 与已有机制的分工

| 机制 | 管什么 | 存储 |
|---|---|---|
| `scheduled_tasks`（早安 / 续火花） | 每天固定的两个后台动作，时刻与名单可改（执行仍由各自计划器，覆盖存在 `kind=routine` 行里） | `surf_plans` |
| `qq_set_reminder` | 到点发一句话（提醒，不花模型；已并进 `plans`，`kind=reminder`） | `surf_plans` |
| 工坊后台任务 | 长任务跑完 → 落一条 `kind=watch` 的 plan，由 tick 叫醒她（`runtime/workshop-watch/*.json` 仍然登记待办的 job） | `surf_plans` |
| **`plans`** | **她自己排的「到点做一件事」，带可执行判据** | **`surf_plans`** |
| 自查窗口 | 每天 10:30 / 15:30 / 20:30 安静叫醒她一次，让她自己决定要不要排新事（`kind=checkin`，不要求回执） | `surf_plans` |

主动开口（`purpose` / `pacing`）**不在这张表里**：它回答的是「现在要不要说话」，
不是「哪件事什么时候做完」。两者共用同一条唤醒通道（`DriveTurn`）。

## 2. 数据与状态

`surf_plans` 一行：

| 字段 | 含义 |
|---|---|
| `id` / `key` | `plan-<uuid>`；在哪个会话做、向谁交代（`task` 固定主人私聊） |
| `source` | `self`（她自己排的）/ `owner` / `system` |
| `kind` | `task`（到点叫醒她去做，必须带 `verify`）/ `reminder`（到点直接发 `goal`，不叫醒模型）/ `watch`（宿主投递的通知，叫醒她但不要求判据）/ `routine`（早安/续火花的时刻覆盖，执行仍由各自计划器）/ `checkin`（每日自查窗口，看过就算完） |
| `title` / `goal` | 一句话标题；到点时给她的完整指令 |
| `done_when` | 自然语言判据（给她看的，不是机器判据） |
| `verify` | 普通任务保存命令，退出码 0 算通过。自主活动传工具名，宿主将名称保存在 `payload.activityTool`，命令列留空 |
| `due_at` / `repeat_kind` / `repeat_hhmm` | 什么时候；`none` / `daily`（每天同一时刻） |
| `status` | 见下 |
| `attempts` / `last_error` / `last_result` | 跑过几次、上次卡在哪 / 上次结果 |

```text
planned --到点--> running --普通任务提交回执--> verifying --通过--> done
                      |--自主活动取得指定工具回执并收尾--> done
   ^                  |--plans fail--> failed
   |                  `--回合结束没有回执--> planned（attempts+1，10 分钟后重试）
   `-- attempts >= 3 --> blocked
```

- **提醒**（`kind=reminder`）：没有验证、没有回合；tick 到点把 `goal` 原样发到
  `key`，成功记 `done`（`daily` 的滚到下一次）。空内容 / 目标不在白名单 /
  端口永久拒绝 ⇒ `cancelled`（`last_error` 记原因）；限频等暂时性失败留 `planned`
  下一拍再试；目标会话没载入也先挂着，不新建空白状态。提醒**不受**每日预算与
  安静时段限制——那是她（或主人）明确指定的时刻。
- **工坊通知**（`kind=watch`，`source=system`）：工坊任务结束时不直接叫醒她，
  而是落一条 watch plan，由 tick 统一唤醒（≤60 s）。首轮对话允许她调用工具时
  一样；**没有回执就按「已通知」收尾**，不像 `task` 那样重试——通知送到就够了。
  该拍没叫醒（会话正忙）仍然只推迟、不算失败。
- **routine**（`kind=routine`，两行固定 id `routine-morning_greeting` /
  `routine-douyin_spark`）：`payload` 存原来 `surf_task_overrides` 的那几个字段
  （每日时刻 / 一次性 / 名单 / 跳过 / 暂停）。启动时由这两行还原内存里的
  `ScheduleBook`，`scheduled_tasks` 改完覆盖后投影回这两行——`surf_task_overrides`
  已经不再读写。tick 和计划器照旧，routine 行不会被当成 task 唤醒。
- **自查**（`kind=checkin`，三行固定 id `checkin-1030` / `checkin-1530` /
  `checkin-2030`，`source=system`）：宿主在会话启动/后台保存时补齐，已有的行
  保留原状态。到点走和其它任务同一条唤醒通道，但**没有 `verify`、也不要求回执**：
  回合结束一律 `settle_checkin` 记 `lastResult=自查结束`，`daily` 的滚到下一次。
  她不会在 `plans list` 里看到这三条（列表与常驻提示都过滤掉），也不能用
  `plans` 改它们。
- `paused` / `cancelled` 是人工闸门；`blocked` 需要她（或主人）处理。
- `daily` 的条目在**验证通过**之后才滚到第二天的同一时刻，`attempts` 归零；
  验证没过就还在当天重试（先滚走会丢掉这一天的重做机会）。

## 3. 普通任务的一次执行

1. 她在主人私聊里 `plans add`：`title` + `goal` + `dueAt`（或 `dueInMinutes`）+
   `verify`。**没有 `verify` 的 `task` 会被拒绝**——没法用命令验证的事，用
   `qq_set_reminder` 提醒自己（它写的是同一张表的 `kind=reminder` 行）。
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

## 3.1 自查与自主活动

每天本地时间 10:30、15:30、20:30，芸汐可以查看已有安排，再决定要不要做一件小事。
可以空过。自查只给 `plans list` 和 `plans add`，不会给主人发汇报。自主活动只排一次，
禁止设置提醒、重复执行和验证命令。历史安排保留原记录，宿主用自查类型和
`payload.autonomous` 区分权限，不能只看 `source=self`。

- 只读探索可选 `web_search` 或 `web_fetch`。游戏可选钓鱼、种植、采矿、合成、放置。
  候选名单来自 `plan::ACTIVITY_TOOLS`，仍受原工具开关和权限约束。
- 到点只能查看游戏状态、使用选定工具和提交回执。取得实际成果后只允许收尾。
  空结果、失败、排队以及上次运行留下的回执都不能证明完成。
- 主人可在概览中查看进度。成功的活动在原会话生成简短经历，不保存搜索词或网页原文。
  自查属于系统日程，模型调用仍受花费预算约束。

## 4. 权限与额度

- **自主活动**仅可进行上述探索或游戏。不能调用电脑、工坊、部署、代发、拨号或公开发布。
  支持执行命令的普通任务保留原有验证流程。
- **每日预算**：`[plans] max_self_runs_per_day`（默认 20）。按「今天开始跑过的
  计划」计，重试同一件事不重复计数。
- **安静时段**：`[plans] quiet_start` / `quiet_end`（默认 `01:00`–`07:00`）。
  这段时间不启动她自己排的新回合；主人安排的事不受影响。
- **连续失败**：`MAX_ATTEMPTS = 3` 后 `blocked`，不再自动重试。
- **同时挂着**：`MAX_ACTIVE = 50`，挡住模型一次生成几十条。
- **每天新排**：`MAX_SELF_PLANS_PER_DAY = 2`，自查/对话里 `plans add` 都算
  （只数今天创建且还活着的任务；取消/完成的让出名额）。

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
- `surf_reminders` 与 `surf_task_overrides` 两张表已经没有读写（前者并入提醒、
  后者并入 routine 行）；表本身留着，等一次带批准的删除迁移，不要顺手 `DROP`。
- 原 `surf_task_overrides` 里的数据没有自动迁移：本机与生产上都是 0 行，所以
  这次直接换了存储；有数据的部署需要先手工搬进 routine 行。
