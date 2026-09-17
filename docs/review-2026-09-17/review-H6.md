# H6 分片评审报告：宿主侧的后台调度与主动行为

- 基线：工作区 HEAD `664bcdbee5079620e448a8fc12840416782f6236`（工作区干净，评审期间未做任何改动）
- 覆盖（逐行读完）：`plugins/model/src/agent_runs.rs`、`agent_tasks.rs`、`agent_runtime.rs`、
  `reminders.rs`、`proactive_chat/{mod.rs,observation.rs,startup.rs}`、`topic_generator/mod.rs`
  （合计 10557 行），并按因果链外读 `chinese_time.rs`、`tracked_send.rs`、`interrupt.rs`、
  `tool_access.rs`、`yunxi/{mod,autonomous,memory_store,proactive_state_store,delivery_ledger}.rs`。
- 只读取证：为复现 C4 在 `/tmp/c4probe` 建了一个独立 scratch crate（用仓库 `Cargo.lock` 钉的
  chrono 0.4.45 / chrono-tz 0.10.4），**没有改动工作区任何文件**。

---

## 结论摘要

| # | 级别 | 结论 | 位置 |
|---|---|---|---|
| H6-1 | critical | C3 未修：终态 Agent Run 通知闸门失败 → 0ms 热循环 + 每轮一条持久记忆行，`max_consecutive_failures` 仍然只自增不比较 | `agent_runs.rs:690`、`:862-865`、`:1047-1068`、`:395` |
| H6-2 | medium | 持久世界事实写在"不可逆通知"之前：通知没送到/进程死在发送中途，库里已经留下一条"已经通知主人"的事实 | `agent_runs.rs:499-504` |
| H6-3 | medium（报告） | 跨群问答：租约 30s 短于发送路径，发送闸门被自己的旧租约顶过期 → 走超时的 fail-fast 分支，用户的未送达汇总**永远不重发** | `agent_tasks.rs:862`、`:958`、`:726-769` |

---

### [critical] 终态 Agent Run 的通知闸门持续失败时，调度器 0ms 热循环，每轮写一条持久世界事实，且终态路径永不放弃

- 位置：`plugins/model/src/agent_runs.rs:690`（写回 `next_wake_at`）、`:862-865`（`claim_due` 谓词）、
  `:1047-1068`（`next_scheduler_delay`）、`:395`（`max_consecutive_failures` 的唯一比较点）
- 判据：BUG
- 去重：`重报（仍存在，已验证）` —— 上一轮 C3（`docs/code-review-2026-09-16-full-tree.md:145-168`，
  证据链指向 `agent_runs.rs:689` / `:856-865` / `:1047-1068`）。**本轮的结论：四个环节一个都没修，
  行号只位移了 1 行。**
