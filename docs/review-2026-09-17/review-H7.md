# 分片 H7 评审报告：平台专属能力（语音通话 / 表情包库 / 情绪系统）

基线：当前工作区 HEAD（`664bcdb`）。逐行读了 `qq_call/mod.rs`、`qq_call/session.rs`、
`sticker_library.rs`、`sticker_memory.rs`、`mood_system/mod.rs`、`sing_reply.rs`、
`admin/sticker_api.rs`，以及 core 侧的 `event.rs` / `action.rs` / `lib.rs` / `planner.rs` / `runtime.rs` 相关段落。
行号均为当前 HEAD 行号。

---

## 0. 三问结论（可直接引用）

### 问 1：表情包 label 流进 core —— **是"单个宿主的兼容"（判据 P1 + P3 + P4，命中）**

**结论：`MessageContent.sticker` / `sticker_label()` / `MAX_STICKER_LABEL_CHARS` / `[表情包] {label}`
是 QQ 宿主素材库概念的泄漏，宿主侧素材库的键被写进了 core 的公共 API 与 core 自己的长期记忆。**

可直接引用的证据链：

1. **字段本身是"宿主素材库的键"**：`crates/yunxi-core/src/event.rs:283-294` 的注释写明
   "attach a sticker from **the host's own asset library**, identified by its label (e.g. `无语又想笑`)…
   The core owns *what* to express, the host owns *which* file that label maps to"；
   取值链是 `crates/yunxi-core/src/event.rs:345-353`（`MessageContent::sticker`）与
   `event.rs:361-365`（`sticker_label()`）。
2. **core 为它开了一个公共常量给宿主遵守**：`crates/yunxi-core/src/event.rs:19-20`
   `MAX_STICKER_LABEL_CHARS: usize = 64`，被 `crates/yunxi-core/src/lib.rs:65` 重导出为 core 公共 API；
   宿主反过来要用 core 的常量来约束自己素材库的键：
   `plugins/model/src/yunxi/core_model.rs:1727-1736`（`normalize_core_sticker_label`）。
   宿主侧还有一份同值常量 `plugins/model/src/sticker_library.rs:29`（`MAX_LABEL_CHARS = 64`）——
   **一个概念、两个仓库各自的常量、靠"目前都是 64"对齐**。
3. **core 把它写进自己的历史与长期记忆，且前缀由 core 编造**：
   `crates/yunxi-core/src/event.rs:392-411` 的 `history_text()` 对 sticker 产出 `"[表情包] {label}"`；
   `crates/yunxi-core/src/working_state.rs:129-137` 把它放进 compact event（进提示词）；
   `crates/yunxi-core/src/driver.rs:150-157` 把它放进 `delivered_replies`；
   宿主落库：`plugins/model/src/yunxi/bridge.rs:3740-3743` →
   `plugins/model/src/yunxi/memory_writeback.rs:145-166`（`write_memory(..., MemoryKind::Conversation, ...)`）。
   即 `芸汐: [表情包] 芸汐的照片` 这种行是 core 的前缀 + 宿主素材库的键，**由 core 生成、写进 core 的记忆库**。
4. **第二个宿主（`apps/yunxi-cli`）里这个概念不成立**：`apps/yunxi-cli/src/lib.rs` 全篇只用
   `MessageContent::text`（`:90`、`:158`、`:177`、`:204`、`:569`、`:1031`），没有素材库、也没有 sticker 出口——
   字段恒为 `None`、`MAX_STICKER_LABEL_CHARS` 对它毫无意义、"素材库按 label 取图"这个语义在它这里根本不存在。
5. **core 生产代码从不构造它**：`grep MessageContent::sticker crates/yunxi-core/src` 只命中
   `action.rs`/`event.rs` 的测试常量（`action.rs:1155`、`:1166`、`:1405`、`:1500`、`:1509`、`:1522`、
   `event.rs:1549`、`:1553`、`:1557`、`:1567`、`:1572-1580`）。这与台账 §1.2.2 用来删掉
   `SpeakMedium::Call` 的判据（"Core 生产代码从不构造它"）是同一条。
6. **core 自己承认这是不对称的、并且是"绕开了已有通用抽象"**：
   `crates/yunxi-core/src/action.rs:245-263` 承认 `voice`/`sing`/`sticker` 是"宿主已经在解析的
   marker 协议"、"re-encoding them here would duplicate that protocol"——也就是说它们留在
   `MessageContent` 的理由**不是"这是 Core 的 typed 知识"，而是"宿主已经这么做了、再收口会重复"**，
   这正是 P3（为不破坏已有宿主而保留的兼容字段）+ P4（core 已有 `SpeakMedium::HostDeclared` /
   `Attachment` 这类通用载体却没用）。

**应该由什么承载**：core 已经有现成的通用载体——`Attachment { kind, reference, media_type, file_name }`
（`crates/yunxi-core/src/event.rs:143-155`，注释就写着"host may use a URL, content-addressed key, or
another adapter-owned locator"）。素材库的键就是"宿主自有的 locator"，应当走
`AttachmentKind::Image` + adapter-owned `reference`（或宿主自定义元数据），表情包"是一个媒介/附件"
而不是 core 内容模型上的一个 typed 字段；core 的记忆渲染也就不会再有 `[表情包] <宿主键>` 这种
只有某个宿主能解释的行。若坚持要保留一个"表达方式"位，也应落在
`SpeakMedium::HostDeclared`/宿主声明的属性上（台账 §1.2.2 的方向），而不是 core 的公开字段。

