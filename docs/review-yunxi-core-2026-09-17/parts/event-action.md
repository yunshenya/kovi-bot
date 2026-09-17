# 分片：event-action

**覆盖**：逐行读了以下生产代码段（测试段只按需抽查，用于核对判据是否被钉住）

| 文件 | 读过的行段 | 说明 |
|---|---|---|
| `crates/yunxi-core/src/event.rs` | 1–438（常量 / `EventPriority` / `EventScope` / `TraceContext` / `Attachment` / `HostForm`） | 全文逐行 |
| `crates/yunxi-core/src/event.rs` | 440–752（`MessageContent` + 两套上限 + `Deserialize` + `MessageValidationError` + 三个 attachment 校验器） | 全文逐行 |
| `crates/yunxi-core/src/event.rs` | 754–1100（`MessageReceivedEvent` / `MessageSentEvent` / 工具与动作结果事件 / `HostDeclaredEvent` / `WorldEventKind` / `EventType`） | 全文逐行 |
| `crates/yunxi-core/src/event.rs` | 1102–1601（`WorldEvent` 信封 + `validate` / `validate_trace` / `validate_scope` / `validate_payload` + `EventValidationError`） | 全文逐行 |
| `crates/yunxi-core/src/event.rs` | 1603–2679（测试） | 抽查：1603–1810、2030–2260、2280–2470、2540–2640 |
| `crates/yunxi-core/src/action.rs` | 1–1120（常量 / `event_action_idempotency_key` / `ActionScope` / `ActionId` / `ActionMetadata` / `SpeakTarget` / `SpeakMedium` / `HostMedium` / `SpeakAction` / `ActAction` / `ProposedAction` / `PortCall` / `ActionClass` / 全部校验器） | 全文逐行 |
| `crates/yunxi-core/src/action.rs` | 1122–1675（测试） | 抽查：1128–1300、1400–1675 |
| `crates/yunxi-core/src/intent.rs` | 1–316（`ToolNotificationPolicy` / `CognitiveIntent` + 手写 `Deserialize` + `validate` / `propose_action` / `speak_action`） | 全文逐行 |
| `crates/yunxi-core/src/intent.rs` | 317–489（测试） | 全文读过 |

**基线**：d130798（工作区干净）

**为走通因果链而额外读的旁证**（不是本片，但每条后果都落到这些行）：
`runtime.rs:295/3202`（唯一两处 `validate` 闸门）、`runtime.rs:5021-5031`（幂等键套用与拒绝）、
`runtime.rs:5076-5109`（意图作用域）、`driver.rs:128-160/583-620`（`delivered` 记账）、
`conversation.rs:381-408`（`delivered=false` 的后果）、`working_state.rs:129-150/206-217`、
`proactive.rs:1008-1017`（`validate_speak_medium`）、`plugins/model/src/yunxi/host_mediums.rs`、
`plugins/model/src/yunxi/bridge.rs:4641-4672`（宿主侧的界）。

---

## 1. findings

### [medium] `stands_alone` 形态只要没有 `history_label`，"Core 认为说了话"与"Core 的历史/投递账本里什么都没有"就会同时成立 ——（新发现）

- **位置**：`crates/yunxi-core/src/event.rs:482-500`（`history_text`）、`:526-528`（`is_empty`）、
  `:370-393`（`HostForm::validate`——缺这条蕴含）
- **证据**（原文引用）：
  ```rust
  // event.rs:484-486
  let Some(label) = self.form.as_ref().and_then(HostForm::history_label) else {
      return text.to_owned();
  };
  // event.rs:526-528
  pub fn is_empty(&self) -> bool {
      self.text.trim().is_empty() && self.attachments.is_empty() && !self.form_stands_alone()
  }
  ```
- **触发条件**：宿主要求一个"自己就是一条完整回复"的形态，但没声明历史标记词——按 `HostForm`
  自己的文档这是合法声明（`history_label`：`None` = 只写正文；`stands_alone`：`false` 时才要求有正文）。
  最自然的写法就是：
  ```rust
  HostForm::new("x.reaction").with_stands_alone(true)   // 没有 with_history_label
  ```
  内容为 `MessageContent::text("").with_form(form)`。第二个形状同一处判据：只有附件、没有正文也没有形态的
  内容（`event.rs:2456-2462` 的测试就钉着 `!content.is_empty()`），`history_text()` 同样是 `""`。
