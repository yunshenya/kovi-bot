# kovi-bot 全量代码评审（2026-10-03）

> **状态：** 评审记录 · 2026-10-03 · 基线 `2b82ee97`（工作区干净）· 机器层全绿 + 13 分片深读 · **含未修项**

**评审对象**：`crates/yunxi-core`（114 文件 / 101,098 行）与 `plugins/model`（183 文件 / 187,335 行），
合计 **~293k 行**。`apps/yunxi-cli`（4,867 行）只在为宿主行为提供证据时引用。

**与上一轮的关系**：上一轮是 `docs/code-review-2026-09-24-full-tree.md`（8 路并行 + 真机取证）。
此后到本次基线之间 **159 个提交**，新增 7 个 `.rs` 文件（OAuth 四连、`reply_pacing` 两件、
`provider_health`、`prompt_prefix`、`vision_router/analysis_cache`）。
本轮**不重复报**上一轮已报且未修的项；对上一轮的"已修"做了复核（见 §10）。

---

## 1. 方法与边界（先说清楚，免得把覆盖当结论）

1. **机器层基线（亲跑，全绿）**：`scripts/ci-local.sh` = 13 组步骤 + **98 条真库门禁**——
   fmt / `clippy -D warnings` / 平台依赖边界 / 未接线公开面 / 门禁用例名 / workspace 全量测试 /
   SSRF / 并发黑盒 / 指令台账 / 忽略用例接线 / 文档纪律 / 配置读者 / release 构建，全部 `[OK]`。
   **所以本文不报格式、lint、编译、缺门禁用例名这类问题。**
2. **供应链**：`cargo audit --no-fetch`（本机缓存库）= 仅 `RUSTSEC-2024-0436`（`paste` unmaintained，
   已在 `deny.toml` 豁免并写明理由）。`ci-local.sh` 里 `audit`/`deny` 两步**红在拉不到 github.com
   的 advisory 库（SSL 网络故障），不是代码问题**。
3. **分片深读**：13 片并行（OAuth、网关、前缀读数、消息管线、自主开口、core runtime、
   core 心智/记忆、core 决策/世界模型、数据层、安全边界、宿主适配、配置/CLI、外围功能）。
   **每条进入本文的结论我都独立复核过**；复核后下调口径的条目在正文注明。
4. **判据**：只收能指到具体代码路径的缺陷——`file:line` + 原文引用 + 触发条件 + 可观测后果。
   风格、命名、格式、"可以更清晰"一律不收。
5. **本次的缺口（如实列出）**：
   - 13 片里有 **7 片没有取得可采纳的系统性结果**（多次代理在基础设施层中途失败）：
     **前缀读数、core runtime、core 决策/世界模型、安全边界、宿主适配/可观测、配置/CLI、外围功能**。
     已有结果的分片是：消息管线、自主开口、core 心智/记忆、数据层、OAuth、网关；
     core 心智/记忆的结果在报告写成后补回，并据此修正了上一轮 #26 的结论（见 §11）。
   - **没连生产、没连数据库、没有 `EXPLAIN`**：索引结论都是静态的。
   - 结论都是**静态读出来的**（分片评审员按要求不跑 cargo，避免与基线争 target 锁）；
     "既有用例是否真绿"由 §1 第 1 条的机器层基线覆盖。修复阶段新增的测试与变异验证未在本文展开。

---

## 2. 总判读

**这一轮的代码质量明显高于上一轮评审时的状态**，三个可量化证据：

| 维度 | 实测 |
|---|---|
| 生产段 `unwrap()` | `crates/yunxi-core` 生产段 **0 处**（`runtime/mod.rs` 18,869 行里生产段只占 5,980 行）；仅 2 处 `expect()`，都带不变量说明 |
| 测试可信度 | 2,555 条测试里**只有 1 条**粗筛无断言（且是构造性 smoke test） |
| `unsafe` / `TODO` | `unsafe` 仅 1 处（safetensors mmap）；`TODO/FIXME/HACK` 全仓 **1 处** |
| 进程级缓存 | 30 个全局容器**每一个**都有清理路径或硬上限（`RECENT_GROUP_MESSAGES` 还是三重上限） |

发现集中在三类：**看不见的失败**（§5）、**看不见的错数**（§5.3、§6）、**看不见的老库**（§8）。
**本轮唯一的高**（§4）是一条状态机缺陷，不在上面三类里。

---

## 3. 发现总表

严重度：**高** = 错误行为/数据损坏/安全漏洞/验收失真；**中** = 特定条件下失效或长期误导；**低** = 潜伏、影响面小。

