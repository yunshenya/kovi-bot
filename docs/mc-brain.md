> **状态：** 现状 · 2026-11-13 · 单脑 Minecraft 决策：sidecar 按状态变化递情境卡，由主人私聊那颗脑子决定一个游戏动作

# 单脑 Minecraft 决策（tick）

Minecraft 里的每一步"她自己想做什么"，都走 **kovi-bot 的 owner 私聊会话**
——和 QQ 聊天、游戏聊天同一份会话、同一份人格与记忆。sidecar 不再调模型。

```
mc-agent（Node + mineflayer）
  状态 diff / 事件
    → 拼情境卡（deploy/mc-agent/tick.js）
    → POST /api/mc/tick  {card}                       （Bearer + x-mc-token）
    → surf_entry::inject_tick                          plugins/model/src/surf_entry.rs
    → surf agent tick 回合（同一个 owner 会话、同一个 prompt 人格）
    → 她调一个 mc_bot_* 动作 → surf::tools → mc provider → sidecar /action
  ← {ok, delivered, reason}                            sidecar 按结果排下一次
```

## 1. 分工

| 角色 | 负责 | 不负责 |
|---|---|---|
| 那颗脑子（owner 私聊会话） | 决定"做什么"：22 个 `mc_bot_*` 动作（见 §4） | 执行、保命 |
| 执行器（`agent.js`） | 把动作做出来；推进已下达的目标；记 journal | 选目标 |
| 反射（`agent.js` 的 `reflex`） | 低血逃、3 格反击、饥饿自动吃 | 决策 |

规则不再自己挑目标、自己开口：原来的 `pickInstinct`（先攒木头→探索）、
`stepExplore`、`sayIfPlayers`、`greetNearby` 已删除。留在 `agent.js` 里的
规则只剩反射与"执行已下达的目标"。

## 2. 触发（状态 diff，不是固定定时）

| 触发 | 判据 | 最小间隔 |
|---|---|---|
| `blood-loss` | 相对上次 tick 的时刻，血量掉 ≥ 3 | 有（`TICK_MIN_GAP_SECS`，默认 90 秒） |
| `hostile` | 敌对进入 12 格，或换了一种 | 有 |
| `goal-progress` | `goal.done` 变了 | 有 |
| `dawn` / `dusk` | 白天 ↔ 夜里 | 有 |
| `online.names` | 在线名单（tab 列表，含她自己）变了 → 有人上下线 | 有 |
| `players` | **视野内**的玩家（带距离）变了 | 有 |
| `death` / `goal_done` / `goal_failed` | 事件 | 无（立即） |
| `idle` | 距上次打扰 ≥ `TICK_IDLE_SECS`（默认 300 秒） | — |

连续三次 tick 都没新信息时，空闲窗口允许落在 180–300 秒之间（`QUIET_TICKS`）。

## 3. 门禁与预算

- **主人活跃保护**：最近 3 分钟有 QQ 消息，或还有未读，就不注入——
  返回 `delivered=false, reason=owner-active | unread-pending`，不重试、不占预算。
  这一条放在 bot 侧（`surf_entry::owner_waiting` 直接读 `surf_conversations`），
  不让 Node 侧碰数据库凭据。
- **会话在忙**：`delivered=false, reason=busy`，sidecar 15 秒后重试（最多两次），
  重试不占预算。`delivered` 在模型开口**之前**就确定（抢到会话即 true），
  所以 HTTP 不会等一次挖矿的几十秒。
- **预算**：`TICK_MAX_PER_HOUR=20` 硬上限，用完就完全不再注入，只留反射。
- **聊天**：游戏聊天走 `/api/mc/event`，不进 tick 队列，所以"被叫"不会重复触发。

## 4. 她能做的动作