- **后果**（链路已逐行走通）：
  1. `is_empty()==false` → `action.rs:1039-1056 validate_message` 放行 → 动作合法、真的投递出去；
  2. `history_text()==""` → `working_state.rs:130-147` 的 `CompactEvent.text` 被 `.filter(|v| !v.is_empty())`
     丢掉：她**真的发过**的这一条在自己的短期上下文/长期记忆里不留痕迹（正是 `event.rs:474-480` 记录的那次
     2026-09-14 翻车的镜像）；
  3. `driver.rs:154-158` 用它算"这一轮送出去了什么"，`driver.rs:583` `let delivered = !delivered_replies.is_empty();`
     → **一次成功送达被记成 `delivered: false`**；
  4. 自主回合里 `AutonomousTurnDisposition::Finish { delivered: false, .. }` → 宿主
     `bridge.rs:3844-3864 finish_claim_token(..., delivered=false, ...)` → `conversation.rs:398-406`：
     `last_outbound_at` **不更新**（防刷屏/冷却时钟看不见这条真实外发消息），且 `apply_directive(Wait)` 把
     模型挣到的 `Continue` 降级掉。
- **建议修法**：在 `MessageContent::validate` 里补一条蕴含——`form_stands_alone()` 为真时，
  非空内容必须能渲染出非空历史文本（即 `!history_text().trim().is_empty()`，或直接要求
  `HostForm::validate` 里 `stands_alone ⇒ history_label.is_some()`）。判据归属 Core 是自洽的：
  "这次表达算不算说了话"与"说了什么"必须由同一处决定。
- **确定性**：`已复核`（触发输入 → 校验放行 → 投递 → 记账 → 生命周期四跳全部读到行；
  **但本仓两个宿主今天都不会触发**：QQ 宿主的 `sticker_form` 声明了 `history_label`（`host_mediums.rs:77-83`），
  CLI 宿主不构造形态。它命中的是"第二个宿主只加一条声明"这个扩展点。）

### [low] 反序列化路径确实比意图路径宽松：`HostMedium` 名字校验只在构造器里 ——（新发现）

- **位置**：`crates/yunxi-core/src/action.rs:318-324`（`derive(Deserialize)`）、`:326-360`（`HostMedium::new` 的校验）、
  `:545-576`（`SpeakAction::validate`——不查名字）
- **证据**（原文引用）：
  ```rust
  // action.rs:318-320
  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
  #[serde(deny_unknown_fields)]
  pub struct HostMedium { name: String, rings_peer: bool, speech_only: bool }
  // action.rs:314-316（同一文件里被违反的那句话）
  /// `SpeakAction::validate()` 目前与上下文无关，反序列化也会走到它（本仓的规矩是"反序列化不能比意图路径宽松"）。
  ```
  `SpeakAction::validate`（`:545-576`）只查 `metadata`、内容、`validate_speak_medium`（`proactive.rs:1008-1017`，
  只看 `speech_only`）、目标/媒介配合——**唯独没有名字的形状**。`MediumNameTooLong`/`InvalidMediumName` 这些
  变体只有 `HostMedium::new` 会产生。现有测试只钉了构造器（`action.rs:1538-1544`），
  反序列化用例只改 `content.text` 与 `idempotency_key`（`action.rs:1610-1621`），所以这个洞没有被钉住。
- **触发条件**：任何走 JSON 进 core 的 `ProposedAction`/`SpeakAction`/`CognitiveIntent`/`HostMedium`
  （载荷形状合法即可）：`{"medium":{"host_declared":{"name":"<任意长/含换行的串>","rings_peer":true,"speech_only":false}}}`。
- **后果**：名字绕过"非空、≤64、无 NUL、小写点分"四条判据进入 core 的 `as_str()`/日志/工作状态；
  同时 `rings_peer`/`speech_only` 这两个**宿主能力声明**变成载荷可自选（现有 `validate` 只按属性判，
  于是反序列化方可以自报"我会响"来换取 `Person` 目标路径）。