### 问 2：唱歌 template 是谁的词汇 —— **是宿主 TTS 服务的，core 里这个字段是宿主泄漏（P1）**

**结论：`sing_template` 的名字空间属于某个宿主自建的歌声合成服务，不是 core 的词汇；core 把它当
自己的公共 API 字段，且自己的单元测试直接引用了那个服务的模板 id。**

1. 字段与文档：`crates/yunxi-core/src/event.rs:276-282`（"sing `text` to **the named melody template**"、
   "Only set when the host has a singing channel *and* advertised the template"）、
   `event.rs:327-339`（`MessageContent::sing`）、`event.rs:355-359`（`sing_template()`）。
2. **模板 id 的出处是宿主侧的服务**：`tools/sing-service/templates.json:4-6` 里
   `{"id": "xiaoxingxing", "name": "小星星（完整四句）", ...}`；宿主取它的代码在
   `plugins/model/src/sing_reply.rs:25-32`（`SingTemplate { id, name, mood, syllables }`）与
   `:75-86`（`GET /v1/templates`）；默认值 `zichang-qingkuai` 在 `plugins/model/src/config/qq_sing.rs:81`。
3. **core 自己的测试直接把这个宿主 id 当成契约示例**：
   `crates/yunxi-core/src/event.rs:1536`（`MessageContent::sing("今天的风轻轻吹过", "xiaoxingxing")`）、
   `event.rs:2257-2259`（`assert_eq!(sung.sing_template(), Some("xiaoxingxing"))`）——
   core 的测试在为一个它不拥有的服务 id 背书。
4. **core 对这个字段不做任何校验，却又用它的存在做媒介校验**：
   `crates/yunxi-core/src/event.rs:432-462` 的 `validate()` 检查了 sticker
   （`validate_sticker_label`，`:602-617`）与全部附件，**完全没有碰 `sing`**——没有长度上限、
   没有控制字符检查；而 `crates/yunxi-core/src/proactive.rs:784-795` 又用 `is_sing()` 参与
   "只能出声的媒介不许带唱歌"这条判据。core 一边声称不认识这个词汇，一边拿它做规则判断。
   后果不重但可复现：模型写了 `[[SING <很长/带换行的串>]]` 时，
   `plugins/model/src/yunxi/core_model.rs:1696-1708` 只要求 `[A-Za-z0-9_-]`、**不限长度**，
   `core_model.rs:7853-7876` 在模板清单取不到时用 `unwrap_or(chosen)` 保留原串，
   `plugins/model/src/yunxi/delivery.rs:1678-1691` 把它原样交给
   `plugins/model/src/sing_reply.rs:106-116`（同样 `unwrap_or_else(|| template.to_owned())`），
   最后进 `:129-134` 的 JSON 请求体与 `delivery.rs:1689` 的日志行。
5. **判据"换一个宿主后这个概念还成立吗"**：这首歌的"旋律模板"由宿主的 TTS/PSOLA 服务提供
   （`docs/qq-singing.md:9-14` 明确模板库是 `tools/sing-service/` 的一部分），
   第二个宿主（`apps/yunxi-cli`）没有这个服务，`sing_template()` 对它永远无意义。
   同一条里被引用的 `voice` 不是这种情况（见问 3）。

**应该由什么承载**：模板名是宿主能力的参数，应当跟"这个宿主有没有唱歌通道、有哪些模板"一起
由宿主声明（`SpeakMedium::HostDeclared` + 宿主自定义元数据 / 附件），core 只保留
"这条内容是唱出来的"这一个**元数据位**（若确实要保留），不要暴露模板名空间，也不要给它编一条
"only when the host advertised the template"这样 core 无法验证的契约。

### 问 3：`MessageContent::voice()` 与 `SpeakMedium` 的关系 —— **不是宿主泄漏，判定为 no-issue**

- `crates/yunxi-core/src/event.rs:269-275`（字段 + 文档）、`:314-325`（`voice()`）、`:377-381`（`is_voice()`）。
- 它表达的是"这条内容应当**说**出来而不是打出来"，是**内容侧的交付模态**，不含任何宿主专有词汇
  （没有平台名、没有服务 id、没有素材键）。任何宿主都可以有"说"的能力，没有的宿主忽略标志、照文字发
  （文档即如此，且 `delivery.rs:1661-1669` 就是这条回退）。
- 与 `SpeakMedium` 的分工是清楚的、不冲突：`SpeakMedium`（`crates/yunxi-core/src/action.rs:264-311`）
  回答"**用哪种媒介送达**"（消息 / 宿主声明媒介，属性 `rings_peer` / `speech_only`），
  `voice` 回答"这条消息**以说的形式**呈现"。`voice` 不参与 `validate_speak_medium`
  （`crates/yunxi-core/src/proactive.rs:784-795` 只看 attachments / sticker / sing），
  所以"只能出声的媒介" + `voice=true` 是自洽的。