- 证据链：
  1. `agent_runs.rs:690`：
     `let next_wake_at = std::cmp::min(now + ChronoDuration::seconds(30), run.expires_at);`
     —— 与上一轮 `:689` 是同一行代码（仅因上方注释增删位移）。把 deadline 当**上限**：一旦
     `expires_at <= now`，写回的 `next_wake_at` 落在**过去**。
  2. `agent_runs.rs:860-865` `claim_due` 谓词原样保留：
     `WHERE status='active' AND ( COALESCE(next_wake_at, expires_at) <= $1 OR expires_at <= $1 OR execution_count >= max_executions )`
     —— 过期行**永远**可被立即重新认领。而且 `:881-887` 把它判成 `ClaimReason::Expired`，
     `:888-892` 这条分支**不增** `execution_count`，所以 `OR execution_count >= max_executions`
     这条出口对"过期后闸门一直失败"的 Run 不成立。
  3. `agent_runs.rs:1047-1068` `next_scheduler_delay` 原样保留：取
     `LEAST(COALESCE(next_wake_at, expires_at), expires_at)` → 过去时刻 →
     `:1066 num_milliseconds().max(0)` → **0ms** → `:1067 min(0, recovery)` = 0 →
     `start_scheduler:251-254` 的 `select!` 立刻返回 → 回到 `dispatch_due`。**无 sleep 的忙循环。**
  4. `max_consecutive_failures` 仍然只在**执行期**比较：`agent_runs.rs:395`
     （`failures >= run_config.max_consecutive_failures() as i32`）。全仓 grep 确认
     `max_consecutive_failures` / `consecutive_failure_count` 只出现在
     `agent_runs.rs` 与 `config/agent_runs.rs`（配置定义+校验+访问器），**没有任何第二处比较**。
     终态闸门这条路径（`:689-696`）只 `consecutive_failure_count + 1`，从不与上限比较，
     没有"放弃发送"的终态。
  5. `agent_runs.rs:499-504`：`begin_notification` 的**第一步**就是
     `observe_world_fact(MemoryScope::Global, &content, 60, false, None)`，而它在闸门
     （`:508-544` 的 `timeout(NOTIFICATION_SEND_TIMEOUT, send_tracked_message_with_revalidation(..))`）
     **之前**。`yunxi/mod.rs:490-545` 的 `observe_world_fact` 会 `store.remember(&draft)`
     —— 一次真实写库（`yunxi/memory_store.rs:864-892`：`pool.begin()` +
     `owner_lock::lock_memory_maintenance`（**每事务一把维护锁的排他模式**）+ INSERT + COMMIT）。
     所以热循环里每轮都留下一条 durable 记忆行，还会反复抢占记忆维护锁。
  6. 触发条件（现实可达，无需构造）：`send_tracked_message_with_revalidation` 返回
     `Err(TrackedSendError::ConversationBusy)`——`model/tracked_send.rs:397`，条件是这个私聊会话
     当前有活跃回复（主人正在私聊）。此时 `begin_notification:551-584` 落入
     `(result, None)` 分支 → `reschedule_notification_gate_failure` → 第 1 条把
     `next_wake_at` 写回过去。另一条触发路径是租约在闸门前过期（同分支）。
  7. 唯一"能自己停下来"的出口是 `process_claim` 在 `claim_due` 之前被判 `ClaimReason::Expired`
     ——它**直达** `begin_notification`（`:286-296`），根本不经过 `:395` 的比较。
- 触发条件：主管理员创建过任意一条 `url_watch` Run（工具 `agent.run.create`），Run 已过
  `expires_at`（或到期瞬间），且通知投递时该私聊会话正忙 → 进入永久 0ms 循环。
- 后果：每轮 ≈ 4 次 DB 往返（claim 事务 + observe_world_fact 事务 + 闸门/重排事务 + 事件）+ 一条
  **durable** `yunxi_memories` 行；在进程级连接池上把库位抢干（记忆维护锁还会拖住其他记忆写入与
  擦除），并让 `yunxi_memories` 无界增长。它同时污染召回面：每轮写一条内容完全相同、importance=60
  的"接口已经满足条件"事实，会挤掉真实记忆的召回名额。注意这与 C3 的原始触发（主人正在私聊）
  属于同一条因果链，主人结束聊天后循环才停——但期间写入的事实**不会回滚**。
- 建议修法：`next_wake_at = now + 30s`（绝不写过去）；在 `reschedule_notification_gate_failure`
  里比较 `failures >= max_consecutive_failures` 并转终态"通知未送达"（且不再重放）；
  把 `observe_world_fact` 移到闸门提交成功之后。
- 置信度：已复核（我读通了整条因果链；`chinese_time` 式的外部依赖除外，本条的每一步都在本仓内）

---

### [medium] 不可逆通知之前先落"已经知道结果"的持久世界事实：通知从未送达时，认知层已经记住了这件事

- 位置：`plugins/model/src/agent_runs.rs:499-504`（`observe_world_fact`）相对
  `:508-544`（不可逆发送闸门）的顺序