| # | 级别 | 位置 | 问题 | 复核 |
|---|---|---|---|---|
| 4.1 | **高** | `model/group.rs:2543/2590/2604` | 排空路径**领了答复回合**、再被节奏闸拒，降级分支不结回合 ⇒ `active_generation` 永久挂着，该群此后只入队不出话 | 我 |
| 5.1 | 中 | 全仓（`bridge.rs` 等 225 处） | 两套日志通道，运维健康读数**系统性漏掉** `log::*!` 那一半 | 我 |
| 5.2 | 中 | `runtime/mod.rs` + 20 个 store | core 无日志出口、13/51 个 port 调用点吞错、13/20 个 store 零日志 ⇒ 持久化失败**全链路静默** | 我 |
| 5.3 | 中 | `model/prompt_prefix.rs` | `scheduled_task` 不在"会话轮"清单，与模块文档冲突；"相减得旁路"这条读法不准 | 我 |
| 6.1 | 中 | `provider_health.rs:110-126` | 熔断无维度、无重置入口、重启归零 ⇒ 换账号/换端点后仍被挡最长 5 分钟 | 我 |
| 6.2 | 中 | `provider_health.rs:241-249` | 探活窗口过期时闸是**整个打开**，与注释和用例标题都不符；既有用例对两种实现都绿 | 我 |
| 6.3 | 中 | `llm_trace.rs:262` | 熔断挡下的调用被计进 `PurposeStats.calls` ⇒ 报告写"412 次调用（失败 412）"而一次没出网 | 我 |
| 6.4 | 中 | `utils.rs:3446` + `health_check:205` | 持续 5xx/429 不进供应商健康层 ⇒ `[HEALTH]` 照旧"正常"（**复核后由"高"下调**） | 我 |
| 7.1 | 中 | `conversation.rs:276-283` | 清 `ambient_opening_spent` 那行在**生产不可达**的分支里 ⇒ 被点名不再重新武装群聊开口，与三处文档冲突 | 我 |
| 7.2 | 中 | `relation_evidence.rs:94` | 群级降温**绕过置信/强度门槛**（个人级有 0.6 门槛并按强度缩放） | 我 |
| 7.3 | 中·待确认 | `conversation.rs:486-491` | `autonomous_due` 拿**平台时间戳**与**宿主墙钟**直接比大小 ⇒ 平台时钟快时私聊第二拍彻底不触发 | 分片 |
| 8.1 | 中 | `reminders.rs:193-238` | `kovi_bot_reminders.kind`/`.payload` 的补列语句被 `7bb78e17` **删掉** ⇒ 老库永远缺列，报 `42703`（**回归**） | 我 |
| 8.2 | 中 | `memory_migration.rs:2205-2224` | 三张核心表有**第二份建表清单且已漂移**；谁先跑谁定形状 | 我 |
| 8.3 | 中 | `memory_store.rs:364-372` | 记忆维护轮 `ORDER BY COALESCE(...)` 无可用索引，一轮 8 批 | 分片 |
| 9.1 | 中 | `yunxi/oauth.rs:494-527` | 凭据写入非原子（`O_TRUNC`），写失败先毁旧凭据；读者会读到 0 字节文件 | 我 |
| 9.2 | 中 | `yunxi/oauth.rs:539/556` | `.ok()?` 把"文件坏了"吞成"从没登录过"，全链路无提示 | 我 |
| 9.3 | 中 | `config/server.rs:241-248` | 缺密钥的诊断语只提 `api_key`/`api_key_env`，不提解析链上排在前面的 `oauth_provider` | 分片 |
| 9.4 | 中 | `group.rs:2054-2063` | 名额"确认"不绑定预留 ⇒ 一条控制面回执替没发出去的那轮把名额钉成已用，永不归还 | 分片 |
| 10.x | 低 | 见 §10 | 9 条：网关读数 4 条、OAuth 4 条、Core 授权模型、前端检查无 runner、视觉缓存双解码、TTL 惰性、门禁盲区 | 混合 |

---

## 4. 本轮唯一的高：排空路径把答复回合永久挂在 active

**这一条是全文最该先看的。** 位置：`plugins/model/src/model/group.rs:2543` / `:2590-2603` / `:2604-2609`。

### 4.1 代码形状（我先读的，后由分片评审补全调用链）

```rust
2543:  let Some((pending, ticket)) = take_pending_window_turn(group_id, completed, wait).await  // ← 回合在这里就被领走了
...
2590:  let (budget_ok, reply_slot) = match drain_pacing(pending.reply_expected, sender_is_admin, pacing_exempt) {
2593:      None => (true, None),
2594:      Some((class, gap_secs)) => match reserve_group_chat_reply_slot(group_id, gap_secs, class).await {
2596:          Some(at) => (true, Some(at)),
2600:          None => (false, None),      // ← 被节奏闸拒
2604:  let replied = if !budget_ok {
2605:      println!("[INFO] 群聊排队消息被群节奏闸挡下，本轮只作观察 ...");
2609:      false
2610:  } else {
2611:      crate::model::utils::process_group_reply_claimed(...)   // ← 只有这一支会 finish_reply
```

### 4.2 我逐环节验证的链条

| 环节 | 证据 |
|---|---|
| 领回合**先于**过闸 | `take_pending_window_turn`（:2664）→ `claim_next_locked`（`conversation_coordinator.rs:736-741`）→ `claim_follow_up_locked`（`interrupt.rs:809-829`），**第 820 行 `state.active_generation = Some(state.generation);`** |
| 降级分支**不结答复回合** | `!budget_ok` 分支只有 `println!` 与 `false`；随后调用的 `release_unconfirmed_reply_slot`（slot 为 None，空操作）与 `finish_conversation_turn`（`group.rs:2325-2338`，只碰 `GROUP_INTERJECTION_STATE[group].conversation`）**都不碰** `REPLY_STATES` / `REPLY_LIFECYCLES` |
| 谁才能清 `active_generation` | 只有 `interrupt::finish_locked`（`:907-916`），而它在生产上由 `recall::finish_reply_locked`（`:292-294`，`matched` 才调）到达；`interrupt::finish` 带 `#[cfg_attr(not(test), allow(dead_code))]`，生产不用 |
| `DrainGuard::Drop` **不是**兜底 | `waiting_room.rs:699-703` 的 Drop 只调 `finish_drain`（落 waiting_room 的观测态），**不碰答复生命周期**——注释里那句"把 active 落回去"指的是观测活性 |
| 卡住之后领不到新回合 | `claim_follow_up_locked` 要求 `state.active_generation.is_none()`（`interrupt.rs:813`） |
| 卡住之后的用户可见后果 | `group.rs:842 let active_reply = is_active(reply_scope).await;` → `ambient_sampling_eligible`（`:2944-2947`）恒假（不再主动插话）；`window_queue_decision(active=true, …)`（`conversation_coordinator.rs:106-125`）对 `Keep` 一律 `Queue` ⇒ **此后每一条入站（含被点名的）都只入队**，而排空又领不到回合 |
| 自动回收指望不上 | `turn_reclaim_enabled = false`、`turn_deadline_secs = 0`（`bot.conf.toml:349,352`）⇒ `reclaim_stalled` 不生效 |

### 4.3 触发条件有多常见

被拒**几乎是排空路径的常态**：未点名档 `reply_gap_secs = 150`（`bot.conf.toml:138`），
而排队项正是在"她刚发过一条可见回复"的窗口里积起来的——`now - last.at` 通常只有几秒，
`reserve_visible_reply_slot` 的间隔判据（`group.rs:2251-2257`）必然 `Rejected`。

### 4.4 逃生路径（如实列出，别把它读成"永久哑掉"）

1. 后续某条消息被语义判为 `conversation_relevant` → `ExtendsPendingTopic` → `Merge` →
   `supersede_active_incoming_locked` → `advance_generation_with_active` **顺手清掉** `active_generation`（`interrupt.rs:1886`）；
