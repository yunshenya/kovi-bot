# H3 分片评审报告：宿主侧收发会话路径

**基线**：`664bcdb`（工作区 HEAD，评审期间未修改任何文件）
**范围**：`conversation_coordinator.rs` / `group.rs` / `private.rs` / `interrupt.rs` / `coalesce.rs` /
`waiting_room.rs` / `tracked_send.rs` / `recall.rs` / `message_actions.rs`（生产代码共约 12.7k 行，
逐行读完；`#[cfg(test)]` 段落只读断言不看实现）。
**方法**：逐行读 + `grep` 定位 panic 面（生产段只剩 5 处 `expect`，全部推演为不可达，见末节）+
对每条旧 finding 在当前 HEAD 上重新定位行号后判定"已修/仍存在"。
**结论**：16 条（high 5 / medium 6 / low 5），最高 high；其中 12 条是上一轮已记录、
在当前 HEAD 上**仍然存在**（逐条标 `重报（仍存在，已验证）`），4 条是新增
（1 条 must-execute 在 prepare 被空闲前置挡住、1 条换代让 must-execute 的 ticket 失效、
1 条名额确认串台、1 条入站路径 `expect` 形态）。

---

## plugins/model/src/model/interrupt.rs ＋ reminders/coordinator 交互

### [medium] "必须执行的出站"在 prepare 阶段就被"会话必须空闲"挡住：会话一忙提醒根本走不到投递闸门（新增，上一轮未记录）

- 位置：`plugins/model/src/model/tracked_send.rs:390-411`（非 Proactive 来源一律要求空闲）、
  `plugins/model/src/model/interrupt.rs:1054-1074`（`active_ticket_locked` 把在途回合/未冻结预留都算"不空闲"）、
  `plugins/model/src/model/reminders.rs:368-390` + `:1428-1451`、`:1481-1529`
- 判据：BUG
- 证据链：
  1) `tracked_send.rs:390` 只有 `source == OutgoingSource::Proactive` 走"空闲才发"分支；
     `:400-410` 的 `else` 分支里，**任何**非 Proactive 来源（含 `Reminder`/`TaskDelivery`/`System`）
     都先 `if active_ticket_locked(scope).await.is_some() { return Err(ConversationBusy) }`。
  2) `interrupt.rs:1054-1074` `active_ticket_locked` 在 `active_generation == generation`、
     或存在 `pending_incoming`、或 `active_incoming` 非空时返回 `Some` —— 也就是"这个会话此刻正在回话"。
  3) `reminders.rs:348-356` 提醒走的正是这条：`OutgoingSource::Reminder` +
     `Some(&reminder.delivery_key)`，且同处注释写着"提醒**必须执行**：不再冒充可取消的主动消息
     （**会话忙时也要发**）"。
  4) 台账 `docs/core-abstractions-ledger.md:2297`（F2）与 `:2318`（`ec75187`）把这件事写成
     **已完成、且对外行为变化是"忙时提醒也发出去"**。
  5) 此时 `begin_delivery`（`:1362-1379`，把行置成 `sending` 并写 token/key 的唯一入口）**还没跑**，
     所以 `fail_send_attempt`（`:1428-1451`）第一条 UPDATE 的 `status='sending'` 不成立 →
     `rows_affected()==0` → 落到 `fail_claim`（`:1481-1529`）的指数退避重投（`1<<attempt_count` 秒），
     而不是立即终态。
- 触发条件：提醒到点的**同一时刻**目标会话有一条在途回合（正在生成回复、或有一条未冻结的入站预留）。
  私聊里主人正和她聊天、群里正在排空队列，都是常态。
- 后果：① 与代码注释/台账承诺的行为相反——那一刻她**不会**发这条提醒，只是被推迟；② 推迟要消耗
  重试预算，而 `attempt_count` 在 `claim_due` 认领时就 `+1`（`:1293-1295`，正是上一轮
  `docs/code-review-2026-09-16-full-tree.md:402-410` H13 记录的"纯记账式膨胀"），
  默认 `max_attempts=3` 时"连续几次都赶上忙"即可把提醒永久打成 `failed`。
- 建议修法：`prepare_tracked_message` 对 `source.is_must_execute()` 的来源跳过空闲前置检查
  （照 `try_freeze_prepared_for_incoming_locked:378-387` 已经写下的"不参与被后到者顶掉"的口径），
  或把 `ConversationBusy` 单独映射成"立刻重投"（不消耗 `attempt_count`）。
- 置信度：已复核（重试路径与 `status` 取值已逐行核对）

