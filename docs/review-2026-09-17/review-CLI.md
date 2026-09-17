# kovi-bot 全仓评审 —— 分片：`apps/yunxi-cli`（第二宿主验证）

审查范围：`apps/yunxi-cli/{src/lib.rs,src/state.rs,src/journal.rs,src/main.rs,tests/acceptance.rs,Cargo.toml}`
对照契约：`crates/yunxi-core/src/{channel.rs,ports.rs,planner.rs,delivery.rs,action.rs}`（按需扩到 `event.rs`/`arbiter.rs`/`driver.rs`/`conversation.rs`/`memory.rs`/`open_loop.rs`）
基线：工作区 HEAD `664bcdb`。行号均为当前 HEAD 实测。

---

## 结论

**答案：有条件能，但不能当"core 通用"的实证。** `yunxi-cli` 确实只靠 `crates/yunxi-core` 的公共 API
就能完整跑起来（`Cargo.toml:8-12` 依赖只有 `yunxi-core + chrono/serde/serde_json/thiserror`；它的源码与测试里
`voice`/`sing`/`sticker`/`qq`/`onebot`/`group` 出现 0 次），但这是因为它只实现了 core 宿主契约的**一个子集**：
`ActionPort` + `ModelBackend` + 四个 store，**不实现** `ChannelAdapter` / `DeliveryResolver`（core 指定的宿主入口
`CoreHost` 全仓 0 个构造点），也不实现 `IdentityStore` / `ConversationMemberStore` / `GoalStore` / `MindSnapshotProvider`。
core 里确实有"只为 QQ 宿主成立、第二个宿主只能忽略或只能假装"的东西：`MessageContent` 的
`voice`/`sing`/`sticker` 三个 delivery hint 与 `[语音]/[唱歌]/[表情包]` 历史词汇（其设计理由在 core 注释里
被写成"the host already parses 的标记协议"），以及动作派发里一句明确为 CLI 留的分支。最后，本仓自己的架构文档
写着 **"`yunxi-cli` 是 Fake Host，不算"** 真实第二宿主验收（`docs/yunxi-core-architecture.md:3992-3994`、
`docs/yunxi-core-boundary.md:209`、`docs/yunxi-core-v1.md:824`）——所以"core 是否真通用"这条线，
本仓目前**没有**实证。

支撑结论最强的三条证据：

1. **宿主契约没有被第二宿主验证过**：`CoreHost`（`crates/yunxi-core/src/channel.rs:28`）全仓
   `CoreHost::` 构造点为 **0**；`impl ChannelAdapter` 全仓只有 **1 处**，就是 QQ 宿主
   （`plugins/model/src/yunxi/delivery.rs:1517`）。CLI 绕开两者，直接
   `yunxi_core::drain(&mut runtime, &self.arbiter, ...)`（`apps/yunxi-cli/src/lib.rs:719-724`）。
2. **core 的领域类型带着第一宿主的标记协议**：`MessageContent::{voice,sing,sticker}`
   （`crates/yunxi-core/src/event.rs:275/282/293`）在 core 里的存在理由被写成
   "they ride inside `MessageContent` as **the marker protocol the host already parses**
   (`[[VOICE]]` / `[[SING]]` / `[[STICKER]]`, 台账 §6.6)"（`crates/yunxi-core/src/action.rs:245-251`），
   而这三个标记常量确实只存在于 QQ 宿主（`plugins/model/src/yunxi/core_model.rs:142-145`）；CLI 侧 0 次出现，
   投递时只读 `as_text()`（`apps/yunxi-cli/src/lib.rs:996`）。
3. **core 里已经有一句为第二宿主写死的分支**：`crates/yunxi-core/src/arbiter.rs:1422-1427`
   ——"The standalone CLI intentionally uses a tiny non-Tokio executor. Keep that host compatible"，
   代价是 CLI 这条路上**动作派发的执行超时被静默丢弃**（见 finding 4）。

---

## Findings