2. 管理员直发命令（`#系统信息` / `#健康检查` / `#禁言` 等）走 `resolve_active_reply_for_direct_response`；
3. 后台「回收这一轮」按钮。

**活跃群里第 1 条大概率会命中**，这也是它没在线上表现为"全员哑掉"的原因；
但它是一条**依赖语义分类恰好返回合并**的运气路径，而状态本身没有任何兜底。

### 4.5 建议修法

把"领回合"与"是否生成可见回复"解耦——降级成观察时也走同一条收尾：

```rust
let replied = if !budget_ok {
    println!(...);
    crate::model::recall::finish_reply(scope, ticket).await;   // 与 process_group_reply_inner 同源
    false
} else { ... };
```

更稳的形态：给 `active_generation` 补一个 RAII 凭据（同 `InterjectionAttempt`（`group.rs:2992-3018`）、
`CommittedOutgoing`（`interrupt.rs:201-212`）、`IncomingAdmissionGuard`（`lib.rs:322-356`）那三处的做法）——
**仓库已经为三个更弱的状态上了 Drop 兜底，唯独生命周期最长、影响面最大的这个没有**。
另建议把顺序改成"先过闸再领"（正常路径 `group.rs:1196/1248/1303` 就是这么写的），从形状上消除"领了又不要"。

> 分片评审的旁证：`73ebc635`（2026-09-25）把节奏闸加进排空路径、加了 `None => (false, None)` 这条降级支路，
> 提交信息自陈"排空路径本身没有端到端用例……这一格的网是档位判据"——正是这一格漏网。

---

## 5. "看不见"的三类

### 5.1 两套日志通道：运维口径漏掉 `log::*!` 那一半

| 通道 | 站点数 | 生产上的实际形状 |
|---|---|---|
| `println!("[LEVEL] …")` | INFO 129 / WARN 101 / ERROR 85 | `[ERROR] 模型请求返回 HTTP 402 …` |
| `kovi::log::*!` | info 90 / warn 216 / error 9 / debug 38 | `info` → **`[10-02 16:33:10] msg`（无任何级别标记）**；`warn` → `[Warn] [ts]: msg`；`error` → `[Error] [ts]: msg` |

格式正本是框架 `kovi-0.12.7/src/logger.rs:18-34`（`Level::Info => writeln!(buf, "[{t}] {}", …)`，
`Warn`/`Error` 走 `_format!`，标签是 **`Warn`/`Error` 而非 `WARN`/`ERROR`**）。
生产 systemd 单元设了 `RUST_LOG=info,…`（`.github/deploy/kovi-bot.service:17`），**所以确实会打出来**——
只是形状不同（这条专门查过，避免把"被等级过滤"误报成"形状不同"）。

而本仓库自己的运维口径**按行首标记数数**：`deploy.yml` 发布后的健康读数
`journalctl … | grep -cE '^\[(WARN|ERROR)\]'`；定期日志复盘程序（`docs/known-issues-log-review-*.md`）；
上一轮 §1 判定那次两天故障用的也是同一个 grep。

**后果**：**225 处 warn/error（9 处是 error）永远不进这个计数**，其中包括最该被看见的：

```rust
// plugins/model/src/yunxi/bridge.rs:2369 —— 一条群消息被丢掉
kovi::log::error!("Yunxi Core reliable ingress closed: … action=drop", …);
// plugins/model/src/lib.rs:794 —— 可见的群消息没被接纳
kovi::log::error!("Yunxi Core visible group event was not admitted: … action=drop", …);
```

`bridge.rs` 里 `println!("[WARN]…")` 是 **0 处**、`kovi::log::*` 是 **41 处**——**宿主最核心的那一层全部用运维口径看不见的形状在报错**。

**建议**：两条通道收敛成一条；过渡期让 `deploy.yml` 的判据同时认两种形状。**只改可观测性，不改行为。**

### 5.2 core 没有日志出口，13/51 个 port 调用点吞错，13/20 个 store 零日志

三件事叠成一条**全链路静默**：

1. **core 无法报错**：`crates/yunxi-core` 全 crate 只有 2 处 `println!`（都在 bench/test 路径），没有日志设施——这是"平台无关"的代价，本身没问题；
2. **core 把错误吞掉或降级**：生产段 51 个 `services.<port>.<method>(…)` 调用点里 **13 个**用 `let _ =` / `.ok()?` / `.is_ok()` / `if let Ok(…)`，全在 `runtime/mod.rs`：

   ```rust
   // :2069 —— 读库失败 = "这一拍没想"（与"没东西可想"同形）
   let memories = services.memory.recall(&query).await.ok()?;
   // :2480 —— 她答应的回访，写失败就永远不发生
   let _ = services.open_loops.create(&draft).await;
   ```
3. **宿主承担日志责任，但多数 store 不打**：20 个 `*_store.rs` 里 **13 个零日志**，含
   `open_loop_store.rs`(1236 行)、`executive_store.rs`(2626 行)、`goal_store.rs`、`memory_trace_store.rs`、
   `affect_store.rs`、`relation_store.rs`；而 **sqlx 默认不打查询错误**（查了上游源码：
   `sqlx-core-0.8.6` 只在 TLS 证书路径有 `log::warn`）。

**后果**：`think_offline` 召回失败 ⇒ 她"这一拍没想"；`open_loops.create` 失败 ⇒ 她说过"我一会儿再问你"然后永远不回来。两者**零日志、零读数**。而 DB 连接池打满是**实际发生过**的
（`docs/known-issues-log-review-2026-09-12.md:69`：`pool timed out while waiting for an open connection`）。

**建议**：给 core 加最小的失败上报端口由宿主定期读出并打日志；退一步先让那 13 个零日志 store 各打一行 `[ERROR]`。**不要靠"每个调用点都记得处理"——13/51 已经说明那不可靠。**

### 5.3 前缀读数：定时任务投递被算成"旁路"

`model/prompt_prefix.rs` 的模块文档（`:11-18`）写着会话轮包含"**定时任务投递**"，且
"`wire_prompt_*` − `wire_prompt_conversation_*` = 旁路那一份"。而"是不是会话轮"由一张字符串清单决定（`:98-108`），
**清单里没有 `scheduled_task`**：