### [high] 换代时保留了 must-execute 记录、却作废了它的 ticket：提交必得 `Stale`，豁免形同虚设（新增）

- 位置：`plugins/model/src/model/interrupt.rs:1850-1856`（豁免）、`:1429-1436`、`:1513-1521`（提交前的 ticket 校验）、
  `plugins/model/src/model/conversation_coordinator.rs:393-398` + `interrupt.rs:642-685`（换代入口）
- 判据：BUG
- 证据链：
  1) `interrupt.rs:1851-1856`：换代时 `for pending in &mut state.pending_outgoing`，
     `if pending.source.is_must_execute() { continue; }` —— 提醒/任务投递/系统告知的 `PendingOutgoing`
     保持 `Prepared`（注释与测试 `:2227-2255` 都只断言**状态**）。
  2) 但同一个函数 `:1850` 无条件 `state.pending_precommit = None;`，且 `:1884-1885` 推进
     `generation`/`conversation_version`；而 `ticket_matches`（`:1983-1987`）要求三者全等。
  3) `begin_outgoing_commit:1429-1436` 与 `commit_prevalidated_outgoing:1513-1521` 都先判
     `!ticket_matches(..) || pending_precommit 不是自己` → `supersede_prepared` + `Err(Stale)`。
     于是那条被"豁免"保留的 `Prepared` 从此**永远无法提交**。
  4) 换代入口在真实流量里可达：入站消息在 `refine_current_incoming`（`conversation_coordinator.rs:365-411`）
     被语义判为 `ExtendsPendingTopic` → `Merge` → `supersede_active_incoming_locked`（`interrupt.rs:642-685`）
     → `advance_generation_preserving_active`（`:1827-1833`）。而提醒的准备会让该会话
     `active_generation` 非空（`tracked_send.rs:407` 的 `claim_active_locked`），所以走的就是 preserve 分支。
  5) 后果落到 `reminders.rs:368-388`：`Stale` 被当投递失败。此时 `begin_delivery`
     （`:1362-1379`）已经把行置成 `sending`，所以 `fail_send_attempt`（`:1428-1451`）必然命中 1 行 →
     **首次即终态 `failed`**，再发一条"我没能送到，重试也没成功，这条提醒不会再触发了"。
     （"闸门之后的错误一律终态"本身是上一轮已复核的 H14；本条新的是**成因**：一次普通入站就能
     让 must-execute 信封的 ticket 失效。）
  6) 测试 `interrupt.rs:2227-2255` 只断言"换代后状态仍是 Prepared"，从没断言"它还能 commit 成功"——
     这正是这条缺陷能长期存活的原因。
- 触发条件：提醒/任务投递/系统告知在 `prepare` 之后、`begin_outgoing_commit`/`commit` 之前，
  同会话进来一条被判为"与当前话题相关"的入站消息（群里有人接着说话即可）。
- 后果："必须执行"的投递被降级成永久失败（提醒不再触发），而台账 §F2 与 `interrupt.rs:1852-1853`
  的注释都明确宣称它"即使此刻有新的入站也要照发"。
- 建议修法：换代时对 must-execute 信封**重新签发 ticket**（或提交路径对 must-execute 只比
  `scope_epoch` + fingerprint，不比 generation），并补一条"换代后 must-execute 仍能 commit"的测试。
- 置信度：已复核

### [medium] 出站终态记录可被立即淘汰，而幂等键就存在那张表里（提醒正在用它）`重报（仍存在，已验证）`

- 位置：`plugins/model/src/model/interrupt.rs:2051-2058`（`outgoing_is_evictable`）、`:2004-2038`
  （`make_outgoing_room_for`）、`:1532-1551`（幂等去重只看 `Committed|Sent|Unknown`）
- 判据：BUG
- 证据链：1) `Sent`/`Cancelled`/`Superseded` 一律 `true`（可立刻淘汰），只有 `Unknown` 有
  `UNKNOWN_EVICTION_GRACE`（5 分钟）：`:2051-2058`。2) 容量上限 16（`:18-19`、
  `yunxi_core::REQUESTED_MESSAGE_COUNT_RANGE`），`make_outgoing_room_for` 逐个删最旧的
  **可淘汰**记录：`:2026-2036`。3) 去重键 `idempotency_key` 存在 `PendingOutgoing` 上（`:219`），
  被删即失去记忆。4) 现在提醒真的在用幂等键：`reminders.rs:354` `Some(&reminder.delivery_key)`。