### [high] core 的 `MessageContent` 把 QQ 宿主的三个投递标记固化成了领域字段，绕开了 core 自己的 `SpeakMedium::HostDeclared`
- 位置：`crates/yunxi-core/src/event.rs:257-294`、`:314-353`、`:383-411`、`:602-620`；`crates/yunxi-core/src/action.rs:245-251`
- 判据：P1（兼 P3/P4）
- 证据链：
  1. 字段本体：`event.rs:275`（`voice: bool`）、`:282`（`sing: Option<String>`）、`:293`（`sticker: Option<String>`），
     每个都只有"宿主没有这个通道就忽略"的注释与 `#[serde(default, skip_serializing_if = ...)]`（`:259-261` 的
     `is_false` helper 注释原文是 **"payloads written before the hint existed round-trip unchanged"**）。
  2. 语义只对第一宿主成立：`:283-291` 把 `sticker` 定义成"**the host's own asset library**, identified by its label
     (e.g. `无语又想笑`)"，`:602-620` 的 `validate_sticker_label` 注释写"不做'标签是否真的存在'的判断——那是
     宿主的素材库说了算"；`sing` 定义成"the named melody template"（`:276-282`）。素材库/模板库是 QQ 宿主的资产
     （`plugins/model/src/sticker_library.rs`、`plugins/model/src/sing_reply.rs`）。
  3. core 自己承认理由是"第一宿主已经这样解析"：`action.rs:247-251`——"they ride inside `MessageContent` as
     the marker protocol **the host already parses** (`[[VOICE]]` / `[[SING]]` / `[[STICKER]]`, 台账 §6.6)"；
     这三个常量只在 `plugins/model/src/yunxi/core_model.rs:142-145`。
  4. core 同时拥有通用机制却没被这条路用：`SpeakMedium::HostDeclared(HostMedium)`（`action.rs:266-311`），
     QQ 宿主用它声明了 `qq.call`（`plugins/model/src/yunxi/host_mediums.rs:32-40`），CLI 侧完全没出现
     （见 Q3）。即"通用抽象已就位，具体能力仍以硬编码字段留在 core"。
  5. 第二宿主只能忽略：`apps/yunxi-cli` 的源码与测试里 `voice`/`sing`/`sticker` **零命中**（`grep -rniw` 实测），
     投递侧唯一读取入口是 `MessageContent::as_text()`（`apps/yunxi-cli/src/lib.rs:996`），构造侧只调用
     `MessageContent::text`（`lib.rs:90,158,176,204,569`）。
- 触发条件：任何不是 QQ 的宿主，或任何按 `docs/yunxi-core-architecture.md:3981-3982`（"宿主没有对应通道就忽略它，按文本发"）
  实现投递的宿主。
- 后果：core 的公共 API/校验/历史渲染都为"有素材库和曲库的宿主"定型；换宿主后这三个字段要么被忽略（信息静默降级），
  要么逼新宿主实现第一宿主的资产概念。这不影响 CLI 的功能正确性（它永远不构造这三个提示），但它直接否证
  "core 里不能包含单个 host 的兼容"这条判据。
- 建议修法：把这三档改走 `SpeakMedium::HostDeclared` 或给 `MessageContent` 一个宿主声明的"表达方式"通道，
  由宿主在声明里给名字与属性，core 只保留"只能出声的媒介不能带图"这类属性判据。
- 置信度：已复核

### [high] "第二宿主"根本没有实现 core 的宿主接缝：`CoreHost` 是死代码，`ChannelAdapter` 只有 QQ 一个实现
- 位置：`crates/yunxi-core/src/channel.rs:17-24`（trait）、`:28-110`（`CoreHost`）；`apps/yunxi-cli/src/lib.rs:353-354,706-724`
- 判据：P4（抽象没有被真正使用）
- 证据链：
  1. `grep -rn "CoreHost::" --include=*.rs .` → **0 命中**；`CoreHost` 只出现在它自己的定义与 `lib.rs:47` 的
     re-export。连 `channel.rs:118-186` 自己的测试都只建 `FakeAdapter`，不建 `CoreHost`。
  2. `grep -rn "impl ChannelAdapter" --include=*.rs .` → 只有 `plugins/model/src/yunxi/delivery.rs:1517`（QQ）。
  3. CLI 不用 `CoreHost::new`，而是自己拼 `ActionArbiter::new(ActionArbiterConfig::default().with_capabilities(...))`
     并用 `yunxi_core::drain(&mut runtime, &self.arbiter, &action_port, &mut observer)` 驱动
     （`apps/yunxi-cli/src/lib.rs:353-354`、`:713-724`）。
  4. 架构文档把 CLI 列为"同一套回路"的参考实现（`docs/yunxi-core-architecture.md:3935-3938`），
     但同一份文档又声明 CLI 不算真实第二宿主验收（`:3992-3994`）。前者与代码不符：CLI 走的是
     `drain` 直连，不是 `CoreHost`。
- 触发条件：任何人以 CLI 为样板接新宿主（`docs/jarvis-roadmap.md:74` 已有这个计划），会照抄这条绕过路径，
  于是 `ChannelAdapter`/`CoreHost` 永远只有 QQ 一个实现。
- 后果：core 声称的"宿主接缝"（channel.rs:3-5 "A channel adapter is the only object a host needs to provide
  for visible delivery"）在第二宿主上零覆盖；"core 通用"这条线拿到的是 `ActionPort`+store 的可复用性证据，
  不是宿主契约的证据。
- 建议修法：让 `yunxi-cli` 用 `CoreHost::new` + 一个真 `ChannelAdapter`（`platform_id = "cli"`、
  `DeliveryResolver` 返回它唯一的会话），否则把 `CoreHost` 从公共 API 里删掉，别让它冒充已验证的接缝。
- 置信度：已复核