```rust
matches!(context, "group_chat" | "private_chat" | "group" | "private" | "group_chat_batch" | "private_chat_batch")
```

生产上真正走到记录点（`memory_query.rs:158`）的 context 只有三种：`group_chat`、`private_chat`、
**`scheduled_task`**（`reminders.rs:568` → `ModelGateway::complete` → `params_model_with_tool_access`）。

**后果**：① 会话轮桶**不含**定时任务投递（文档说含）；② 那条**相减读法不成立**——差值里混着定时任务，
旁路那一份被系统性高估。这条读数正是最近十几个提交用来决定"下一步优化哪里"的依据。

---

## 6. 网关与读数

### 6.1 熔断没有维度、没有重置入口、重启即归零

`provider_health::State` 是**一份**进程级状态，没有 (provider, 账号, 模型) 维度；生产侧只有健康检查与
后台概览两个读者，**没有任何写入/清除入口**（只有两个 `#[cfg(test)]` 的 reset）。
于是最新提交 `2b82ee97` 加的"切换账号"会撞上它：后台说"已经切到这一个；下一次取密钥就生效"
（`oauth_api.rs:191`，而 `oauth::load` 每次真读文件，这句是真的），但闸不知道换人了 ⇒ 新账号继续被挡
60s→120s→240s→300s。同时 `/api/model/test` 用自建客户端（`model_api.rs:359`）会返回"模型可用"，
**读数与行为矛盾**。

### 6.2 探活窗口过期时闸是整个打开（已复核确证）

```rust
// provider_health.rs:241-249
// 探活那条还在飞：其余调用继续挡下。窗口过后还没结论就再放一条，
if let Some(probing_until) = state.probing_until {
    if now < probing_until { return Some(suppress(&mut state, now, probing_until)); }
    state.probing_until = None;
}
None          // ← 对所有调用者都是"放行"，不是"再放一条"
```

注释承诺"再放一条"，实现是"全放"；既有用例
`the_breaker_lets_exactly_one_probe_through_after_the_cooldown` 只断言 `breaker_error().is_none()`——
**两种实现都会让它绿**（按 AGENTS §1.2，这一格没有网）。影响有界（最多放掉并发上限 4 条）。

### 6.3 被挡下的调用被计进 `calls`

```rust
// llm_trace.rs:262 —— record_entry 无条件按 purpose 计数，不看 outcome
let stats = purposes.entry(purpose).or_default();
stats.calls += 1;
if outcome != "ok" { stats.failures += 1; }
```

熔断挡下走 `record_suppressed`（`count_usage=false, outcome="suppressed"`），
而 `count_usage` 只门控 metrics 与 token、**不门控 purpose 统计**。于是事故期间 `#llm-trace` 的汇总行会写成
"Core 回复/规划：N 次调用（失败 N）"——**N 全部是"没出网"的**（举例：若挡下 412 次，它写"412 次调用（失败 412）"），
而同一份报告下方的列表里这些条目标着"未发出"，**同一份报告自相矛盾**。

### 6.4 持续 5xx/429 不进供应商健康层（复核后由"高"下调为"中"）

分片报成"高"，我复核后下调，理由是**代码里写明了这是设计决定**：

```rust
// utils.rs:3521-3523
// 终态拒绝（上游明确不收，重试也不会变）进供应商可用性那一层。
// 这是它**唯一**的写入点……可重试失败（5xx/429/超时）不进——它们会自己变好，接进去就是误报。
```

对**熔断闸**而言这个取舍是对的。**真实缺口在健康检查只有这一个输入**（`health_check/mod.rs:205-219` 就三条分支）：
上游持续 5xx（最常见的故障形态）时 `outage()` 恒 `None` ⇒ 每 5 分钟照旧 `[HEALTH] 系统运行正常`，
后台 `available` 恒 `true`；`metrics` 里也没有失败计数键（`LlmCalls` 成功失败一起加）。
这与上一轮 §1.2 的病同构：**"她哑了"这件事没有任何一行在说**。
**建议**：闸与结论拆开——闸继续只认 401–403，另养一个"任意原因的连续失败且此后无成功"的读数；补 `llm_failures` 指标。

### 6.5 另外四条（低）

- **取消的调用与预检拒绝不进轨迹**：`relation_evidence.rs:27` 的 8 秒外层 `timeout`、
  `memory_query.rs:1215` 的 `select!` 打断都在网关之外 ⇒ `record_*` 一个都不跑，
  这次调用在轨迹、用量、供应商连续段三处都不存在；而同族的"熔断挡下"专门有 `record_suppressed`——**口径不一致**。
- **整体超时掐断 SSE 正文按 `parse_error` 重试**：请求体恒定 `stream: true`，`request_timeout_secs`（默认 60）
  是**整体级**（含正文，查了 `reqwest-0.12.28` 的 `TotalTimeout` 语义），日志给的原因与事实不符。
- **attempt 读数失真**：失败恒写 `N/N`（哪怕只发了 1 次），挡下恒写 `0/0`。
- **汇总时间戳语义**：`outage().summary()` 的"（最近一次 …）"用的是最后一次**失败**时刻，却与 `suppressed` 并排，会被读成"最近一次挡下"。

---

## 7. 自主开口

### 7.1 被点名不再重新武装群聊开口——清旗标那行在生产不可达的分支里（已复核确证）

`conversation.rs:276-283`（`observe_inbound`，**没有**清旗标）对 `:308-312`（`observe_inbound_activity`，清旗标）：

```rust
// observe_inbound_activity 里才有这一行：
self.ambient_opening_spent = false;   // 有人重新点名她 = 新的一波对话开始
```

**我核过的可达性**：`observe_inbound_activity` 只能从 `yunxi/autonomous.rs:402` 的 `None =>` 分支到达，
那要求 `person_id: Option<PersonId>` 为 `None`；而唯一传 `None` 的包装函数（`autonomous.rs:333`）
带 `#[allow(dead_code)]`、**生产零调用**（全仓 grep：只有定义与测试）。生产走 `bridge.rs:5513` 的
`observe_inbound_from_person(…, person_id: PersonId)` ⇒ 恒 `Some` ⇒ core 的 `observe_inbound` ⇒ 不清旗标。

