# kovi-bot 全量代码评审（2026-09-24）

> **状态：** 评审记录 · 2026-09-24 · 基线 f6626d1；8 路并行评审 + 真机日志取证；含已修项与未修项

**评审对象**：`crates/yunxi-core`（114 文件 / 100,077 行）与 `plugins/model`（175 文件 / 175,893 行），
合计 **276k 行**。`apps/yunxi-cli` 只在为宿主行为提供证据时引用。

**触发这次评审的不是例行巡检，是一次真机故障。** 先看日志（本文 §1），再由日志指向的
子系统决定评审分片（§2）。所以本文的顺序与别的评审记录相反：**故障在前，代码在后**。

**方法**：

1. **真机取证先行**：`journalctl -u kovi-bot`（近 7 天 27,912 行）、DeepSeek 账户余额接口、
   `systemctl is-active`、生产 release 的 `REVISION`。结论见 §1。
2. **机器层基线（我亲跑）**：`scripts/ci-local.sh` 全绿——12 组步骤 + **52 条真库门禁**，
   所以本文不报格式、lint、编译、缺门禁用例名这类问题。
3. **8 个并行评审员按模块分片深读**，每人独立取证、逐条给 `file:line` + 触发路径 +
   可观测后果，并单独列出"看着可疑但其实是好的"。
4. **判据**：只收能指到具体代码路径的缺陷。风格、命名、格式、"可以更清晰"一律不收。
   每条修复都按 AGENTS.md §1.2 做变异验证（把实现改错，确认用例真的红）。

---

## 1. 真机日志：一次已经持续两天的全站不可用

### 1.1 事实

当时线上还是 `[ERROR]` / `[WARN]`。PR #34 之后 Kovi 的 logger 写 `[Error]` /
`[Warn]`，info 不再带级别标签；重跑请用 `scripts/log-problem-pattern.sh`
（`grep -iE '\[(WARN|ERROR)\]|panicked'`，不要 `^`，journal 行带 `kovi-bot[PID]:`）。

```text
$ journalctl -u kovi-bot --since "3 days ago" | grep -oE "\[(ERROR|WARN|PANIC)\]" | sort | uniq -c
   1219 [ERROR]
    157 [WARN]

$ journalctl -u kovi-bot --since "3 days ago" | grep -E "\[ERROR\]" | 按行归并
    704 + 348 + 51 + 23 + 16 + 12 + 11 + 11 + 10 + 9 + 8 + 8 + 6 + 1
    = 1,218 行全是同一句：模型请求返回 HTTP 402 Payment Required: 余额不足
      （剩下 1 行是"截图分析失败：本地 Intrinsic 不支持视觉"）

$ 按日
    362  Sep 23
    844  Sep 24（采样的那一刻仍在增长，21:37:44 还在打）
```

余额接口（用生产密钥在本机直接问上游，不经过机器人）：

```text
$ curl -s https://api.deepseek.com/user/balance -H "Authorization: Bearer $BOT_API_TOKEN"
{"is_available":false,"balance_infos":[{"currency":"CNY","total_balance":"-0.02", ...}]}

$ curl -s -o /dev/null -w "%{http_code}" https://api.deepseek.com/chat/completions ...
402
{"error":{"message":"Insufficient Balance ..."}}
```

**结论：账户余额 −0.02 元，上游对每一次调用都拒绝。她的模型能力为零已经两天。**

### 1.2 为什么两天没人发现——这才是本文真正要解决的问题

故障本身是运维问题（余额），但**"故障被自己的重复淹掉"是工程问题**，而且有三条独立的成因：

| # | 成因 | 证据 |
|---|---|---|
| ① | **健康检查只问"密钥字符串在不在"** | `health_check/mod.rs` 的 `server_config.resolved_api_key().is_none()` —— 余额为负时它有值，于是每 5 分钟照旧打印 `[HEALTH] 系统运行正常`，两天打了近 600 次 |
| ② | **没有任何跨调用的"供应商挂了"状态** | `round_trip_model_request` 把"终态拒绝"只写进一行 `warn!` 的实参里，函数返回即丢；下一次调用与第一次完全等价 |
| ③ | **同一条错误被每个调用点各说一遍** | 网关一行 WARN + `model_error()` 一行 `[ERROR]` + 调用方一行 `[UNRESOLVED]`；`reflection_unresolved` 每 5 分钟 × 5 个作用域各来一次 |

三条叠加的结果：**1,219 行里没有一行在说"她哑了"**。

---

## 2. 分片与产出

| 分片 | 覆盖 |
|---|---|
| A | `runtime/`（19,196 行）——只查两次评审之后新增的 24 个提交与"声称已修"复核 |
| B | `mind/` + `motivation/` + `thought.rs` + `impulse.rs` |
| C | `memory/` + `memory_trace.rs` + `identity.rs` + `calibration.rs` + `confidence.rs` |
| D | `executive/` + `action/` + `verifier.rs` + `task_entry.rs` + `asset.rs` + `expression*.rs` + `proactive.rs` |
| E | 模型调用路径（网关、错误分类、重试、密钥） |
| F | 消息管线（群/私聊/中断/等待室/合并） |
| G | Core↔宿主适配与可观测（`yunxi/`、`metrics`、`health_check`、`admin`） |
| H | 安全与信任边界（SSRF、白名单、后台、密钥） |

---

## 3. 发现总表

严重度：**高** = 会导致错误行为、数据损坏或验收失真；**中** = 特定条件下失效或长期误导；
**低** = 潜伏、影响面小。

### 3.1 已修（本轮）