### [high] 重报（仍存在，已验证）：CLI 把 core 的"缺 directive = Wait"实现成 Continue，验收测试把反向契约钉死
- 位置：`apps/yunxi-cli/src/lib.rs:756-773`（尤其 `:763-765`）；`apps/yunxi-cli/tests/acceptance.rs:169-171`
- 判据：BUG（旧 H18，`docs/code-review-2026-09-16-full-tree.md:464-479`，当时判 high/已复核）
- 证据链：
  1. 当前代码仍是 `report.expected_directive.unwrap_or(ConversationTurnDirective::Continue)`
     （`apps/yunxi-cli/src/lib.rs:763-765`），注释也仍是"a visible reply without one continues the exchange"。
  2. core 契约相反：`expected_directive` 只在 plan 含 `StateUpdateProposal::ConversationDirective` 时才有值
     （`crates/yunxi-core/src/driver.rs:497-505`）；`ConversationLifecycle::record_outbound` 对 `None` 的处理是
     `unwrap_or(Wait)`，注释明写"缺 directive 是一次决定……只有显式 `Continue` 才排下一轮"
     （`crates/yunxi-core/src/conversation.rs:309-317`）。
  3. 反向契约被测试钉死：`tests/acceptance.rs:169-171` 在一次普通 "hello" 回复之后断言
     `lifecycle.directive() == ConversationTurnDirective::Continue`；CLI 的 `FakeModel` 在普通回复路径上确实
     不产生 directive（`lib.rs:123-126`、`:200-211`）。
  4. 默认自动化开着：`main.rs:45` 的 `YUNXI_CLI_AUTONOMY` 默认为 true，于是普通回复后按 `direct_cooldown`
   （默认 3000ms，`main.rs:128`）就会开始自主续聊——即 `6e3f47a` 在生产修掉的那类"自言自语"。
- 触发条件：任何一次普通回复（`FakeModel` 默认路径），且 `YUNXI_CLI_AUTONOMY` 未显式关掉。
- 后果：验证器钉住了被 core 否决的规则。按 core 语义修 CLI 会让既有用例立刻变红；更糟的是这个反向规则
  会被当样板搬进下一个宿主（roadmap 计划这么做）。"第二宿主验证"因此对生命周期语义是**负向**证据。
- 建议修法：删掉 `unwrap_or(Continue)` 原样透传 `expected_directive`，改注释，把 `acceptance.rs:169-171`
  的期望改成 `Wait`。
- 置信度：已复核

### [medium] core 的动作派发里写死了"CLI 没有 Tokio"的分支，代价是这条路上执行超时静默失效
- 位置：`crates/yunxi-core/src/arbiter.rs:1422-1427`
- 判据：P2（宿主行为写进 core；后果为 BUG）
- 证据链：
  1. 原文注释点名 CLI："The standalone CLI intentionally uses a tiny non-Tokio executor. Keep that host compatible;
     production hosts with a Tokio reactor get the bounded resolver + adapter budget below."
     随后 `execution_timeout.filter(|_| tokio::runtime::Handle::try_current().is_ok())`——**没有 Tokio reactor 时
     `execution_deadline` 直接是 `None`**，超时完全不设。
  2. 被丢掉的预算来自 `crates/yunxi-core/src/runtime.rs:71-84`：单动作 30s（`DEFAULT_ACTION_DISPATCH_TIMEOUT`）、
     一整轮动作阶段 65s（`DEFAULT_PLAN_ACTION_DISPATCH_TIMEOUT`），由 `runtime.rs:1829-1833` 传进来；
     注释写着"Keep one stuck adapter from freezing the runtime worker and every later conversation turn"。
  3. CLI 正是"没有 Tokio reactor"的宿主：`apps/yunxi-cli/src/lib.rs:1004-1017` 的 `block_on` 用 `Waker::noop()`
     + `thread::yield_now()` 自旋，CLI 依赖里没有 tokio（`apps/yunxi-cli/Cargo.toml:8-12`）。
- 触发条件：CLI（或任何非 Tokio 宿主）的 `ActionPort` future 返回 `Pending` 且永不被唤醒——例如宿主的
  `execute_act` 在等一个外部事件。
- 后果：core 承诺的"卡住的适配器不能冻住 runtime"这条保证在第二宿主上不成立；CLI 的 `block_on` 会
  `thread::yield_now()` 无限自旋（100% CPU），且此时 `turn_gate` 与 `runtime` 互斥锁都被持有
  （`lib.rs:530-533`、`:707-710`），整个宿主永久卡死。仓内 `FakeEnvironment` 立即 Ready，所以今天打不出来。
- 建议修法：把超时从"必须要有 tokio reactor"里解出来（例如改用宿主提供的 deadline/预算端口，或让
  `ActionArbiterConfig` 声明"本宿主是否自带超时"并 fail-closed 拒绝不自带超时又无 reactor 的组合）。
