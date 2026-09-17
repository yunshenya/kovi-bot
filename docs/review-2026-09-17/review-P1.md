# 评审分片 P1：core 的接口面 / Core purity

基线：HEAD `664bcdb`。分片文件已逐行读完：`event.rs`(2422)、`action.rs`(1664)、`arbiter.rs`(3113)、
`channel.rs`(187)、`ports.rs`(959)、`delivery.rs`(80)、`identity.rs`(685)、`conversation.rs`(630)、
`intent.rs`(489)、`lib.rs`(163)。为取证另读了跨 crate 的调用点（`plugins/model/src/yunxi/*`、
`apps/yunxi-cli/src/*`、`crates/yunxi-core/src/{proactive,driver,working_state,model/turn_gate}.rs`），
均在证据链里标出行号。未修改任何文件。

**结论摘要**：P1 判据在这一片**成立**。`MessageContent` 上的 `voice`/`sing`/`sticker` 三个字段
就是 QQ 宿主的媒介分类被硬编码进 core 的对外领域类型，而 core 自己已经有一条泛化的
宿主声明媒介路径（`SpeakMedium::HostDeclared`/`HostMedium`）在跑另一件事（`qq.call`）。
`action.rs:247-251` 为这三个字段写的理由（"它们以宿主已解析的 marker 协议搭车"）**与代码不符**。

---

### [high] `MessageContent` 的 `voice`/`sing`/`sticker` 是 QQ 宿主的媒介词汇被写进 core 的对外类型；换掉宿主后 `sing`/`sticker` 整句说不通

- 位置：`crates/yunxi-core/src/event.rs:263-294`（字段）、`:19-20`（常量）、`:355-411`（取值与 `history_text`）、
  `:594-617`（`validate_sticker_label`）、`:428-430`（`is_empty`）；`crates/yunxi-core/src/lib.rs:65`（导出）