| # | 严重度 | 位置 | 问题 | 修法 |
|---|---|---|---|---|
| 1 | 高 | `health_check/mod.rs` | 健康检查对模型不可用完全无感，两天报"正常" | 新增 `model/provider_health.rs`：终态拒绝 → 连续段 → `outage()`，健康检查读它 |
| 2 | 高 | `model/utils.rs` | 终态错误没有跨调用状态，定时路径永远空转 | 网关唯一出网口记录终态失败；熔断 + 半开探活；挡下的调用按窗口汇总 |
| 3 | 高 | `model/utils.rs` | 每次失败两行日志且无去重，故障被自己的重复淹掉 | `ModelCallFailure{ message, already_reported }`：供应商层报过的，调用方不再报 |
| 4 | 中 | `model/utils.rs` | 熔断的终态集合过宽（任何非可重试 4xx） | 收窄到 `401..=403`，400/404/413/422 不算"供应商不可用" |
| 5 | 中 | `model/provider_health.rs` | "半开"实为全开；`suppressed` 跨故障段不归零 | 显式 `probing_until` 只放一条探活；成功时归零 |
| 6 | 中 | `model/llm_trace.rs` | 被挡下的调用不进轨迹 → `#llm-trace` 读成"她没调用过模型" | 新增 `record_suppressed`：进轨迹、不进用量与 token |
| 7 | 中 | `health_check/mod.rs` | 记忆读数失败时静默归零，探针只 `SELECT 1` → 第二条"报正常"的路径 | 探针改为求证 `yunxi_memories` / `yunxi_memory_embeddings` 存在；三个读数失败进 `errors` |
| 8 | 中 | `admin/status_api.rs` | 概览页只报 `has_key`，看不到可用性 | 增 `available` / `unavailable_reason`（与 `[HEALTH]` 同源） |
| 9 | 高 | `yunxi/task_runner.rs` · `admin/task_api.rs` | 人点的 `/api/tasks/run-due` 被记成 `RunTrigger::Automatic`，"自发起"验收可被一次点击伪造 | 触发来源显式传参：维护轮 `Automatic`、人点入口 `Manual` |
| 10 | 中 | `yunxi/release_gate.rs` | `inconclusive`（安静期）被当成"失败判定"，闸门长期假红 | 只把 `fail` 计入阻塞；`inconclusive` 单列、不阻塞 |
| 11 | 中 | `.github/workflows/ci.yml` | SSRF 门禁没接 `ci-assert-tests-ran.sh`，改个名字就能静默变成 0 条测试 | 按同级步骤包上断言脚本，并加进命名空间核对 |
| 12 | 高 | `memory/consolidation.rs` | 偏好的**符号**被 `.abs()` 抹掉："他不喜欢 X"写成正偏好 | 方向取读数的符号，幅度仍由证据给 |
| 13 | 中 | `image_security.rs` | GIF 转码没有像素上限，几百字节的 GIF 换 ~484 MB 峰值内存 | 解码前按头部尺寸判 `MAX_DECODABLE_PIXELS` |
| 14 | 低 | `config/server.rs` | 环境变量来的密钥不 `trim`，配置错误被报成"网络"错误且不重试 | 两条来源都 `trim` |
| 15 | 中 | `yunxi/mind_runtime.rs` | 立场查重"问不出来"与"模型说 different"同形，且零日志 | 三态 `StanceDuplicateVerdict`，`Unavailable` 单独告警 |

> 15 条全部走完 fmt / clippy / workspace 测试 / 门禁脚本，并各自独立提交；
> 其中 14 条带 `AGENTS.md §1.2` 的变异验证（把实现改回错误版本、确认用例变红、再恢复）。

### 3.1.1 第二轮（用户点名的两条）

| # | 严重度 | 位置 | 问题 | 修法 |
|---|---|---|---|---|
| 16 | 高 | `yunxi/mind_runtime.rs` | "反思不值得"时不写 `last_reflections` ⇒ `reflection_due` 恒真 ⇒ 每个会话作用域每 5 分钟重问一次未了结判定，**永不停止**。真机三天：反思真的跑完 **43** 次、"不值得"被跳过 **1,576** 次（37:1），其中 `reflection_unresolved` 的网关调用 **686** 次（占全部调用 31%）。代码里那句"节流不用另加：每作用域每小时一次"与实现不符 | `record_reflection_success` → `record_reflection_attempt`（"看过"就记，不是"跑完"才记），`Ok(None)` 那一支补记账 |
| 17 | 中 | `yunxi/decision_shadow_ask.rs` · `model/semantic.rs` | **54% 的模型调用在 `#llm-trace` 里是 `unlabeled`**（2,195 次里 1,187 次），翻日志对出来两个来源正好分完：shadow 提问 613 次、消息理解 574 次 | 两处都包上 `with_purpose`，并登记进 `EXPECTED_PURPOSES` |
| 17a | — | 同上 | shadow 提问的调用在 `kovi::tokio::spawn` **里面**，而 `with_purpose` 走 tokio 的 task-local，**task-local 不跨 spawn 传递**——在外层包等于没包 | 标签包在 spawn 内部（这条值得单独记：它让"打了标签"与"标签生效"变成两件事） |

### 3.1.4 更正与第六轮

**更正（2026-09-25）**：第五轮那条提交信息写着「真机三天：反思跑完 43 次、失败 53 次——失败的比成功的还多」，
并把原因归到「自我看法表溢出」。**两句都不对**，是这一轮逐条量出来才发现的：

- 43 与 53 **来自不同的天**：53 次失败**全部在 09-22**，反思跑完的 43 次全在 09-23/24
  ——也就是说，「有反思真正跑起来的那两天，失败是 0」；
- 失败的真正原因是**单条看法的证据条数**超限（`self belief evidence contains too many items: 17, maximum 16`），
  而那件事**早就被发现并修过**（§9.146/§9.147；`self_model.rs` 里那条用例的注释写着「7 天 64 次」）。
  我把一个**已修问题**的旧日志当成了现网故障。

错法值得记下来：**我把三天的总数直接当成了一天的现象，没查时间分布就下了因果结论**——
与 AGENTS §3 那条「先确认两次观测来自同一份代码」同族，这次是同一个量的两个不同时段。
第五轮的**代码改动仍然是对的**（失败路径不记账确实是口子），但它是**潜伏**修补，不是止血。

| # | 严重度 | 位置 | 问题 | 修法 |
|---|---|---|---|---|
| 26 | 中 | `mind/self_model.rs` `revise` | 滚动窗口只丢**一条**，挡不住**已经超限**的存量：一条存了 17 条的自我看法，削到 16 → 纳新 → 又是 17 → `validate()` 报错 ⇒ **那条看法永远修订不了**，而 `assembled()` 的校验让整轮反思失败，**不会自愈**。既有用例只覆盖了「正好在边界上」（16 → 16），这一格是空的 | 改成 `while` 削到窗口以内再纳：存量超限一旦被读到就自己收敛回去（与 `MemoryQuery::new_truncating` 同一条口径）|

> 变异验证：`while` → `if` ⇒ **新用例红、既有那条绿**，证明这一格此前确实没有网。

### 3.1.3 第四、五轮