- 置信度：已复核（仓内无触发实例；因果链已读通）

### [medium] 不注册 `DeliveryResolver` 时 core 不 fail closed：给"某个人"的 Speak 会绕过落点校验，CLI 可以"假装投递成功"
- 位置：`crates/yunxi-core/src/arbiter.rs:1428-1469`；`apps/yunxi-cli/src/lib.rs:353-354,244-252,838-913`
- 判据：P6（第二个宿主只能假装满足）
- 证据链：
  1. 唯一的落点闸门是 `if let ProposedAction::Speak(speak) = &action && let Some(person_id) = speak.person_id()
     && let Some(resolver) = &self.delivery_resolver`（`arbiter.rs:1430-1433`）——`delivery_resolver` 为 `None`
     时整段跳过，`validate_at`（`arbiter.rs:1090-1148`）也不检查它。
  2. CLI 恰恰不注册 resolver：`ActionArbiter::new(ActionArbiterConfig::default().with_capabilities(capabilities))`
     （`lib.rs:353-354`），全仓对 `with_delivery_resolver` 的**生产**调用只有 `channel.rs:58` 的 `CoreHost::new`
   （另两处是 core 内部测试，`arbiter.rs:2329`/`:2369`）。
  3. CLI 的端口对"目标是某人"的动作没有落点可用：`SpeakAction::conversation_id()` 对 `SpeakTarget::Person`
     返回 `None`（`action.rs:584-589`），而 `FakeEnvironment` 直接把这个 `None` 塞进
     `ExpressionOutcome::Delivered { conversation_id }`（`lib.rs:244-252`）；`response_from_actions` 只看
     `Delivered` 就把整体判成 `HostResponse::Delivered`（`lib.rs:857-873`、`:907-912`）。
  4. 宿主完全能构造这条路径：`CognitiveIntent::Speak { target, medium, .. }` 是公开变体，
     `ActionDescriptor::new(Speak)` 不限制 scope（`arbiter.rs:225-233`），`supports(Speak, Person)` 成立。
- 触发条件：CLI 的模型（或任何自接模型）产出一次主动接触 `CognitiveIntent::proactive(person_id, ...)`
  （`crates/yunxi-core/src/intent.rs:147-162` 或直接构造 `CognitiveIntent::Speak`，`intent.rs:31-40`）。
- 后果：一个没有任何投递路由的宿主可以回报"送达了"，而 `conversation_id` 是 `None`——在真实的第二个宿主上
  就是"消息没有落点却记为成功"。这与本仓其它地方的 fail-closed（未声明工具被拒、端口默认实现拒绝）方向相反。
- 建议修法：把"宿主是否支持主动接触"变成显式声明；未声明/未注册 resolver 时，对人 Speak 应被拒成
  `TargetUnavailable`，而不是直接下发到端口。
- 置信度：已复核（仓内无模型触发它，但链路已逐段读通）

### [medium] "哪些记忆进上下文"这条认知判断留在宿主里，两个实现已经不一致（CLI 的注释还宣称一致）
- 位置：`apps/yunxi-cli/src/state.rs:343-394`（`:364-365` 是那句宣称）；对照
  `plugins/model/src/yunxi/memory_store.rs:1012-1049`、`:654-704`、`:995-997`
- 判据：P5（core 该有而没有；反向泄漏）
- 证据链：
  1. core 的端口契约只说"每条取数分支都要应用 scope 与 kind 过滤"（`crates/yunxi-core/src/ports.rs:438-449`），
     对**召回下限与排序**只字未提；core 自己的文档却是**用第一宿主的私有函数名**来定义这条语义的：
     `crates/yunxi-core/src/memory.rs:476-485`（"候选不足时用最近的记忆补满（`backfill_recall_pool`，为的是背景管够）"），
     而 `backfill_recall_pool` 只存在于 `plugins/model/src/yunxi/memory_store.rs:654`。
  2. CLI 版本（`state.rs:366-392`）：命中的候选与补满池**都**按 `(importance DESC, occurred_at DESC, id DESC)` 排，
     文本命中用 `content().to_lowercase().contains(needle)`（`:369`），**不看 tags**。
  3. QQ 宿主版本：命中候选按 `(text_relevance, 语义相似度, importance, freshness)` 排
     （`memory_store.rs:1018-1049`），补满池按 `occurred_at DESC, id DESC` 排（`:675`），文本命中走
     `text_relevance(content, **tags**, query) > 0`（`:995-997`），即词面/token 覆盖 + 标签命中。
  4. CLI 的注释却写"这条语义与 `PostgresMemoryStore` 的候选回退一致——两个实现必须给出同样的召回下限"（`state.rs:364-365`），
     实际上补满的**选谁**就不一致：窄查询下 CLI 取"最重要的"，Postgres 取"最新的"。