- 判据：P1
- 证据链：
  1. `event.rs:283-293` 的字段语义就是"宿主素材库的键"：`/// Delivery hint: attach a sticker from the host's own asset library, identified by its label (e.g. 无语又想笑)`、`/// A host without a sticker library ignores the hint`。`event.rs:19` 的常量注释写得更直白：`/// 表情包标签是素材库的键，不是路径也不是 URL`。core 里**没有**任何"素材库"概念，这个键只对拥有素材库的宿主有意义。
  2. `event.rs:20` `pub const MAX_STICKER_LABEL_CHARS: usize = 64;` 由 `lib.rs:65` 放进 core 的公共 API，`event.rs:602-617` 的 `validate_sticker_label` 用来校验"标签的形状"（非空、单行、≤64 字符），错误类型 `MessageValidationError::InvalidStickerLabel`（`event.rs:594-595`）。于是"素材库的键长什么样"成了内核公共契约的一部分；宿主侧也确实在用它（`plugins/model/src/yunxi/core_model.rs:1730` 引 `yunxi_core::MAX_STICKER_LABEL_CHARS`），所以改 core 要连宿主一起改。
  3. `event.rs:276-282` 的 `sing` 同构但更强：`/// Delivery hint: sing `text` to the named melody template.` + `/// Only set when the host has a singing channel *and* advertised the template`。core 里没有任何"模板"注册表，模板名是纯不透明串，但字段的**存在**预设了一个"按命名模板合成歌声"的服务。
  4. `history_text()`（`event.rs:392-411`）把 `[唱歌]` / `[语音]` / `[表情包] {label}` 前缀当成"这条在历史里怎么描述"的唯一写法。这些前缀是中文，且 `[表情包]` 后面跟的是宿主的素材库标签。它不是只进短期上下文：`working_state.rs:129-133` 用它构造 `CompactEvent.text`，`driver.rs:154-157` 用它构造 `TurnReport.delivered_replies`（`driver.rs:67`），后者经 `plugins/model/src/yunxi/bridge.rs:3742` → `memory_writeback.rs:145-179` 的 `record_delivered_turn` → `write_memory(..., MemoryKind::Conversation, ...)` **落进长期记忆**，而记忆是 core 的跨宿主状态（`ports.rs:443-449` 的 `MemoryStore` + `MemoryScope`）。也就是说同一个概念的第三种拼写（宿主 marker → core 字段 → 记忆前缀里的宿主词汇）被写进了跨宿主共享的持久层。
  5. **反例宿主一（同仓、已实测）：`apps/yunxi-cli`。** 全仓 grep 证明它零次读取
     `is_voice`/`is_sing`/`sing_template`/`sticker_label`/`history_text`（`apps/yunxi-cli/src/` 下无任何命中，
     bare `voice|sing|sticker` 只命中 "single" 的子串），唯一的内容访问器是 `as_text()`：
     `lib.rs:996` `ProposedAction::Speak(action) => Some(action.content.as_text().to_owned())`。
     因果链是**真的会坏**，不是"字段闲置"：core 的 `is_empty()`（`event.rs:428-430`）把
     `sticker: Some(label)` 算成非空 → `action.rs:1057` 的 `EmptyMessage` 判据放行 → 该动作合法；
     宿主侧 `as_text()` 返回 `""` → `lib.rs:903` `let message = visible.map_or_else(String::new, ...)`
     → `lib.rs:908-911` 返回 `HostResponse::Delivered { message: "" }` → `main.rs:118`
     `println!("\nYunxi: {message}")` 打印一个空行。**core 认定"她发了一条非空可见回复"，宿主渲染出空串。**
     触发条件：任何复用 `plugins/model` 模型侧的宿主（`core_model.rs:1687-1724` 解析 `[[STICKER …]]`，
     `:5068/:5069/:5071` 转成 `MessageContent::{sing,voice,sticker}`）却没有素材库/歌声服务；
     或任何直接构造 speak action 的宿主。
  6. **反例宿主二：微信 / 桌面客户端。** 微信表情按 pack+index / emoji code 发送，没有"以中文标签为键的素材库"，
     宿主只能把 `label` 当不透明串再自建映射——`event.rs:283-285` 那句 "identified by its label (e.g. `无语又想笑`)"
     对微信不成立；微信语音是录音消息，没有"旋律模板 + 歌词合成"这条路，`event.rs:276-277` 的
     "sing `text` to the named melody template" 无从填写。桌面通知宿主连"说"这个动作都没有，
     `sing`/`sticker` 更不成立。
  7. "任何 IM 都有贴纸"这个反驳救不了这三个字段：贴纸**存在**是普适的，但 core 选的**形状**是 QQ 的形状
     （素材库人工标签 + 单行 + 64 字符上限），而且 core 早就有泛化的不透明载体没被用上——
     `event.rs:143-155` 的 `Attachment` 文档明说 `A host may use a URL, content-addressed key, or another adapter-owned locator`，
     `AttachmentKind` 有 `Image/Audio/Video/File`（`event.rs:136-141`）。`sticker: Option<String>` 是
     `Attachment` 的窄化重复；`voice: bool` 相对最通用（任何有 TTS 的宿主都成立），单看它我不判泄漏，
     但它与另两个共用同一个机制、同一个出口（`as_text()` 之外的旁路字段），所以一并拆。
  8. 同一类泄漏在感知侧还有一个独立站点（**不在本分片文件清单里**，可能是别人的分片，报出来供父 agent 去重）：
     `crates/yunxi-core/src/model/turn_gate.rs:203` `pub has_sticker: bool`、`:260` `pub const HAS_STICKER: u16 = 14;`、
     `:401` `push(context_feature_index::HAS_STICKER, input.has_sticker);`，输入来自宿主
     `plugins/model/src/model/coalesce.rs:245/:449` 的 `sticker_reaction`。同一个"贴纸"概念在 core 里
     既有一个 `AttachmentKind` 里没有的独立 bool（turn gate）、又有一个素材库标签字段（MessageContent）、
     又是一个宿主 marker（`core_model.rs`）。
- 触发条件：宿主复用共享模型层（会把 marker 变成 `MessageContent::sticker/voice/sing`）但自身没有素材库/
  歌声服务/语音通道；或任何面向没有这三种媒介的平台的宿主。见证据 5 的完整链路。
- 后果：core 的对外领域类型把"哪个宿主的媒介分类"固定下来，第二个宿主只能忽略它——而忽略不是无害的：
  `is_empty()` 与 `ActionValidationError::EmptyMessage` 会让"交给宿主也送不出东西"的内容通过校验
  （空行投递，`plugins/model` 侧还会在 `delivery.rs:697-724` 分支里再判一次）。
  `MAX_STICKER_LABEL_CHARS` / `validate_sticker_label` / `InvalidStickerLabel` / `history_text()` 的
  `[表情包] <label>` 让"素材库标签"成为 core 公共 API 与跨宿主记忆格式的一部分；每加一个新宿主，
  它都要先理解一个它没有的概念。影响范围：core 公共 API、事件/动作线上载荷、长期记忆内容。