| # | 严重度 | 位置 | 问题 | 修法 |
|---|---|---|---|---|
| 22 | 高 | `model/recall.rs` + `tracked_send.rs` | `TransportIndeterminate`（**可能已经送达**）被两个包装压成一个 `bool`，而三个直发重试环只看这个 `bool` ⇒ 对一条可能已送达的消息**再发一遍**，同一条可见消息投递 2–4 份，并补一句假失败回执。`message_transport` 自己的注释写着 indeterminate 语义存在的目的就是 *prevent an automatic duplicate send*——它被这一层 `bool` 抵消了 | 分类一路带到决策点；三个环收敛到同一个 `retry_tracked_send`（成功即回 / **不确定即停** / 确定失败才重试）|
| 23 | 中 | `model/send_guard.rs`（第三轮） | 首档退避实为 60 秒，而档位表写的是 30s 起 | 见 §3.1.2 |
| 24 | 中 | `mind_runtime.rs` `process_next_reflection`（第五轮） | 反思**失败**时不写 `last_reflections` ⇒ 下一拍（5 分钟后）原样重跑同一个作用域——**这是潜伏的口子，不是当时的现网故障**（见 §3.1.4 的更正）| 记账从「跑完」挪到「出队」：成功、失败、两条刻意提前返回统一算「看过」|
| 25 | — | `model/utils.rs` 的测试（第五轮） | 第一轮那条端到端验熔断的用例**没占替身那把串行锁** ⇒ 全量 `--workspace` 跑时偶发被并行用例的替身接走请求、连接计数对不上；单跑必绿 | 加 `lock_serialization_for_real_gateway_tests()`，连跑 5 次全绿 |

> 第 25 条是**我自己上一轮引入的**；同一轮还抓到一条我自己写的假测试（第一版用例走的是成功路径，把记账搬回原处它照样绿）。两条都记在这里，不藏。
### 3.1.2 第三轮：投递记账（"同一条消息答两遍"那两条里落在记账上的那一半）

| # | 严重度 | 位置 | 问题 | 修法 |
|---|---|---|---|---|
| 18 | 高 | `model/message_transport.rs` | **记账写在 `?` 之后**：平台拒绝时 `request_api_response` 回的是 `Err(Rejected)`（kovi 只在 `status.to_lowercase() == "ok"` 时给 `Ok`），`?` 直接返回 ⇒ 那句 `record_rejection` **永远走不到** ⇒ Host 链路的退避账从不武装，被禁言时仍反复尝试发送 | 记账搬到 `?` 之前，抽成收 `api_tx` 的自由函数 |
| 19 | 高 | 同上 | 唯一"看起来能记账"的那一支比的是 `response.status != "ok"`（**大小写敏感**）：平台回 `OK`/`Ok` 时它成立 ⇒ 一次**成功**的发送给整群压上 60 秒退避，随后非管理员的消息被静默跳过 | `Ok` 那一支直接记成功，不再比字符串（那条判据 kovi 已经判过一次） |
| 20 | 中 | 同上 | `Indeterminate*`/`Unavailable` 与"平台明确拒绝"没有分开：一次本地超时就能把整群静音 | 只有 `Rejected` 武装退避 |
| 21 | 低 | `model/send_guard.rs` | `record_rejection` 传的是**含这一次**的计数 ⇒ 首档是 60 秒，而模块头的档位表写着 30s 起 | `saturating_sub(1)`，与档位表逐格对齐 |

> #18–#20 都由同一个新用例覆盖：真 `mpsc` 通道 + 假上游，三条分支各一段。
> **四处变异全部让用例变红**：删掉 `Rejected` 那一支 / 让"不确定"也武装 /
> `Ok` 那一支改回大小写敏感 / 首档不减一。
>
> 另外要说明一处：既有的 `success_clears_blocked_window` 断言"两次拒绝 = 119~120 秒"，
> 它把 #21 那个错位**焊死在里面**了。本轮把它改成逐格对档位表——
> 这不是"旧测试也红了所以那格早有网"，是**旧测试把错误行为当成了正确行为**。

### 3.2 已定位、本轮**未修**（需要拍板或另开一轮）

| # | 严重度 | 位置 | 问题 | 为什么没动 |
|---|---|---|---|---|
| K | 中（潜伏） | `mind/self_model.rs` + `mind_runtime.rs:2533` | **一条自我看法的证据数超限 ⇒ 整轮反思永久失败。**（更正：原先写的是「自我看法**表**被填满」，那是错的——真机 09-22 那 53 次全部是证据上限；而「看法条数」那一格生产上只有 2/16，从来没到过。） `MAX_SELF_BELIEFS = 16`，而批量路径 `apply_self_belief_observation`（`:233`）**不看上限**就往 `beliefs` 里 push；最后由 `assembled_with` 的 `validate()`（`:951`）用 `TooManyItems` 把**整轮**掀掉。失败点在 `process_reflection` 的 `consolidate_self_model(&input).await?`（`:2533`），而 `record_reflection_attempt`（`:2564`）与 `remove_through`（`:2568`）都在它**之后** ⇒ ① `last_reflections` 不写 ⇒ 每一拍重跑同一条失败路径（第二轮的节流修复只覆盖 `Ok(None)` 那一支，管不到这里）；② `recent_events` 不清 ⇒ 同一批事件每轮以新 `EpisodeId` 再写一条情节。生产的作用域数 = 每个工具名 + 14 个领域名，很容易越过 16；`self_evidence.rs:122` 的文档还承诺了一个 `limit`，而那个参数在签名里根本不存在（§9.146 记的「已修」只修了证据窗口那一半） | 按本仓先例（`MemoryQuery::new_truncating`：**能被撑破的上限要截断，不要拒绝**）两处一起改：实现那个承诺的 `limit`（按越界距离降序截断）+ 新建分支满了就淘汰 confidence 最低的那条并记一行 WARN。**「淘汰哪一条」是产品口径，先问** |
| B | 高 | `runtime/mod.rs` 数据擦除 | 擦除不清 `expectation_subjects`：被删者名下的预期一结算就产生一条注定 FK 失败的情绪写入，每回合 + 每 fast tick 一次，直到进程重启 | 改动落在擦除事务的语义边界上，影响面大，先记不动 |
| C | 高 | `model/recall.rs` + `tracked_send.rs` | `TransportIndeterminate`（"可能已经送达"）被压成 `bool` 后重发 ⇒ 同一条可见消息投递 2–4 份，并补一句假失败回执 | 需把返回类型从 `bool` 改成带 indeterminate 的枚举，调用点 4 处；旧债（09-16 评审 H10 已报，未修） |
| D | 高 | `group.rs` 排空路径 | 群节奏闸（90 秒 / 10 条每 600 秒）在排空与豁免路径上**不生效**，而台账 §9.89 正是拿它论证"不可能答两遍" | 与 C 同族；改它要碰投递时序，先记 |
| E | 中 | `memory/consolidation.rs` 之外的 `memory_trace_store.rs` | `yunxi_memory_traces` 的 `PRIMARY KEY` 与自己的 `CHECK` 互斥 ⇒ `MemoryScope::Global` 写不进也读不到（本机 PG18 实测复现） | 需要一次 schema 迁移（PG15+ 的 `UNIQUE NULLS NOT DISTINCT`），属不可逆红线，先问 |
| F | 中 | `config_api.rs` | `[[tools.mcp_servers]].env` 里的密钥不打码，配置页明文回显（打码清单与实际行为不一致） | 需要同时支持数组表路径的读与写两条，改动成对，另开一轮 |
| G | 中 | `lib.rs` 维护轮 | 卫生门禁与全部指标基线挂在 **24 小时**一轮的维护轮上；`DIALOGUE_CORPUS_FRESH`（唯一会因为"她不说话"变红的判据）三天最多响 2–3 次，而 `[HEALTH]` 一天响 1440 次 | 改的是调度节奏，先问 |
| H | 中 | `executive/arbiter.rs` `admits_prefix` | 整数前缀判据把"前缀"当"已写完的值"：`Integer{min:10}` 的参数一个合法值也写不出来，且整轮判定作废 | 对外 API 潜伏缺陷，当前无 `Integer` 参数在用；修法明确但需重验语法生成 |
| I | 中 | `task_entry.rs` `TaskBudget` | 时长与花费两项没有任何执行者（`cost_micros` 零读者）；续预算"只能放宽"只比 `max_runs` | 要么真做执行者，要么诚实删字段——是产品取舍 |
| J | 低 | 多处 | `SelfEfficacyEvidence::is_notable` / `ImpulseDisposition` / TurnGate 的 `split` 等"机制齐、无读者"，而 `ci-check-wired.sh` 按名字计数正好漏掉这两类（`pub const fn` 不在它的正则里） | 接线或删除都需要先定口径 |