- 唯一可议的是它和 `sing`/`sticker` 一起被塞进了 `MessageContent`（`action.rs:245-250` 的注释），
  但**这个字段本身**符合"core 拥有 what is said、宿主拥有 how it reaches"的边界，
  不构成 P1/P2/P3。按简报"不要凑数"的要求，这里标 no-issue。

---

## 1. findings

### [high] `dial_peer_inner` 把跨通话存活的 `dialReachedAt` 当"本次拨号回执" → 第二次以后的外呼一律谎报"拨出去了"
- 位置：`plugins/model/src/qq_call/mod.rs:660-674`（判据在 `:663-665`）
- 判据：BUG
- 证据链：
  1) `plugins/model/src/qq_call/mod.rs:663-665`：确认循环的判据是
     `state.phase().is_live() || state.dial_reached_at.is_some()`——**没有任何新鲜度比较**
     （同一个文件里的 `mod.rs:160` / `:756` 对 `dialedAt`、`mod.rs:89` 对 `endedAt`、
     `mod.rs:144-158` 对进房时间都做了"必须是本次之后"的比较，唯独这里没有）。
  2) 桥侧的 `dialReachedAt` 是**只写不清**的持久字段：`scripts/bridge-patches/patch-plugin-dial.py:155-158`
     在 AVSDK 20021 回执里 `state.call.dialReachedAt = new Date().toISOString()`，
     全仓库搜不到任何清空点（`grep dialReachedAt scripts/bridge-patches/` 只有这一处写入）；
     拨号路径 `:102-104`、`:133-135` 只写 `dialedUin`/`dialedAt`/`dialAcceptedAt`，不动它。
  3) 同一语义已经被本项目自己的文档认定为"陈旧状态不许当作刚刚发生"：
     `docs/core-abstractions-ledger.md:1700-1710`（§19.3 最后一条）明确写了
     "`dialedAt` 是时间戳，通话结束后**不会清空**"以及"陈旧状态不许当作'刚刚发生'"。
  4) 测试替身也是持久的，所以现有测试抓不到：`plugins/model/src/qq_call/mod.rs:1248-1253`
     `report_receipt()` 一旦置位就永久回报，`:1308-1317` 用固定时间戳
     `"2026-09-16T00:00:00Z"`，而唯一的相关用例只拨一次（`:1417`）。
- 触发条件：先成功外呼一次（或桥里残留着上一次的 `dialReachedAt`），然后任何一次
  `call.start` / `#打给我`（`mod.rs:588-621`、`mod.rs:677-696`）。
- 后果：① 她回"好，我打给你啦，接一下～"（`mod.rs:680`）而对方手机根本没响；
  ② `record_dial(peer, now)`（`:667`）白吃掉频次额度；
  ③ `remember_dial(peer)`（`:670`）把这一通登记成"本进程真的拨过"，于是
  `call_end_to_report`（`:521-531`）在桥的下一条 `ended` 上**凭空**产生一次通话结束事件
  （"你刚才主动打了一通语音电话，但没能接通"），正是 §18 在跨进程那条路上修掉过的同一类假事实；
  ④ 待用开场白被留在 `PENDING_OPENINGS` 里（`mod.rs:610-613` 只在 `!reached_peer()` 时撤销），
  300 秒内若此人正好打进来，她会用那句"我打给你"的稿子接一通**来电**。
- 建议修法：确认循环里只认"本次拨号之后"的回执——把 `dialReachedAt` 解析成时刻并与拨号请求时刻
  （桥的 `dialAcceptedAt` 或本进程发起拨号前的 `now`）比较，早于它就当没有回执；测试替身补一条
  "残留回执 → 仍然 NoReceipt"的用例。
- 置信度：已复核（读了桥补丁的写入点、判据、调度器消费点与替身）

### [high] 通话记录整条写一次性超限 → 长通话的记忆**一条都不写**（回了 "刚通过电话她一点都不记得"）
- 位置：`plugins/model/src/qq_call/session.rs:2535-2560`（拼接）、`:2511-2519`（轮数上限）
- 判据：BUG
- 证据链：
  1) `plugins/model/src/qq_call/session.rs:2535-2543`：把**全部**转写轮拼成一个 `body`，
     `:2546-2549` 包成 `summary` 后整条交给 `remember_person_memory`；
     **每条 turn 的文本没有截断**（`Turn.text` 的来源见 `:1050-1057`、`:1089-1096`、`:1119-1126`）。
  2) 转写上限是 64 轮：`session.rs:43`（`MAX_TRANSCRIPT_TURNS = 64`）+ `:2511-2519`。
  3) core 的记忆正文上限是 **4096 字符 / 8 KiB**：`crates/yunxi-core/src/memory.rs:10-11`。
  4) 落库前是**整条拒绝、不截断**：`plugins/model/src/yunxi/memory_writeback.rs:447-459`
     （`content.chars().count() > MAX_MEMORY_CONTENT_CHARS → Err`，注释自己写着"那样丢的是一条记忆"），
     `archive_call` 只在 `:2558-2560` 打一行 `[ERROR]`。
  5) 量级对得上：`plugins/model/src/config/qq_call.rs:633`（`max_reply_chars: 120`）、
     `:652`（`archive_to_memory: true` 默认开）、`:661-663`（`monologue_max_chunks` 默认 30）——
     **一次"你别停、一直说"就能产出 30 段、每段最多 120 字**，再加对方那几轮与
     `"芸汐："`/`"对方："` 前缀，很容易越过 4096。40 轮 × 平均 100 字就已超限。