- 建议修法：把三个投递提示从 `MessageContent` 上摘下来回到宿主侧——按台账 §1.2.2 的同一套做法
  用 `HostMedium` 声明（如 `qq.voice`/`qq.sing`/`qq.sticker`，属性由宿主给），或退化成
  `Attachment` 那种不透明引用；至少把 `MAX_STICKER_LABEL_CHARS`、`validate_sticker_label`
  与 `history_text()` 里的 `[唱歌]/[语音]/[表情包]` 从 core 移出去。
- 置信度：已复核（字段、校验、导出、宿主消费点、CLI 渲染链路、记忆落库链路都逐段读过）

---

### [high] 泛化的宿主声明媒介（`SpeakMedium::HostDeclared` / `HostMedium`）真的在跑，但 `voice`/`sing`/`sticker` 完全绕开了它——同一个动作轴上现在有两套媒介机制

- 位置：`crates/yunxi-core/src/action.rs:245-311`（媒介轴）、`:573-575`（`rings_peer` 规则）、
  `crates/yunxi-core/src/proactive.rs:783-795`（`speech_only` 规则）；宿主侧
  `plugins/model/src/yunxi/host_mediums.rs:25-44`
- 判据：P4
- 证据链：
  1. 泛化路径是**真的存在且被生产代码使用**：`action.rs:266-272` `SpeakMedium::{Message, HostDeclared(HostMedium)}`；
     `action.rs:322-328` `HostMedium { name, rings_peer, speech_only }`；宿主只动一个文件就声明了一个媒介——
     `host_mediums.rs:25` `const QQ_CALL_MEDIUM_NAME: &str = "qq.call";`、`:32-36` `SpeakMedium::HostDeclared(HostMedium::new(QQ_CALL_MEDIUM_NAME, true, true)…)`，
     生产调用点 `plugins/model/src/proactive_chat/mod.rs:561`，宿主按名字分派投递
     `plugins/model/src/yunxi/delivery.rs:1601-1602` + `host_mediums.rs:42-44`。所以"core 已经能做泛化的宿主声明媒介"不是设想。
  2. core 侧对它的**全部**认知就是两条按属性（不按名字）的规则：`action.rs:573-575`（会响 ⇒ 目标必须是人）、
     `action.rs:287-301` + `proactive.rs:787-791`（只能出声 ⇒ 不能带"说不出来"的内容）。
     台账 `docs/core-abstractions-ledger.md` §1.2.2 结尾也写"加一个新媒介因此只动宿主一个文件，Core 零改动"。
  3. 但三条投递提示走的是**另一套**机制：`MessageContent` 上的三个 typed 字段（`event.rs:275/282/293`），
     与 `SpeakMedium` 毫无关系。同一件事（"用哪种形态把内容送到对方那里"）在 core 里有两条互不相通的表达。
  4. 两套机制已经被迫纠缠在一起：`proactive.rs:787-791` 这条本该只依赖宿主声明的泛化规则，判据里写的是
     `message.sticker_label().is_some() || message.is_sing()`——**core 的宿主媒介规则直接读硬编码的媒介字段**。
     也就是说 `HostMedium` 的 `speech_only` 属性今天无法描述除"附件/表情/唱歌"之外的任何内容形态：
     宿主新增一个只能出声的媒介时，"这条内容说不说得出来"仍然由 core 里写死的三样决定。
  5. `action.rs:247-251` 为这个选择给出的理由是**假的**：`/// A voice message, a sticker or a song are not different *media* at this layer: they ride inside [MessageContent] as the marker protocol the host already parses ([[VOICE]] / [[SING]] / [[STICKER]], 台账 §6.6), and re-encoding them here would duplicate that protocol in a second place and give the two copies a chance to disagree.`
     事实：那个 marker 协议**只**定义在宿主里（`plugins/model/src/yunxi/core_model.rs:142` `const CORE_VOICE_MARKER: &str = "[[VOICE]]";`、`:144`、`:146`，唯一解析器 `:1687-1724`），core 里的唯一出现就是这句注释本身（全仓 grep：`[[VOICE]]/[[SING]]/[[STICKER]]` 在 `crates/yunxi-core` 只有 `action.rs:249`）。代码走的恰恰是注释声明要避免的"第二处再编码一份"——三个 typed 字段（`event.rs:275/282/293`）+ 第三种拼写 `history_text()` 的 `[语音]/[唱歌]/[表情包]`（`event.rs:392-411`）。
     注释想描述的分工（宿主拥有 marker 协议、core 只透传）没有落地；落地的是 core 把宿主的媒介分类 type 化。
  6. 结果是"加一个新媒介 Core 零改动"只对**通话那类媒介**成立；加一个新的**内容形态**（视频片段、位置、文件卡片…）
     仍要改 core，而且 `voice`/`sing`/`sticker` 这三个已经是这样进去的。