- 判据：BUG
- 去重：**不是** C3 的重复上报。C3 报的是"每轮一条持久事实"这个**放大效应**（量级问题）；
  本条报的是**先观察再判断、且观察对象是不可逆副作用**的顺序缺陷（语义问题）——
  即使 C3 的热循环被修掉（只重试一次、永不写过去），"通知没送到但世界已经记住了"这条错法依然成立，
  修法也不同（C3 修 `next_wake_at` + 重试上限；本条修 `observe_world_fact` 的位置）。
- 证据链：
  1. `agent_runs.rs:493` 的注释明确写着这条事实的用途：让 Core "remembers this monitored outcome"，
     并说"the QQ notification below is the immediate user-facing alert"——也就是说这个世界事实
     的语义是"主人要盯的那个结果**发生了**"。
  2. 但 `:499-504` 在闸门之前无条件执行（只把错误降级成 WARN）。
  3. 闸门 `/ 发送` 之后才是 `finish_notification`（`:740-813`）；失败路径走
     `:570-584` 的 `reschedule_notification_gate_failure` 或 `:558-569` 的
     `finish_notification(..., Some(error))` → `notification_status='unknown'`。
  4. 也就是说存在一条确定的执行序：**写事实成功 → 通知从未到达（`ConversationBusy` / 发送超时 /
     进程在 `notifying` 中退出）→ Run 终态为 `failed`+`unknown`**。库里的
     `yunxi_memories` 已经有一条"接口已经满足条件"的 Global 事实，而主人什么都没收到。
  5. 项目自己的口径（`docs/agent-runs.md:31-33`）：最终通知是 at-most-once，宁可少发一次。
     本条的错法正是"少发一次"的**镜像**：少发一次之后，认知层不再"少记一次"，反而多记了一次。
- 触发条件：Run 命中条件/到期后，通知发送闸门失败或被 5s 超时掐断；随后主人问"那个接口怎么样了"，
  或者她自己在主动聊天里引用这条事实。
- 后果：她会把一件**没有被送达**的监测结果当成既定事实讲出来（用户可见的、与事实相反的说法），
  而且这个错法不会随时间自愈（事实是 durable 的、importance=60）。影响范围是单条 Run，
  但每条失败的 Run 都会留下这样一条。
- 建议修法：把 `observe_world_fact` 移到 `finish_notification` 成功提交（`notification_status='sent'`）
  之后；闸门失败/结果不确定的分支不写事实，或在 Run 转终态"通知未送达"时按 id 补偿删除。
- 置信度：已复核（两个分支的行号与终态我都读通了；唯一没做的是线上实证一次发送超时）

---

### [medium] 跨群问答：发送闸门的租约（30s）短于发送路径本身，慢一点就自己把自己的租约顶过期，未送达的汇总永久消失

- 位置：`plugins/model/src/agent_tasks.rs:958`（`mark_report_sending` 把租约压到 30s）、
  `:726-745`（`timeout(8s, ...)` 包住整条发送）、`:766-768`（超时分支 → `fail_task`，明确不重发）、
  `:862`（`claim_due` 只看 `lease_until <= now`）