---

## 3.3 剩余项的「能不能真的发生」——按证据重排（2026-09-25）

第六轮那次归因错误教了一件事：**别按严重度标签排优先级，要按「它在生产上能不能真的发生」排**。
所以这一节把剩余项的前置条件逐条到真机上量了一遍（窗口 = `journalctl` 近 3 天，28,494 行）。

| # | 项 | 前置条件 | 真机实测 | 判定 |
|---|---|---|---|---|
| D | 群节奏闸在排空路径上不生效 | 排空路径被走到 | `群聊开始处理排队窗口消息` **2 次** | **活的** → **第九轮已修**（`73ebc63`）|
| G | 24h 维护轮节奏 | 维护轮在跑 | `维护轮` **25 次** | **活的**（结构性）|
| J | 机制齐、无读者 | —— | 门禁漏掉的那两类仍在 | **活的**（不改变行为）|
| B | 擦除不清预期归属 | 发生过一次数据擦除 | 擦除 **0 次**、症状 `retry pending` **0 次** | **潜伏** |
| E | `yunxi_memory_traces` 的 PK/CHECK 互斥 | 有 Global 作用域的痕迹生产者 | 今天没有 Global 生产者 | **潜伏** |
| F | `mcp_servers[].env` 密钥不打码 | 配了带 `env` 的 MCP 服务 | 跟踪的配置里 `mcp_servers = []` | **潜伏**（配一行就活）|
| H | `admits_prefix` 整数前缀 | 宿主声明 `Integer{min>=10}` 参数 | 全仓 **0 个** `Integer{` 参数 | **潜伏** |
| I | `TaskBudget` 时长/花费无执行者 | 只要有人真去设这两个值 | 字段被读但从不核 | **潜伏** |

**结论**：剩余项里真正**活着**的只有 D 与 G。B/E/F/H/I 五条都是「条件具备、尚未发生」
——记它们是对的（第 4 节那三种形状里它们各占一条），但**不该排在 D 前面**。
3.2 那张表按严重度排、把 B 放在第一位；按证据它应当是第四位。

### D 具体差在哪一步（留给下一轮，附现成的镜子）

排空路径 `group.rs:2507` 起直奔 `process_group_reply_claimed`，**从不调**
`reserve_group_chat_reply_slot`；而正常路径在 `group.rs:1112-1131` 是这么写的：

```rust
let reply_budget_ok = if !paced_reply_pending || pacing_exempt {
    true
} else {
    let budget_class = reply_budget_class(primary_reply_expected, sender_is_admin);
    match reserve_group_chat_reply_slot(group_id, addressed_gap_secs, budget_class).await {
        Some(at) => { group_reply_slot = Some(at); true }
        None => false,
    }
};
```

#### 第八轮把这件事查实了（四个结论，都带出处）

1. **评审那条claim 成立，不是推测**：`plugins/model/src/model/utils.rs` 里
   `reserve_group_chat_reply_slot` / `release_group_reply_slot` / `reply_budget`
   **一次都没出现**（grep 零命中），所以 `process_group_reply_claimed` →
   `process_group_reply_inner` 整条链都不预留。预留只发生在 `group.rs:1112-1131`。
2. **配对是现成的**：`release_unconfirmed_reply_slot(group_id, slot, replied)`
   已经写好（`group.rs:2016-2023`，只在 `!replied` 时归还），正常路径在 5 个出口各调一次。
3. **漏还的代价是有界的**：`VisibleReplySlot` 有 **30 秒 stale 兜底**
   （`group.rs:120-126` 写着；那段注释还记着 2026-09-14 一次真实事故——
   一个"只观察没回复"的回合预占名额，把管理员紧接着的点名指令挡了 110 毫秒）。
   所以即使排空路径漏了归还，也不会把群永久静音。
4. **唯一还没定的是一处产品口径**：预留被拒时（`slot == None`）该怎么办——
   把这一条**降级成观察**（队列里的消息就此不再回），还是照回但记一行？
   前者才真正让节奏闸生效，但它会让一条**本来会回**的排队消息变成不回。

#### 已修（第九轮）：被拒时**降级成观察、不回** —— 用户口径

但要如实记一条**否定性结论**，它把"看起来的一行改动"否掉了：

**`reply_expected = false` 不等于"不要回"。** 它在下游只影响两件事——
`should_repair_empty_reply(&plan, reply_expected, ..)`（`utils.rs:918`）与
"这一轮算不算对话"的联动记账（`utils.rs:960`）；**它不门控可见回复的生成**。