- 触发条件：同一会话在本轮保留期内先后提交 ≥16 条出站（`Sent` 即可淘汰），随后同 key 重投
  （例如"已发送但 `complete_delivery` 未更新"的重试路径 `reminders.rs:361-366`）。
- 后果：幂等保护失效 → 同一条提醒可能真的发第二遍（用户可见重复），或（对 `Reminder` 而言）
  第二次被 `DuplicateIdempotency` 打成 `failed` 并收到"我没能送到"的假通报。
- 建议修法：把幂等键单独放进有 TTL 的有界集合（不随 `pending_outgoing` 淘汰），或给带键的终态
  记录一个不短于幂等窗口的最小保留期。
- 置信度：已复核

### [medium] `tracked_send` 不在慢 await 前续租预提交租约 → >30 秒的校验/授权让整条发送被 `Stale` 丢掉 `重报（仍存在，已验证）`

- 位置：`plugins/model/src/model/tracked_send.rs:264-303`（无 `renew()`）；
  对照正确写法 `message_actions.rs:449-452`、`:531-534`
- 判据：BUG
- 证据链：1) `PRECOMMIT_VALIDATION_LEASE = 30s`（`interrupt.rs:34`），到期由
  `expire_coordination:1953-1981` 把该 `Prepared` 改成 `Cancelled`。2) `tracked_send.rs:274` 的
  `revalidate().await` 与 `:287` 的 `authorize_group_send(..).await` 都是可能变慢的 DB 往返，
  但全函数 0 处调用 `PreparedOutgoingCommit::renew()`（`grep renew tracked_send.rs` 为空）。
  3) 另外两条路径都在慢 await 前续租：`message_actions.rs:449`、`:531`。
  4) 失败后果对提醒是终态（`reminders.rs:368-388`）。
- 触发条件：Postgres 抖动/慢查询使 `begin_delivery`（提醒）或授权查询超过 30 秒。
- 后果：已渲染好的可见回复/提醒被静默丢弃；提醒还会被永久判死。与上一条不同源：这是租约，
  不是换代。
- 建议修法：在 `revalidate()` 与授权查询之前各 `precommit.renew().await` 一次，失败即放弃。
- 置信度：已复核

### [low] 群聊可见回复名额会被"与本轮无关的可见群消息"确认 → 账本多记一条她其实没发的回复

- 位置：`plugins/model/src/model/group.rs:1854-1861` + `:2024-2033`；
  触发点 `plugins/model/src/model/message_transport.rs:196-201`
- 判据：BUG
- 证据链：1) `message_transport.rs:196-201`：**任何**成功的群发送（含控制命令回执、健康检查、
  提醒/系统告知这类 `send_tracked_*` 直发）都调 `mark_group_reply_sent(group_id)`。
  2) `group.rs:1854-1861` → `confirm_visible_reply_slot`：`:2024-2032` 取"最后一个未确认且在
  当前时刻之前"的槽位置 `confirmed=true`——它不检查这个槽位属不属于本次发送。
  3) `reserve_visible_reply_slot:2179-2181` 的兜底淘汰只删**未确认**且超过
  `UNCONFIRMED_REPLY_SLOT_TTL`(30s) 的槽；`:1986-1990` 的归还也只删未确认槽。
- 触发条件：Host 回合 A 预留了名额（`group.rs:1110-1124`）但最终判沉默，期间另有一条可见群消息
  发出（#禁言 回执、提醒投递、别人的直发回执）。`resolve_active_reply_for_direct_response`
  替换在途回合时正会制造这个窗口。
- 后果：该群账本把"她没说"记成"她说了"，随后 `reply_gap_secs`/`reply_rate_limit` 按它挡住下一条
  消息（可最短 0 秒、最长 `addressed_reply_gap_secs`），表现为"她突然不回这一条"。有界、会自愈。
- 建议修法：`mark_group_reply_sent` 带上预留 token（或发送来源），只确认本次发送所属的槽位；
  无主回执不确认任何槽。
- 置信度：报告（因果链已读通，未实测触发概率）

### [low] `TurnWatch::drop` 用 `strong_count > 2` 判定回合结束，可能提前摘掉在途回合的台账 `重报（仍存在，已验证；当前调用点不触发）`