- 触发条件：任何需要表达"除 文字/语音/唱歌/表情 之外的内容形态"的宿主，或任何需要让 `speech_only`
  覆盖新形态的宿主声明。
- 后果：core 的媒介轴分裂成"宿主声明（走 `HostMedium`）"和"core 写死（走 `MessageContent` 字段）"两套；
  台账 §1.2.2 声称的"Core 零改动"对新形态不成立，而 `speech_only` 这条泛化判据被钉死在三个硬编码字段上，
  新宿主声明"只能出声"的媒介时该规则覆盖不到它自己的内容形态。与上一条同根，但修法不同：
  这一条要的是把三个媒体并回 `HostMedium` 轴（或给内容形态一条同样的宿主声明通道），而不是逐个删字段。
- 建议修法：让"内容形态"也走宿主声明（`HostMedium` 加一个内容形态维度，或让 `speech_only` 判据只看
  `Attachment`/不透明形态标签），删掉 `proactive.rs:789-790` 对 `sticker_label()`/`is_sing()` 的直接依赖。
- 置信度：已复核（泛化路径的生产使用点、core 两条属性规则、纠缠点、注释与实现的矛盾都逐行核过）

---

### [medium] core 的公共文档把三个字段的理由写成"与旧宿主向后兼容"，但本仓 core 与宿主同仓同发、根本没有"旧宿主"，台账自己刚删掉同一类垫片

- 位置：`crates/yunxi-core/src/event.rs:257-261`、`:269-273`、`:283-289`、`:715-720`、`:827-838`、`:1583-1598`
- 判据：P3
- 证据链：
  1. `event.rs:257-258` `/// Keeps the optional delivery hint out of serialized content when unset, so payloads written before the hint existed round-trip unchanged.`；`:272-273` `A host without a voice channel simply ignores the hint and sends `text`, so the flag stays optional and backwards compatible.`；`:287-289` sticker 同样一句 `so the field stays optional and backwards compatible`。
  2. 同一个文件里就有反证：`event.rs:2065-2066` `// 宿主与 Core 同仓同发，所以**没有"老载荷"这回事**：少一个字段就是坏载荷，当场读失败比按一个猜出来的缺省继续跑更安全（Core 只认事件，不认宿主代码）。`。同一条理由在 `:1583-1584`（`/// 旧版宿主写下的、没有 sticker 字段的载荷必须照旧读得进来。`）与 `:2272-2274`（`// A host that predates the hint neither sends nor requires it.`）被当成测试前提写下来了——这个前提在本仓是假的。
  3. 台账 `docs/core-abstractions-ledger.md` §14.1 已经把**同一类**字段缺省判成"只服务于旧载荷"并删除（原话：`host` 与 Core 同仓同发，没有旧载荷"），§15.2 又把 `MessageContent` 的 `attachments/voice/sing/sticker` 从"兼容"改判为"结构性（`skip_serializing_if` 配对）"。所以按台账自己的判据，这三个字段的 `#[serde(default)]` 是合理的往返需要；**站不住的是注释给出的理由**。
  4. 同一段理由还出现在两处事件载荷上：`event.rs:716-720`（`Older event payloads may omit it`）与 `event.rs:833-838`（`deliberately optional so events written by older hosts (whose payload was `{}`) remain readable`）。