所以"被拒就不回"**不能**靠把 `pending.reply_expected` 改成 `false` 实现，
必须让排空路径在预留被拒时**根本不进 `process_group_reply_claimed`**，
同时仍然把回合的起止记账（`begin_conversation_turn` / `finish_conversation_turn(replied=false)`）
与 `waiting_room` 的打点走完。这正是一处**投递时序**的改动，
不是一行替换——也正是前两轮拒绝"做半个"的那个理由，现在有据可查了。

#### 第九轮的实施与验证

按上面第 1–3 条直接开工，一处落点：`group.rs` 的排空循环里，
`begin_conversation_turn` 之后、`process_group_reply_claimed` 之前。

- 判据抽成纯函数 `drain_pacing(reply_expected, sender_is_admin, pacing_exempt)`，
  与正常路径**同源**（同一个 `paced_group_reply_gap_secs` 与 `reply_budget_class`）
  ——两处各写一套正是这条闸当初只在一条路上生效的原因；
- 被拒 ⇒ 不进回复生成，但仍走完回合记账与 waiting_room 打点，并打一行
  「被群节奏闸挡下，本轮只作观察」；
- 预留 token 在本轮结束时经 `release_unconfirmed_reply_slot` 归还。

**变异验证三处，全部让新用例变红**：删掉豁免那一支 / 档位写死成普通档 /
间隔里管理员写死成非管理员。

**没验到的**：排空路径本身仍无端到端用例（要真 `RuntimeBot`，而 kovi 把
`RuntimeBot.api_tx` 设成 `pub(crate)`）。这一格的网是「档位判据」+「预留/归还用的是
正常路径长期使用的同两个函数」。

#### 为什么第八轮仍然没有动它

不是因为难，是因为**这一轮的可验证余量已经用在了上面那四条查证上**。
第 4 条是行为取舍（按 AGENTS §3 要先问）；而剩下三步（取 gap、判管理员、
预留+归还）虽然机械，却要落在**投递时序**上——在这个位置做半个改动、
又没法把排空路径端到端跑一遍验证，比不做更糟。下一轮从上面第 1–3 条直接开工。

## 4. 这一轮反复出现的三种形状

1. **"我查得到这个值"被当成了"这个子系统是好的"**（#1 / #7）。
   健康检查问的是"环境变量里有没有字符串"、"`SELECT 1` 通不通"，
   而不是"密钥还能不能用"、"那几张表还在不在"。**判据要落在观测到的结果上。**
2. **一次失败被每个调用点各说一遍，于是没有一句话能被听见**（#3 / #6）。
   1,219 行 `[ERROR]` 里没有一行在说"她哑了"；去重的正确做法不是少打日志，
   而是让**一个地方**说一句有结论的话（状态码、起始时间、次数、被挡下多少次）。
3. **失败与判断在数据里同形**（#10 / #12 / #15 / A）。
   `inconclusive` 与 `fail` 同形、`问不出来` 与 `different` 同形、
   `valence_delta` 的符号被 `.abs()` 抹平——**每一处都让事后无法归因**。
   这些地方不需要改变策略，只需要让两种含义在日志或字段里分开。

---

## 5. 验证

- **基线（改动前）**：`scripts/ci-local.sh` **全绿**——12 组步骤 + 52 条真库门禁。
- **收尾（改动后）**：`scripts/ci-local.sh` **全绿**——12 组步骤 + **54** 条真库门禁
  （新加的两条：`yunxi::task_runner::tests::the_batch_records_the_trigger_its_caller_named`
  与 `yunxi::release_gate::tests::the_release_gate_only_blocks_on_real_failures`）。
- 本轮每一条修复都按 AGENTS.md §1.2 做变异验证：把实现改回错误版本，确认对应用例
  真的变红，再恢复；变异脚本与被观测到的红/绿结果写在各提交信息里。

## 5.1 这一轮踩到的两个验证陷阱（值得单独记）

1. **变异脚本中途退出时没有还原**。某一次变异因为编译错被"三态判据"判成"无法判读"
   直接 `sys.exit(2)`，脚本没走到收尾的 `restore()`，那处变异**一直留在工作区里**，
   后续编辑都叠在变异态上，直到全量 CI 报红才发现。修法：还原放进 `finally`。
   ——这正是 AGENTS.md §1.2 记过的形状（"一次断言失败会让这一批看起来什么都没发生"），
   换了个面又踩一次。
2. **共享 `target/` 里混进了别的源码树的产物**。一个子代理为了在主干编不过时做变异，
   把 `git archive HEAD` 解到 `/tmp/kovi-verify` 并让 `CARGO_TARGET_DIR` 指回本仓库的
   `target/`；cargo 的产物名不含工作区路径（两侧都叫 `model-2229b2f126a142dd`），
   于是 `target/debug/deps/model-*.d` 里出现了指向 `/tmp/kovi-verify` 的依赖文件，
   本地"跑了 0 个测试"这类读数就不可信了。**本轮的最终验证全部在一个私有
   `CARGO_TARGET_DIR` 里重跑**，包括七处变异与整份 `ci-local.sh`。
   判据：`grep -l "<别的路径>" target/debug/deps/*.d`。那个快照目录已删除。

## 6. 留给运维的一件事

**账户余额 −0.02 元，机器人在余额补上之前一个字都说不出来。**
这不是代码问题，本文的代码改动只保证"下一次发生这种事，五分钟后就有人在日志和
后台里看到它说不可用"，而不是两天后从 1,219 行错误里被翻出来。

---

## 7. 发布记录（2026-09-24 23:09）

```text
./scripts/deploy-local.sh
  revision 28bc62ac5c54b0b82509099ac7af3e3c101abf73（= 本文档之外的最后一个代码提交）
  active (running) since Thu 2026-09-24 23:09:31 CST
```

- 二进制里能按字节找到本次新增的四条文案（`模型供应商连续` / `外部对话模型不可用` /
  `模型请求未发出` / `Core 记忆表缺失`）——改动确实在跑，不是发了个空包。
- **发布后 20 分钟内的状态**：新进程的网关调用数是 **0**，所以 `[HEALTH]` 仍然打印
  "系统运行正常"。这不是漏报，是这一层刻意的口径：**判据是观测到的结果**——
  重启后 `recent_events` 是空的，反思探针没有材料可问，于是一次模型调用都没发生；
  没有调用就不该声称供应商不可用。等她说上话之后，连续三次终态拒绝就会让
  `[HEALTH]` 改口，并在日志里留下那行
  `[ERROR] 模型供应商连续 3 次拒绝（HTTP 402 …）——判定为不可用`。