- 位置：`plugins/model/src/model/waiting_room.rs:264-281`
- 判据：BUG
- 证据链：1) `:270-279`：只有 `owner` 的 `strong_count > 2` 才提前返回；文件自己的注释
  `:268-269` 说明 task-local 里那份强引用要等任务结束才释放。2) 若某个克隆的 `TurnWatch`
  先于 `enter` 的 future 析构，计数会在"任务仍在跑"时回落到 2 → 记录被 `retain` 摘掉，
  该回合后续 `TurnWatch::step` 只改一份没人看的 `Arc`。3) 现有调用点（`group.rs:2510-2541`、
  `private.rs:1619-1641`）都是先 `enter(...).await` 再 `drop(watch)`，因此不触发。
- 后果：一旦将来有人在 `spawn` 里用 `enter`，后台会显示"没有在途回合"，`[STALL]` 影子判定与
  自动回收判据同时失去该回合的证据。
- 建议修法：换成一个显式的"回合结束"标记（`owner.take()` 时置位），不要靠 `Arc` 计数。
- 置信度：已复核

### [low] `conversation_coordinator.rs` 入站路径上的两处 `expect` 目前不可达，但仍是 panic 形态

- 位置：`plugins/model/src/model/conversation_coordinator.rs:303`、`:306`
- 判据：BUG（低）
- 证据链：1) `:301-303` `apply_incoming_locked(scope, OutgoingExecutiveContext::default())`：
  默认 context 的 `incoming_impact = Unknown`，而 `decide_prepared_outgoing:201-209` 对 `Unknown`
  只可能给 `Defer` 或 `Rewrite`，两条分支在 `:636-655` 都返回 `Some(supersede_locked(..))`，
  所以 `ticket.expect` 不可达。2) `:304-306` `reserve_incoming_locked` 失败的三种前提
  （state 不存在 / ticket 不匹配 / `pending_incoming` 已被占）都刚被上一步的 `advance_generation`
  （`interrupt.rs:1848` `clear_pending_incoming`）清掉，且全程持 `scope_mutex`，故不可达。
  3) `tracked_send.rs:300` 的 `precommit.expect` 同理（`:264-284` 两条分支都保证 `Some`），
  `interrupt.rs:482`/`:667` 的 `expect` 也都由紧邻的 `position(..)?`/索引判定保证。
- 后果：今天无后果；但这是**外部消息入站路径**上的 panic 点，与
  `known-issues-log-review-2026-09-15.md:98-106`（"宿主再 panic 一次就又是一个 53 分钟盲区"，
  建议 C：审计热路径 `expect`）同族。全仓无 `catch_unwind`，任务 panic 不会重启进程。
- 建议修法：照 §C 的建议把入站路径的 `expect` 改成 fail-closed 的非 panic 分支（返回
  `ConversationBusy`/不推进），panic 形态本身就不该出现在这条路上。
- 置信度：已复核

---

## plugins/model/src/model/recall.rs ＋ tracked_send.rs

### [high] 控制命令/表情直发的重试把"投递不确定"当"没发出去" → 重复可见消息，违反写死的不变量 `重报（仍存在，已验证）`

- 位置：`plugins/model/src/model/recall.rs:356-375`（`send_tracked_group_message`）、`:377-396`
  （`send_tracked_private_message`）；重试点 `group.rs:1371-1382`、`group.rs:1439-1459`、
  `private.rs:1372-1383`、`private.rs:1437-1457`
- 判据：BUG
- 证据链：1) `recall.rs:362-374` / `:383-395` 把 `TrackedSendError` 压成 `bool`
   （`Ok(_) => true`，`Err(_) => false`），**丢掉 `TransportIndeterminate` 与 `Transport` 的区别**。
   2) 四个调用点只看 bool，失败就按 `[0, 200, 500, 1000]ms` 重发（`group.rs:348`、
   `private.rs:66` 的 `*_DIRECT_RESPONSE_RETRY_DELAYS_MS`）。3) `TransportIndeterminate` 的语义由
   `tracked_send.rs:26`、`message_transport.rs:185-187` 定义：请求**已进入 Kovi 队列**
   （`response.data` 里没有 message_id），消息很可能已送达。4) 不变量写在 `interrupt.rs:113-116`
   与 `docs/privacy.md:43`（"结果不确定时不得重放"）。
- 触发条件：提交成功但平台响应缺 `message_id`（`message_transport.rs:179-187`）或响应超时；
  随后重试循环再发一次。
- 后果：用户在群里看到两条 `#禁言` 回执 / 两张表情包；对擦除类回执则是重复的隐私回执。
- 建议修法：让直发函数返回 `Result`（或至少区分"确定失败"与"不确定"），调用点只在
  `Transport`/`ConversationBusy`/`Stale` 上重试，`TransportIndeterminate` 直接放弃并记账。
- 置信度：已复核