- 触发条件：任何一次转写累计超过约 4096 字符的通话（含长连讲、长通话），
  且 `qq_call.archive_to_memory = true`（默认）。
- 后果：这通电话在 core 的长期记忆里**完全没有记录**。这正是
  `memory_writeback.rs:471-474` 与 `session.rs:2544-2545` 注释里点名的那个已修事故（"刚通过电话，
  她一点都不记得"）在长通话上重新成立——只是失败从"写错库"变成"整条被限额拒收"。
- 建议修法：`archive_call` 按条数/字符预算做**有损但确定**的裁剪（例如保留首尾各若干轮 + 显式
  "中间省略 N 轮"），像 `:2145-2162` 的工具事实回放那样；超过上限时也必须保证写进去一条，
  不能整条丢。
- 置信度：已复核（限额、拒收路径、转写上限与默认配置四处都读过）

### [high] 收尾超时只 **detach** 回复链任务（没有 abort）→ 挂断之后她仍会执行有副作用的工具，结果全丢
- 位置：`plugins/model/src/qq_call/session.rs:585-593`
- 判据：BUG
- 证据链：
  1) `session.rs:588-593`：`timeout(RESPONDER_DRAIN, responder).await`，`responder` 是
     `kovi::tokio::spawn` 出来的 `JoinHandle`（`:402-417`）；`timeout` 超时时**把 `JoinHandle` 丢掉**，
     tokio 的语义是 detach（不是 abort）——任务继续跑。
  2) 超时点之后立刻做的是"会话已结束"的收尾：`:585` 摘掉通话登记、`:595` 关掉打断通道、
     `:599-604` 让桥挂断、`:612` 写诊断、`:613-619` **克隆当前转写并写记忆**。
  3) 被 detach 的回复链此刻最可能停在 `generate_reply` 的工具循环里（`:1681-1751`），
     其中 `run_tool_round`（`:1919-1978`）→ `execute_tool_call`（`:1982-2040`）会真的调用
     `tools.registry.execute(...)`（`:2024-2028`）——发消息、建提醒、写记忆都在这条路上，
     且**没有任何取消检查**（见下一条 finding）。
  4) 它恢复执行后想播报也会失败（打断通道已关：`:595` → `speak` 的 `interrupts.recv()` 返回 `None` →
     `:1298-1301` 返回 `Err`），于是结果是"动作发生了、话没说出来、记忆里也没这笔"。
  5) 紧接着 `:585` 已经 `drop(active_call.take())`，登记槽空了 → 新一轮通话可以立刻开始，
     而旧回复链还在用旧的 `PhoneTools`（含 `tools.ticket`）执行工具，两条链并行。
- 触发条件：一次通话里出现任何单轮耗时超过 `RESPONDER_DRAIN = 15s`（`session.rs:52`）的回合
  （模型慢 + 搜索类工具很容易到），同时采集链因到点（`max_call_seconds`，`:476-484`）、
  对方挂断或桥上报结束而 `break`。
- 后果：挂断之后仍可能发生有副作用的动作（给同一个人发消息 / 建提醒），而转写、记忆、
  记账全部已经封盘——事后没有任何地方能对上"她其实还做了什么"；也违反
  "会话结束 = 不再做事"这条直觉契约。
- 建议修法：超时后对 `responder` 显式 `abort()`（或让回复链持有一个
  `end_signal`/取消令牌并在每轮工具前检查），把"会话结束"变成真正的取消；同时把超时本身
  记成一条 WARN（现在只打"未在限定时间内收尾"）。
- 置信度：已复核

### [medium] `qq_call` 自己的工具循环与 Core 那条链的停止条件/预算/取消语义不一致
- 位置：`plugins/model/src/qq_call/session.rs:1612`、`:1679-1751`、`:1929-1935`；对照
  `crates/yunxi-core/src/runtime.rs:144-159`、`:1793-1795`、`crates/yunxi-core/src/driver.rs:340-360`
- 判据：BUG（口径分歧；`docs/yunxi-core-boundary.md:207-208` 已点名"它们没有被统一"）
- 证据链：
  1) **Core 有两维预算**：`TaskBudget { max_rounds, max_tool_actions }`
     （`crates/yunxi-core/src/runtime.rs:144-159`），每次派发 `Act` 前
     `reserve_tool_actions(..., 1)`（`runtime.rs:1793-1795`），额度用尽会
     `tool_actions_remaining > 0` 挡住（`runtime.rs:1691-1698`）。
     **`qq_call` 只有轮数**：`tool_rounds` 上限 `tool_max_rounds`（`session.rs:1724-1728`，
     默认 3：`config/qq_call.rs:661`），而 `run_tool_round` 会把模型这一轮返回的
     **全部** `payload.tool_calls` 顺序执行完（`session.rs:1929-1935`，无逐条计数、无上限）；
     模型侧也没有对 `tool_calls.len()` 设限（`plugins/model/src/model/utils.rs:3321-3336`）。
     即"每轮一个工具"和"每轮五十个工具"在电话里花的是同一个预算。
  2) **Core 在规划前/规划后/每次派发前都问宿主"还要继续吗"**
     （`crates/yunxi-core/src/driver.rs:340-360` 注释 + `runtime.rs:1670`、`:1714`、`:1749`），
     `qq_call` 的 `generate_reply` 签名里**根本没有取消信号**
     （`session.rs:1616-1624`：config/context/transcript/tools/voice/peer/hint），
     循环体内也不查 `requested_end(&end_signal)`（对比 `continue_monologue` 就查了：`:1173-1175`）。
  3) **通话时长上限只在采集链每轮 poll 时检查**（`session.rs:470-484`），
     单轮工具链可以把它整个越过——越过之后唯一的兜底就是上一条 finding 里那个 detach。
  4) 语义后果正是用户担心的那句"同一个她在不同能力上耐心不同"：同样一句"帮我查一下"，
     走 Core 主回复路径受 `max_rounds`/`max_tool_actions`/取消三重约束；
     走电话则受"3 轮 × 不限工具数、且中途不可取消"约束。