- 触发条件：读 core 公共 API 文档的下一个宿主作者。
- 后果：无功能损坏（`skip_serializing_if` 配对的 default 是往返必需）。但这正是本次评审要抓的
  "为某个已有宿主保留兼容"的指纹：它把一个宿主兼容理由写进了 core 的公共 API 文档，并且与
  `event.rs:2065-2066` 的既定事实自相矛盾。留着它，P1 那三个字段就有了"这是兼容垫片"的辩解空间，
  而实际上它们不是兼容垫片，是宿主泄漏。影响范围：文档与三条测试的注释。
- 建议修法：把理由改成"往返所必需"（台账 §15.2 的判据），删掉 `event.rs:1583`/`:2272` 里
  "旧版宿主"这个不存在的前提；`event.rs:716`、`:833-838` 同理。
- 置信度：已复核（两处互相矛盾的原文都已定位，台账 §14.1/§15.2 原文已读）

---

### [medium] `arbiter` 在没有 Tokio reactor 时静默取消动作执行超时——这条分支是为 CLI 宿主写的，代价是任何自建 executor 的宿主都失去 core 的超时承诺

- 位置：`crates/yunxi-core/src/arbiter.rs:1422-1427`（配合 `:1384-1396` 的文档承诺、`:1505-1528` 的 `Indeterminate` 路径）
- 判据：P2
- 证据链：
  1. `arbiter.rs:1422-1427`：
     ```rust
     // The standalone CLI intentionally uses a tiny non-Tokio executor.
     // Keep that host compatible; production hosts with a Tokio reactor get
     // the bounded resolver + adapter budget below.
     let execution_deadline = execution_timeout
         .filter(|_| tokio::runtime::Handle::try_current().is_ok())
         .map(|timeout| (Instant::now() + timeout, timeout));
     ```
     理由直接点名 CLI 宿主（本仓第二个宿主，`apps/yunxi-cli`），且分支条件与 PlatformId 无关——它是"宿主的运行时拓扑"。
  2. 承诺被悄悄作废：`arbiter.rs:1384-1387` 的 `dispatch_with_timeout` 文档写 `A timeout after admission is returned as an indeterminate outcome, and the reservation guard prevents the same action from being replayed while its platform result is unknown.`。`execution_deadline` 为 `None` 时，超时分支（`:1505-1528` 的 `tokio::time::timeout` + `Indeterminate`）**永远不会走到**，调用方也拿不到任何"这次没有预算"的信号。
  3. core 自己的调度路径无条件依赖它：`runtime.rs:1829-1832` `let action_timeout = action_dispatch_timeout_for_elapsed(action_dispatch_started.elapsed()); let result = arbiter.dispatch_with_timeout(proposed.clone(), port, action_timeout).await;`。
  4. CLI 真的走在这条分支上：`apps/yunxi-cli/Cargo.toml` 没有 tokio 依赖，`apps/yunxi-cli/src/` 里 grep `tokio` 零命中（只有注释），所以 `Handle::try_current()` 恒为 `Err`。
- 触发条件：宿主在没有 Tokio reactor 的 executor 上调用 core（CLI 今天就是这样；将来换成 async-std/smol/自建 executor 的宿主同样命中），
  且某个 `ActionPort` 实现（`arbiter.rs:930-940`，包括宿主自己写的适配器）不返回、卡在网络 IO 上。
- 后果：`dispatch_with_timeout` 的界失效 → 该轮处理永久阻塞，幂等预约停在 `terminal: None`（`:1316-1322`），
  后续同一 key 的重放被判 `Duplicate`（`:1222-1228`）而原动作永远不会到达终态；
  `ActionRejection::DeliveryResolutionFailed{…timed out…}` 这条路径（`:1437-1449`）在该宿主上也同样不可达。
  也就是说 core 的"执行预算"这条安全性质随宿主的运行时选择而静默变化——正是"为单个宿主降级"的形态。
- 建议修法：把超时实现成不依赖 Tokio 的形式（`Future` + 宿主提供的定时器/或要求 `Clock` 端口参与），
  或让"没有预算"变成显式可见的错误/日志而不是静默的 `None`；不要在 core 里按宿主运行时分支。
- 置信度：已复核（分支条件、被跳过的两条超时路径、调用点、CLI 无 tokio 均已核实）

---

### [low] `has_sticker` 在 core 的 turn-gate 特征里又是一个贴纸专属概念（跨分片，可能有重复上报）