### [low] `recent_replies` / `recalled_message_ids` 只有时间窗、没有条数上限 `重报（仍存在，已验证）`

- 位置：`plugins/model/src/model/recall.rs:46-52`（结构）、`:662-681`（`prune_lifecycles`）
- 判据：BUG
- 证据链：1) `:667`、`:670` 只按 `RECALLED_MESSAGE_RETENTION`(15 分钟) retain，没有任何
  `truncate`/条数上限；2) 同文件 `recent_bot_messages` 明确有 `MAX_RECENT_BOT_MESSAGES = 24`
  的上限（`:21`、`:692-694`），说明"有界"是本项目自己的口径；3) `recent_replies` 每条带两个
  `Vec<i32>`，热群 15 分钟内累积的条数与该群出站量同阶。
- 触发条件：任意活跃群/私聊持续 15 分钟的正常回复流量。
- 后果：单会话内存随出站量线性增长（有 15 分钟窗口兜底，不是无界泄漏），
  `source_messages_already_answered`（`:232-254`）的线性扫描成本同步上升。
- 建议修法：给这两张表加条数上限（照 `record_recent_bot_message` 的写法）。
- 置信度：已复核

---

## plugins/model/src/model/group.rs

### [high] 群聊入站流量闸门对同一条消息记两遍 → 配置的按人额度实际只有一半 `重报（仍存在，已验证）`

- 位置：`plugins/model/src/lib.rs:660-668`（Core 选主前的闸门）+ `group.rs:516-530`（Host 观察路径的同一闸门）
- 判据：BUG
- 证据链：1) `lib.rs:661` `should_suppress_core_group_message`（`group.rs:363-377`）→
  `should_suppress`（`traffic.rs:35-84`）。2) 未被拦下的消息若被 `classify_group` 判为 `Observe`
  （`lib.rs:692-711`），会调 `group_message_event_after_ingress`，其中 `group.rs:516-523`
  **再调一次** `should_suppress`。3) `should_suppress` 每次放行都 `recent.push_back` +
  `global_recent.push_back`（`traffic.rs:81-82`），且按人上限判定用的是 `recent.len()`（`:75`）。
- 触发条件：任何通过 Core 闸门、又被判为 Host 观察（未点名接话）的群消息——即绝大多数普通群消息。
- 后果：`[traffic] window_secs=60 / per_user_limit=20`（`config/traffic.rs:192-193`）实际生效为
  10 条/60 秒；配合下面那条 `contains("芸汐")` 绕行口，用户观感是"她突然不理我"。
- 建议修法：两条链路只留一处闸门（把判定结果从 `lib.rs` 传下去），或让 `should_suppress`
  增加"本次事件已计账"的幂等键。
- 置信度：已复核

### [high] `stop_group_reply` 忽略 `cancel` 返回值 → 过期票也会清掉新一轮的批次与整个群队列 `重报（仍存在，已验证）`

- 位置：`plugins/model/src/model/group.rs:2452-2463`；对照正确写法 `private.rs:989-1003`
- 判据：BUG
- 证据链：1) `group.rs:2456` `let _ = ConversationCoordinator::cancel_current_incoming_locked(ingress).await;`
  —— 返回值表示"这张票是否仍是当前代数"（`interrupt.rs:760-776` 的 `cancel_if_current_locked`
  在 `!ticket_matches` 时返回 `None`）。2) 无论返回值如何，`:2457` 取消该用户的合并批次、
  `:2458` 直接 `remove` 整群待处理队列。3) 私聊那份 `:993-998` 在 `None` 时**先 return false**，
  只有确认仍是当前代才清队列——同一语义两处写法不一致。4) `stop_group_reply` 的入口在
  `group.rs:1009-1019`，从 admission 到这里的 await 链很长（语义理解、额度预留、队列判定），
  期间任何人发言都会推进代数。
- 触发条件：用户 A 发一句"停/别说了"（`understanding.wants_stop`），在语义调用返回前，
  群里有人发了新消息（推进代数）→ 这张票已过期。
- 后果：新一轮的合并批次与整群排队消息被清掉且**没有一行日志**（`remove` 的返回值被丢弃），
  这些用户消息再没有机会被回答。
- 建议修法：照 `private.rs:993-998` 加返回值判断；确认要丢队列时至少打印条数与原因。
- 置信度：已复核

### [high] 排空去重按"任一 id 已被回答"丢弃整条合并 turn —— 连带丢掉从未被回复过的最新一条 `重报（仍存在，已验证；上一轮 §12.1 记 medium，本轮按"静默丢一条入站"升为 high）`