### 第三轮发布（2026-09-25 06:22）

```text
./scripts/deploy-local.sh
  revision c15326b2bf9409bbba2c4800726e62afb3fe0015
  active (running) since Fri 2026-09-25 06:22:06 CST
```

### 第二轮的真机读数（2026-09-25 03:45–06:22，进程 2784305，2 小时 37 分）

上一次发布的那一版跑了 157 分钟，够收口了。**两条都验到了**：

```text
入站 5 条，网关调用 4 次：
      2  purpose=decision_shadow        ← 修之前是 unlabeled
      1  purpose=reflection_unresolved
      1  purpose=semantic_understanding ← 修之前是 unlabeled
      0  purpose=unlabeled              ← 这条线以前占全部调用的 54%

反思 skipped：3 条，**全部 scope=Global**
反思 finished：1 条
```

**① 用途标签**：4 次调用全部有标签、`unlabeled` 归零，而且两条新标签各自都真的
产生了（不是"登记了但没跑"）。

**② 反思节流**：Global 在 157 分钟里被评估 **3** 次 = `157 / 60`，与
`reflection_min_interval_minutes = 60` 逐格吻合。修之前是每 5 分钟一次 ⇒
同样窗口应约 **31** 次。**这是 10 倍量级的差**，且样本少（只有 Global 一个作用域
被走到，因为凌晨没有会话）——会话作用域那一格要等有人聊天时再对一次。

### 第二轮发布（2026-09-25 03:45）

```text
./scripts/deploy-local.sh
  revision ce3c51e80e43bf300ae50e71f74cf514ce7e424a
  active (running) since Fri 2026-09-25 03:45:57 CST
```

**这一轮的验证与前一轮不同**：两条修复都有可数的读数，但它们都要求"有对话发生"
（反思探针只在 `Conversation` 作用域上发；用途标签由网关在真正出网那一刻读）。
发布后 10 分钟里新进程的网关调用是 **0**（凌晨、群里没人说话），
所以两条都还**没有**真机读数——这不是验证失败，是还没有样本。
等有对话之后的判据写在第 8 节。

## 8. 自己核对这两件事（各一行命令）

```bash
# ① 供应商可用性（等有对话发生过之后再看，空闲期它本来就该是"正常"）
ssh <host> "journalctl -u kovi-bot --since '1 hour ago' | grep -E '模型供应商|\[HEALTH\]' | tail"

# ② 反思节流：每个作用域每小时最多一条 skipped（修之前是每 5 分钟一条）
ssh <host> "journalctl -u kovi-bot --since '2 hours ago' \
  | grep 'reflection skipped' | grep -oE 'scope=[A-Za-z]+' | sort | uniq -c"

# ③ 用途标签：新出现的网关调用里不该再有 purpose=unlabeled
ssh <host> "journalctl -u kovi-bot --since '2 hours ago' \
  | grep 'Model gateway attempt' | grep -c 'purpose=unlabeled'"

# ④ "自发起"这条验收现在是不是真的（人点 run-due 不再污染它）
scripts/verify-task-entries.sh 7
```

---

## 9. 提交清单（本次评审会话，基线 `f6626d1`）

共 **37** 个提交（**代码 21 个**、评审记录与更正 16 个），
每一个都在 `scripts/ci-local.sh` 全绿后独立提交（12 组步骤 + **55** 条真库门禁
——本次会话从 52 条涨到 55 条，新增的三条都是给「已经漏到过生产」的格子补的网）。

| # | commit | 内容 |
|---|---|---|
| 1 | `2296bf1` | ★★ 模型不可用不再静默：健康检查改读观测到的结果（真机 402 连报两天"正常"） |
| 2 | `96a4437` | 修：偏好的**符号**被 `.abs()` 抹掉——"他不喜欢 X"会写成正偏好 |
| 3 | `1079ee4` | 修：GIF 转码缺像素上限（几百字节换 ~484MB）；环境变量密钥不 trim |
| 4 | `d551101` | 修：立场查重"问不出来"与"模型说 different"同形，且零日志 |
| 5 | `a303dc1` | ★★ 修：人点的 `/api/tasks/run-due` 被记成"自发起"——第 5 步那条验收可被一次点击伪造 |
| 6 | `eedaa74` | 修：发布闸门把"判不了"当失败——安静期长期假红，还告诉运维"有 1 条失败判定" |
| 7 | `7fcb29e` | 修：CI 的 SSRF 门禁没包 `ci-assert-tests-ran.sh`，改个名字就能静默变成 0 条测试 |
| 8 | `28bc62a` | docs: 2026-09-24 全量评审记录（8 路并行 + 真机日志取证） |
| 9 | `b0f681a` | docs: 评审记录补发布记录与自查命令（28bc62ac 已上线；20 分钟内新进程 0 次模型调用，故 [HEALTH] 仍报正常——这是"空闲期不报警"的既定口径，不是漏报） |
| 10 | `ce3c51e` | ★★ 修：反思探针的重试风暴——"不值得"也要记账，节流才名副其实 |
| 11 | `aadcca1` | docs: 评审记录补第二轮（反思重试风暴 / 54% 调用无用途标签）与第二轮发布记录 |
| 12 | `96c0fa8` | 修：群发送退避的记账永远走不到，而它记到的那一次是**成功** |
| 13 | `c15326b` | docs: 评审记录补第三轮（投递记账的三处缺陷 + 首档退避错位） |
| 14 | `b61dfa4` | docs: 第二轮修复的真机读数收口（unlabeled 归零、Global 评估 3 次=157/60 而非 ~31 次）+ 第三轮发布记录 |
| 15 | `aae73d2` | ★★ 修：投递结果不确定被压成 bool 后重发——同一条可见消息投递 2–4 份 |
| 16 | `795e9fd` | docs: 补回一条漏记的高危 finding——自我看法表填满会让整轮反思永久失败 |
| 17 | `3315db0` | 修：反思失败/被丢弃也要记账——把记账从「跑完」挪到「出队」 |
| 18 | `32101d4` | 修：直连假上游的用例没占替身那把串行锁 ⇒ 全量跑偶发红（我上一轮引入的） |
| 19 | `0ff5b07` | docs: 评审记录补第四、五轮（投递结果不确定重发 / 反思失败不计账 / 我自己引入的那条偶发红用例） |
| 20 | `e0e3e6f` | 修：证据窗口对「已经超限」的存量要一次削平，而不是只丢一条 |
| 21 | `22bf849` | docs: 更正第五轮的归因错误，并把 K 降级为潜伏 |
| 22 | `f5c632e` | docs: 剩余项按「能不能真的发生」重排——真正活着的只有两条 |
| 23 | `bb093be` | docs: 把 D（排空路径绕过群节奏闸）查实——claim 成立，配对是现成的，只剩一处产品口径 |
| 24 | `0293ea0` | docs: D 的口径已定，并记一条否定性结论——reply_expected=false 不是「不要回」 |
| 25 | `eca82c6` | docs: 评审记录补提交清单（24 个提交，含基线），闭掉最后一项交付要求 |
| 26 | `73ebc63` | 修：排空路径绕过群节奏闸——排队释放时可能连着刷屏 |
| 27 | `a4755ad` | docs: D 标记为已修（第九轮 73ebc63），并补实施落点、三处变异与「没验到的」 |
| 28 | `35ff232` | 修：把「她不说话了」从一天一次提前到五分钟一次（便宜代理） |
| 29 | `98ae97b` | 修：配置页把 [[tools.mcp_servers]].env 的密钥回显成明文（两头都断） |
| 30 | `328bda7` | 修：打码与还原不对称会把 `********` 当成 API key 写进磁盘（上一条的连带） |
| 31 | `87712a6` | 修：上一轮那条健康读数在真机上每 5 分钟报一次假错（make_interval + bigint 绑参） |
| 32 | `42ea40c` | 补网：「绑参与字面量不等价」这一格——它昨天真的漏到过生产 |
| 33 | `8060e70` | 删：一份没人读的"第二份门限"（`SelfEfficacyEvidence::is_notable`） |
| 34 | `27a8e42` | 接：TurnGate 那三个只写不读的计数器（`#turn-gate-status` 现在打出来了） |
| 35 | `86222ea` | docs: ImpulseDisposition 那一列的动工计划（含一个改变形状的发现） |
| 36 | `66b3965` | docs: 补上 ImpulseDisposition 真正的构造入口与它带的约束（planned() 的第 6 个入参 + 两个调用点） |
| 37 | `3b7eca8` | docs: 查实 driver.rs 两个构造点都拿不到 Assessment/参数表——这件比原计划大，要先过模块边界 |