- 触发条件：电话里模型一次返回多个工具调用，或模型连轮调用；或通话到点/对方挂断发生在
  一个回合的工具链执行期间。
- 后果：电话里的工具动作总量可以远超 Core 的每任务预算；且"到点/挂断"不能中断在途动作。
- 建议修法：把 Core 的 `TaskBudget`（两维）与取消查询接进 `generate_reply`——至少在
  `run_tool_round` 前查一次 `requested_end`，并给工具动作数加与
  `MAX_TOOL_ACTIONS_PER_TRACE` 同源的逐条额度。
- 置信度：已复核

### [medium] 畸形 `[[SING …]]` / 超长 `[[STICKER …]]` 标记既不被采用也不被删除，**原样发给用户**
- 位置：`plugins/model/src/yunxi/core_model.rs:1742-1769`（与 `:1687-1724`）
- 判据：BUG
- 证据链：
  1) 该函数的注释写明契约（`:1740-1741`）："这类标记不改变投递方式，但**绝不能展示给用户**"；
     调用点上面的注释也写"标记不会漏进可见正文"（`:7541-7543`）。
  2) 实现却是"遇到畸形就 `break`"：`:1750-1756`（sing 的头必须全是
     `[A-Za-z0-9_-]`，否则 `break`）与 `:1765-1767`（sticker 的头必须过
     `normalize_core_sticker_label`，否则 `break`）——**`break` 之后这些字符不再被删除**。
     前置的 `split_core_delivery_markers`（`:1696-1716`）同样因为条件不成立而整体不消费，
     返回原正文（`:1719-1723`）。
  3) 没有任何后置防线拦它：`intrinsic_output_is_unsafe`（`:899-929`）的清单里没有
     `[[sing` / `[[sticker`；`reply_text_has_semantic_content`（`:1127-1135`）只判空/NUL/少量内部措辞，
     `"[[SING 小星星]]一闪一闪"` 会通过。
  4) 模型很容易写出这两种形态：提示词教的是 `[[SING 模板id]]`，而模板清单是
     `id（名字，N 个音节，情绪）`（`:1537-1550`、`:186`），写中文名是自然的失误；
     sticker 侧更直接——素材标签上限 64（`sticker_library.rs:29`），模型自拟一个更长的描述性标签
     就会被 `normalize_core_sticker_label`（`:1727-1736`，用 core 的 `MAX_STICKER_LABEL_CHARS=64`）
     判为 None。
  5) 这一条**只有 sticker 那半边留了日志**（`:1753-1764` 的 `sticker marker not leading`），
     sing 那半边完全静默。
- 触发条件：模型输出以 `[[SING 小星星]]` 或 `[[STICKER <超过 64 字/带控制字符的标签>]]` 开头的回复。
- 后果：用户在 QQ 里看到 `[[SING 小星星]]` 这种协议原文（QQ 侧不会把它当标记），
  且这条正文会进历史与记忆（`history_text` 用的是同一份 `response_content`）。
- 建议修法：把"找不到合法头就 `break`"改成"跳过这一处、继续扫"（`continue`），
  并在正文进入 plan 之后再加一道"残留 `[[` 就拒绝/走修复通道"的兜底；sing 也补一条 WARN。
- 置信度：已复核（四个环节都读了；未在真机上抓到一次现场实例，但触发条件由提示词措辞直接给出）

### [medium] Core 泄漏①（本片第一判据）：素材库标签进了 core 的公共 API 与长期记忆（P1+P3+P4）
- 位置：`crates/yunxi-core/src/event.rs:19-20`、`:283-294`、`:345-365`、`:392-411`；
  `crates/yunxi-core/src/lib.rs:65`；消费方 `plugins/model/src/yunxi/bridge.rs:3740-3743`
- 判据：P1 / P3 / P4
- 证据链：见上文【问 1】的 6 条（不再重复；每条都带 file:line）。
  补充一条**边界漂移的静默失败**：宿主产标签用的是自己的常量
  （`plugins/model/src/sticker_library.rs:29` `MAX_LABEL_CHARS = 64`、
  `:336` `file_stem_for_label(...take(MAX_LABEL_CHARS))`、`:590` `label_for_path` 同样截到 64），
  而 core 用 `MAX_STICKER_LABEL_CHARS`（`event.rs:602-617`）判合法性；
  这两个数由两个仓库各自维护，一旦宿主的素材库放宽（`normalize_review_label` 就已经有
  `MAX_LABEL_CHARS.min(96)` 这种分支，`sticker_memory.rs:1493-1498`），65–96 字的标签会被 core 判非法，
  经上一条 finding 的 `break` 直接漏成用户可见的 `[[STICKER …]]`。