- 判据：BUG
- 证据链：
  1. `agent_tasks.rs:692-699`：`build_report` 期间有 `maintain_lease` 心跳，租约被持续续期；
     `:699` 心跳在 `build_report` 结束后被 `abort`。
  2. `:958`：进入发送闸门时把 `lease_until` 重设为 `NOW() + INTERVAL '30 seconds'`，
     且**此后没有任何心跳**（`:692` 的心跳已经 abort，`:726` 的 timeout 只包 8 秒发送本身）。
  3. `:726-745` 的 `send_tracked_message_with_revalidation_guard`：它内部要跑
     准备、`begin_outgoing_commit`、群/私聊授权、`MessageTransport::send`，并持有
     `authorize_main_admin_commit` 的 guard 到提交后（`agent_tasks.rs:741`）。
  4. `model/tracked_send.rs:110-121` 的 `Drop for PreparedTrackedSend` 会在 drop 时
     `runtime.spawn(...)` 两个 async 清理任务。`:346-357` 的 `timeout(DELIVERY_SEND_TIMEOUT…)`
     一旦触发，被取消的 future 在那个 spawn 点被 drop，**清理是游离任务**，不保证在
     `:963` 的下一次 UPDATE 之前跑完——而排队等库/等锁的时间很容易超过 30s 减去已耗时。
  5. 后果链：发送闸门的内层谓词 `model/interrupt.rs:1497`（`precommit.expires_at = now +
     PRECOMMIT_VALIDATION_LEASE`，`:34` = 30s）与 `agent_tasks.rs:958` 自己压到 30s 的
     `lease_until > NOW()` 是同一个量级；租约一旦过期，闸门这次返回失败 → 这次调用**确定什么都没发出去**
     → 但 `:766-768` 的 `Err(_)`（超时）分支已经无条件执行
     `fail_task(&task, "私聊汇报发送超时；为避免重复没有自动重试")` → 任务转 `failed`（`:1000`），
     汇总永久丢失，主人只看到"任务失败"。
  6. 反向的情况同样存在：若发送**已经成功**而 `complete_delivery`/`complete_task` 慢过租约，
     `:862` 的 `claim_due` 会把这条 `reporting` 行重新认领（`attempt_count` 再 +1），
     新 worker 会**再生成一份汇总并再发一次**；此时唯一挡住重复的是
     `:725` 的 `report_delivery_key(task.id)` 幂等键（DB 唯一索引 `:280`）+ 发送层的
     `DuplicateIdempotency`（`model/interrupt.rs:1532-1551`）——也就是靠幂等键在兜住一个
     "状态机允许重复"的窗口。
- 触发条件：`build_report` 正常返回后，发送路径上任何一步（授权 RPC、transport、
  `complete_task` 前的队列等待）累计超过 30 秒。
- 后果：① 用户可见的失败通知 + 一份永远收不到的汇总（静默丢数据，只是这次有一句说明）；
  ② 或者一次重复的私聊汇总（靠幂等键挡住，属于"差一点就重复"）。
- 建议修法：`mark_report_sending` 的租约改成与 `lease_secs` 一致（或发送阶段也保留心跳），
  并让"闸门因自己的租约过期而失败"这一确定未发送的情况走重排而不是 `fail_task` 终态。
- 置信度：报告（因果链我逐行读过；30 秒被超出的**实际**耗时分布我没有线上数据，
  需要父 agent 用 `agent_task.report_sending` 的实际停留时间复核）

---

## 已确认不是问题

核查过但判定没问题的疑点，附当前行号，供父 agent 免于重复排查：

1. **C4（chrono 溢出 panic）未修的调用方在 `reminders.rs:842`，不是旧行号 `:838`**。
   `reminders.rs:841-842` `natural_time` → `resolve_natural_time`（`:903-960`）→
   `:912 chinese_time::resolve(phrase, local_now)`；`natural_time` 只校验非空（`:751-760`），
   **无量级校验**。`chinese_time.rs:278` 的
   `now + Duration::seconds(seconds.saturating_mul(i64::from(count)))` 原样保留，
   `chinese_time.rs:74-80` 的 `chinese_number` 仍无条件接受 `text.parse::<u32>()`。
   我在 `/tmp/c4probe`（chrono 0.4.45 / chrono-tz 0.10.4，与 `Cargo.lock` 一致）实测：
   `now + Duration::seconds(86_400 * 99_999_999)` 在 `DateTime<Tz>` 上 panic
   （`` `DateTime + TimeDelta` overflowed ``，来自 `chrono-0.4.45/src/datetime/mod.rs:1535`
   的 `checked_add_signed(..).expect(..)`）。**这条仍是上一轮 C4 的原样重报**，
   归到 C4 即可，不另立 finding。对照组：`chinese_time.rs:254-263`（"半小时后"= 固定 1800s）
   与 `:148`/`:327` 的 `Duration::days(±1..3)` 都在安全量级内。