而三处文档都写"由 `observe_inbound` 清"（`conversation.rs:128`、`:383-384`、`:457-459`），
`e82b560e` 的提交信息也这么写——**那行从一开始就加错了函数**。

**触发与后果**：群里一波已评估过（`spent=true`）后，只要相邻消息间隔一直 < `AMBIENT_BURST_GAP`(90s)
（没有一次 90 秒空档），同波内的点名不再放行 ⇒ **该群只剩"被点名才说话"**，直到重启或出现一次 ≥90s 空档。
与 `db6bb51b`（"那个群从此只能靠点名说话"）**同一形态、换个触发条件**。

### 7.2 群级降温绕过置信/强度门槛（已复核确证）

```rust
// relation_evidence.rs:94 —— 群级只看 tone
pub(crate) fn cooling_signal(self) -> GroupCoolingSignal {
    GroupCoolingSignal::for_relation_evidence(self.evidence)
}
// 个人级同一个判定要过门槛并按强度缩放（:68-78）
if confidence < MIN_CONFIDENCE { return None; }   // 0.6
Some(step * strength * confidence)
```

提示词还**明确向模型承诺**低置信会被忽略（`:188`）。于是任意一条 `unfriendly` 判定——哪怕
`confidence < 0.6` 或**缺字段**（`parse_judgement` 用 `serde(default)`，缺 ⇒ 0.0 仍被接受）——
群级按**满权重 0.22** 计入；三个不同的人各一次 ⇒ 0.66 ≥ `GROUP_COOLING_SKIP_THRESHOLD`(0.6) ⇒ 该群开始跳过未点名抽样。
反方向同样漏：无法识别的 tone 一律归 `Neutral` ⇒ `Engaged` ⇒ **-0.10 回暖**，一份 `{}` 就能抹掉降温证据。
`group_cooling_enabled` 生产为 `true`（`bot.conf.toml:480`）⇒ **这是生产生效的误判通道**。

### 7.3 `autonomous_due` 拿平台时间戳与宿主墙钟比大小（待确认）

入站时间戳来自协议回包（`bridge.rs:3252` 的 `event.time`），出站时间是宿主 `Utc::now()`（`bridge.rs:4779`），
而两者在 `conversation.rs:486-491` 直接比大小。平台时钟快 δ 且 δ > 回复时延时，`last_outbound < last_inbound`
**恒真** ⇒ 私聊（`ambient_group_opening` 恒 `false`，是私聊唯一返回值）**第二拍彻底不触发**，群聊第二拍同样不兑现，且全程无日志。
**待确认**：生产上 QQ 端与宿主是否同机（同机则 δ≈0，退化为理论风险）。

### 7.4 两条低

- **主人决策记账早于提交**（`proactive_chat/mod.rs:1108-1111`）：`record_proactive_event(decision_key)` 在
  `submit_private_reach_out` **之前**落库，而后者 `Ok(false)` 的每条路都是瞬时/环境故障 ⇒ 一次抖动让主人关怀停 3 小时（`main_admin_decision_interval_secs` 默认 10800）。
- **512 会话淘汰会顺手丢掉在飞租约**（`autonomous.rs:380-385`）：那一轮被整个丢弃（不投递、不结算）。
  可达性很窄（需在一个租约内 511 个其它会话各被 touch 一次），故列低。

### 7.5 文档漂移（低）

`yunxi/mod.rs:131` 写"默认只影子观察（`silence.group_cooling_enabled = false`）"，
实际默认 `true`（`silence.rs:82`，且 `:139` 有用例断言为 true），生产 `bot.conf.toml:480` 也是 `true`。
**读代码的人会以为 §7.2 那条判据没生效**——它正是 §7.2 的现场前提。

---

## 8. 数据层：两条会静默咬人的

### 8.1 `kovi_bot_reminders` 的补列语句被**删掉**了（回归，已复核）

建表里有 `kind` / `payload`（`reminders.rs:199-202`），补列只覆盖 `delivery_key` /
`delivery_started_at` / `delivery_message_id`（`:225-238`）。git 证据（我亲自跑的）：

```text
$ git log --oneline -S "ADD COLUMN IF NOT EXISTS kind TEXT" -- plugins/model/src/reminders.rs
7bb78e17 增加定时任务      ← 删除
057ffcb6 增加定时任务      ← 添加
$ git show 7bb78e17 -- plugins/model/src/reminders.rs | grep '^\-.*ADD COLUMN IF NOT EXISTS'
-        "ALTER TABLE kovi_bot_reminders ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'message'",
-        "ALTER TABLE kovi_bot_reminders ADD COLUMN IF NOT EXISTS payload JSONB NOT NULL DEFAULT '{}'::jsonb",
```

**后果**：若库里的表是 `7737755e`（2026-08-22，早于这两列）那一版建的，`CREATE TABLE IF NOT EXISTS`
是空操作、补列又不存在 ⇒ 这两列永远不出现，`reminders.rs:1222` 的 `SELECT … kind, message, payload …`
直接 `42703`（**响亮失败，不涉及数据损坏**）。
**同类前科**：`world_model_store.rs:123-128` 记着同一形状在 2026-09-18 真炸过（`column "reaffirmation_count" does not exist`）。
那次是补上 ALTER，**这次是删掉**，所以是回归。（**待确认**：是否真有这样一个库——没连库；代码层面的缺陷是确定的。）

### 8.2 三张核心表有第二份建表清单，且已漂移（已复核）

`memory_migration.rs:2205-2224` 的测试夹具自己建 `yunxi_persons` / `yunxi_external_identities` /
`yunxi_memories`，与正本（`identity_store.rs:1722-1749`、`memory_store.rs:44-59`）**连同一个 `DATABASE_URL`**，
两边都是 `CREATE TABLE IF NOT EXISTS` ⇒ **谁先跑谁定形状**，而夹具收尾只 `DELETE` 行、从不下表。

| 表 | 夹具缺什么 |
|---|---|
| `yunxi_external_identities` | `created_at`、两列 `COLLATE "C"`、两条 CHECK、`REFERENCES yunxi_persons(id) ON DELETE CASCADE`（正是 `identity_store::validate_schema` 逐项强校验的东西） |
| `yunxi_memories` | `subject`、`source`、`tags` 的 `DEFAULT '[]'::jsonb`、四条列 CHECK + 一条 scope 配对 CHECK |