- 触发条件：任何用了查询词的召回，且候选多于 `limit`；或查询词命中记忆的 tag（CLI 写 `cli_ingress` tag，
  `state.rs:292`）而非正文。
- 后果：同一条 core 查询在两个宿主上会得到不同的背景集合 → 同一份记忆、同一个问题，第二个宿主的回答依据与
  第一个不同；而且这条规则没有 core 所有者，第三个宿主只能再猜一次。
- 建议修法：把召回下限与排序（或至少"候选不足时补满到 limit、按什么键补"）写进 `MemoryStore` 的契约或
  core 的共享函数，两个宿主都调它。
- 置信度：已复核

### [medium] core 的历史渲染把"投递提示"当既成事实：按文档忽略该提示的宿主，会让她在上下文里"唱过/说过语音"
- 位置：`crates/yunxi-core/src/working_state.rs:129-137` → `crates/yunxi-core/src/event.rs:383-411`；投递回执复制处 `crates/yunxi-core/src/runtime.rs:3711-3735`
- 判据：BUG（与 finding 1 同根因）
- 证据链：
  1. `MessageSent` 事件的内容直接取 `speak.content.clone()`（`runtime.rs:3714-3722`），不区分宿主实际怎么送的。
  2. 工作状态/上下文渲染走 `history_text()`（`working_state.rs:131-137`），而 `history_text` 只看提示位：
     `is_sing()` → `"[唱歌] {text}"`、`voice` → `"[语音] {text}"`、`sticker` → `"[表情包] {label}"`
     （`event.rs:392-411`）。
  3. 但同一份 core 的架构文档要求新宿主对这三个提示的做法是**忽略、按文本发**
     （`docs/yunxi-core-architecture.md:3981-3982`），`event.rs:269-273` 也写"a host without a voice channel
     simply ignores the hint and sends `text`"。
  4. 这个函数的注释自己记录了它要防的事故正是"历史与事实不符"（`event.rs:386-390`，2026-09-14 线上"她唱歌被记成打歌词"）。
- 触发条件：任何宿主设置 `voice`/`sing`/`sticker` 提示但按文档降级为文本投递（CLI 今天不设置，故仓内无触发点；
  §140.5 却是给新宿主的推荐做法）。
- 后果：core 自己记录的对话历史与用户实际看到的不一致（"她说唱了一段"而实际是一条文字），下一轮模型据此答错——
  这正是 `event.rs:387-390` 记录的故障类，只是方向反过来。
- 建议修法：历史标记应由**投递结果**决定（端口回报实际形态），或在 `Delivered` 时清除未被宿主兑现的提示位。
- 置信度：已复核（仓内无触发实例）

### [medium] 重报（仍存在，已验证）：CLI journal 明文落盘但没有 0600，和同 crate 的状态文件处理相反
- 位置：`apps/yunxi-cli/src/journal.rs:145-149`；对照 `apps/yunxi-cli/src/state.rs:924-929`
- 判据：BUG（隐私面；旧 §12.2，`docs/code-review-2026-09-16-full-tree.md:1106`）
- 证据链：
  1. journal 只有 `OpenOptions::new().create(true).read(true).append(true)`，没有任何 `mode`（`journal.rs:145-149`）。
  2. 同一 crate 的 `CliCoreState` 明确处理了同一件事：`#[cfg(unix)] options.mode(0o600)`，注释
     "Unix state can contain personal memory, so never inherit a broad process umask"（`state.rs:924-929`）。
  3. journal 里存的东西与状态文件同级敏感：`TurnStarted.input` 是用户原话、`TurnCompleted.response.message`
     是她发出的原文（`journal.rs:27-44`）。
  4. 触发只要求 `YUNXI_CLI_JOURNAL` 被设置（`main.rs:12-16`），且文件此前不存在。
- 触发条件：同机其它本地用户；进程 umask 常见为 022 → 文件 0644 可读。
- 后果：用户的对话原文与她的回复在默认权限下对同机其他用户可读（多用户/共享主机）。
- 建议修法：journal 创建时同样 `mode(0o600)`（并补一条断言权限的用例，照 `state.rs:1192-1203`）。
- 置信度：已复核

### [low] 一轮多回合时，宿主的可见投递结论只看最后一个回合，早先回合的投递被漏记
- 位置：`apps/yunxi-cli/src/lib.rs:737-753`（`observer.turns.pop()`）、`:586-591`（用响应决定是否记 outbound）、`:838-914`
- 判据：BUG
- 证据链：
  1. `CognitiveTurnObserver::on_turn` 每个被处理的回合被调用一次（`crates/yunxi-core/src/driver.rs:440`），
     所以一次带工具跟进的 cycle 会在 `observer.turns` 里留下多条报告；`TurnReport.delivered_replies` 也是
     按回合记的（`driver.rs:65-67`）。
  2. CLI 只取 `pop()` 出来的最后一条报告来算响应（`lib.rs:737-753`），并用这个响应决定是否记 outbound
     （`lib.rs:586-591` → `:756-773`）。作者显然知道会有多回合（`:728-736` 专门去找自主回合的报告），
     但响应只算了最后一回合。
  3. 触发形态："同一轮里既回复又调工具"的 plan：第 1 回合投递了回复 + 调工具，工具跟进产生的第 2 回合
     模型选择沉默 → `response_from_actions` 得到 `HostResponse::Noop`（`lib.rs:903-913`）。