2. **`reminders.rs` 其余 chrono 加减全部有界**：`:840`（`max_delay_days` 配置有上限）、
   `:856`（`after_seconds` 被 `:850` 卡在 `5..=max_delay.num_seconds()`）、`:868`/`:953`（±4s）、
   `:1266`/`:1346`/`:1363`（lease/gate，均 ≤600s 配置）、`:1513`（retry ≤256s）、
   `:1538`（retention ≥1 天）。`next_occurrence:1666-1673` 的 `local + days(1|7)`、
   `+hours(1)` 都在 `NaiveDateTime` 上且步长固定。`roll_to_next_occurrence:971`（512 步上限）、
   `next_occurrence_after:1687`（10000 步上限）都有硬上限。
3. **`reminders.rs` 的重试闸门是有界且真的会放弃的**：`fail_claim:1489-1509`
   （`attempt_count >= max_attempts` → `status='failed'` + 一次性失败说明）、
   `claim_due:1295-1308` 每次领取都 `attempt_count + 1`、`fail_claim:1511-1513` 指数退避
   （`clamp(1,8)` → 2..256 秒）。不存在"只自增从不比较"的分支。
4. **`reminders.rs` 的主动/定时发送不会重复**：`dispatch_due:346-403` 的三条失败分支
   （超时 / `Ok(Err)` / 内容生成失败）都各自把状态推向 `failed` 或 `pending`，没有"既发又重排"
   的组合；`settle_uncertain_deliveries:1455-1469` 只收敛 `sending` 行且明确不重放；
   `delivery_key`（`:1638-1644`，含 `due_at` 的秒+纳秒）让"重复出现"各有自己的键
   （`complete_delivery:1403-1423` 在重复路径上把 `delivery_key` 清空）。
5. **`MAX_RETRY_DELAY_SECS = 300`（`reminders.rs:29`）是死常量**：退避最大
   `1<<8 = 256`（`:1511-1512`），`.min(300)` 永远不生效。只是冗余，不是缺陷。
6. **`autonomous` 的"重试"不是热循环**：`proactive_chat/mod.rs:305-321` 调
   `retry_claim_token`，其实现 `yunxi/autonomous.rs:416-426` → `schedule_retry:509-525`
   有指数退避（5s 起，`min(300)`）且 `MAX_TRANSIENT_FAILURE_RETRIES` 后 `suspended = true`；
   `claim_due_with_context:278-325` 在重新认领前也会先把陈旧在途（`in_flight_timeout`）走一遍
   `schedule_retry`。**§9 的"back off so the 3-second scheduler cannot become a hot loop"注释
   与实现一致。**
7. **`proactive_chat` 的 `ConversationBusy` 拒绝路径不会重放/重复发送**：
   `:967-991` 的 `match send_result` 把 `ConversationBusy` 归入静默 `return Ok(())`（不记账、不排重试），
   下一次 tick 从零重新生成；`initiate_private_chat:1077-1091` 只在
   `delivery.is_terminal_attempt()` 之后才 `record_proactive_event`，不确定投递也会消耗冷却
   （`:1081-1083` 提前返回前不记账——这是有意的"少发不多发"）。
8. **`proactive_chat` 的限频账本键集合有界**：`sent_state_keys:133-139` 最多写 3 个键
   （global + target + 好奇动机键），动机键由 `motive_state_key:125-127` 走
   `ledger_id()`（闭集），`record_proactive_event:712-736` 只写这些键。不存在"每轮新键"。
9. **`topic_generator` 无外部可达 panic**：唯一的 `expect` 在 `:169-172`
   （`serde_json::to_string` 一个已校验的 Rust `String`，不可能失败）。
   `:291` 的 `Local::now() - hours(1)`、`:813`（测试）都有界；`:680`
   `content.matches(['?','？']).count()` 与 `:443`/`:470` 的 `chars().count()` 都是字符级、
   不在字节边界切片。
10. **`agent_runtime` 无时间算术越界**：`:101` 只有 `Utc::now() - days(retention_days.max(1))`；
    `:487` `collect_minutes` 被 `reserve_task:313-317` 卡在 `<= max_collect_minutes`。
    `:659-676` 的 `settle_stale_goals` 用 `NOW() - INTERVAL '10 minutes'`（SQL 侧，无 Rust 溢出）。