- **建议修法**：把 `HostMedium::new` 的四条判据抽成 `fn validate_medium(&self)`，在 `SpeakAction::validate` 里
  调用（构造器与反序列化共用一处）；`HostMedium` 也值得像 `Attachment` 那样手写校验型 `Deserialize`。
- **确定性**：`已复核`（谁校验、谁不校验、测试覆盖到哪一步都读到了）。
  **可达性说明（重要，避免误升级）**：我在全仓确认了**没有生产调用方**从 JSON 反序列化
  `WorldEvent`/`CognitiveIntent`/`ProposedAction`/`SpeakAction`/`HostMedium`/`HostForm`——两个宿主都用
  `::new`/`with_*` 构造（`bridge.rs`、`core_model.rs`、`apps/yunxi-cli/src/lib.rs`），
  `serde_json::from_*` 命中这些类型的只有测试。所以今天它不是"外部消息可触发"，是加固缺口；
  一旦出现 wire 或落盘回读路径（本仓已有先例：`relation_read`/`affect_read`）就应升级为 high。

### [low] 三对 `*_BYTES` / `*_CHARS` 里，字节上限恒为字符上限的 4 倍 ⇒ 它永远不是先触发的那个；`MAX_MEDIUM_NAME_CHARS` 更把"字符"写成了 `len()` ——（新发现）

- **位置**：`crates/yunxi-core/src/event.rs:10/17`（正文 32 KiB / 8192 字符）、`:27-30`（工具输出 16 KiB / 4096、错误详情 4 KiB / 1024）、
  `crates/yunxi-core/src/action.rs:21 + 338`（`MAX_MEDIUM_NAME_CHARS` 用 `trimmed.len()` 判）
- **证据**（原文引用）：
  ```rust
  // action.rs:20-21, 338-343
  /// 宿主声明的媒介名的长度上限（字符）。与宿主声明的事件种类同量级。
  pub const MAX_MEDIUM_NAME_CHARS: usize = 64;
  if trimmed.len() > MAX_MEDIUM_NAME_CHARS {
      return Err(ActionValidationError::MediumNameTooLong { length: trimmed.len(), ... });
  ```
- **触发条件 / 后果**：UTF-8 每字符最多 4 字节，所以 `bytes > 4×chars` 不可能成立 ⇒ 当 `BYTES == 4×CHARS`
  时字节判据只会与字符判据同时触发，**它不增加任何约束**：正文真正的上限是 8192 字符
  （中文 24 KiB、ASCII 8 KiB），不是注释里看起来的 32 KiB。第二个宿主若只读 `MAX_MESSAGE_CONTENT_BYTES`
  按 32 KiB 放行，能造出 12000 个 ASCII 字符（12 KiB < 32 KiB）这种 Core 必拒的内容
  （`TextTooManyCharacters`，`event.rs:543-549`）。含义清晰的对照组是
  `MAX_ATTACHMENT_REFERENCE_BYTES/CHARS`（`event.rs:23-24`，2 倍关系，中文时字节先触发）——
  说明这套常量本身没有统一语义，读者无法只凭名字判断哪一个是权威。
  `HostMedium` 那一条是同类混淆的第二处：判据用字节、常量名与错误文案都说字符（合法输入全是 ASCII 所以今天不打脸，
  但 `MediumNameTooLong{length}` 报出来的数是字节）。
- **建议修法**：要么把字节上限删掉/注明"仅作 UTF-8 上界，永不单独触发"，要么改成真正独立的界
  （例如按 UTF-8 上界取 `4×CHARS` 之外的更严值）；`MAX_MEDIUM_NAME_CHARS` 改用 `chars().count()`。
- **确定性**：`已复核`（这里是纯算术：`text.len() > 4 * text.chars().count()` 恒不成立；两组常量各自的
  校验点、宿主侧的界 `bridge.rs:4641-4649`（两个常量都用）与 `delivery.rs:1809-1817` 都已读）。
  **当前不是活 bug**：宿主截断用的是同一组常量且两个都判，所以不存在"Core 按 bytes 判、宿主按 chars 截"
  的错配；风险面是下一个宿主照名字理解。

### [low] 三个"宿主声明的名字"有三套拼写：`HostDeclaredEvent.kind` 不查字符集、不拒绝控制字符，而另外两处的注释都写着"与它同规矩" ——（新发现）