- 触发条件：宿主自己的模型在同一 plan 里同时给出 reply 与工具调用，并在工具补回的回合里保持沉默
  （仓内 3 个测试模型都不满足，故未暴露）。
- 后果：明明发出过一条可见消息，宿主却报"(no action)"，且 `record_reactive_outbound` 不执行
  （`lib.rs:587-590`）——生命周期没记下"她说过话"，冷却不生效，空闲后会更早触发自主续聊。
- 建议修法：按整轮 cycle 汇总所有回合的投递（或直接使用 core 的 `TurnReport.delivered_replies`）。
- 置信度：已复核（仓内无触发模型）

---

## 分片问题逐条回答（Q1–Q7）

### Q1. 实现了哪些 core trait，没实现哪些？

**实现**（都有唯一入口）：
| trait | 位置 |
|---|---|
| `ModelBackend` | `apps/yunxi-cli/src/lib.rs:46`（`FakeModel`）；`tests/acceptance.rs:24/57/571/687` |
| `ActionPort` | `lib.rs:232`（`FakeEnvironment`）、`lib.rs:931`（`CliActionPort` 转发）；`tests/acceptance.rs:626/727` |
| `MemoryStore` | `apps/yunxi-cli/src/state.rs:739` |
| `OpenLoopStore` | `state.rs:786` |
| `RelationStore` | `state.rs:773` |
| `AffectStore` | `state.rs:753` |
| `CognitiveTurnObserver` | `lib.rs:963` |

**没实现**：
| trait / 契约 | 定义处 | 性质 |
|---|---|---|
| `ChannelAdapter` | `crates/yunxi-core/src/channel.rs:17` | **宿主接缝，CLI 完全绕开**（见 finding 2） |
| `DeliveryResolver` | `crates/yunxi-core/src/delivery.rs:33` | 可空 ⇒ core 不 fail closed（见 finding 5）；CLI 无出站路由 |
| `IdentityStore` | `crates/yunxi-core/src/ports.rs:264` | 可选：CLI 自己造稳定 Person/Conversation ID（`state.rs:100-101,219-248`），不需要"外部 id → Core id"。**能做到，只是不需要** |
| `ConversationMemberStore` | `ports.rs:304` | 可选：只有一个 Direct 会话，无成员表。能做到 |
| `GoalStore` | `ports.rs:93` | 可选（全部方法有 unavailable 默认实现）。**没实现导致 CLI 用不了 core 的 goal 通道**：`StateUpdateProposal::StartGoal` 会走 `services.goals.create`（`runtime.rs:2548-2558`）而拿到 `Unavailable` → 该轮状态更新报错。CLI 的 `core_services` 只装 4 个 store（`lib.rs:916-925`） |
| `MindSnapshotProvider` | `ports.rs:161` | 可选（`CoreServices::new` 填 `None`） |
| `Clock` | `ports.rs:713` | 没用到；CLI 显式传时间戳（`lib.rs:525-529`） |

**结论**：没实现的部分**没有一条是"CLI 做不到"**——`IdentityStore`/`ConversationMemberStore`/`GoalStore` 都可以
照 `CliCoreState` 的样子实现。真正的缺口在另一边：**core 指定的宿主接缝（`ChannelAdapter` + `DeliveryResolver`
+ `CoreHost`）没有被第二个宿主验证过**，而 CLI 用来替代它的是 `drain` 直连。

### Q2. `voice` / `sing` / `sticker` 三个 hint，CLI 怎么处理？是单个宿主的兼容吗？

CLI **完全忽略**，而且是结构性忽略：`grep -rniw 'voice|sing|sticker'` 在 `apps/yunxi-cli/{src,tests}` 上 0 命中；
它只构造 `MessageContent::text`，投递时只读 `as_text()`（`lib.rs:996`）。字段是私有的，CLI 连"看见"它们都做不到。

**判断：是单个宿主的兼容，而且是本仓最典型的一处。** 理由不是"CLI 用不上"，而是 core 自己的证据链：
(a) 这三个字段解决的问题是宿主素材库/曲库（`event.rs:283-291`、`:602-620`），只有 QQ 宿主有这两种资产；
(b) core 在 `action.rs:247-251` 明说它们存在是因为"the host already parses 的标记协议"，常量只活在
`plugins/model/src/yunxi/core_model.rs:142-145`；
(c) 兼容写法齐全：`#[serde(default, skip_serializing_if)]` + `is_false` 的注释
"payloads written before the hint existed round-trip unchanged"（`event.rs:257-261`）；
(d) 同一份 core 已经有通用的 `SpeakMedium::HostDeclared`（`action.rs:266-311`）却没被这条路使用。