- 触发条件：换宿主（`apps/yunxi-cli`）；或两处常量漂开。
- 后果：core 的公共类型/常量/记忆正文里带着一个只有某个宿主能解释的概念；
  第二宿主拿到的 core 契约里有一部分它永远用不上、也无法解释。
- 建议修法：把素材库标签改成宿主自有的 attachment `reference`（`event.rs:143-155` 的注释已经允许
  "adapter-owned locator"），或宿主自定义元数据；core 只保留通用位（这一条表达了什么、是不是唱/说的），
  不再导出 `MAX_STICKER_LABEL_CHARS`。
- 置信度：已复核

### [medium] Core 泄漏②：唱歌 template 的名字空间属于宿主 TTS 服务（P1）
- 位置：`crates/yunxi-core/src/event.rs:276-282`、`:327-339`、`:355-359`、`:432-462`
- 判据：P1
- 证据链：见上文【问 2】的 5 条。关键两条：
  `tools/sing-service/templates.json:4-6` 的 `id: "xiaoxingxing"` + `config/qq_sing.rs:81`
  的默认 `zichang-qingkuai` 是宿主服务的词汇；
  `crates/yunxi-core/src/event.rs:1536`、`:2257-2259` 是 core 自己的测试把它当契约。
- 触发条件：任何第二个宿主实现 `MessageContent::sing`；或 `qq_sing` 服务换模板库。
- 后果：core 的公开字段名与文档描述了一个它不认识、也无法校验的外部名字空间
  （`validate()` 对它零检查，见 `event.rs:432-462`）。
- 建议修法：把模板名收进宿主声明的能力/元数据（与"有没有唱歌通道、模板清单"同一处），
  core 只保留"这条是唱出来的"这一个通用位。
- 置信度：已复核

### [high] `kovi_bot_sticker_observations` 的群作用域行存成员原文且没有发送者列，`#删除我的数据` 删不到 `重报（仍存在，已验证）`
- 位置：`plugins/model/src/sticker_memory.rs:824-843`（写）、`:1507-1555`（删）；表结构 `:217-232`
- 判据：BUG（隐私）
- 证据链：
  1) 观察表只有 `(sticker_key, scope_type, scope_id, source_message_id, user_text, bot_context)`
     （`:217-227`），**没有 user_id / sender 列**。
  2) 群聊写入把成员原话直接落进 `user_text`：`sticker_memory.rs:826-843`，
     调用点 `plugins/model/src/model/group.rs:1166-1173`、`:1219-1227`、`:1275-1283`
     （三处都传 `&text_message`、scope 是 `sticker_scope`＝群）。
  3) `delete_user_data` 对 usage/observations/candidates **只删私聊作用域**：
     `sticker_memory.rs:1521-1550`（`WHERE scope_type = 'private' AND scope_id = $1`），
     而 `#删除我的数据` 走的正是它：`plugins/model/src/model/private.rs:1076`。
  4) 数据要留到 `memory.sticker_ttl_days`（默认 90 天）自然过期：
     `sticker_memory.rs:286-307`。
- 触发条件：用户在群里发过表情，之后在私聊发 `#删除我的数据 确认`。
- 后果：`#删除我的数据` 的回执说删掉了"与你关联的表情记忆"，但那张表里仍有该用户在群里的原话，
  且按人检索不出来（无法定位、无法补删）。
- 建议修法：给观察表加 `sender_id`（或让群作用域行也带上 `learned_by`/`source_user`），
  并让 `delete_user_data` 同时按该列删；迁移需要一次带库变更的改动。
- 置信度：已复核（0916 全仓评审第 19 条，当前 HEAD 行号如上）

### [medium] 三份 `is_loopback_http_url` 仍可被 userinfo 绕过（合成语音/歌词/通话音频可被发到任意外部主机）`重报（仍存在，已验证）`
- 位置：`plugins/model/src/config/qq_voice.rs:115-130`、`plugins/model/src/config/qq_call.rs:671-686`、
  `plugins/model/src/config/qq_sing.rs:86-101`
- 判据：BUG（隐私/边界）
- 证据链：三份逐字相同的实现都用 `authority.split(':').next()` 取主机名
  （`qq_voice.rs:127`、`qq_call.rs:683`、`qq_sing.rs:98`），
  于是 `http://127.0.0.1:80@evil.example/v1/tts` 的 host 被读成 `127.0.0.1` 而通过校验，
  真实请求会打到 `evil.example`。合成文本 / 歌词 / 通话音频因此可以明文出网。
  对照组（正确写法）在 `plugins/model/src/image_security.rs:161-167`（`Url::parse` + 显式拒绝
  `url.username()`/`url.password()`）。
- 触发条件：配置里把三段的 `base_url` 写成带 userinfo 的地址（运维笔误或配置被改）。
- 后果："必须是回环"这条承诺不成立；离开本机的就是她的合成语音与歌词。
- 建议修法：三份收敛成一处、改用 `Url::parse` + `url.host()` 并拒绝 userinfo。
- 置信度：已复核（0916 全仓评审已报，行号已核对为当前 HEAD）