### 推送与远端 CI

```text
git push origin main
   f6626d1..3b7eca8  main -> main        # 一次干净的快进

GitHub Actions run 36138159792（push · 3b7eca8）
  ✓ Dependencies and secrets      41s
  ✓ Format, lint, and test        17m29s
```

推送前按 AGENTS §6 核对过三件事：`origin/main..HEAD` 里的提交**全部**是本次会话的、
远端没有本地缺的提交（纯快进）、改动里没有敏感文件。

**生产跑的是最后一次代码提交 `27a8e42`**；它之后的提交只改本文件，
所以没有为它们重启服务（线上与远端相差 3 个纯文档提交）。

#### 边界打通了：捕获点在生产上只有两个，而且就在 runtime 里（2026-09-25 查实）

顺着 `Assessment` 反查，链路是清楚的：

```
ExpressionAssessor::assess(input, verdict) -> ExpressionAssessment   // expression.rs:439
  ├─ impulse  = impulse_of(...)
  ├─ decision = executive::decision::decide(input, &impulse, verdict, params, ...)
  └─ 返回的 ExpressionAssessment **自带** disposition(&self, params)  // expression.rs:350
```

也就是说**判据不用重算**——`ExpressionAssessment::disposition(params)` 就是那四分类，
而它需要的两样东西在 `assess` 里刚刚同时存在过。

生产上的调用点只有两个，**都在 runtime 里**：

| 调用点 | 位置 |
|---|---|
| `crates/yunxi-core/src/runtime/mod.rs:2209` | `let assessment = self.expression.assess(...)` |
| `crates/yunxi-core/src/runtime/mod.rs:2332` | 同上（另一条分支） |

（另外两处 `16676` / `18787` 是测试；`proactive.rs:1004/1060` 是主动开口那条独立路径。）

⇒ **`RuntimeObservation` 的构造点 `runtime/mod.rs:3595` 与这两个捕获点同在一个模块**，
所以"跨模块边界"这道坎比我上一轮估计的小：不需要新增交接字段穿过 crate，
只要在这两处拿到 `assessment` 后算一次 `disposition`，再让它随这一轮的报告走到
`:3595` 那个 observation（`report` 已经贯通了这条路径——`replay` 就是从那儿取的）。

**修正后的落点清单（7 处 → 实际 5 处）**：

1. `runtime/mod.rs:2209` / `:2332` —— 捕获 `assessment.disposition(params)`；
2. 把它带进这一轮的 `TurnReport`（与 `replay` 同一趟）；
3. `crates/yunxi-core/src/replay.rs:71` 的 `TurnReplay` 加字段（`planned()` 第 6 个入参，
   文档要求显式传参、不许在里面重算）；
4. `plugins/model/src/yunxi/replay_store.rs:92` 的 `COLUMN_MIGRATIONS` 5→6 + 写入；
5. 读者（建议与 `chosen_action` 同处的那份报告）+ 真库用例 + CI 接线。

—— 前四步全在 core 侧，且都有现成的路径可搭；**这一件现在是"照单子做"，
不再有未知的架构障碍。**

#### 最后一跳：`assessment` 在哪儿被消费（2026-09-25 再查实）

两个捕获点上，`assessment` 算完立刻交给同一个消费者：

```rust
// runtime/mod.rs:2209（入站那条路）
let assessment = self.expression.assess(&ExpressionInput { .. }, verdict);
Some(ExpressionGate::Assessed(
    self.finish_expression_pass(event, attention, input, assessment, now),   // :2239-2241
))
```

`finish_expression_pass` 返回的就是这一轮的"表达闸门结论"，而
`RuntimeObservation`（`:3595`）是在**处理这个事件的另一个函数**里造的。

⇒ 所以携带动线是：**捕获点（2209/2332）→ `finish_expression_pass` 的返回
→ 这一轮的处理结果 → `:3595` 的 `RuntimeObservation`**。
`params` 在捕获点现成（`self.expression.parameters()`）。

**没有未知的障碍了**，只剩"沿着这条既有的返回链把一个 `u8`/枚举带过去"。
下一轮开工的唯一注意点是：这条链上任何一处 `..Default::default()` 或重建
`RuntimeObservation` 的地方（例如 `replay.rs:163` 的测试夹具）都要跟着补字段，
编译器会逐个指出来。