**这正是 AGENTS.md §1.0 已经立过规矩的坑**（"清单只能有一份……修法是让第二份不存在（改成委托）"）。
§1.0 修的是 `identity_store` 自己那份，**这三张表是残留的第二份**。
CI 目前绿是因为 identity/memory 用例排在夹具之前、正本先建（顺序结论来自分片对 `ci.yml` 步骤号的读取，
我没有逐行复核），而按文档方式**单跑**那条 `--ignored --exact` 门禁就会把库塑造成错的形状，且**再无修复路径**。

### 8.3 索引两条（中 / 低）

- **记忆维护轮无可用索引**（`memory_store.rs:364-372`）：`ORDER BY COALESCE(strength_updated_at, created_at)`
  是表达式，任何 btree 都不供序；而 `importance > 0 AND importance < 70` 基本不筛掉多少行 ⇒ 每批对接近整表排序求值，一轮 8 次。建议补表达式索引（最优形态需真库 `EXPLAIN`）。
- **判定账本**（低）：`yunxi_verifier_verdicts` 既缺 `(verdict, occurred_at)` 索引，也**全仓没有任何保留期清理**——
  另外四本账（`wire_audit`/`replay`/`dialogue`/`memory_recalls`）都是"保留期索引 + 接线的 prune"，**它是唯一的例外**。

---

## 9. OAuth 新子系统

**先说好的**：`state` 校验、PKCE 绑定、30 分钟过期、单次消费都**真的做到位了**；PKCE 把
"拿到 state 也换不出凭据"钉死了（兑换用服务端保存的 verifier，代码里用 RFC 7636 附录 B 的向量钉住算法）；
`oauth.json` 落在 0700 的 `runtime/`、新建即 0600、每次写完再收权限；对外只序列化 `AccountSummary`
（结构体里没有 `api_key`，有专门用例断言整段响应找不到 key）；删除/切换按 id、前后端口径同源；
旧格式兼容用 `#[serde(untagged)]` 且刻意不给 `accounts` 加 `default`（否则任何 JSON 都会落进新格式）。
**问题全在落盘的写入/错误通道上。**

### 9.1 凭据写入不是原子的（中，已复核）

```rust
// oauth.rs:505-517
options.write(true).create(true).truncate(true);   // ← 打开即清零
...handle.write_all(&body)...                     // ← 失败时文件已是 0 字节/半截
```

`O_TRUNC` 在**打开那一刻**就清空，与后面写成功与否无关。后果两条：
① 一次失败的"添加账户"会把同一文件里的**其它账号一起清掉**（`oauth.json` 不在任何备份名单里）；
② `resolved_api_key()` 在**每次模型调用**都要重读这个文件，写入窗口里那次调用会读到
`CredentialFile::default()`（`:487-489` 把空文件当"没有凭据"）⇒ 偶发的"未配置主模型密钥"。

**这是仓库已有的约定没跟上**：`admin/config_api.rs:1356` 的 `write_atomically_private` 与
`group_access.rs:206-210` 都是同目录 `tmp.<pid>` + `rename`，注释还专门解释了"文件从出现的第一刻就是 0600"。
**建议**：照抄同形状，写一个 `oauth.json.tmp.<pid>` → 0600 → `rename`。

### 9.2 读路径把"文件坏了"吞成"没有凭据"（中，已复核）

```rust
// :539 每次模型调用取密钥都走这里
let file = read_file_at(path).ok()?;
// :556 GET /api/oauth/providers 走这里
let Ok(file) = read_file_at(path) else { return Vec::new(); };
```

`read_file_at` 对"不存在/空文件"返回 `Ok(default())`，对"读不了/解析不了"返回 `Err`——
两类在**读路径**上合流成同一个 `None`。后果：`resolve_api_key_with` 静默降级到环境变量（**密钥来源换了，没有一行日志**）；
面板显示"这台机器上没有凭据"（**文件坏掉时这句话是错的**）；而唯一的报错点在被坏文件挡住的**写路径**上，
要一次完整 OAuth 往返之后才出现。`oauth.rs` 的 15 条用例里**没有一条喂过坏文件**。
**建议**：类型上分开"没有凭据"与"读不出来"，读失败时至少节流打一行 `[ERROR]`，面板加 `credential_error` 字段。

### 9.3 缺密钥的诊断语不提 `oauth_provider`（中）