- 位置：`group.rs:2587-2601`、`private.rs:1679-1693`（去重循环）+
  `conversation_coordinator.rs:870`（折队把旧 `message_ids` 并进新 turn）
- 判据：BUG
- 证据链：1) 队列满（`traffic.max_pending_turns=16`，`config/traffic.rs:196`）时
  `fold_into_bounded_queue` 把最旧 turn 的正文折进新 turn，并
  `turn.message_ids.splice(0..0, oldest.message_ids)`（`conversation_coordinator.rs:870`）。
  2) 排空时 `group.rs:2587-2600` 对队首 turn 调 `source_messages_already_answered(scope, &oldest.message_ids)`
   （`recall.rs:232-254` 的判据是"**任一** id 命中已答轮次"），命中即 `pop_front` 整条丢弃，
  只打一行把 id 列出来的 INFO。3) 同一条消息同时被 Core 与 Host 看到是设计前提
   （`recall.rs:222-224` 的注释明确），所以"被折进来的那条已被 Core 答过"可达。
- 触发条件：忙碌群在一条回复生成期间涌入 >16 条消息（触发折队），其中被折的最旧一条已被 Core
  回答过，而最新那条从未被任何一轮回答。
- 后果：最新那条用户消息既没有被答、也不会再被排空处理——静默丢失，日志还写成"已被回复覆盖"。
- 建议修法：去重判据改成"这条 turn 自己的（非折进来的）`message_ids` 全部已被答才丢"，
  或折队时把旧 id 单独放一个 `folded_message_ids` 字段，只对新 id 去重。
- 置信度：已复核

### [low] 点名判据是纯子串 `contains("芸汐")` → 可绕按人限流并吃点名额度 `重报（仍存在，已验证）`

- 位置：`plugins/model/src/model/group.rs:3041-3043`；同口径副本还有
  `plugins/model/src/yunxi/bridge.rs:4646`、`plugins/model/src/agent_tasks.rs:1384`
  （上一轮记的是 `bridge.rs:4620-4622`，行号已变，且**从两处变成三处**）
- 判据：BUG
- 证据链：1) `:3042` `["芸汐","云汐"].iter().any(|name| message.contains(name))` 命中即
  `addressed` → 走 `paced_group_reply_gap_secs` 的短间隔档、`ReplyBudgetClass::Addressed`
  与 `directly_addressed` 限流豁免（`group.rs:374`、`:521`）。2) 用户在正文里写"芸汐"两个字
  就能触发，包括"小芸汐""芸汐这个词"这类非称呼语境。
- 后果：绕过按人限流、消耗更宽的点名额度，让她在热闹群里更容易被触发回复；
  同一判据三处独立实现，改一处会漂移。
- 建议修法：三处收敛成一个函数，并加边界（前后为非汉字/或必须以称呼形式出现）。
- 置信度：已复核

---

## plugins/model/src/model/coalesce.rs

### [medium] 热改 `[message_batch] enabled=false` 时 `cancel(key)` 丢掉窗口里已合并的用户消息 `重报（仍存在，已验证）`

- 位置：`plugins/model/src/model/coalesce.rs:315-328`
- 判据：BUG
- 证据链：1) `BatchPolicy::from_config()` 每次 push 都重读配置（`:108-121`），所以开关热改立刻生效。
  2) `:315-316` 关掉时先 `self.cancel(key).await` 再只返回**本次这一条**（`:317-327`）。
  3) 上一个仍睡在 `:368` 的任务醒来后按 identity 判据（`:375-381`）找不到自己的批次，返回 `None`；
  它在 `batch.parts` 里已经攒下的 `A` 就此消失。4) 两条路径都没有日志。
- 触发条件：批次窗口内有待合并消息时，后台/配置热重载把 `[message_batch] enabled` 改成 false。
- 后果：静默丢一条已在合并窗口里的用户消息（既没被回答也没进队列）。
- 建议修法：关闭开关时按"取走已有批次 + 本次这条"返回，而不是 `cancel`；或 `enabled=false` 时
  只对**新 key** 立即返回、对已有 pending 走原路径。
- 置信度：已复核

---

## plugins/model/src/model/waiting_room.rs

### [medium] 自动回收用"回收前新读"的代数，与产生卡住判据的快照不同源 → 可能误杀刚起的健康回合 `重报（仍存在，已验证）`

- 位置：`plugins/model/src/model/waiting_room.rs:482-499`（`reclaim_stalled`）、
  `:473-477`（`turn_generation` 现场新读）、`:441-467`（`reclaim`）