- 位置：`crates/yunxi-core/src/model/turn_gate.rs:203`、`:260`、`:401`
- 判据：P1
- 证据链：
  1. `turn_gate.rs:203` `pub has_sticker: bool,` 在 `pub struct TurnGateInput` 里（`:190-205`），
     `:260` `pub const HAS_STICKER: u16 = 14;`，`:401` `push(context_feature_index::HAS_STICKER, input.has_sticker);`。
  2. 输入来自宿主：`plugins/model/src/model/coalesce.rs:245` `has_sticker: batch.sticker_reaction,`、`:449` 同。
  3. 同一个入站媒介在 core 里另有一处分类 `AttachmentKind { Image, Audio, Video, File }`（`event.rs:136-141`）——**没有 `Sticker`**。所以"贴纸"在 core 里既不是 `AttachmentKind` 的一个取值，却又单独占了 turn-gate 特征向量的一位（`HAS_IMAGE`/`HAS_STICKER` 并列，`:259-260`），加上投递侧的素材库标签字段，共三处。
- 触发条件：无（声明层问题，不是运行时失败）。
- 后果：core 的特征编码与领域分类对"贴纸"给出两种互不兼容的表述；下一个宿主若把贴纸表达为
  `Attachment(Image)`，`has_sticker` 一律为 false，turn-gate 的输入分布与训练/线上不一致。
  只影响 turn gate 的输入特征，不影响投递。
- 建议修法：若贴纸要进 core 的领域模型，就进 `AttachmentKind`；否则把这一位移出 core 的公共输入类型。
- 置信度：报告（我只读了 `turn_gate.rs` 的这三处与它的宿主输入点，没有通读该文件；
  `model/turn_gate.rs` 不在本分片清单里，请与拥有该文件的审查员去重后再决定是否保留）

---

### [low] `arbiter.rs` 里描述档位豁免的注释引用了不存在的 `ActionClass::Commitment`

- 位置：`crates/yunxi-core/src/arbiter.rs:1149-1156`（引文在第 1151 行）
- 判据：BUG
- 证据链：
  1. `arbiter.rs:1151` `// (`ActionClass::Expression` / `::Commitment` / `::Silence`) rather than`。
  2. `ActionClass` 只有三个变体且**没有** `Commitment`：`action.rs:954-977`（`Expression` / `Act` / `Silence`），
     `action.rs:973-975` 的注释还专门解释"承诺不在这里：未结之事、目标、提醒是 Core 自己的状态"。
  3. 该注释段落讲的正是档位豁免这条安全性质（`arbiter.rs:1163-1179` 的实现），读者会去找一个不存在的分类。
- 触发条件：无（声明层问题）。
- 后果：无功能影响；但这是被删概念（"承诺"作为动作分类）留下的错误注释，且位于安全判据上方，
  会误导下一个改这条判据的人。
- 建议修法：把 `::Commitment` 从注释里删掉。
- 置信度：已复核（两处原文已读）

---

## 已确认不是问题

- **`arbiter.rs:522-531` 与 `:2626-2629` 的"以前只在 QQ 适配器里判"**：方向是**收进来**而不是搬进来。
  `permits()` 里 `if let ActionScope::Person(person_id) = action.scope && action.actor() != Some(person_id)`
  是按 Core 领域规则（"动作能影响谁的状态"）判的，与平台无关，没有宿主名字/平台分支；
  配套测试 `a_person_scoped_act_requires_that_person_as_the_actor`（`:2630-2666`）也没有 QQ 假设。
  core 里没有 `tool_person_scope_actor_mismatch` 这个宿主符号（grep 无命中）。这是一次正确的去泄漏，不是泄漏。
- **`arbiter.rs:292-296` 提到 QQ/NapCat AV bridge**：只是文档举例说明"能力变体为什么不按工具拆"，
  该函数（`EnvironmentCapabilities::all`，`:298-302`）只构造 `Speak`/`Act` 两个描述符，无 QQ 分支。
- **`event.rs:874-907` 的 `HostDeclaredEvent` 分工（`event.rs:887` "the QQ host owns the kind name, the tier and the prose"）**：
  分工完好。`HostDeclaredEvent` 只有 `kind`/`attention`/`summary`（`:899/:904/:906`），core 只做有界校验（`:939-959`）与
  按档位消费（`attention.rs:125-127`、`planner.rs:1078-1085`）；`EventType::CallEnded` 已从 `WorldEventKind`（`:969-990`）
  与 `EventType`（`:1034-1056`）中删除（只剩 `event.rs:883`、`attention.rs:382` 的注释在提它）。
  core 非测试代码里没有任何 `qq.*` 种类名——`working_state.rs:774`、`planner.rs:1821` 是测试 fixture，按简报不计泄漏。