| 类 | 动作 |
|---|---|
| 移动 | `goto` `follow` `tunnel`（开挖掘寻路，能刨开挡路方块）`pillar`（垫脚上升）`bridge`（往前铺路）`stop` |
| 采集 | `mine`（按方块 id 采）`dig`（精确挖坐标上那一块，不区分是谁放的） |
| 建造 | `place`（绝对坐标 + 自动依附）`goal{kind:build}`（空心小屋，w×d×h，正面留门洞） |
| 造物 | `craft`（需要材料；3×3 要工作台）`smelt`（熔炉 + 燃料，一次 ≤8 块） |
| 容器 | `container`（list / take / put）`give`（走到玩家身边丢给他） |
| 生存 | `sleep` `wake` `fish` `plant` `mount` `dismount` `attack`（生物与玩家都可） |
| 目标 | `goal`：`gather` / `build` / `tunnel` / `farm`，由执行器逐格推进 |
| 说话 | `chat`（游戏内） |
| 报平安 | `screenshot`（**第一人称画面**：从她眼睛看出去的地形/方块/天空/HUD；`mode=map` 换成俯视地形图；拍完直接发到当前 QQ 会话；tick 回合没有它） |

`screenshot` 是**她自己看到的世界**：mineflayer 没有渲染器，所以画面由我们自己算——
把身边 49×25×49 的方块读成体素表，再从她眼睛（脚 + 1.62，按 yaw/pitch）做体素光线
投射，得到一张 480×270 的第一人称图：透视、遮挡、天空、距离雾、昼夜明暗、HUD
（准星/血量/饱食/快捷栏/左上小地图）都是真的；方块用近似色（没有材质贴图）。
`mode=map` 换成俯视地形图（脚下每格方块、墙与家具、附近生物、她的朝向）。
它只出现在 QQ 回合——tick 回合不给发图能力。

代价与边界：`attack` 打玩家会真的掉血；`dig` 能挖别人的建筑——但服务器侧的
GriefPrevention 领地保护会拒绝领地内的破坏，那不是她能绕过的。长动作各自的
预算写在 `surf::tools::mc_timeout`（熔炼 115 秒、挖通道 90 秒、钓鱼 70 秒）。

## 5. 回合口径（硬保证在代码里，不靠提示词）

`AgentOptions { tick_mode: true }`（`plugins/surf/src/agent.rs`）：

| 约束 | 落点 |
|---|---|
| 只给 `mc_bot_*` 动作工具（无 `mc_bot_status`、无 `qq_*`） | `tools::tick_tool_specs()` |
| 就算硬调名单外工具也在分发层拒绝 | `tools::dispatch` 的 `TurnMode::Tick` 分支 |
| 编出来的工具名（如 `mc_bot_gather`）不会被当成"功能没开" | `tools::unknown_tool_message`：明说"没有这个工具"，列出这一轮能用的名字，`gather/build/tunnel/farm` 会被点明是 `mc_bot_goal` 的 `kind` |
| 最多执行一个动作，之后不再要 completion | `agent::prep_turn` 的 `tick_mode && steps >= 1` |
| 一次给多个工具调用只留第一个 | `agent::absorb_completion` |
| 输出 ≤ 200 token（temperature 仍是网关固定的 0.7） | `CompletionRequest::max_output_tokens` + `turn_guard::TICK_MAX_OUTPUT_TOKENS` |
| 正文是思考，不进 QQ、不 ack 未读 | `absorb_completion` 的空 tool_calls 分支 |
| 不计入 QQ 的 no-action 计数 | `finish_drive` |
| 跳过引用解析、图片预载、"太旧了"软放弃、"本轮没有新消息"引导语 | `begin_run_with_budget` |

`submit_memory` 不在 tick 的工具集里；深记忆蒸馏只吃 QQ 的 `recentMessages`
（`Session::distill_due`），tick 不写那里，所以 tick 回合不会触发蒸馏。

## 6. 情境卡

平静 5 行，危险/失败时全量（出处：`tick.js` 的 `renderCard`）：