- 判据：BUG
- 证据链：1) `:484` 遍历 `report(stall_after)` 得到的 `ScopeReport` 快照（其
  `report.reply`/`turn_waiting_secs` 是**旧**回合的数字）。2) `:492` 却用
  `turn_generation(scope).await` 现场重读当前代数并把它当作 `observed_generation`
  （`:495`）传给 `reclaim`。3) `reclaim_generation`（`interrupt.rs:725-737`）的幂等保护是
  `state.generation != observed_generation` → 现场重读的值**必然相等**，保护失效。
  4) `ScopeReport.ticket.generation`（`:927-936`）本来就是产生判据那一份快照的代数，却没被用。
- 触发条件：看门狗扫描（默认 30 秒一轮，`config/traffic.rs:197`）两轮之间旧回合结束、新回合
  在同一个 scope 上开始，且 `reclaim_reason` 依据旧快照判出 `StalledTurn`/`DeadlineExceeded`。
- 后果：新一代（可能刚接手几秒、正在正常生成）被判死并推进代数，它已生成未发出的回复被成
  `Superseded` 丢掉——正是 `:336-343` 的 `should_reclaim` 想避免的形态。
- 建议修法：`reclaim(scope, report.ticket.map(|t| t.generation)?, reason)`，让判据与代数同源。
- 置信度：已复核

### [medium] `SCOPE_STATES` 只增不删（无界），且每轮报告对全部会话做 O(会话数) 扫描 `重报（仍存在，已验证）`

- 位置：`plugins/model/src/model/waiting_room.rs:657-661`（定义）、`:775-787`（`update` 只 push）、
  `:877-914`（`report` 遍历全部）
- 判据：BUG
- 证据链：1) `update`（`:775-787`）先按 scope 找，找不到就 `states.push((scope, ScopeState::default()))`，
  任何 `record_queue`/`begin_drain`/`note_progress`/`finish_drain`/`note_processing` 都会创建条目；
  **全文件没有任何 `retain`/`remove`**。2) `report` 把 `states` 里所有 scope 与
  `interrupt::known_scopes()` 合并后逐个 `scope_report`（`:889-900`），后者对每个 scope 做一次
  `scope_reply_snapshot`。3) 同文件其它表都有 TTL/上限（`OBSERVATION_TTL`：`:137-139`、
  观测表 `retain`：`:291-300`），这张没有。
- 触发条件：进程生命周期内出现过的每个不同会话（每个群、每个私聊对象）各留一格。
- 后果：内存随历史会话数单调增长（每条很小，但按"一切 State bounded"的项目口径是违规）；
  看门狗/后台每次报告的成本随历史会话数线性增长。
- 建议修法：加与 `prune_states`（`interrupt.rs:2105-2122`）同款的年龄 + 容量回收。
- 置信度：已复核

---

## 已确认不是问题（核查过、判定无缺陷，避免父 agent 重复劳动）

1. **并发/串行化骨架**：`conversation_coordinator.rs` 的 per-scope 串行化成立——所有会改
   `REPLY_STATES` 的函数都是 `*_locked`，唯一入口 `begin_incoming`（`:254-258`）持
   `scope_mutex`（64 分片 tokio Mutex，`interrupt.rs:319-341`）；锁序恒为
   `scope_mutex → REPLY_STATES`，`take_pending_window_turn` 的
   `scope_mutex → PENDING_* → REPLY_LIFECYCLES`（`group.rs:2576-2589` 的注释）
   在反向找不到任何路径。`wait_for_*` 系列都"先 `notified().enable()` 再查状态"
   （`interrupt.rs:583-605`、`:610-637`、`:1266-1306`），无丢失唤醒。
2. **同一会话不会被回两次**（除上面那条排空去重缺陷外）：`begin_reply_locked` 的
   `claim_active_locked`（`interrupt.rs:865-900`）保证同一张票只有一个 owner；
   `prepare_outgoing_batch_locked`（`:1319-1348`）对同一 ticket 已有 `Prepared|Committed`
   时直接拒绝；`commit_prevalidated_outgoing` 的幂等键检查（`:1532-1551`）只认
   `Committed|Sent|Unknown` 这个"可能已送达"的集合，语义正确（`Cancelled`/`Superseded`
   确实不该挡重投）。
3. **`min_dwell`/`max_wait`/容量三档成轮**（`coalesce.rs:402-422`）：`reached_capacity` 立即返回、
   `min_dwell` 只抬底、统一受 `remaining` 封顶；配合 identity 判据（`:375-381`）"只有最后一个
   pusher 取走整批"，我逐个推演了 A/B/A+B 三种交错，未发现重复取批或漏取。