- **位置**：`crates/yunxi-core/src/event.rs:1022-1042`（事件种类，弱）、`event.rs:370-393 + 400-423`（形态名，强）、
  `action.rs:326-360`（媒介名，强但会静默 trim）
- **证据**（原文引用）：
  ```rust
  // event.rs:1022-1041（HostDeclaredEvent::validate：只有 size / 非空 / NUL）
  check_payload_size("host_event_kind", self.kind.len(), MAX_HOST_EVENT_KIND_BYTES)?;
  ...
  if self.kind.trim().is_empty() || self.kind.contains('\0') { return Err(...InvalidHostEventKind); }
  ```
  ```rust
  // event.rs:19-20（形态名）与 action.rs:311-312（媒介名）都这样自称：
  /// 名字的形状上限（稳定、小写点分，与宿主声明的事件种类同规矩）。
  /// 名字与 [`crate::HostDeclaredEvent`] 的 `kind` 同规矩：稳定、小写、点分，进日志与工作状态……
  ```
  实际三处不同：形态名 = 非空 + 必须已 trim + 无控制字符 + `[a-z0-9._-]` + ≤64 字符（`validate_host_form_field`）；
  媒介名 = 非空 + **静默 trim** + 无 NUL + 同一字符集 + ≤64（按字节判）；事件种类 = 非空 + 无 NUL + ≤128 字节，**不看字符集也不看控制字符**。
- **触发条件**：宿主用 `HostDeclaredEvent::new("build\nfailed", …)` 或带 `\u{1b}`/空格的 kind 声明一个种类
  （`event.rs:978` 的文档写"稳定、小写、点分（`build.failed`）"，但没有任何东西强制它）。
  这个 kind 会：进 `working_state`（但只留 `summary`）、进 `executive/expectation.rs:91` 的**期望匹配键**
  （`host.kind() == kind`，精确串比较）、进序列化载荷与落盘。
- **后果**：三处同概念的名字判据不一致 ⇒ 文档承诺的"同规矩"是假的；含换行/控制字符的 kind 会原样进入
  日志与持久化载荷（日志行伪造面），并且永远不会与任何 `expect_host_event` 写出来的 kind 相等。
  影响有限（kind 由宿主声明，本仓两个宿主都写常量），所以是 low，不是越权面。
- **建议修法**：让 `HostDeclaredEvent::validate` 复用同一套 `[a-z0-9._-]` + 无控制字符判据（或把三处
  收敛成一个 `validate_declared_name`），并把 `HostMedium::new` 的静默 trim 改成与形态名一致的显式拒绝。
- **确定性**：`已复核`（三处校验器与两处"同规矩"注释的原文都逐个读过；
  跨分片线索：模型侧 `planner.rs:1907/1920-1926` 的 `ExpectHostEvent{kind}` 只校验时间窗、**不校验 kind**，
  那是 planner 分片的事，见 §4）。

### [low] `Attachment.media_type` / `Attachment.file_name` 没有任何生产者与消费者（死载荷 + 死校验分支） ——（新发现）

- **位置**：`crates/yunxi-core/src/event.rs:155-156`（字段）、`:174-190`（`with_media_type`/`with_file_name`）、
  `:202-210`（访问器）、`:219-232`（两条校验分支）、`:247-254`（反序列化里的两行）
- **证据**（原文引用）：
  ```rust
  // event.rs:150-157
  #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
  #[serde(deny_unknown_fields)]
  pub struct Attachment {
      kind: AttachmentKind,
      reference: String,
      media_type: Option<String>,
      file_name: Option<String>,
  }
  ```
- **触发条件**：不触发——全仓 `with_media_type`/`with_file_name`/`media_type()`/`file_name()` 的调用点只有
  `event.rs:2452-2455` 一处测试；唯一的宿主构造器 `bridge.rs:4654-4672 normalize_attachments` 只填 `kind`+`reference`，
  core 侧 `model/media.rs:152`、`model/intrinsic/mod.rs:99-146`、`model/fallback.rs:251` 只读 `kind()`。
- **后果**：两个字段与两套 256/1024 字节的校验（含 `AttachmentFieldTooLong`/`EmptyAttachmentField` 的错误面）
  纯属负担；按本仓 §1.2.2 的判据（"Core 生产代码从不构造它 ⇒ 该归宿主声明"），它们是上一轮 `voice`/`sing`/`sticker`
  的同类残留——只是这次没人读也没人写，所以危害是 API 面积而不是错误结论。