```
【情境卡】第{day}天 {hh:mm}（{时段}）｜血 {hp}/20 饿 {food}/20｜({x},{y},{z})
背包：{前 4 类物品}｜附近：{玩家(格)}；敌对 {n}，最近 {mob} {d}格
目标：{采集块 done/count}（失败 {f} 次）
最近：{事件}（触发：{中文原因}）
最近动作：{动作带结果}｜可用动作：say/idle/goto/follow/gather/stop/set_goal
```

危险/失败时追加：`处境`（只有真的危险才写）、`失败`（同目标累计次数）、`背包明细`。
沉默配额用尽时追加一行"这轮先别开口"（危险时不受限）。

设计约束：只写她看得到的东西（都是 `/state` 里真实存在的字段）；"触发"折进第 4 行，
不额外占一行；"可用动作"由系统给，不写进常驻提示。

## 7. 人味约束与落点

| 约束 | 落点 |
|---|---|
| 决策文字不进游戏聊天；说与不说只由 `mc_bot_chat` 决定 | tick 回合不发 QQ 文本（§4） |
| 沉默配额：每 10 次 tick 最多开口 2 次 | `tick.js` 的 `quota()`，用尽时写进卡 |
| 允许不回应 | 提示词"什么都不想做就直接结束回合" |
| 延迟抖动：说话前 1–3 秒、动作前 0.3–1.2 秒 | `agent.js` 的 `jitter`（`stop` 不延迟） |
| 失败必须进卡 | `goalTick`/`/action` 失败 → `note(动作名, false, {error})` → journal → 下一张卡 |
| 连续没新信息可以更闲 | `tick.js` 的 `quietStreak` / `idleSecs` |

## 8. 成本与上下文

- 每次 tick 输入约 3–6k token，2–4 秒；6 次/小时约 20–35k token/小时。
- **上下文不随 tick 线性增长**：tick 的卡是 `begin_run` 的"运行时 system"消息，
  只活在本次请求里，**不进会话历史**；历史仍由 `chat_turns::build` 从
  `recentMessages` 渲染（最近 12 轮、30 分钟窗、单行 200 字）。
  surf 的预算闸（`surf_agent::fit_request`）在超过 700k token 时按 user 边界丢最早的
  回合——所以既不需要 tick 专用折叠，也不会被 tick 撑爆。

## 9. 验收

| 项 | 怎么验 |
|---|---|
| 连续 3 次 tick：`delivered=true`，游戏里出现动作/发言 | `~/.mc-agent/ticks.jsonl` + `actions.jsonl` |
| QQ 私聊照常；tick 期间发 QQ 最终有回复 | 正常聊天；tick 回合 `chain=true`，结束后接着处理积压唤醒 |
| 问"刚才在游戏里干嘛"能答上来 | 同一份会话；`mc_bot_status` 的 `/state` 里有 `activity`、`goal`、`recentActions` |
| 30 分钟无死循环、无 `qq_send_message` / `qq_wait_for_messages` / `mc_bot_status` | 工具集 + 分发层双保险；bot 日志里 tick 回合的 `tool-calls` 审计 |
| 20 次/小时后停止注入 | `TICK_BUDGET_EXHAUSTED` 日志 |
| 上下文不随时间线性膨胀 | 看 token 使用曲线（每轮 prompt token 只随 QQ 历史变化） |

## 10. 排查

- `TICK_DISABLED`：`BRAIN_ENABLED` / `TICK_URL` / `TICK_TOKEN` 缺一不可。
- `TICK_SKIPPED owner-active`：主人在聊，属预期；`unread-pending` 是有未读没回。
- `TICK_POST_ERROR`：bot 侧 `/api/mc/tick` 不可达（端口、token、bot 未启动）。
- 回合没动作：看 bot 日志 `[surf] private:... loop steps=...`，以及 `turn-calls` 审计。
- 目标不推进：`/goal` 看 `stalled`；`goal.json` 在 `~/.mc-agent/`。

## 11. 相关

- sidecar 侧说明：[`deploy/mc-agent/README.md`](../deploy/mc-agent/README.md)
- 引擎与灰度：[`surf-rollout.md`](surf-rollout.md)