4. **`InterjectionAttempt` / `DrainGuard` 的 Drop 兜底**（`group.rs:2896-2922`、
   `waiting_room.rs:679-703`）：`interjection_in_flight` 与 `drain.active` 在任何早退/取消/
   panic（unwind）路径都会复位，不会把某个群永久钉在"有插话在途"。Drop 里用
   `Handle::try_current().spawn` 而不是 await，正确。
5. **撤回越权**：`recall_bot_messages`（`recall.rs:452-506`）的候选集只来自
   `recent_bot_messages(scope)`（`:463`，本会话机器人自己发出的消息），
   `handle_recalled_message`（`:577-634`）也只删 `recent_replies` 里登记的
   "源消息 ↔ 她发出的消息"配对。**没有**任何按 id 直接删他人消息的路径。
6. **消息 id 边界**：`normalize_recall_message_ids`（`:833-848`）过滤非正数 + 去重 +
   `MAX_RECALL_MESSAGES_PER_ACTION=8`；`parse_recall_notice`（`:644-660`）对
   `message_id` 做 `i32::try_from`；`recent_bot_messages` 的 Redis 时间戳用
   `saturating_sub` + `checked_sub`（`:752-770`），无 `Instant`/整数溢出 panic。
7. **`message_actions.rs` 的执行器**：`strip_one_leading_bracketed_note`（`:633-648`）的
   三处切片都建立在 `starts_with`/`find` 给出的字符边界上，`open.len_utf8()`/
   `close.len_utf8()` 正确；`follow_up_delay_millis`（`:659-692`）的加减法量级
   （u8 人格字段 × 45）不可能溢出，且最后 `clamp(180,4000)`；`execute_reply_plan` 每条气泡
   在 prepare 失败时 `break`（`:440-442`）是有意的容量保护（配合 `UNKNOWN_EVICTION_GRACE`
   之后极难触发），发送失败只记 ERROR 继续下一条，符合"一条发不出去不该带走整轮"。
8. **私有表情包/纯图消息的静默分支不是丢消息**：`private.rs:564` 与 `group.rs:863` 的
   `stickers.is_empty()` 判据里，`extract_stickers`（`sticker_memory.rs:320-345`）把
   `image`/`mface`/`face` 三种段都算作 sticker，所以纯图片消息不会走进"静默 return"，
   而是在 `group.rs:838-846`/`private.rs:752-759` 打日志后静默观察。我核对了
   `borrow_text()` 为空的各种段组合，没有"有内容却被无日志丢弃"的组合。
9. **群聊 `#删除本群数据`/`#系统信息` 的闸门顺序**：这两条都在 `is_group_admin_command`
   （`utils.rs:291-296`）里，因而在 `group.rs:414-430` 就被"非管理员静默"挡下，
   不可能以非管理员身份走到 `:516` 的流量闸门；管理员走 `trusted=true`
   （`group.rs:521`），闸门里只剩全局上限（`traffic.rs:49-51`）一条路。私聊虽把
   `#删除我的数据 确认` 放在闸门之前（`private.rs:362-378` 早于 `:379`），但两者的
   可达性差异不构成缺陷，故不报。
10. **`is_must_execute` 之外的三处生产 `expect` 不可达**：`tracked_send.rs:300`、
    `interrupt.rs:482`、`interrupt.rs:667`，理由见上面那条 low finding 的证据链。
11. **`recall.rs` 的 Redis 撤回候选**：`persist_redis_bot_message`/`remove_redis_bot_messages`
    的失败只 WARN（`:728`、`:807`），本地 `recent_bot_messages` 仍是一份完整来源，
    读失败返回空表（`:747-750`）→ 表现为"少几个撤回候选"，不会误删他人消息。
12. **`message_actions.rs:182` / `group.rs:250` / `private.rs:72` 的 `#[allow(dead_code)]`**：
    都是 `#[allow(dead_code)] pub async fn ..._event`（历史直连入口）与 `ReplyPlan::silent()`，
    与上一轮 §8 的死代码清单一致，不算新增。
13. **重试导致的"假失败"**：`reminders.rs:391-402` 的发送超时分支把"消息可能已送达"记成
    `status='failed'` 并给用户发"我没能送到"——我已核对，这是上一轮
    `docs/code-review-2026-09-16-full-tree.md:50`（#17，"闸门之后的发送错误一律终态"）
    的同一处，不再重复上报。