- **建议修法**：删掉两个字段（宿主真要传媒体类型，可以走 `HostForm.detail` 或 `AttachmentKind` 扩枚举），
  或补上明确的消费者与用途说明。
- **确定性**：`已复核`（全仓 grep 过调用点，只有测试命中）。

### [low] `event.rs` 测试模块开头留了一段孤儿文档注释（d96d93c 合并形态时的残留） ——（新发现）

- **位置**：`crates/yunxi-core/src/event.rs:1605-1607`
- **证据**（原文引用）：
  ```rust
  /// 历史与记忆里必须看得出"怎么说的"：语音/唱歌带前缀，纯文字不带。
  /// 线上 2026-09-14 19:38 她唱了一段，两分钟后却答"歌我没听到呀，你发的是
  /// 文字"——因为 `as_text()` 把表达方式抹掉了。
  /// 测试用的宿主形态声明。
  fn voice_form() -> HostForm {
  ```
  这段描述的是 `:1633 fn history_text_keeps_how_it_was_said`，但两段文档被并进了 `voice_form()` 的注释里。
- **后果**：纯文档——读代码的人会以为"语音/唱歌带前缀"这条判据属于 `voice_form()`。
- **建议修法**：把前三行还给 `:1633` 那个测试。
- **确定性**：`已复核`（注释、被注释项、对应测试三者行号都已核对）。

---

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P1 §1 [high] | `MessageContent` 的 `voice`/`sing`/`sticker` 是 QQ 宿主媒介词汇写进 core 对外类型 | **已修**（commit `d96d93c`）：三字段并成 `HostForm{name,detail,speech_compatible,stands_alone,history_label,history_includes_detail}`，core 生产代码零形态名 | `event.rs:259-295`、`:425-438`、`:457-461`；宿主侧词汇只在 `plugins/model/src/yunxi/host_mediums.rs:55-83` |
| P1 §2 / H1 §1 / H2 §4 / H7 | 同一动作轴上两套媒介机制（`SpeakMedium::HostDeclared` 与硬编码字段并行） | **已修**：形态走 `HostForm`、媒介走 `SpeakMedium`，两条轴的判据都只按宿主声明的属性 | `action.rs:241-268`、`event.rs:431-437` |
| P1 §3 [medium] | 公共文档把字段理由写成"与旧宿主向后兼容"（本仓同仓同发，没有旧宿主），且与 `event.rs` 自述矛盾 | **仍在（措辞未变）**，无功能损坏；已在 P1 判过 medium，本片不重开 finding | `MessageSentEvent.content`：`event.rs:799-803`；`claim_token`：`event.rs:928-932` |
| H1 §3 [low] | `proactive.rs` 的 `CallRequiresSpeech` 与 `action.rs` 的 `SpeechOnlyMediumRequiresSpeech` 一个概念两个拼写，文案里还有"stickers or singing" | **已修**：全仓 0 处 `CallRequiresSpeech`；文案改成 "a speech-only medium cannot carry this content" | `action.rs:999-1000`（`SpeechOnlyMediumRequiresSpeech`）、`proactive.rs:1013-1014` |
| H1 证据链 4 / H7 §1 | core 侧硬编码 sticker 标签规则（`validate_sticker_label` + `MAX_STICKER_LABEL_CHARS`）与宿主各写一份 | **已修**：两个符号全仓 0 处；现在是通用 `validate_host_form_field` + `MAX_HOST_FORM_DETAIL_CHARS` | `event.rs:400-423`、`:20-22` |
| H7 §3 [low] | `voice` 与 `SpeakMedium` 分工可议（塞在 `MessageContent` 上） | **已改形态**：同上，`MessageContent` 只剩 `text/attachments/form` | `event.rs:425-438` |
| P1 §5 [low] | `turn_gate.rs` 的 `has_sticker` 特征（P1 自标跨分片） | **不在本片**（`model/turn_gate.rs`），未复核 | — |
| P1 §4 [medium] | `arbiter` 无 Tokio reactor 时静默取消执行超时 | **不在本片**，未复核 | — |