`config/server.rs:241-248` 的 `missing_api_key_message` 只说 `server.api_key` 与 `api_key_env`，
而解析顺序是 **`api_key` → OAuth → `api_key_env``**——`oauth_provider` 恰好是唯一没被提到的一路。
`[HEALTH]` 每 5 分钟打一次、模型调用每次都把这句当失败原因返回 ⇒ **把运维引向错误的方向**（该看的是 OAuth 面板）。

### 9.4 其余四条（低）

- **`state` 的"一次性"在兑换失败时不成立**（`:846-849` `restore_pending`）：可被反复提交到匿名回调端点，
  每次都会触发一次出网 POST（PKCE 保证换不出凭据，所以只是添乱 + 与文档不符）。建议要么改文档、要么给 `attempts` 计数。
- **`POST /api/oauth/complete` 回显 `anyhow` 原文**（`oauth_api.rs:157-159`，含绝对路径与 OS 错误），
  与同文件另三处用 `ApiError::internal` 的纪律不一致。
- **自动备注重名**（`oauth.rs:566-571` 用 `len()+1`）：删掉中间那个再加会重名，前端只能靠时间分辨。
- **读改写无互斥**（`:599-622` 等四处）：无锁、无版本比对；可达性未经证明（窗口只有几十微秒），标待确认。

---

## 10. 低危与结构性问题

### 10.1 Core 的授权模型生产上从未被配置

`ActionArbiterConfig::default()` 把 `authorization` 设为 `AuthorizationPolicy::allow_all()`
（`arbiter.rs:879`）；而唯一的生产构造点 `bridge.rs:1969`（`run_bridge` 内，非测试）只调
`.with_capabilities(...)` 与 `.with_execution_timer(...)`，**从不调 `.with_authorization(...)`**——
另外 7 处构造点全在 `bridge.rs` 的 `mod tests`（5933 行之后）。
于是 `allow_speak` / `allow_act` / `allowed_actors` / `allowed_people` / `allowed_conversations` / `owner`
这六个开关在生产上**恒为默认值**（即全部放行），而它们都有测试证明"能用"。

**这不是越权**：`permits()` 里有一条**无条件**的领域规则仍然生效——
`ActionScope::Person(person_id)` 要求 `action.actor() == Some(person_id)`（`arbiter.rs:789-793`，注释说明它以前只在 QQ 适配器里判）；
宿主也有自己的白名单/拉黑层。**问题是这套机制给出了虚假的保证**：
仓库为它写了 `deny_all`、`with_allowed_*` 与多条用例，却没有任何一条生产路径会把它们接上。

### 10.2 `check-oauth-accounts-ui.mjs`：451 行的真断言检查，没有任何 runner

`scripts/check-oauth-accounts-ui.mjs` 把 `index.html + app.js` 装进 jsdom、配假服务端、
用真点击驱动并断言真 DOM（出口码 0/1/2 齐备）——**但 `.github/workflows/ci.yml` 与
`scripts/ci-local.sh` 里都没有它**（grep 为空）。它需要手工 `npm install jsdom`，
而仓库不装 `node_modules`。

现有门禁覆盖不到它：`ci-check-wired.sh` 只管 `crates/yunxi-core` 的 `pub` 项，
`ci-check-config-readers.py` 只管配置键。**这属于仓库自己认定的一类缺陷（"机制存在、没有任何东西会跑它"）**，
建议要么接进 CI（加一步装 jsdom），要么在 `AGENTS.md` 里明确它是手工工具。

### 10.3 名额"确认"不绑定预留（中，来自消息管线分片）

```rust
// group.rs:2054-2063 —— 确认按「最近一条未确认」，与是谁发的无关
if let Some(slot) = state.visible_replies.iter_mut().rev().find(|s| !s.confirmed && s.at <= now) { s.confirmed = true; }
// group.rs:2016 —— 归还却按精确 at 绑定
state.visible_replies.retain(|slot| slot.at != at || slot.confirmed);
// message_transport.rs:227 —— 只要平台受理了一条群消息就调用，不区分是谁预留的
```

于是"任何不经名额预留的群消息发送成功"（`#禁言`/`#系统信息`/`#健康检查`/表情库命令回执、
`send_sys_info`、主动消息/提醒、Core 投递）会替**在途但没有发出去**的那一轮把名额钉成已用，
而 `confirmed` 的槽不受 30 秒 TTL 管 ⇒ 整个 `reply_rate_window_secs = 600` 内被算作一条真实回复，
下一次回复还要再等 150 秒。**建议**：确认也带 token（预留时取号），控制面直发不确认任何槽。

### 10.4 未确认名额的 30 秒 TTL 是惰性清理（低）

`UNCONFIRMED_REPLY_SLOT_TTL` 只在 `reserve_visible_reply_slot`（`group.rs:2231-2233`）里执行；
读侧 `group_reply_budget_available_now`（`:1859-1880`）与 `prune_interjection_states` 都不认它，
所以 TTL 的实际生效上界是 `min(rate_window, 下次预留时刻)` 而不是 30 秒。
**建议**：抽成 `prune_stale_slots(state, now)`，让读侧也调。

### 10.5 视觉缓存指纹在 async 线程上同步解码整图（低-中）

`vision_router.rs:218`（`async fn analyze` 体内）调 `analysis_cache::key(...)`，
而 `key()` 为了算指纹会**完整 base64 解码**每张图（`analysis_cache.rs:44-45`），GIF 还要**转码成 PNG**
（`image_security.rs:369-373`），上限 `MAX_TOTAL_VISION_IMAGE_BYTES = 20 MB`。
而**同一段解码在分析路径里是刻意塞进 `spawn_blocking` 的**（`vision_router.rs:65-67`）——
于是同一张图被解码两次，其中一次在 async worker 上同步做。
**建议**：先解码一次再把字节喂给 `key()`，或至少把 `key()` 也放进 `spawn_blocking`。

### 10.6 门禁盲区的实测规模（给下一次评审用）

`ci-check-wired.sh` 自己写明了一个盲区："引用计数**不区分生产与测试**：只要有引用就算'接线'"。
我写了个精化版（剥掉 `#[cfg(test)]` 块后再数跨文件引用）量了一下：

- core 里**179** 个公开项在生产代码里没有跨文件消费者；
- 其中 **86** 个已被 `wired-baseline.txt` 冻结，**93 个不在基线里**（跨文件只被测试引用）。

这 93 条**性质是混合的**（我抽查了三条）：多数是"只有测试用的 getter/构造器"
（如 `last_inbound_at` @ `conversation.rs:213`、`empathy` @ `expression_drive.rs:654`），**无害**；
少数是真没被消费的机制（`allow_speak` / `allow_act` @ `arbiter.rs:690`，正是 §10.1 那条）。
**建议**：要么把这 93 条显式记进基线并写明口径，要么把门禁的引用计数改成区分测试——现状是"数不清"。

---

## 11. 上一轮"已修"项的复核结论

**逐条对上代码、都真修了**：`health_check` 读 `outage()`（`:208`）；`probe_core_storage` 真的用
`to_regclass` 求证两张表（`:26-44`）；`status_api` 真的暴露 `available`/`unavailable_reason`；
`record_call_success` 里 `state.suppressed = 0` 在；`record_suppressed` 真的 `count_usage=false`；
`is_provider_rejection` 真的收窄到 `401..=403`；`with_purpose` 的 11 个站点逐个核过
（`decision_shadow_ask.rs` 的标签确实包在 `spawn` **里面**；`crates/yunxi-core` 生产代码里**没有**
`tokio::spawn`，core 那条路不会被 spawn 吃掉）。此结论仅限上述网关/健康检查修项。**补回的心智评审发现一个例外：上一轮 #26 并未实现生产端存量超限自愈。** `PostgresMindStore::get()` 先 `value.validate()?`，存量 17 条证据在读端被拒，无法到达 `revise()` 的 `while`。当前写路径不会产生该存量，因此这是潜伏兼容问题，而非现网故障证据。