11. **`agent_tasks` 的事件表不会无界增长**：`:594-597` 有 `max_events_per_task` 闸门，
    `:604` 有 `(task_id, group_message_id)` 唯一约束 + `ON CONFLICT DO NOTHING`；
    `:1069-1080` 的两条擦除路径把 `agent_task_events`（按 sender）与 `agent_tasks` 都删掉；
    `:1053-1064` 的 `compact_expired` 按 `retention_days` 清终态行。
12. **`agent_runs` 的事件/动作表在热循环路径上是幂等的**：
    `reschedule_notification_gate_failure:723-734` 用固定键
    `"final:notification_gate_retry"`，`insert_event:1864-1885` 是
    `ON CONFLICT (run_id, event_key) DO NOTHING` → 每个 Run 最多一行。
    `begin_notification` 不写事件（它写的是 `yunxi_memories`，见 H6-2）。
13. **`agent_runs` 的 `compact_expired:1307-1320` / `delete_user_data:1322-1330` 存在**，
    所以正常终态 Run 不会无界堆积；`create_from_tool:1117-1137` 还有
    `max_active_per_user` / `max_active_total` 两道闸门。
14. **`agent_runtime::execute_send_group_message` 的失败路径不会重复投递**：
    `:310-351` 用 `delivery_key = agent-goal:{goal_id}:group-send`；`:335-350` 的 `Err` 分支
    只 `mark_goal_failed` + `fail_pending_task`，`reserve_goal:503-520` 的
    `request_key` 幂等重放（`action_request_key:474-483` = 私聊来源消息号）让同一条指令复放返回
    `existing_goal_result`（`:584-607`）而不会再发一次。
15. **`proactive_chat::startup::IS_STARTED` 的抢占发生在 `PeerContext::from_runtime()` 之前**
    （`startup.rs:15-29`）：`from_runtime()` 返回 `None` 时标记已被置位，该进程内不会再建管理器。
    查了调用点：`lib.rs:888` 在插件注册期**只调一次**（不在消息处理器里），所以生产路径不受影响；
    仅在"插件被重复初始化且首次初始化时 Core 尚未就绪"的假设下才会永久关闭主动链路。
    作为加固项记在这里，不作为 finding 上报。
16. **`proactive_chat::get_active_groups:844-854` 的 `let _ = since;` 是死代码**：
    算了一个 `since` 又立刻丢弃，实际用的是 `self.context.group_has_live_conversation(group_id)`
    （`peer_context.rs:637-644`，内部用同样的配置窗口）。
    两处窗口口径一致，**行为等价**，故不是缺陷，只是未清理的演进残留。

---

## 与已记录项的对照（去重结论）

- `docs/code-review-2026-09-16-full-tree.md:145-168` C3 → **H6-1 重报（仍存在，已验证）**，
  四个环节（`:690` 写过去 / `:862-865` 恒可领取 / `:1047-1068` 0ms / `max_consecutive_failures`
  只自增）逐条复核，一个都没修。
- `docs/code-review-2026-09-16-full-tree.md:170-189` C4 → **仍存在**（我独立复现了 panic），
  见"已确认不是问题"第 1 条，不另立 finding；调用方当前行号是 `reminders.rs:842`，
  `chinese_time.rs:278` 未改。
- `docs/code-review-2026-09-16-full-tree.md:1040-1042` 与 `:1409-1411`：
  "人/群擦除漏掉 `yunxi_proactive_states`、该表全仓无删除路径" —— 我独立复核到同一结论
  （`proactive_state_store.rs` 只有 `load`/`record`，`private.rs:1074-1097` 的擦除清单里没有它），
  **已记录在案，不重复上报**。
- `docs/known-issues-log-review-2026-09-15.md` 全文与 `docs/agent-runs.md`、`docs/reminders.md`
  无本分片的其他重复项。