### [low] `sticker_library` 的若干未收口项（并发覆盖、无 sync_all、超大文件整份读、子目录删错、清单口径）`重报（仍存在，已验证）`
- 位置：`plugins/model/src/sticker_library.rs:252-264`、`:287-293`、`:341-354`、`:699-719`、`:93`、`:195-207`
- 判据：BUG
- 证据链：
  1) 同名并发上传互踩：`store_upload` 先 `next_available_name`（`:252`，纯查询、不预留），
     临时名是最终名的纯函数 `.{name}.upload-{pid}`（`:254`），再 `rename` 覆盖（`:258`）——
     两个并发上传同名标签会算出同一个目标名，后到的 `rename` 直接覆盖先到的文件，
     且两者都返回"成功"。`rename` 前也没有 `sync_all`（`:255-258`）。
  2) 扫描只按扩展名收录（`:565-576`、`:581-585`），超大文件在 `:699-719` **整份读进内存**之后才拒；
     `read_upload`（`:287-293`）连事后大小检查都没有。
  3) 子目录素材能列出（`collect_files` 递归，`:546-568`），但 `validated_file_path`（`:299-313`）
     只接受根目录裸名 → 列表里 `nested/收到.webp` 显示为 `收到.webp`，删/读会落到根目录或报不存在。
  4) `library_listing_reply`（`:93`）写"现在有 {labels.len()} 张表情"，实际是**标签数**（`:71-93`）。
  5) 归一化后为空的标签会匹配任何查询：`resolve_in` 的 `query.contains(&normalized)`
     （`:640-643`）在 `normalized == ""` 时恒真（`normalize_for_match` 只滤空白与标点，`:655-688`），
     于是 `。。。.png` 这类标签会被任意查询选中。
- 触发条件：并发上传同名标签 / 运维放超大文件或子目录 / 库里有全标点标签。
- 后果：素材被静默覆盖或删错文件；后台下载把大文件读进内存；命令回执的数量口径错。
- 建议修法：上传用 `OpenOptions::create_new` 直接抢占最终名（失败换编号），临时名带随机后缀，
  `rename` 前 `sync_all`；扫描时就按大小拒收；列表/读/删统一用相对路径；
  `normalize_for_match` 为空即不参与匹配。
- 置信度：已复核（0916 全仓评审 §4 已列，行号已核为当前 HEAD）

### [medium] "她此刻什么状态"有两套互不可见的实现（Core `AffectState` vs 宿主 `BotPersonality`），阈值与写者都不同
- 位置：`plugins/model/src/mood_system/mod.rs:242-251`、`:353-362`、`:219-236`；
  `crates/yunxi-core/src/planner.rs:41-79`；`crates/yunxi-core/src/ports.rs:38-44`；
  `plugins/model/src/yunxi/core_model.rs:2628-2641`
- 判据：P5（+ 行为不一致）
- 证据链：
  1) **宿主一套**：`plugins/model/src/mood_system/mod.rs:242-251` 把模型判出的 mood 写进
     `BotPersonality`（`plugins/model/src/yunxi/bot_state.rs:27-56`：`current_mood` 12 个名字、
     `mood_intensity`/`energy_level`/`social_confidence`/`curiosity_level` 0..=10，**全局单行**）；
     宿主自己的判据阈值是 `understanding.mood_confidence < 35` 就沿用旧心情（`mod.rs:353-362`）、
     "同心情 + 强度差 < 2 + 30 分钟内"就不写（`mod.rs:219-236`）、时间漂移按小时段赋值（`mod.rs:419-443`）。
  2) **Core 另一套**：`crates/yunxi-core/src/planner.rs:41-79` 的 `AffectState`
     （valence/arousal ∈ [-1,1]、social_energy/curiosity ∈ [0,1]，**per-person**）；
     写入是 core 自己（`planner.rs:217-258` 用 `InteractionCues` 混），
     存储端口 `crates/yunxi-core/src/ports.rs:38-44`，宿主实现
     `plugins/model/src/yunxi/affect_store.rs:68-101`，该文件自己的注释写着"当前写者只有 Core 一个"（`:122`）。
  3) **两套互不读**：`plugins/model/src/yunxi/core_model.rs` 全文没有 `bot_state`/`BotPersonality`/
     `current_mood` 的任何引用（Core 路径的提示词只看 `input.affect`：`:2628-2641`，
     阈值 `valence ±0.35` / `arousal ±0.45` / `social_energy ≤0.35`）；
     而宿主侧渲染全局心情的地方是另一条提示词路径
     `plugins/model/src/model/utils.rs:3752-3791`，与 core 无关。
     宿主的心情还在影响投递节奏（`plugins/model/src/model/message_actions.rs:659-689`
     按 `current_mood` 决定气泡间隔、`energy_level`/`social_confidence`/`mood_intensity` 加减），
     以及主动模块的门槛（`plugins/model/src/proactive_chat/mod.rs:337`、`:505`、`:875`）。
  4) 更混的是主动那条路**同时**用两套：`plugins/model/src/proactive_chat/mod.rs:505-515`
     既读全局 `bot_state()`，又读该人的 per-person affect（`situational_curiosity`）。