---

## 3. 已确认不是问题（有价值的否定结论）

1. **`AttachmentKind` 保持封闭是对的，不该照 `HostDeclaredEvent` 泛化。** 与事件种类不同，Core 对它有实打实的
   typed 语义：`model/media.rs:152`（只认 `Image` 才走视觉）、`model/intrinsic/mod.rs:99-146`（"这一轮有没有图"）、
   `model/fallback.rs:251`。第二个宿主塞不进不认识的 kind——`Attachment::deserialize`（`event.rs:237-257`）
   在 `AttachmentKind` 上直接失败（fail-closed），宿主侧也把未知 OneBot 段归 `None`（`bridge.rs:4658-4664`）。
2. **幂等键不会因拼接越界**：`EventId` 是 UUID newtype（`identity.rs:12-79`），
   `event_action_idempotency_key`（`action.rs:34-36`）产出 `event:<36 字符>:intent:<十进制>` ≤ 约 56 字符，
   远低于 128 字符/256 字节；运行时套用键是 `metadata.validate()` → 失败即 `Err`（`runtime.rs:5021-5031`），
   **没有截断路径**（截断才会撞键）。`MAX_ACTION_IDEMPOTENCY_KEY_*` 这一对是 2 倍关系，中文键会先撞字节上限
   ——因为键全仓都由 Core/宿主用 ASCII 铸，今天不构成问题。
3. **`EventPriority` 没有被错误实现 `Ord`**：它只 derive `PartialEq/Eq/Hash`（`event.rs:32-39`），`EventScope` 同样
   （`:48-55`）——所以"排序与文档不符导致抢占错序"这条在本片不成立（Core 里没有按优先级排序或抢占的代码）。
   Core 内唯一比较是 `requires_backpressure()`（`event.rs:41-46`），消费点 `runtime.rs:298` 与宿主
   `plugins/model/src/yunxi/events.rs:372`：`Critical|High` 走带背压的 `send`，`Normal|Low` 走 `try_send`
   并把结果如实回报成 `Admission::DroppedAtCapacity`（`runtime.rs:313-319`）。我核对了宿主的分档：
   入站消息只会被分成 `High`/`Normal`（`bridge.rs:4214-4225`），所以不存在"用户消息被判 Low 后静默丢弃"。
4. **wire 不能铸造 actor / 不能自定"这轮要几条"**：`actor`、`tool_notification_policy` 是
   `skip_deserializing`，`source_message_id`、`requested_message_count` 是 `skip`（`event.rs:1157-1173`）；
   可信 actor 由 Core 自己从 `message.sender` 推出（`runtime.rs:5256-5264`），person 作用域的动作
   因此只能在"行动者本人"名下生效（`arbiter.rs:545-556`）。
5. **"A 会话的动作投给 B" 有唯一且 fail-closed 的闸门**：`SpeakTarget`/`ActionScope` 是同一份数据的两面
   （`SpeakTarget::scope()`，`action.rs:231-239`），运行时对每个意图做
   `validate_intent_targets` + `scope_matches_action_scope`（`runtime.rs:5076-5109`），
   `_ => false` 兜底——跨会话/跨人目标变成 `PlannerError::InvalidOutput`。构造器本身是公开的
   （`ProposedAction::speak`、`SpeakAction::with_metadata`），但没有绕过校验的执行路径。
6. **`MessageContent` / `Attachment` / `Message` / `ActionMetadata` / `SpeakAction` / `ActAction` / `CognitiveIntent`
   的反序列化都不比意图路径宽松**（逐个读过）：分别走 `event.rs:563-586`、`:237-257`、`:631-658`、
   `action.rs:121-151`、`:416-447`、`:707-725`、`intent.rs:52-113`，且都在末尾调了 `validate()`。
   `intent.rs:394-399` 与 `action.rs:1610-1621` 有对应守卫测试。
7. **中文 3 字节下两套上限的相对强度是自洽的**：正文 8192 字符（中文 24 KiB / ASCII 8 KiB），
   宿主截断用的是 `MAX_MESSAGE_CONTENT_CHARS` 与 `MAX_MESSAGE_CONTENT_BYTES` 两个常量一起判
   （`bridge.rs:4641-4649`，注释也写明"出处只能是 Core"），所以不存在"Core 按 bytes 判、宿主按 chars 截"的错配；
   `MAX_TOOL_RESULT_*`/`MAX_TOOL_ERROR_DETAIL_*` 同样被宿主成对使用（`delivery.rs:1809-1817` + `:1437-1449`）。