- **`identity.rs` 的 `ConversationId`/`PlatformId`/`ExternalIdentity`/`ExternalConversation`**：
  `ConversationId` 等是裸 UUID（`identity.rs:12-82`）；`PlatformId` 是不可解释串 + 形状校验（`:89-149`、`:413-433`），
  拒绝大写是**格式**规则不是宿主规则（`channel.rs:178-180`、`identity.rs:518-521` 只是测试举例）。
  没有"平台名"枚举，没有 QQ 专有字段。
- **`conversation.rs` 的 `ConversationKind`（定义在 `identity.rs:203-241`）**：`Direct/Group/System` 三档在 core
  与宿主两侧都被当通用概念用（`conversation.rs:73-87`、`event.rs:1420-1429`、`planner.rs:315`、
  `plugins/model/src/yunxi/delivery.rs:1841`），`System` 的含义是"非聊天/系统会话"（`conversation.rs:610-629` 的测试），
  不是 QQ 的某个会话类型。`event.rs:1421-1428` 拒 `Group + person_id` 是 Core 的投递语义规则
  （群里的自主回合关于会话、不关于某个人），不是平台特判。唯一可说的是这个封闭集合没有
  `Channel/Thread/Room` 这类第三方宿主概念（`identity.rs:612-617` 的测试把 `"channel"` 钉成读失败），
  但把 channel 映射到 `Group` 不丢语义，属有界抽象而非宿主泄漏，证据强度不足以按 P5 上报。
- **`ports.rs` 的全部 8 个 Store trait（`:25/:37/:93/:264/:304/:359/:443/:713`）**：逐个读过签名，
  没有任何方法要求宿主暴露平台消息 id、素材库、语音通道或群/好友语义；参数与返回全是 core 类型。
  第二个宿主是活证据：`apps/yunxi-cli` 只实现 4 个（`state.rs:739/753/773/786`），其余靠
  `ports.rs:186-198` 的 `Unavailable*` 适配器兜底，没有 `unimplemented!`/`todo!`，也没有伪造平台概念。
- **`ports.rs:85-113` 的 `GoalStore` 默认方法全返回 `Unavailable`**（文档明说"existing hosts … can continue to implement `GoalStore` with an empty `impl`"）：
  按字面它属于"为已有宿主保留的兼容"，但它是**通用**宿主兼容（任何宿主都适用），不是"某个宿主"的兼容，
  且是显式错误而不是静默成功。判为可接受的设计取舍，不上报；若要收口，应作为一次独立的端口清理。
- **`delivery.rs` 全文 80 行**：`DeliveryResolver` 只吃 `PersonId` 吐 `DeliveryRoute{conversation_id, conversation_kind}`
  （`:9-35`），无宿主类型；`:31-32` 的"exposes no QQ/OneBot or other host-specific types"与实现一致。
- **`channel.rs` 全文 187 行**：`ChannelAdapter` 只有 `platform_id` + `capabilities`（`:17-24`），
  测试用 `"fake"` 平台（`:155-164`），没有宿主分支。
- **`intent.rs` 全文 489 行**：`CognitiveIntent` 的 `Speak{target,medium,content,…}` 与 `Act{tool_name,input,scope,…}`
  都是 core 数据类型（`:26-50`），反序列化（`:52-113`）与 `validate`/`propose_action` 共用同一条判据（`:281-299`），
  无宿主词汇、无按宿主的缺省。
- **`event.rs:719-720` `MessageSentEvent.content` 的 `Option`**：与 `skip_serializing_if` 配对的往返需要，
  但它的理由注释（`event.rs:716-718` "Older event payloads may omit it"）属于上面 P3 那一条，不另开 finding。
- **`action.rs:1132-1188` 的 `actions_reject_invalid_content_and_metadata` 等测试用 `MessageContent::sticker` 与
  `"猫猫歪头"`**：测试 fixture，按简报不计泄漏（它们是上面 P1 那三个字段的**结果**，不是独立证据）。