- 触发条件：常态。群聊会被 `mood_system` 改写全局心情（组路径活着：`model/group.rs:1196/1249/1308`
  → `utils.rs:4009` → `:4044` → `:4102` `control_model` → `utils.rs:601`），私聊经
  `model/private.rs` 的 `private_chat_claimed`（`utils.rs:4240` → `:4269` → `:4304` → `:4323`）同样会写；
  而 Core 路径只更新/读取 per-person affect。
- 后果："她心情如何"在同一个进程里有两个真相、两套阈值、两个写者：回复语气由 Core 的 affect 决定，
  气泡节奏与主动频率由宿主全局 mood 决定；同一个人刚经历过的情绪变化可能只体现在其中一套上。
  第二个宿主（`apps/yunxi-cli`）两套都没有实现，行为必然与 QQ 宿主不同。
- 建议修法：二者选一作为唯一真相——把"她此刻的心情"定义成 Core 的状态（`AffectState` 已有端口与
  `StateUpdateProposal::Affect`），宿主只做投影（渲染措辞、节奏参数）；或明确写清两者是不同层次
  （person 级 affect vs 全局 mood）并让宿主从 core 投影出来，去掉独立写者与独立阈值。
- 置信度：已复核（读写路径、唯一性、两套阈值都逐条读过；未去比对线上两条日志的具体分歧）

---

## 2. 已确认不是问题

| 疑点 | 结论 | 依据 |
|---|---|---|
| `MAX_TOOL_CALLS`/`mood` 表把 `core_owned_enabled` 写错段 | 与 H7 无关，0916 评审已记（medium #27），未变 | `docs/code-review-2026-09-16-full-tree.md:60` |
| `#确认表情` 在私聊里 `scope=None`（能确认任意群的候选） | **不是越权**：这些命令在私聊分发层就被限制为管理员 | `plugins/model/src/model/private.rs:125` + `plugins/model/src/model/utils.rs:267-270` |
| `sticker_library::USE_COUNTS` "从不清理会无界增长" | 有界：键是 `resolve_label` 后的真实标签，标签数由 `qq_sticker.max_files` 封顶 | `sticker_library.rs:738-748`、`:498` |
| `MessageContent::is_empty()` 没把 `sing` 算进去 | 不是缺陷：sing 的正文必须非空才有意义，`is_empty` 忽略纯交付位是自洽的 | `event.rs:428-430`，且无生产调用点依赖它判 sing |
| `mood_system` 缓存无界 | 有界：`MAX_MOOD_CACHE_ENTRIES = 2048` + `prune_mood_cache` 双保险 | `mood_system/mod.rs:23`、`:495-515` |
| 宿主把 12 个心情名字泄漏进 core `AffectState` | **没有**：`AffectState` 只有 4 个平台中立的浮点，`Mood` 枚举完全留在宿主 | `planner.rs:41-48` vs `mood_system/mod.rs:45-71` |
| `qq_call` VAD 的 `frame_dbfs` 索引/除零 panic | 不可达：`chunks_exact(2)` + `samples == 0` 早退；`frame_ms` 被校验在 10..=60 | `vad.rs:174-189`、`vad.rs:69`、`config/qq_call.rs:482-487` |
| `speak()` 里的两处 `expect` | 不可达：`segments` 空已在 `:1260-1263` 早退，`pending` 在循环内恒为 `Some` | `session.rs:1271-1283` |
| `qq_call` 的 `DialLedger` / `PENDING_OPENINGS` / `DIALED_THIS_PROCESS` 无界 | 都有条数上限 + TTL（512 / 64 / 64） | `mod.rs:291`、`:418`、`:474` |
| `#打给我` 的两道判据（管理员 + 通话名单）看似矛盾 | 不是缺陷，代码与注释都写清了语义不同 | `mod.rs:200-205` + `private.rs:125-131` |
| `archive_call` 双写 legacy | 已按台账退役，只写 Core 记忆是**对的**；本报告只报它整条超限被拒 | `session.rs:2544-2562` |
| 相册语义（她否认自己的照片） | 已修，修法在提示词层且带验收脚本，未再发现代码级缺口 | `sticker_library.rs:414-432`、`docs/known-issues-log-review-2026-09-15.md:110-241` |

## 3. 说明与未覆盖

- 本片未跑测试（只读命令为主）；`qq_call` 的 dial 假桥测试（`mod.rs:1172-1900`）只覆盖单次拨号，
  上面第 1 条需要新增"残留回执"用例才能咬住。
- `qq_call/bridge.rs`、`qq_call/audio.rs`、`qq_call/diagnostics.rs`、`admin/sticker_api.rs` 已通读：
  前者只有解析与鉴权（无 panic 路径），`audio.rs` 的 `Capture`/`Playback` 都在 `Drop` 里
  `start_kill`（`audio.rs:123-127`、`:223-226`），`sticker_api.rs` 只是把 HTTP 翻成
  `sticker_library` 调用（鉴权在 admin router，body 上限 9 MiB 覆盖配置上限 8 MiB），未发现新问题。
- `qq_call/session.rs` 的 `speak()` 预取任务在每条错误分支都走 `stop_pending`
  （`session.rs:1296`、`:1307`、`:1314`、`:1327`、`:1335`），未发现 TTS 任务泄漏。