8. **`AutonomousConversationTickEvent` 的空载荷 `{}` 不是 fail-open**：`event.rs:922-933` 全字段 `Option` + `Default`，
   `validate_payload` 显式接受 `(None, None)`（`:1504-1511`），但**路由来自信封**——
   `validate_scope` 要求它必须是 `EventScope::Conversation`（`:1413-1417`），所以"缺省"只影响路由上下文的丰富度，
   不会把事件落到错误的会话或全局。与 `relation_read`/`affect_read` 那类"缺省把闸门打开"不同。
9. **`InteractionCuesObservedEvent` 的浮点→定点转换不会静默饱和**：`planner.rs:152-181` 先做 `is_finite()` 与
   区间校验，NaN/越界都返回 `Err`；`event.rs:866-887` 再对定点值复核一次，两道都在。
10. **`TraceContext` 的不变量由信封强制**：`depth` 与其一致性、`root/parent` 关系在
    `validate_trace`（`event.rs:1335-1360`）里按 0/1/≥2 三档检查，测试 `:2033-2059` 钉住了两种伪造；
    `child()` 是 `pub(crate)`，外部只能经 `WorldEvent::derived_from`（`:1211-1235`）派生。

---

## 4. 未决线索（未升级为 finding）

1. **附件引用上限与宿主截断上限不同源，失败被宿主静默吞掉。** Core 的上限是 4 KiB
   （`event.rs:23` `MAX_ATTACHMENT_REFERENCE_BYTES`），而宿主用 `bounded_text`（按正文的 32 KiB/8192 字符，
   `bridge.rs:4641-4649`）去 bound 同一个 reference 字段，然后 `Attachment::new(kind, reference).ok()`
   （`bridge.rs:4670`）把校验失败直接丢掉——超长引用会**静默消失**（正文为空时整条消息可能退化成空内容）。
   要定性还缺一份真实样本：哪个 OneBot 字段（`file_unique`/`md5`/`file_id`/`file`/`url`）能超过 4 KiB
   （`delivery.rs:2357` 表明本仓知道 `base64://` 形态的 `file`，但我没有生产样本，也没有 NapCat 的字段长度事实）。
2. **模型侧 `ExpectHostEvent{kind}` 无界**（跨分片，planner 分片更合适）：`planner.rs:1907` 的
   `kind: String` 只过 `validate_expectation_window`（`:1920-1926`），没有长度/字符集判据；它会成为
   期望匹配键（`executive/expectation.rs:91`）并存进期望状态。本片能提供的对照是：宿主声明的同名键
   `HostDeclaredEvent.kind` 有 128 字节上限（`event.rs:1046`）。
3. **`MessageSentEvent.content` 的 `Option` 今天没有生产者**：Core 自己派生时总是 `Some(`
   `runtime.rs:5796-5801`），宿主不构造 `MessageSentEvent`（全仓只有 `core_model.rs` 的测试）。
   所以 `None` 分支（`working_state.rs:135-137` 记不下正文）只在"旧载荷回读"这个本仓不存在的场景里生效——
   与 §2 表里 P1 那条"没有旧宿主"是同一类，我按 P1 的定级不重开。
4. **`MAX_HOST_EVENT_KIND_BYTES=128` 的 kind 进日志的实际渲染**：我确认了消费点（`expectation.rs:91` 的精确串比较、
   序列化载荷、`HostDeclaredEvent.kind()` 访问器），但没有逐行读"kind 带换行时"的日志/落盘渲染路径，
   所以本条只按"判据不一致"记成 low finding（§1 第四条），没有升级成"日志注入"。
5. **`HostForm` 单独反序列化时无校验**（`event.rs:274-295` 是 derive）：今天唯一的反序列化入口是
   `MessageContent::deserialize`（`:563-586`，末尾会 `form.validate()`），所以不可达；
   若将来 `HostForm` 被单独放进任何 wire 结构，它会与 §1 第二条的 `HostMedium` 一样漏。