#### 已实施（2026-09-25，代码提交 `8754f6f`）——上面这一节现在是记录，不是计划

五处落点全部落地，**判据只取一处**（`ExpressionAssessment::disposition`，
Core 是唯一生产者，宿主只落库与渲染）：

| # | 落点 | 实际位置（提交后行号） |
|---|---|---|
| 1 | 当场取判据（不重算） | `runtime/mod.rs:2404` `finish_expression_pass` 里 `assessment.disposition(self.expression.parameters())`，装进 `ExpressionPass::disposition` —— 两处捕获点共用这一个出口 |
| 2 | 挂到这一轮的观察结果 | `runtime/mod.rs:3721` / `:3900`（两条 planner 路径），字段 `RuntimeObservation::expression_disposition`（`:692`） |
| 3 | 回放记录 | `replay.rs:105` 字段 + `planned()` 第 6 个显式入参；driver 两个调用点 `:622` / `:752` |
| 4 | 落库 | `replay_store.rs:137` 第 6 条 `ADD COLUMN IF NOT EXISTS expression_disposition TEXT`，接进 `append` 的绑参与读出 |
| 5 | 读者 | `yunxi/mod.rs:1944` `activity_snapshot_of` 数出四分类 + `NULL` 那一格，渲染在"她的近况"那一行（`:1793` 起） |

**与计划不同的两处（都是实现时才知道的）**：

1. **判据的取出点放在 `finish_expression_pass` 里，不在两个捕获点上各写一遍。**
   `assessment` 与 `self.expression.parameters()` 在那一个函数里同时现成，
   而它本来就是两处 `assess(...)` 的共同下游——写两遍就是两份会分叉的判据。
2. **赋值放在 `expression_review_authority` 之前。** 那一关管的是"这一轮要不要
   花模型"，不是"她本来想不想说"：后者已经判完了，被它挡下的轮照样有读数。

**三态语义（这一列的全部要点）**：`NULL` = 没走到表达闸门（注意力门先挡下、
事件类型不是表达机会、判定之前就被拦下）；`no_impulse` = 问过了、她没想接。
真机上前者是绝大多数（`observe_only` / `ignore` 压根没进规划器），所以那一行
把分母（"走到表达闸门的 N 轮"）一起打出来了——只报分子会让人以为数据丢了。

**验证**（`scripts/ci-local.sh` 全绿：12 组步骤 + **74** 条真库门禁，全部通过——
条数为什么从 56 涨到 74，见本节末尾那次顺手修）：

- 新增真库门禁 `yunxi::activity_tests::the_disposition_reading_counts_the_ledger_by_spelling`
  按 §1 接进 `.github/workflows/ci.yml`；本机那套的名单从它抽，不再另抄一份。
  用例走生产同形的绑参通道（`replay_store::append` → `activity_snapshot_of`），
  干净库上跑。
- **八个变异体全部抓到**：丢掉入参 / 把 `None` 补成 `NoImpulse` / 闸门处写死取值 /
  没走到闸门也写读数 / 那一列不绑参 / 读者数错一档 / 渲染分母写死 /
  `Spoken` 的拼写漂了——每一个都把对应用例跑成红的。
- **m6（读者数错一档）第一版没抓到**：每档只塞一行时，"把某一档的过滤条件改到
  另一档上"两边增量都还是 1，变异跑出来是绿的。改成每档条数各不相同
  （2/3/5/7/11）才真的抓到——这个形状（测试绿、而它盯的那一行可以是错的）
  就是本仓库反复吃过的假测试。
- 真库用例第一版红在 `relation "yunxi_dialogue_samples" does not exist`：
  它读整份近况（回合 / 语料 / 门禁三张表），而干净库上逐条 `--exact` 跑时
  **不能指望"前面某条用例建过表"**（AGENTS §1.0 记的就是这个形状），
  三处 `initialize_schema` 都写全了。

**对外可观察行为**：库多一列（老行 `NULL`）、日志那一行多一段读数；
判定、门限与投递语义一个比特都没动。

#### 顺手修：`ci-local.sh` 的真库名单改成**从 workflow 抽**（2026-09-26）

起因就是上面这一条加门禁用例时看到的形状：`scripts/ci-local.sh` 头部写着"名单从
`.github/workflows/ci.yml` 里抽"，而第 13 步其实是一份**手抄的 heredoc**——
正是 AGENTS §1.0 那条"清单是人写的，就一定会变成子集"。

改成真抽取（新脚本 `scripts/ci-db-gate-names.py`：文本级认三种命令形状——
`run: |` 的续行、`run: >-` 折叠标量（**没有反斜杠**，第一版抽取器就漏在它上面）、
`for test in` 大循环；带 `REDIS_URL` 的步骤整段排除）之后，名单从 56 条涨到 **74** 条：

| 手抄名单漏掉的 | 条数 |
|---|---|
| `yunxi::erasure_tests::*`（按人 / 按群擦除） | 6 |
| `yunxi::executive_store::*` | 5 |
| `yunxi::world_model_store::*` | 2 |
| `agent_tasks::*` / `reminders::*` / `memory_migration::bot_state_migration_*` | 5 |

**这 18 条从来没在本机这套里跑过**，而它们在干净库上全部通过（本轮实测 18/18）
——所以这是一个纯粹的子集洞，不是潜伏的坏用例。但它正是"本地绿、CI 红"的那条
通道，而 `erasure_tests` 那六条恰恰是 §1.0 记过的那次事故（7 条擦除用例在干净库上
`42P01`）的当事人。

两处防呆，都做了验证：

1. **下限守卫**：抽出的条数 < 74 就红，而且**那一段不跑**（跑了也是假绿）——
   解析坏掉时它会安静地少跑几条，而"看起来全绿、实际有一批门禁没跑"是这里
   最坏的一种绿。端到端验过：从 workflow 里删掉一条之后跑**真的** `ci-local.sh`，
   退出码 1、红在下限那一条上、那一批确实没跑；从 `HEAD` 取回 workflow 再跑，
   12 组步骤 + 74/74 全绿。
2. **抽取器自己的变异验证（4/4 抓到）**：`run: |` 循环里删一条 → 名单少一条；
   `run: >-` 去掉 `--ignored` → 少一条；要 Redis 的步骤里加一条 → **不许**出现；
   新增一条单条形式 → 自动多一条。