**但发现两条同族残留**：
- §6.4 的健康检查仍是单一输入（上一轮 #1/#7 修的是"密钥在不在"与"记忆读数失败静默归零"，5xx 那一路没覆盖）；
- §7.1 与 `db6bb51b`/`c9c1f483` 同族，只是换了个触发条件——**说明那两次是逐个修症状，没有把"旗标清在哪条分支上"这件事做成判据**。

---

## 12. "看着可疑但其实是好的"（本轮核过、确认没问题，下次不必再查）

| 可疑点 | 结论与证据 |
|---|---|
| 7 处 `#[allow(clippy::await_holding_lock)]` | 全在测试里，且都写明理由（进程级全局的跨用例串行锁） |
| `group:`/`direct:` 键口径 | 四处解析**语义一致**；`identity_store` 三处裸整数解析的都是**人物** id（人物 id 本来就是裸整数），会话走 `split_part(external_id,':',3)` |
| 群聊回复额度"预留了没归还" | 有兜底：`UNCONFIRMED_REPLY_SLOT_TTL = 30s` 清未确认预留（`group.rs:2229-2233`），已确认的按 `rate_window` 滑走（§10.4 说的是读侧不认它，不是没兜底） |
| `send_guard` 退避会不会永久锁死 | 不会：`blocked_until` 到期自然放行，且管理员解禁有 `clear()` 入口 |
| `InterjectionAttempt` / `CommittedOutgoing` / `IncomingAdmissionGuard` 的 Drop | 有效兜底；`recall::begin_reply_locked` 的 recalled 早退也自己补了 `finish_locked`（`:97-100`）——**正是 §4 缺的那一步的正面例子** |
| 30 个进程级缓存的无界增长 | 逐个核过，都有清理路径或硬上限 |
| `proactive_chat` 的每日配额"只增不减" | 不成立：`day_key` 不匹配即 0，写侧 SQL 也 `CASE WHEN day_key = EXCLUDED.day_key THEN +1 ELSE 1 END`，且落库（跨重启保留、跨天复位） |
| `energy_level < 5 \|\| social_confidence < 4` 这类闸 | 默认 7/6 且 `natural_mood_drift` 会 `move_toward(…, 6)` ⇒ 自愈 |
| `conversation_coordinator.rs:438-456` 返回已释放的 `reservation_id` | 安全：`release_incoming_locked` 三重比对 + `incoming_sequence` 单调不复用 |
| 后台鉴权与脱敏 | 路由分层清楚（只有登录页/静态资源/登录接口/OAuth 回调匿名）；token 常量时间比较且处理了"长度差 256 倍数"的边角；`is_secret_key` 关键词表与实配键逐个对过**没有漏网**；`.env` 不在可管理文件清单里 |
| `oauth.json` 会不会被日志/接口带出 | 不会（只序列化 `AccountSummary`，有专门用例断言响应里找不到 key） |
| `cargo audit` 红 | **网络故障**（拉不到 GitHub advisory 库），不是代码问题；缓存库跑 = 仅 1 条已豁免 |
| CI workflow 的安全性 | 加固得好：action 全部钉 SHA、`permissions: contents: read`、deploy.yml 首步即 `exit 1` 守卫、诊断工作流对 QQ 号/昵称掩码 |
| 测试是不是"假测试" | 抽查了最近三次闸门修复（`db6bb51b`/`c9c1f483`/`f660c5ed`）的用例：都带**变异描述**；`f660c5ed` 修的还是一个偶发红的时序型断言（改成显式停止旗标），方向正确 |

---

## 13. 建议的处理顺序

按"后果 × 修复成本"排：

1. **§4 排空路径补 `finish_reply`**（或给 `active_generation` 上 RAII 凭据）——本轮唯一的高，且是"群里不再回话"级别。
2. **§8.1 恢复那两条 ALTER**（一行的事，防提醒功能整体 `42703`）；**顺手**把 §8.2 的夹具改成委托（两者同源，与 AGENTS §1.0 同一个规矩）。
3. **§7.1 把清旗标那行移到 `observe_inbound`** + 补一条"已消费的一波 → 点名 → 同波旁听 → 应当 due"的用例（按 §1.2 做变异验证）。
4. **§9.1 凭据写入改 tmp+rename**（仓库已有两处同形状可抄），并给 §9.2 的读路径加一次可见报错。
5. **§5.3 把 `scheduled_task` 加进会话轮清单**（或改文档与读法）——它决定下一步优化方向。
6. **§5.1 收敛日志通道**（只改可观测性）——让运维那条健康线第一次覆盖全量。
7. **§6.2 探活窗口改成"再放一条"** + 补一条真能抓住的断言（现有用例对两种实现都绿）。
8. **§5.2 给零日志的 store 补错误日志**（可作为给 core 加失败上报端口的第一步）。
9. 其余（§6.1 熔断维度与重置入口、§6.4 健康检查的第二输入、§6.3 汇总口径、§7.2 群级置信门槛、§8.3 索引、§10.1~§10.6）按排期做。

---

## 14. 附：可复现命令

```bash
# 机器层基线（13 组 + 98 条真库门禁）
scripts/ci-local.sh
# 供应链（本机缓存库；无网络）
cargo audit --no-fetch

# §5.1 两套日志通道的站点数
for lv in INFO WARN ERROR; do printf "%s %s\n" $lv "$(grep -rn "println!(\"\[$lv\]" --include='*.rs' plugins crates | wc -l)"; done
grep -rn "kovi::log::\(info\|warn\|error\)!" --include='*.rs' plugins/model/src | wc -l
# 格式正本
sed -n '14,36p' ~/.cargo/registry/src/*/kovi-0.12.7/src/logger.rs
# 运维口径依赖行首标记
grep -n "grep -cE" .github/workflows/deploy.yml

# §5.2 宿主各 store 的日志量（13 个为 0）
for f in plugins/model/src/yunxi/*_store.rs; do echo "$(grep -c 'log::\|println!' $f) $f"; done

# §8.1 补列语句的增删史
git log --oneline -S "ADD COLUMN IF NOT EXISTS kind TEXT" -- plugins/model/src/reminders.rs

# §10.6 门禁盲区：剥掉 #[cfg(test)] 后数跨文件引用（脚本见评审记录）
#   → core 179 个无跨文件生产消费者 = 基线 86 + 盲区 93
```