补充：这不是"文档笔记"层面的判断——这三个字段带着 core 侧的校验（`event.rs:602-620`）、
`is_empty()` 语义（`event.rs:428-429`）与历史词汇（`event.rs:392-411`），是实打实的领域类型。

### Q3. `SpeakMedium::HostDeclared(HostMedium)` 用了吗？

**没用，但是"不需要"，不是"用不了"。**
- CLI 侧对 `HostDeclared`/`HostMedium` 零引用（全仓 grep：只有 core 与 QQ 宿主
  `plugins/model/src/yunxi/host_mediums.rs:32-40`）。
- "用不了"不成立：`CognitiveIntent::Speak { target, medium, content, .. }` 是公开变体（`intent.rs:31-40`），
  任何 model backend 都能直接构造带声明媒介的意图；`CognitiveIntent::reply` 只是把 medium 固定成
  `SpeakMedium::Message` 的便捷构造（`intent.rs:118-127`）。CLI 现在只用 `reply`，所以没用到这条路径。
- 因此这条泛化路径**在 core 里是被 QQ 宿主验证的**（`qq.call`），CLI 没有为它提供第二个数据点。

### Q4. `EnvironmentCapabilities` / `ActionDescriptor`：CLI 声明了什么？有没有只能填假值的字段？

CLI 只声明一个能力：`EnvironmentCapabilities::new([ActionDescriptor::new(ActionCapability::Speak)])`
（`lib.rs:343-344`）；需要工具时显式加（`lib.rs:400-454`，验收用例 `tests/acceptance.rs:662`/`:770`）。
诚实、无多报。

只能填无意义值的地方（都不是缺陷，但确实是"CLI 语境下没有意义"的字段）：
- `ActionDescriptor.effect` / `may_carry_foreign_text`（`arbiter.rs:88-103`）只对**工具**声明有意义
  （消费点是 `effect_of`/`may_carry_foreign_text`，按 `tool` 名查，`arbiter.rs:348-359`）。
  CLI 的 `Speak` 描述符由 `ActionDescriptor::new` 填成 `outward`/`false`（`arbiter.rs:225-233`），
  这两个值对它永远不被读取。
- `AutonomyPolicy` 强制四个窗口都必须 > 0（`conversation.rs:54-71`），包括 CLI 根本不存在的 group：
  `main.rs:135-141` 只能把 `group_idle`/`group_cooldown` 写成与 direct 相同的值。
  （`ConversationKind::Group` 本身是通用概念，不算泄漏；但"没有群概念的宿主也必须给出非零群窗口"是
  类型形状上的宿主假设。）

### Q5. 有没有 core 类型让 CLI 不得不引入 QQ 概念，或只能"假装"？

不能算"不得不引入 QQ 概念"——CLI 全仓 `qq`/`onebot`/`group` 零命中（唯一的 "QQ" 是 `lib.rs:6`
"independent from Kovi and QQ" 这句声明）。但有两处**只能假装**：
1. **主动接触没有落点**：`SpeakTarget::Person` 的动作在 CLI 上 `conversation_id()` 为 `None`
   （`action.rs:584-589`），`FakeEnvironment` 照样回报 `Delivered`（`lib.rs:244-252`），宿主也照样报"送达"
   ——见 finding 5。
2. **goal 通道**：`DecisionPlan.goal` / `StateUpdateProposal::StartGoal` 在 CLI 上没有 store，
   只会得到 `GoalStoreError::Unavailable`（`runtime.rs:2548-2558` + `lib.rs:916-925`）；
   §137.4 要求第二宿主核对 "Goal 一致性"，CLI 连通道都没有。

### Q6. CLI 里有没有"因为 QQ 宿主是这样，所以这里也这样"的注释/代码？

只有一处，而且是**对齐契约**而不是引入概念：`state.rs:364-365`——"这条语义与 `PostgresMemoryStore`
的候选回退一致——两个实现必须给出同样的召回下限"。它把第一宿主的私有实现当成了契约（见 finding 6）。
其余提到宿主的注释都是"宿主该做什么"的通用说明（`lib.rs:6`、`:161`、`:892`，`tests/acceptance.rs:502-521`）。

### Q7. `tests/acceptance.rs` 真的端到端跑 core 了吗？

**跑了，而且是真端到端**：所有用例都经 `CliHost::process_line*` → `CoreServices` → `drain`
（`lib.rs:706-754`）→ `ActionArbiter` → `ActionPort`，没有 mock 掉 core 的回路。覆盖到：
- 计划校验与多意图投递（`acceptance.rs:85-137`）；
- 多回合工具跟进：成功（`:657-676`）与失败（`:763-785`）两条路，并在模型里断言
  `WorkingAttempt`（`:586-595`）；
- 自主回合的完整生命周期：idle/cooldown/End/Wait/新入站重置（`:152-309`）；
- 持久化：journal 崩溃尾截断（`:324-386`）、状态快照重启恢复（内存/未结之事/affect/relation，`:405-477`）、
  容量失败必须报出来（`:480-527`）。
**没覆盖**（所以"通用性"没被验证的部分）：`ChannelAdapter`/`CoreHost`、`DeliveryResolver`/主动接触、
`Group` 会话、groupId/participants、声明媒介（`HostDeclared`）、goal 通道、`IdentityStore`、
`MindSnapshotProvider`。也就是说它验证的是 **CLI 自己那一小片**，而不是宿主契约。

---

## 旧清单复核（`docs/code-review-2026-09-16-full-tree.md` §12.2 的 CLI 条目）

| 旧条目 | 当前状态 | 当前行号 |
|---|---|---|
| `journal.rs:145-149` 无 0600 | **仍存在**（已重报，见 finding 8） | `journal.rs:145-149` vs `state.rs:924-929` |
| journal 总大小与读取内存无界 | **仍存在**：`records()` 把全部记录读进 `Vec`，`read_records` 只限单条（128 KiB），无总上限 | `journal.rs:171-179`、`:248-317` |
| `state.rs` 的 `generation` 只自增、无跨进程 CAS/文件锁 | **仍存在**：`transact` 只在进程内 `Mutex` + 单文件 rename 原子替换 | `state.rs:297-317`、`:955-983` |
| `main.rs` 退出码恒 0 | **仍存在**：输入错误分支 `eprintln!` 后 `break`，`main` 返回 `Ok(())` | `main.rs:71-74`、`:111` |
| `lib.rs:969-975` 静默吞掉循环中间的 planner 错误 | **仍存在**，且注释明说是有意的（"the earlier round's delivery already happened"） | `lib.rs:964-975` |

---

## 已确认不是问题

1. **core 生产代码里没有平台专有词**：`grep -rniE '\bqq\b|onebot|kovi|napcat' crates/yunxi-core/src` 的命中
   全部是注释或 `#[cfg(test)]` 夹具（如 `working_state.rs:774` 的 `"qq.call.ended"`、`action.rs:1528` 的
   `"QQ.Call"` 非法名用例、`runtime.rs:6213` 的 `external_reference`）。符合 `docs/yunxi-core-architecture.md:3998`
   的自检；`ConversationKind::{Direct,Group}` 是通用多会话概念，不算泄漏。
2. **CLI 的 `MessageContent` 处理不会丢信息**：CLI 输入来自 stdin 文本、输出只发文本，从不设置三个 hint，
   所以 `as_text()` 足够；`history_text()` 的缺失在 CLI 语境下无实际损失（见 finding 7 才是它的真实风险面）。
3. **CLI 的四个 store 满足 core 的文档化契约**：`MemoryStore` 的 scope + kind + `requires_subject`
   在每条分支都应用（`state.rs:352-362`）；`OpenLoopStore::claim_due` 在单锁内原子认领
   （`state.rs:584-611`）；租约直接引用 core 常量（`state.rs:30-31`）；`defer` 的三条判据调用 core 的
   `OpenLoop::deferred` 而不是自己重写（`state.rs:626-644`）。`recover_stale_triggered` 的计数不会虚高：
   被过滤的项一定满足 `stale_recovery` 的返回条件（`state.rs:707-734` vs `open_loop.rs:564-583`）。
4. **`AutonomyPolicy` 的 group 窗口**：虽然 CLI 只能把 `group_idle`/`group_cooldown` 复制成 direct 值
   （`main.rs:135-141`），但这是类型形状问题，不是语义泄漏；group 是通用概念。
5. **`ActionDescriptor::new` 与 serde 默认值不一致**（构造给 `may_carry_foreign_text=false`、
   `#[serde(default)]` 给 true，`arbiter.rs:102-103,231`）：该字段只按 tool 名消费，对 `Speak` 描述符无影响，
   且"忘记声明 → true → fail closed"是文档化的意图。
6. **`CliHost` 用 `ActionArbiterConfig::default()` 不构成越权**：效应上限由 core 自己算的
   `round_effect_ceiling` 判定（`runtime.rs:1807-1825`）——与上一轮评审 `§12.3` 的结论一致，复核仍成立。
7. **`block_on` 自旋本身可接受**：它对立即 Ready 的 fake 端口是正确的单线程执行器（`lib.rs:1001-1017`）；
   问题只在 core 没有给它兜超时（finding 4），不是这段代码写法错。
8. **验收测试不是"只测边角"**：见 Q7；它真的驱动 core 的 driver/arbiter/planner 校验/状态更新，
   只是覆盖面仅限 CLI 自身形状。
