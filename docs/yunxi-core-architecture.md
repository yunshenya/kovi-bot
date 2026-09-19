# Yunxi Core：平台无关的持续认知 Agent 架构需求文档

> **状态：** 历史归档 · 2026-09-18 · v2.0 需求快照，类型清单已漂移；对照见 yunxi-core-v2-alignment.md

> 这是需求文档的 v2.0 快照，正文里的类型清单
> 已经漂移：`OpenLoopOwner` / `GoalOwner` 已合并成 `yunxi_core::Owner`（拼写表
> 由 `Owner::parts()` 唯一给出），`Hypothesis` / `WorldProposition` 整个域已删除。
> **契约以 `crates/yunxi-core/src` 为准。**
>
> **想看"这份 v2 设想 vs 今天的实现"：** 见
> [`yunxi-core-v2-design-vs-current.md`](yunxi-core-v2-design-vs-current.md)（逐项对照）
> 与 [`yunxi-core-architecture-current.svg`](yunxi-core-architecture-current.svg) /
> [`.png`](yunxi-core-architecture-current.png)（现状架构图）。

**项目：** `yunshenya/kovi-bot`  
**文档版本：** 2.0  
**主要语言：** Rust  
**当前宿主：** Kovi + OneBot 11 + QQ  
**当前存储：** PostgreSQL，可选 Redis  
**长期目标：** Yunxi Desktop / Mobile / Web / Server / Kovi 等多个宿主共享同一个芸汐核心

**当前交付范围（2026-08-27）：** `yunxi-core` 与现有 Kovi/QQ Host 的渐进迁移。
Desktop、Mobile、Web、Server 产品 Host、协议层和 UI 均是未来方向，不属于当前阶段的
交付物或完成条件。Live2D、语音、游戏、桌面控制等高级能力也只保留架构扩展点，不代表
已经实现或已进入本阶段排期。`yunxi-cli` 是 Fake Host 边界测试，不等同于真实第二宿主迁移。

---

> **收口状态（2026-09-16，见 [`core-abstractions-ledger.md`](core-abstractions-ledger.md)）**
>
> Core 对外的抽象已经按台账收口成 **知觉 / 表达 / 作为 / 承诺 / 沉默** 五个，动作轴只剩
> **表达（`Speak`）** 与 **作为（`Act`）** 两个，能力枚举是 `{ Speak, Act }`，承诺
> （未结之事 / 目标 / 提醒）走状态更新通道而不是动作通道。
>
> **接一个新宿主照 §140 走**（三件套 + 注入服务 + 声明知觉，Core 零改动）。
>
> **相关章节已就地核对/更新**：§24–§26、§41–§43（知觉侧的宿主声明通道）、§104、§137 及其
> 子节；台账 §12 清单里的 §28、§32、§47–§52、§67、§69、§71、§79–§80、§94、§100、§133
> 核对后仍然准确，未改。§137.1 的 Phase 表已在 2026-09-16 就地改成收口后的写法，读它不需要
> 再做换算。
>
> 知觉侧已开**宿主声明通道**：`WorldEventKind::HostDeclared` 由宿主声明种类的名字与注意力档，
> Core 不必认识每一种 kind（见 §26、§42）。台账 §7 的**第五步（连线上取值一起改名）已做**：
> `DecisionActionKind` 的落盘取值改为 `speak` / `act`，生产库已完成归一化，之后**连别名与
> 历史变体一起删掉了**——Core 侧不留任何读兼容，旧拼写读不出来是故意的（台账 §15）；
> **唯一没变的是投递账本的 `action_kind`**——它是持久化指纹的哈希输入，按 §5.1 冻结
> （仍是 `send_message` / `reach_out`）。

---

# 1. 文档定位

本文档取代此前以：

> “在 QQ Bot 内部构建 Neuro-sama-like Cognitive Runtime”

为核心的设计。

新的最高架构目标是：

> **构建一个完全不依赖 QQ、Kovi、OneBot 或具体 UI 的 `Yunxi Core`。**

当前 `kovi-bot` 应逐步变成：

> **Yunxi Core 的第一个 Platform Adapter / Host。**

未来即使：

- 不再使用 QQ；
- NapCat 停止维护；
- Kovi 不再使用；
- OneBot 被替换；
- 项目改成独立桌面 App；
- 改成手机 App；
- 改成 Web；
- 接入 Live2D；
- 接入语音；
- 接入游戏；

都不应该要求重新实现：

- 人格；
- 长期记忆；
- 关系；
- 情绪；
- OpenLoop；
- Goal；
- Attention；
- Cognitive Runtime；
- Planner；
- 主动行为逻辑。

---

# 2. 最终产品定义

不要把芸汐理解成：

```text
QQ机器人
  +
LLM
```

而应该理解成：

```text
                    Yunxi Core
                 “芸汐本身”
                      │
       ┌──────────────┼──────────────┐
       │              │              │
       ▼              ▼              ▼
    Kovi Host      Desktop App    Mobile App
       │              │              │
       ▼              ▼              ▼
      QQ           GUI/Voice      GUI/Voice
```

甚至未来：

```text
                    Yunxi Core
                         │
      ┌────────────┬─────┼─────┬────────────┐
      ▼            ▼     ▼     ▼            ▼
     QQ          Desktop Web  Live2D      Game
```

各个平台只是：

> 芸汐观察世界和影响世界的不同“身体”。

---

# 3. 最高级架构原则

## 3.1 Core 不认识 QQ

`yunxi-core` 中禁止直接出现：

```rust
qq_number: i64
group_id: i64
RuntimeBot
PrivateMsgEvent
GroupMsgEvent
OneBot
Kovi
NapCat
```

这些全部属于：

```text
Platform Adapter
```

Core 只能认识：

```text
Person
Conversation
Message
WorldEvent
Intent
Action
Memory
Goal
```

---

# 4. 核心与平台关系

输入：

```text
QQ消息
   ↓
Kovi
   ↓
Kovi Adapter
   ↓
通用 WorldEvent
   ↓
Yunxi Core
```

未来 App：

```text
App文本输入
   ↓
App Adapter
   ↓
通用 WorldEvent
   ↓
Yunxi Core
```

输出：

```text
Yunxi Core
    ↓
Intent / Action
    ↓
Platform Adapter
```

QQ：

```text
Speak
↓
OneBot
```

App：

```text
Speak
↓
GUI message bubble
```

Mobile：

```text
Speak
↓
Push Notification
```

---

# 5. 关键产品要求

应该能够做到：

今天：

```text
用户通过 QQ 和芸汐聊天
```

几年以后：

```text
QQ 接口彻底关闭
```

然后用户启动：

```text
Yunxi Desktop
```

芸汐仍然拥有：

- 原来的长期记忆；
- 原来的用户身份；
- 原来的关系状态；
- 原来的 OpenLoop；
- 原来的未完成 Goal；
- 原来的情绪慢状态；
- 原来的人格；
- 原来的偏好。

从芸汐自己的认知角度：

> **不是换了一个 AI，而只是换了一个身体。**

---

# 6. Workspace 最终结构

长期建议：

```text
kovi-bot/
│
├── Cargo.toml
│
├── crates/
│   │
│   ├── yunxi-core/
│   │   └── src/
│   │       ├── cognitive/
│   │       ├── identity/
│   │       ├── memory/
│   │       ├── goals/
│   │       ├── affect/
│   │       ├── relation/
│   │       ├── ports/
│   │       └── lib.rs
│   │
│   ├── yunxi-storage-postgres/
│   │
│   ├── yunxi-model/
│   │
│   ├── yunxi-protocol/
│   │
│   └── yunxi-adapter-kovi/
│
├── apps/
│   ├── kovi-bot/
│   ├── yunxi-cli/
│   ├── yunxi-desktop/
│   └── yunxi-server/
│
└── plugins/
    └── model/       # 迁移期间保留
```

但：

> **不要第一轮就把整个仓库移动成这个样子。**

应渐进迁移。

---

# 7. 第一阶段实际物理结构

初期只强制增加：

```text
crates/
└── yunxi-core/
```

当前：

```text
plugins/model
```

继续工作。

然后：

```text
plugins/model
     │
     ▼
depends on
     │
     ▼
yunxi-core
```

随着迁移：

```text
plugins/model
```

逐步变薄。

---

# 8. Yunxi Core 的依赖边界

`yunxi-core`：

允许依赖：

- serde；
- chrono / time；
- uuid；
- tokio 中必要的 async primitives；
- thiserror / anyhow 中适合 library 的部分；
- 小型通用工具 crate。

原则上不得依赖：

- kovi；
- OneBot；
- NapCat；
- sqlx；
- PostgreSQL；
- Redis；
- GUI；
- Tauri；
- Android；
- QQ SDK；
- 特定 OpenAI HTTP client。

尤其建议：

> **Core 不直接依赖 SQL 数据库。**

---

# 9. Ports and Adapters

Core 通过 trait 使用外部世界。

例如：

```rust
pub trait MemoryStore {
    // ...
}

pub trait IdentityStore {
    // ...
}

pub trait OpenLoopStore {
    // ...
}

pub trait RelationStore {
    // ...
}

pub trait GoalStore {
    // ...
}

pub trait ModelBackend {
    // ...
}

pub trait ActionPort {
    // ...
}
```

具体实现：

```text
yunxi-storage-postgres
yunxi-model
yunxi-adapter-kovi
```

这样以后可以增加：

```text
yunxi-storage-sqlite
yunxi-adapter-desktop
```

无需修改 Core。

---

# 10. Core 必须可独立测试

必须能够：

```bash
cargo test -p yunxi-core
```

并且：

- 不需要 QQ；
- 不需要 NapCat；
- 不需要 Kovi；
- 不需要真实 PostgreSQL；
- 不需要真实模型 API；
- 不需要网络。

通过：

```text
FakeMemoryStore
FakeModel
FakeActionPort
```

测试完整 Cognitive Runtime。

这是平台解耦是否真正成功的重要验收标准。

---

# 11. 内部身份系统

这是本次架构调整最重要的内容之一。

当前大量业务使用：

```rust
user_id: i64
group_id: i64
```

作为领域 ID。

长期必须逐步废除。

---

# 12. PersonId

芸汐认识的是：

```rust
pub struct PersonId(Uuid);
```

而不是：

```text
QQ号
```

例如：

```text
PersonId:
550e8400-e29b-41d4-a716-446655440000
```

代表：

> 某个人。

---

# 13. ExternalIdentity

平台身份：

```rust
pub struct ExternalIdentity {
    pub platform: PlatformId,
    pub external_id: String,
}
```

例如：

```text
platform = "qq"
external_id = "123456789"
```

映射：

```text
QQ 123456789
       ↓
ExternalIdentity
       ↓
PersonId abc
```

未来：

```text
platform = "yunxi_app"
external_id = "owner"
```

也可以：

```text
↓
PersonId abc
```

于是两个平台身份属于：

> 同一个人。

---

# 14. 禁止自动合并身份

绝不允许根据：

```text
昵称相同
头像相同
名字相似
```

自动判断：

```text
这是同一个人。
```

跨平台身份关联必须：

- 显式配置；
- 用户认证；
- 管理员确认；
- 安全迁移流程。

---

# 15. Person 数据库

新增平台无关身份表。

建议：

```sql
CREATE TABLE yunxi_persons (
    id UUID PRIMARY KEY,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
```

以及：

```sql
CREATE TABLE yunxi_external_identities (
    platform TEXT NOT NULL,
    external_id TEXT NOT NULL,
    person_id UUID NOT NULL
        REFERENCES yunxi_persons(id),

    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),

    PRIMARY KEY (platform, external_id)
);
```

---

# 16. QQ Identity Resolver

当前 Kovi Adapter：

收到：

```text
user_id = 123456
```

执行：

```text
resolve_external_identity(
    platform="qq",
    external_id="123456"
)
```

得到：

```text
PersonId
```

再送给 Core。

---

# 17. ConversationId

同样：

Core 不认识：

```text
QQ群 98765
```

而认识：

```rust
pub struct ConversationId(Uuid);
```

---

# 18. ConversationKind

```rust
pub enum ConversationKind {
    Direct,
    Group,
    System,
}
```

以后可扩展：

```text
VoiceSession
GameSession
```

不要现在过度扩展。

---

# 19. Conversation 表

建议：

```sql
CREATE TABLE yunxi_conversations (
    id UUID PRIMARY KEY,

    kind TEXT NOT NULL,

    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
```

平台映射：

```sql
CREATE TABLE yunxi_external_conversations (
    platform TEXT NOT NULL,
    external_id TEXT NOT NULL,

    conversation_id UUID NOT NULL
        REFERENCES yunxi_conversations(id),

    PRIMARY KEY (platform, external_id)
);
```

例如：

```text
QQ group 98765
    ↓
ConversationId xyz
```

---

# 20. ConversationMember

建议：

```sql
CREATE TABLE yunxi_conversation_members (
    conversation_id UUID NOT NULL,
    person_id UUID NOT NULL,

    role TEXT,

    PRIMARY KEY (
        conversation_id,
        person_id
    )
);
```

但大型 QQ 群不要求实时同步所有成员。

可以：

> 按实际互动懒加载。

---

# 21. Core 的 Message 模型

定义内部：

```rust
pub struct Message {
    pub id: MessageId,

    pub conversation_id: ConversationId,

    pub sender: PersonId,

    pub content: MessageContent,

    pub timestamp: DateTime<Utc>,

    pub reply_to: Option<MessageId>,
}
```

---

# 22. MessageId

使用：

```rust
pub struct MessageId(Uuid);
```

不要 Core 中暴露：

```text
OneBot message_id: i32
```

---

# 23. 外部消息 ID

Adapter 保存：

```text
MessageId
↔
OneBot message_id
```

映射。

这样 Core 只说：

```text
ReplyTo(MessageId)
```

QQ Adapter 再翻译：

```text
OneBot message_id
```

---

# 24. WorldEvent

系统统一事件：

```rust
pub struct WorldEvent {
    pub id: EventId,

    pub occurred_at: DateTime<Utc>,

    pub scope: EventScope,

    pub priority: EventPriority,

    pub trace: TraceContext,

    pub kind: WorldEventKind,
}
```

---

# 25. EventScope

禁止使用：

```text
Private(user_id)
Group(group_id)
```

改成：

```rust
pub enum EventScope {
    Global,

    Conversation {
        conversation_id: ConversationId,
    },

    Person {
        person_id: PersonId,
    },

    Goal {
        goal_id: GoalId,
    },
}
```

---

# 26. WorldEventKind

至少：

```rust
pub enum WorldEventKind {
    MessageReceived(MessageReceivedEvent),

    MessageSent(MessageSentEvent),

    ToolCompleted(ToolCompletedEvent),

    ToolFailed(ToolFailedEvent),

    ReminderDue(ReminderDueEvent),

    GoalUpdated(GoalUpdatedEvent),

    GoalCompleted(GoalCompletedEvent),

    ProspectiveMemoryDue(
        ProspectiveMemoryEvent
    ),

    ActionSucceeded(
        ActionSucceededEvent
    ),

    ActionFailed(
        ActionFailedEvent
    ),

    /// 宿主声明的种类（台账 §1.3）。Core 不认识它，只按声明的属性对待它。
    HostDeclared(HostDeclaredEvent),

    IdleTick,

    MaintenanceTick,

    HostStarted,

    HostStopping,
}
```

未来：

```text
VoiceReceived
VisionObserved
LocationChanged
GameStateChanged
NotificationOpened
```

无需改架构。

> **已收口（知觉侧，台账 §1.3）**：上面的"未来"已经由 `HostDeclared(HostDeclaredEvent)`
> 兑现。宿主声明三样东西：种类的名字（稳定、小写、点分的键，如 `build.failed`）、一句话
> 摘要、以及这个种类该占的**注意力档**（`AttentionDisposition` 四档之一）。Core 不认识
> `kind`，只按声明的档位处理（`AttentionSystem::evaluate` 的 `HostDeclared` 分支；
> `EventPriority::Critical` 仍覆盖为必办）。于是"未来：VoiceReceived / GameStateChanged …"
> 这些**加一种 = 一条宿主声明 + 一个事件，Core 改动 0 处**（2026-09-16 晚核对：`CallEnded`
> 原先正是那个 6–8 处的反例——`WorldEventKind` 变体 + `EventType` 变体 + 映射 + 注意力档 +
> 默认决心 + 路由 + 提示词 + 落盘取值——现在它自己就搬到了这条通道上，Core 侧连变体带结局
> 枚举都没有了；见 `docs/qq-call.md` 与台账 §13.5）。
>
> `EventType::HostDeclared` 只说"这一类"（线上取值 `host_declared`，是**新**取值而不是改名）；
> 2026-09-16 晚起 `EventType` 又少了一个取值：`call_ended` 随通话种类一起搬走，
> Core 侧**不留读兼容**（`EventType` 不落盘，唯一存它的 `yunxi_expectations.expected_event`
> 生产库 0 行，见台账 §15）；
> 要精确等待某一种用 `PlanExpectation::ExpectHostEvent { kind, within_secs }` /
> `ExpectedEventPattern::HostEvent { kind }`（否则"我在等构建结果"会被任意一条宿主事件
> 兑现）。载荷有界：`kind` ≤ 128 字节且非空、不含 NUL，`summary` ≤ 2048 字节 / 1024 字符。

---

# 27. Adapter 的唯一输入职责

例如 `KoviAdapter`：

```text
PrivateMsgEvent
↓
resolve PersonId
↓
resolve ConversationId
↓
normalize attachments
↓
create internal Message
↓
WorldEvent
```

Adapter 不负责：

```text
长期人格
情绪
长期动机
全局 Attention
OpenLoop
```

---

# 28. Environment Capability

不同平台能力不同。

QQ：

可能支持：

- send message；
- reply；
- @；
- recall；
- group member query。

Desktop：

可能支持：

- display text；
- notification；
- TTS；
- Live2D。

因此 Adapter 启动时应暴露：

```rust
pub struct EnvironmentCapabilities {
    pub actions: Vec<ActionDescriptor>,
}
```

---

# 29. Action 也必须平台无关

禁止 Core 输出：

```rust
SendQqPrivateMessage
SendQqGroupMessage
```

应该：

```rust
pub enum ProposedAction {
    // 表达：目标 × 媒介 × 内容 × 是否本轮产出（台账 §1.2 / §6.1）
    Speak(SpeakAction),

    // 作为：宿主声明的一个能力名 + 一条效果声明
    UseTool(ToolAction),

    // 沉默
    Noop,
}
```

> **已收口（2026-09-16）。** 原清单里的 `SendMessage` 与 `ReachOut` 是同一个动作的两个
> 变体，已合成 `Speak`（目标与媒介是数据）；`CreateOpenLoop` / `ResolveOpenLoop` /
> `StartGoal` / `CancelGoal` 是 Core 自己的状态，已移到 `StateUpdateProposal` 通道。
> 落点与媒介现在是数据，所以加一个新落点/新媒介不再需要动 Core 的类型。判据与
> 验证见台账 §1.2、§1.2.1、§13。

---

# 30. 表达（原 SendMessage）

> **已收口（2026-09-16）：`SendMessage` 与 `# 31 ReachOut` 合成一个表达动作 `Speak`。**
> 下面是收口后的形状；两节保留原编号只为让引用还能对上。

```rust
pub struct SpeakAction {
    pub target: SpeakTarget,   // Conversation(ConversationId) | Person(PersonId)
    pub medium: SpeakMedium,   // Message | Call
    pub content: MessageContent,
    /// 是不是**这一轮**她自己的可见产出（台账 §6.1 / §6.2）
    pub is_turn_output: bool,
    pub reply_to: Option<MessageId>,
    pub motive: Option<ProactiveMotive>,
    pub metadata: ActionMetadata,
}
```

目标集是**封闭**的，且只包含 Core 真正会推理的东西（本轮所属会话、人）：其余落点
（桌面通知 / TTS / 屏幕）没有 `ConversationId` 也没有 `PersonId`，归"作为"——宿主
要为它声明一个工具，而不是让 Core 再长一个目标变体（台账 §6.3）。

`medium` 只有两个取值。语音条 / 表情 / 唱歌不是这一层的"媒介"：它们装在
`MessageContent` 里、由宿主按既有的标记协议解析（`[[VOICE]]` / `[[SING]]` /
`[[STICKER]]`），在这里再编码一份等于把同一套协议抄两遍。`Call` 不同类：它是带外
通道，有自己的投递语义与"只能承载说得出来的内容"这条校验，所以它是 Core 的字段。

---

# 31. ReachOut

这个抽象尤其重要。

主动聊天真正表达的不是：

```text
给 QQ 123456 发消息
```

而是：

```rust
// 收口后：表达给某个人
pub struct SpeakAction {
    pub target: SpeakTarget,   // Person(person_id)
    pub content: MessageContent,
    pub motive: ProactiveMotive,   // 为什么这次主动接触
    pub medium: SpeakMedium,       // Message | Call
    // is_turn_output = false：主动接触不是本轮产出
}
```

---

# 32. DeliveryResolver

平台层负责：

```text
PersonId
↓
当前有哪些可达渠道？
```

比如：

```text
QQ direct
Yunxi App
Desktop
```

然后根据策略选择。

---

# 33. 当前只有 QQ 时

```text
Speak(PersonId)
       ↓
resolve QQ identity
       ↓
QQ private conversation
       ↓
send
```

---

# 34. 未来只有 App 时

```text
Speak(PersonId)
       ↓
Yunxi App
       ↓
Push Notification / UI
```

Core 完全不变。

---

# 35. 多平台同时在线

以后可能：

```text
QQ
+
Desktop
+
Mobile
```

不能让芸汐同时：

```text
三个平台发同一句主动消息
```

需要：

```text
DeliveryPolicy
```

例如：

1. 当前活跃平台；
2. 用户指定首选平台；
3. 最近互动平台；
4. fallback。

该逻辑属于：

```text
Host / Delivery Router
```

不是 Persona。

---

# 36. Cognitive Runtime

Core 的核心：

```text
WORLD
  ↓
EVENT
  ↓
ATTENTION
  ↓
WORKING STATE
  ↓
MEMORY / AFFECT / RELATION
  ↓
DECISION
  ↓
INTENT
  ↓
ACTION
  ↓
ADAPTER
  ↓
WORLD
```

---

# 37. CognitiveRuntime

建议：

```rust
pub struct CognitiveRuntime {
    rx: Receiver<WorldEvent>,

    state: WorkingState,

    attention: AttentionSystem,

    planner: Planner,

    services: CoreServices,
}
```

注意：

这里不能有：

```rust
RuntimeBot
PgPool
```

---

# 38. CoreServices

例如：

```rust
pub struct CoreServices {
    pub memory: Arc<dyn MemoryStore>,

    pub identity: Arc<dyn IdentityStore>,

    pub open_loops: Arc<dyn OpenLoopStore>,

    pub relations: Arc<dyn RelationStore>,

    pub goals: Arc<dyn GoalStore>,

    pub model: Arc<dyn ModelBackend>,
}
```

具体 trait 设计由实际 Rust toolchain 决定。

---

# 39. Event Bus

继续使用：

```text
bounded mpsc
```

即可。

不要一开始引入：

- Kafka；
- RabbitMQ；
- actor framework。

---

# 40. Backpressure

队列必须 bounded。

Critical：

```text
等待容量
```

Low：

```text
try_send
```

队列满不能内存无限增长。

---

# 41. Attention

继续采用：

```text
高频感知
低频思考
```

大部分事件：

```text
Rust filter
```

结束。

只有重要事件：

```text
LLM
```

---

# 42. AttentionDisposition

```rust
pub enum AttentionDisposition {
    Ignore,
    ObserveOnly,
    Attend,
    MustHandle,
}
```

> **已收口（知觉侧，台账 §1.3）**：四档不变，但"是哪一档"不再只由 Core 算出来——宿主声明
> 的种类在载荷里自带其中一档（`HostDeclaredEvent::attention`），Core 拥有的是这四档的语义
> 与后果（哪一档会花一轮规划）。`AttentionSystem::evaluate` 现在**不留 `_` 兜底**：新增一个
> Core 认识的种类会编译失败，逼人当场判档（与表达/作为的分类点同一套机制，台账 §1.2.1）。
> §41 的"高频感知 / 低频思考"与 §43 的档位规则照旧。

---

# 43. MustHandle

以下始终 MustHandle：

- 用户直接私聊；
- 用户明确叫芸汐；
- 回复芸汐；
- Stop；
- Reminder；
- 用户明确请求的操作；
- Goal completion；
- 必须交付的任务结果。

> **宿主声明的种类不在此列**：它按载荷里声明的档位处理——声明成 `MustHandle` 才始终必办，
> 声明成其它三档就按那一档（台账 §1.3）。

---

# 44. WorkingState

平台无关：

```rust
pub struct WorkingState {
    pub global: GlobalWorkingState,

    pub conversations:
        HashMap<
            ConversationId,
            ConversationWorkingState
        >,
}
```

---

# 45. ConversationWorkingState

```rust
pub struct ConversationWorkingState {
    pub current_topic: Option<String>,

    pub active_people: Vec<PersonId>,

    pub recent_events: VecDeque<CompactEvent>,

    pub last_message_at:
        Option<DateTime<Utc>>,

    pub last_bot_action_at:
        Option<DateTime<Utc>>,

    pub open_loops: Vec<OpenLoopId>,

    pub version: u64,
}
```

---

# 46. 所有 State 必须 bounded

例如：

```text
global events: 64
conversation events: 32
open loops refs: 32
active participants: 32
```

不能无限增长。

---

# 47. OpenLoop

继续作为非常重要的能力。

例如：

用户：

> 明天下午面试。

形成：

```text
OpenLoop:
等待面试结果
```

---

# 48. OpenLoop 不属于 QQ

必须：

```rust
pub struct OpenLoop {
    pub id: OpenLoopId,

    pub owner: OpenLoopOwner,

    pub kind: OpenLoopKind,

    pub summary: String,

    pub due_at: Option<DateTime<Utc>>,

    pub status: OpenLoopStatus,
}
```

---

# 49. OpenLoopOwner

```rust
pub enum OpenLoopOwner {
    Person(PersonId),

    Conversation(ConversationId),

    Global,
}
```

禁止：

```text
QQ user_id
```

---

# 50. OpenLoop Store

Core：

```text
OpenLoopStore trait
```

PostgreSQL：

```text
yunxi-storage-postgres
```

实现。

以后 Desktop offline 可以：

```text
SQLite implementation
```

---

# 51. OpenLoop PostgreSQL

建议：

```sql
CREATE TABLE yunxi_open_loops (
    id UUID PRIMARY KEY,

    owner_kind TEXT NOT NULL,

    owner_id UUID,

    kind TEXT NOT NULL,

    summary TEXT NOT NULL,

    source_message_id UUID,

    due_at TIMESTAMPTZ,

    expires_at TIMESTAMPTZ,

    salience SMALLINT NOT NULL,

    status TEXT NOT NULL,

    created_at TIMESTAMPTZ NOT NULL,

    updated_at TIMESTAMPTZ NOT NULL,

    resolved_at TIMESTAMPTZ
);
```

---

# 52. Reminder 和 OpenLoop 必须继续分开

Reminder：

> 用户要求系统必须做。

OpenLoop：

> 芸汐自己觉得以后值得想起。

---

# 53. Affect

也必须属于：

```text
Yunxi Core
```

而不是：

```text
QQ Bot mood
```

---

# 54. AffectState

```rust
pub struct AffectState {
    pub valence: f32,

    pub arousal: f32,

    pub social_energy: f32,

    pub curiosity: f32,
}
```

---

# 55. Relation

关系必须与：

```text
PersonId
```

绑定。

```rust
pub struct RelationState {
    pub person_id: PersonId,

    pub familiarity: f32,

    pub affinity: f32,

    pub trust: f32,

    pub comfort: f32,

    pub tension: f32,
}
```

---

# 56. 关系不能属于某个平台

错误：

```text
QQ用户 123 与芸汐关系 8/10
```

正确：

```text
Person abc 与芸汐关系
```

QQ 只是：

```text
Person abc 的一个外部身份。
```

---

# 57. Memory v2

这是长期必须解决的问题。

当前历史 Memory 很多依赖：

```text
subject_id: i64
```

这对未来 App 不够。

最终平台无关 Memory 应使用：

```rust
pub enum MemoryScope {
    Person(PersonId),

    Conversation(ConversationId),

    Global,
}
```

---

# 58. 不要立刻破坏旧 Memory

必须：

```text
legacy memory
+
memory v2
```

渐进迁移。

不能：

```text
ALTER 旧表然后一次把所有生产数据改掉
```

---

# 59. 新 Memory 表建议

长期：

```sql
CREATE TABLE yunxi_memories (
    id UUID PRIMARY KEY,

    scope_kind TEXT NOT NULL,

    scope_id UUID,

    memory_type TEXT NOT NULL,

    content TEXT NOT NULL,

    importance SMALLINT NOT NULL,

    tags JSONB NOT NULL,

    occurred_at TIMESTAMPTZ NOT NULL,

    created_at TIMESTAMPTZ NOT NULL
);
```

具体 schema 可根据当前数据库风格调整。

---

# 60. Legacy Memory Migration

需要单独 migration service。

例如：

```text
旧 private memory
subject_id = QQ USER
        ↓
qq identity map
        ↓
PersonId
        ↓
new Yunxi Memory
```

旧 group：

```text
subject_id = QQ GROUP
        ↓
external conversation map
        ↓
ConversationId
```

---

# 61. 双读策略

迁移期：

```text
new memory
   +
legacy memory fallback
```

生成 Context 时合并。

---

# 62. 双写策略

在稳定迁移阶段：

```text
写 new memory
+
保留必要 legacy write
```

等确认：

```text
所有 Host 都能读新 Memory
```

再逐步停止 legacy 写。

---

# 63. 不得自动删除旧 Memory

迁移成功也先保留。

需要：

- migration count；
- hash / comparison；
- manual validation。

---

# 64. Planner

Core Planner 输入必须平台无关。

不能：

```text
group_id=123
user_id=456
```

而应该：

```text
person
conversation
relation
memory
open loops
available capabilities
```

---

# 65. PlannerInput

```rust
pub struct PlannerInput {
    pub event: WorldEvent,

    pub state: PlannerStateSnapshot,

    pub memories: Vec<Memory>,

    pub open_loops: Vec<OpenLoop>,

    pub relation: Option<RelationState>,

    pub affect: AffectState,

    pub capabilities:
        Vec<ActionDescriptor>,
}
```

---

# 66. PlannerOutput

只输出：

```text
高层决策
```

不能直接副作用。

```rust
pub struct DecisionPlan {
    pub disposition: DecisionDisposition,

    pub intents: Vec<CognitiveIntent>,

    pub state_updates:
        Vec<StateUpdateProposal>,
}
```

---

# 67. Intent 与 Action 分开

推荐：

```text
Intent
=
芸汐想干什么
```

例如：

```text
想联系某个人
想回答消息
想查天气
想继续一个 Goal
```

Action：

```text
环境具体如何做
```

---

# 68. 示例

Core：

```text
Intent:
Speak(Person abc)
```

Host：

```text
QQ:
Send private message
```

未来 App：

```text
Push notification
```

---

# 69. Action Arbiter

必须存在。

负责：

- 权限；
- cooldown；
- stale；
- rate limit；
- scope；
- capability；
- delivery；
- dedupe。

---

# 70. 平台权限仍由 Adapter 强制

例如 QQ 跨群：

Core 可以表达：

```text
Speak(
    Conversation xyz
)
```

但 Kovi Adapter 必须再次判断：

```text
这个 Conversation 是否对应授权 QQ 群？
```

不能因为 Core 通过了就绕过。

---

# 71. Goal

Goal 也必须平台无关。

```rust
pub struct Goal {
    pub id: GoalId,

    pub owner: GoalOwner,

    pub kind: GoalKind,

    pub state: GoalState,
}
```

---

# 72. 当前 agent_tasks

当前跨群问答状态机不要重写。

第一阶段：

```text
agent_tasks
↓
Adapter/Bridge
↓
GoalUpdated WorldEvent
```

以后再泛化。

---

# 73. Proactive 行为

当前 DoD 要求主动意图进入平台无关边界：

```text
Core motive
```

而不是：

```text
QQ push
```

成熟的主动调度、画像/冷却和真实投递可以继续由 Kovi Host/Adapter 承担。把其中需要由多个
真实 Host 共享的平台无关选择策略迁入 Core，是长期可选演进，不是当前完成条件。

---

# 74. ProactiveMotive

```rust
pub enum ProactiveMotive {
    FollowUp,

    CheckIn,

    Share,

    React,

    Curiosity,
}
```

---

# 75. Proactive Candidate

目标是：

```text
PersonId
```

而不是：

```text
QQ user id
```

---

# 76. Proactive Flow

```text
IdleTick
↓
open loops
↓
memory
↓
relation
↓
affect
↓
candidate motives
↓
Attention
↓
Planner
↓
Speak(PersonId)
↓
DeliveryResolver
↓
Adapter
```

---

# 77. 主动行为失败

如果当前：

```text
没有任何可达平台
```

例如 QQ 下线、App 不在线：

不能把 Goal/Memory 丢掉。

可以：

```text
DeliveryUnavailable
↓
ActionFailed WorldEvent
```

之后 defer。

---

# 78. ModelBackend

Core 不应该硬编码：

```text
OpenAI Responses API
```

定义平台无关接口。

当前：

```text
ModelGateway
```

可以作为第一版 Adapter。

---

# 79. Tool

工具也不应该全部绑在 Kovi plugin。

长期：

```text
Core Tool Intent
↓
Tool Runtime
```

---

# 80. 环境专属 Tool

有些工具：

```text
group.members.search
```

明显属于 QQ。

因此需要：

```text
capability-based exposure
```

只有 Kovi Host 提供时：

Planner 才能看到。

---

# 81. Standalone App 架构

未来至少支持两种方式。

### 模式 A：本地嵌入

```text
Desktop App
     │
     └── Yunxi Core Library
```

### 模式 B：Core Server

```text
Yunxi Server
   │
   ├── Core
   └── PostgreSQL

Desktop/Mobile/Web
       ↓
 WebSocket / HTTP
```

当前架构不得排除任一种。

---

# 82. 推荐未来 Desktop

例如：

```text
Tauri
+
Rust Yunxi Core
```

但本 PRD 不要求现在开发 Tauri。

---

# 83. yunxi-protocol

长期如果使用 Server 模式，可以增加：

```text
crates/yunxi-protocol
```

定义：

- ClientEvent；
- ServerEvent；
- Message DTO；
- stream event；
- action update。

本阶段不强制。

---

# 84. CLI Host

强烈建议较早实现一个：

```text
yunxi-cli
```

原因不是产品价值。

而是：

> **证明 Core 真的已经脱离 QQ。**

---

# 85. CLI 验收

执行：

```bash
cargo run -p yunxi-cli
```

需要跨重启验收 Core context 时启用 host-owned snapshot：

```bash
YUNXI_CLI_STATE=/path/to/yunxi-cli-state.json cargo run -p yunxi-cli
```

该 snapshot 有文件大小、记录总量和 per-scope/per-owner 上限，并通过 `CoreServices` 提供
Memory、Affect、Relation、OpenLoop port；Core crate 本身不引入文件或 SQL 依赖。

然后：

```text
You: 你好
Yunxi: ...
```

它不使用：

- Kovi；
- OneBot；
- QQ。

如果 CLI 能使用：

- Core；
- Memory；
- Affect；
- Relation；
- OpenLoop；
- Planner；

说明 Core 可以在 Fake Host 中脱离 QQ 运行，是依赖边界的自动验收。它不能证明生产数据
可迁移、真实第二宿主可用，或 QQ 到未来 App 的用户连续性；这些仍按 137.4 人工验收。

---

# 86. Phase 0：建立 Core crate

新增：

```text
crates/yunxi-core/
```

第一轮只放：

```text
identity
event
working_state
attention
runtime skeleton
ports
```

不改变生产行为。

---

# 87. Phase 0 关键验收

运行：

```bash
cargo tree -p yunxi-core
```

不得出现：

```text
kovi
```

最好也不出现：

```text
sqlx
```

---

# 88. Phase 1：Identity

实现：

- PersonId；
- ConversationId；
- MessageId；
- ExternalIdentity；
- ExternalConversation；
- IdentityStore。

PostgreSQL 增加：

```text
yunxi_persons
yunxi_external_identities
yunxi_conversations
yunxi_external_conversations
```

---

# 89. Phase 1 Kovi Bridge

Kovi message：

```text
QQ user
↓
PersonId
```

QQ group/private：

```text
↓
ConversationId
```

但原业务逻辑仍继续使用旧：

```text
i64
```

暂时允许：

```text
old ID
+
new ID
```

同时存在。

---

# 90. Phase 2：WorldEvent Shadow Runtime

Kovi 消息额外发送：

```text
generic WorldEvent
```

进入 Core。

Core：

```text
Observe
↓
Attention
↓
WorkingState
↓
log
```

不产生真实副作用。

---

# 91. Phase 3：OpenLoop

OpenLoop 必须从第一天就使用：

```text
PersonId / ConversationId
```

不要再做一套：

```text
QQ subject_id
```

版本。

---

# 92. Phase 4：Memory Bridge

新增：

```text
MemoryStore port
```

第一版实现可以包装：

```text
现有 MemoryManager
```

这样不需要马上重写全部 memory。

---

# 93. Phase 5：Proactive

当前 DoD 在 Core 建立主动意图边界：

```text
QQ-oriented proactive
```

到：

```text
Core proactive motive
```

实际发送仍由 Kovi Adapter。

现有 Kovi 主动调度、画像和冷却策略可作为 Host 策略保留。把其中与平台无关、需要被多个
真实 Host 共享的选择规则迁入 Core，是长期可选演进，不阻塞本 Phase 的当前范围完成。

---

# 94. Phase 6：Intent / Action

增加：

```text
CognitiveIntent
ProposedAction
ActionArbiter
DeliveryResolver
```

Core 不执行 Kovi API。

---

# 95. Phase 7：Direct Conversation

逐步让：

```text
MessageReceived
```

成为直接聊天的统一入口。

但是：

当前成熟：

- coalescing；
- ReplyTicket；
- Vision；
- sticker；
- queue；

暂时仍可以留在 Kovi Adapter / host。

---

# 96. 长期这些功能归属

推荐：

### Platform Adapter

- OneBot parsing；
- QQ message segments；
- group member query；
- external message ID；
- recall implementation；
- @ implementation。

### Yunxi Core

- conversation relevance；
- attention；
- memory；
- relation；
- affect；
- motivation；
- planner；
- goal。

---

# 97. Phase 8：Affect

长期目标是把可跨宿主复用的 affect 领域规则从 QQ 插件搬入 Core；这不要求当前把所有
global mood 兼容策略都搬走。

当前已完成 Core state/port、PostgreSQL store、`InteractionCues` 和读取时的确定性时间衰减。
legacy `MessageUnderstanding` 的 mood/confidence/gratitude 会归一化后 best-effort 投射；Core
直聊可复用同一次模型回复的受限 cue sidecar。旧 global `BotPersonality`/mood 策略可继续
作为 Host 兼容策略；进一步迁移是长期可选项，不是当前 DoD 缺口。本 Phase 的“部分完成”
指跨天、跨重启和真实第二宿主的长期行为尚待人工验收。

---

# 98. Phase 9：Relation

将关系状态与：

```text
PersonId
```

绑定。

当前 Relation 已绑定 canonical `PersonId`，接受有界 gratitude/sentiment cue，并在 PostgreSQL
读取时按 `updated_at` 做确定性衰减。仍需验证跨天、重启和真实第二宿主中的长期行为。

---

# 99. Phase 10：Memory v2

实现真正：

```text
platform-independent memory
```

迁移旧 QQ memory。

---

# 100. Phase 11：Goal Event Integration

Reminder / agent_tasks / tools：

逐步转成：

```text
generic WorldEvent
```

---

# 101. Phase 12：CLI Host

实现一个最小：

```text
apps/yunxi-cli
```

作为离线平台边界验收。它不是最终的真实第二宿主迁移验收。

---

# 102. Phase 13：App 预留

这一阶段不要求开发完整 App。

Desktop/Mobile/Web/App Host、协议、认证、同步、通知和 UI 均为未来 / 当前非目标；本阶段只
检查通用 API 没有把这些可能性封死。

但 Core API 必须已经可以：

```text
App input
↓
WorldEvent
↓
Core
↓
Action
↓
App output
```

---

# 103. App 所需未来事件

本节仅是未来扩展词汇表，不是当前已实现 API 或交付清单。

架构要允许：

```text
AppForegrounded
AppBackgrounded

VoiceReceived
VisionObservation
NotificationOpened
```

但现在不要实现。

---

# 104. App 所需未来 Action

本节仅是未来扩展词汇表，不是当前已实现 API 或交付清单。

架构要允许：

```text
Speak
ShowExpression
SendNotification
PlayAnimation
OpenPanel
```

> **已按新轴收口（2026-09-16）**：`Speak` 是**唯一的表达动作**，落点（本会话 / 某人）与
> 媒介（消息 / 通话）是它的数据。`ShowExpression` / `PlayAnimation` / `OpenPanel` /
> `SendNotification` 这些**不是新的 Core 动作**——它们没有 `ConversationId`，也没有
> `PersonId`，按判据归"作为"：由宿主声明成工具即可（台账 §1、§6.3，见本文 §30）。这正是
> "加一个新的对外能力 = Core 改动 0 处"的含义。

但现在不要写死。

---

# 105. 数据可携带性

当前 PostgreSQL adapter 已提供 versioned Person snapshot，覆盖：

```text
external identities
+ Person memories
+ relation / affect
+ Person-owned open loops / goals
```

导出使用一致性只读事务；各有界集合会额外探测一行，超过上限时整体失败，不会静默
截断。导入先验证所有 Core state 与 owner/scope，再在单一事务中恢复；external identity
若已属于其他 Person，或 Memory/OpenLoop/Goal ID 对应异内容记录，整笔导入回滚。新增字段
使用 `serde(default)`，因此 version 1 的旧 JSON 可继续导入为空状态。当前仍需完成真实跨平台
host 的端到端携带性验收；生产数据抽样和生产 rollback 演练也仍是人工门槛，不能因 adapter
API 和本地测试存在而标为已通过。

QQ-specific metadata 可作为：

```text
optional external identity metadata
```

而不能成为主数据。

---

# 106. 数据删除

用户删除数据时必须删除：

- Person memories；
- relation；
- private conversation data；
- open loops；
- goals；
- linked external identities（视策略）；

当前 Kovi Host 的删除边界必须同时成立：

- Person import、direct route 创建和 Person 删除统一采用
  `Person -> external route -> Conversation` advisory-lock 顺序；
- Person 删除以 `ConversationMember` 为 canonical 枚举源，覆盖跨平台 direct
  conversation、保留共享 Group；external identity mapping 缺失时也不得删除已归属其他
  Person 的 direct route；
- Group/Conversation 删除先经 Core FIFO erasure command 阻断并清空 `WorkingState`，再清
  reference/route cache，并用 group handler epoch/write gate 排空 legacy handler；PostgreSQL
  事务持 Conversation owner lock，原子删除 group domain、canonical Conversation 和可归属
  delivery ledger；
- 数据库所有退出路径都执行 barrier cleanup；cleanup 失败时保持 blocked fail-closed。删除
  receipt 使用 tracked-but-unrecorded 路径，旧 epoch 的晚到结果不得重建 recall 或 ledger。

不能只删除：

```text
QQ subject_id
```

---

# 107. Identity unlink

未来用户可能要求：

```text
解绑 QQ
```

应该：

```text
删除 ExternalIdentity mapping
```

但：

```text
Person
Memory
Relation
```

不一定删除。

这就是身份与人格数据分离的价值。

---

# 108. Identity delete

而：

```text
彻底删除我的数据
```

才删除：

```text
Person domain data
```

---

# 109. 数据迁移必须可回滚

所有新表：

```text
additive
```

禁止：

```text
直接 drop legacy table
```

---

# 110. 不要一次“大搬家”

尤其禁止 Codex 第一轮：

```text
把 plugins/model 全部移动到 crates/yunxi-core
```

这种 massive diff。

正确：

```text
抽象
→ Bridge
→ 迁移一个模块
→ 测试
→ 下一个模块
```

---

# 111. Commit 原则

每个阶段独立 commit。

例如：

```text
feat(core): add platform-neutral identity model

feat(core): add world events and bounded runtime

feat(kovi): bridge qq identities into yunxi core

feat(core): add prospective open loops

feat(core): add proactive reach-out intents
```

---

# 112. Platform Boundary Test

建议专门写一个 lint/test。

例如 CI：

```text
grep / cargo tree
```

保证：

```text
yunxi-core
```

不能依赖：

```text
kovi
```

---

# 113. 代码级禁止项

在：

```text
crates/yunxi-core
```

禁止：

```rust
use kovi::*;
```

禁止：

```rust
pub qq_user_id: i64
```

禁止：

```rust
pub qq_group_id: i64
```

禁止：

```rust
send_group_msg()
```

禁止：

```rust
PgPool
```

---

# 114. 可接受的外部 ID

Core 某些诊断 DTO 可以存在：

```rust
pub struct ExternalReference {
    pub provider: String,
    pub opaque_id: String,
}
```

但只能：

> opaque。

Core 不允许解释它。

---

# 115. PersonId 不暴露平台

不要：

```text
person_id = "qq:123456"
```

应该使用真正平台无关 UUID。

---

# 116. ConversationId 同理

不要：

```text
conversation_id = "qq-group-9988"
```

---

# 117. Owner 身份

当前主管理员最终应该映射到：

```text
canonical owner PersonId
```

例如配置可以：

```toml
[identity]
owner_person_id = "..."
```

当前：

```text
main_admin QQ
```

作为：

```text
owner Person 的 QQ ExternalIdentity。
```

---

# 118. 未来 App Owner

Yunxi App 登录后：

```text
app owner identity
```

也映射到同一个：

```text
owner PersonId
```

于是关系和记忆连续。

---

# 119. Persona 本身

Persona 属于：

```text
Yunxi Core global state
```

绝对不能属于：

```text
QQ plugin config
```

配置最终应逐渐迁移：

```text
Yunxi persona config
```

---

# 120. 身份透明性

芸汐是：

> 一个 AI 驱动的虚拟角色。

不能把“是真实人类”写成 Core 约束。

平台不同，也不能改变这一点。

**2026-09-15 修订（这条约束不再写进提示词）**：上面这句曾以自我认知的形式常驻每一轮
提示词（`SelfIdentity` 的 description 加 `ai_driven` / `claims_human_identity` /
`host_independent` 三个由 `validate` 强制维持的标记），结果是它与人设直接打架——有人
要她的照片时她答"我哪有什么照片呀，就是个只会打字陪你聊天的人"，连素材库里那张
"芸汐的照片"都不肯认（线上 2026-09-15 13:20）。

现在的分工是：**她是誰由配置里唯一一份 `prompt.persona` 负责**，Core 与宿主两条链路
共用；自我认知只剩名字与一句自我介绍，不再声明技术身份，也不再由代码强制"必须承认
自己是 AI"。这条设计原则本身没被推翻——她仍然不是人类、也不该声称有肉身——只是不再
用一句技术声明去表达它：那句话说给模型听时，压掉的是人设而不是幻觉。

---

# 121. 最终认知模型

芸汐不是：

```text
一个 QQ Bot
```

而是：

```text
                  ┌──────────────┐
                  │   Identity   │
                  └──────┬───────┘
                         │
                  ┌──────▼───────┐
                  │    Memory    │
                  └──────┬───────┘
                         │
       ┌─────────────┬───┴────┬─────────────┐
       ▼             ▼        ▼             ▼
    Affect        Relation   Goals       OpenLoops
       │             │        │             │
       └─────────────┴───┬────┴─────────────┘
                         ▼
                   WorkingState
                         │
                         ▼
                     Attention
                         │
                         ▼
                      Planner
                         │
                         ▼
                       Intent
                         │
                         ▼
                       Action
                         │
                         ▼
                 Platform Adapter
```

---

# 122. 最终宿主模型

```text
                     YUNXI CORE

                          │
        ┌─────────────────┼─────────────────┐
        │                 │                 │
        ▼                 ▼                 ▼
 Kovi Adapter       Desktop Adapter    Mobile Adapter
        │                 │                 │
        ▼                 ▼                 ▼
       QQ                GUI            Notification
```

---

# 123. 最终最重要的边界

下面这一句话作为整个项目的架构铁律：

> **Yunxi Core 决定芸汐“想做什么”；Platform Adapter 决定这个环境里“具体怎么做”。**

例如：

Core：

```text
我想联系这个人。
```

QQ Adapter：

```text
发 QQ 私聊。
```

Desktop：

```text
弹出消息。
```

Mobile：

```text
发通知。
```

这三者对 Core 来说：

> 是同一个 Intent。

---

# 124. 第一轮 Codex 实施范围

第一轮不要实现整个 PRD。

只实现：

```text
crates/yunxi-core

identity/
event/
working_state/
attention/
runtime/
ports/
```

加：

```text
Identity mapping PostgreSQL tables
```

再给现有 Kovi Plugin 做一个：

```text
Bridge
```

将收到的 QQ 用户和群：

```text
QQ ID
↓
PersonId / ConversationId
↓
WorldEvent
```

送入：

```text
shadow Yunxi Core
```

---

# 125. 第一轮严格禁止

第一轮不得：

- 改现有回复行为；
- 改主动聊天行为；
- 删除旧 Memory；
- 改 agent_tasks 状态机；
- 改 Reminder 可靠执行；
- 搬整个 plugin；
- 开发 App；
- 开发 TTS；
- 开发 Live2D。

---

# 126. 第一轮完成标准

必须能够证明：

```text
QQ PrivateMsgEvent
      ↓
Kovi Adapter/Bridge
      ↓
PersonId
ConversationId
      ↓
WorldEvent
      ↓
Yunxi Core
      ↓
Attention
      ↓
WorkingState
```

同时：

```text
旧 QQ Bot 行为完全正常。
```

---

# 127. 第二轮

实现：

```text
OpenLoop
```

必须使用新的：

```text
PersonId / ConversationId
```

绝不允许再绑定 QQ `i64`。

---

# 128. 第三轮

主动行为：

```text
ProactiveMotive
↓
Speak(PersonId)
```

然后 Kovi Adapter：

```text
PersonId
↓
QQ
```

真正发送。

---

# 129. 第四轮

实现 Action / Delivery Router。

---

# 130. 第五轮

实现：

```text
Affect
Relation
```

全部 Core 化。

---

# 131. 第六轮

Memory v2。

迁移 legacy QQ memory。

---

# 132. 第七轮

增加：

```text
yunxi-cli
```

作为 Core 可脱离 QQ 运行的依赖边界证明；真实第二宿主仍需人工验收。

---

# 133. 目标 Definition of Done（不是当前完成状态）

平台无关架构完成必须满足：

## Core

`yunxi-core`：

- 无 Kovi dependency；
- 无 OneBot dependency；
- 无 QQ domain ID；
- 无 PostgreSQL dependency；
- 可 Fake Store 测试；
- 可 Fake Model 测试；
- 可 Fake Environment 测试。

## Identity

存在：

```text
PersonId
ConversationId
MessageId
ExternalIdentity
```

QQ 只作为 external identity。

## Cognitive

存在：

```text
WorldEvent
Attention
WorkingState
OpenLoop
Affect
Relation
Goal
Planner
Intent
Action
```

## Host

Kovi：

```text
QQ
↔
Yunxi domain
```

当前 DoD 中，Kovi 负责 QQ 与 Yunxi domain 的 Adapter 集成，也可保留成熟的主动调度、
画像/冷却和 global mood 兼容策略；平台无关的身份、状态、意图和 Action 合同必须留在 Core。
把可跨宿主复用的 Host 策略进一步迁入 Core 是长期可选目标，不是当前完成条件。

## Portability

至少有：

```text
yunxi-cli
```

可以在没有：

```text
Kovi
OneBot
NapCat
QQ
```

的情况下运行 Yunxi Core。这只构成 Core 依赖边界门槛；产品级 portability 还必须通过
137.4 的真实第二宿主和数据连续性人工验收。

---

# 134. 未来产品人工验收场景（当前未完成）

以下是 QQ 到未来 App 连续性的最终人工场景，不是当前实现事实。只有真实 App Host、identity
link 和数据迁移均存在后才能执行并判定通过。

今天：

```text
QQ：

用户：
我明天下午面试。

芸汐：
那今晚早点休息呀……
```

Core：

```text
PersonId A
↓
OpenLoop:
等待面试结果
```

明天：

```text
Speak(Person A)
```

Kovi：

```text
→ QQ
```

几年后 QQ 不存在。

同一个：

```text
OpenLoop
Relation
Memory
Person A
```

App：

```text
→ 手机通知
```

> “对了……那个面试后来怎么样啦？”

这时才说明：

> **芸汐不是 QQ 机器人，而是真正拥有跨平台连续性的 Agent。**

---

# 135. 给 Codex 的最高优先级说明

将下面这段放在任务提示词最前面：

> 本文档取代此前的 Cognitive Runtime PRD。新的最高架构目标是平台无关性。
>
> `kovi-bot` 只是 Yunxi Core 的当前宿主，不是最终领域边界。
>
> 所有新 Cognitive Runtime 领域类型必须避免直接依赖 Kovi、OneBot、QQ、PostgreSQL 或具体 UI。
>
> 平台消息必须先由 Adapter 转换为 `PersonId`、`ConversationId`、`MessageId` 和通用 `WorldEvent`。
>
> Yunxi Core 只能生成平台无关的 Intent / Action；Kovi Adapter 负责将其转换成 QQ / OneBot 操作。
>
> 不得为了快速完成而在新的 Core 类型中继续使用 QQ user_id/group_id 作为领域主键。
>
> 当前成熟代码必须渐进迁移，不允许 massive rewrite。
>
> 如果“短期开发方便”和“未来 Core 可脱离 QQ”发生冲突，应优先选择清晰的平台边界，但同时必须保证现有生产功能不回归。

---

# 136. Codex 无人值守实施规则

## 136.1 总原则

这是一次允许长时间无人值守执行的开发任务。在没有真正阻塞的情况下：

- 不要等待用户确认；
- 不要反复询问是否继续；
- 不要因为任务较大而只输出建议；
- 需要实际阅读代码、修改、测试、Review、修复并逐阶段提交。

正确优先级：

```text
correctness
> safety
> compatibility
> maintainability
> amount of completed code
```

不要为了“全部完成”牺牲正确性。

---

## 136.2 开始编码之前

先阅读至少：

```text
README.md
Cargo.toml
AGENTS.md（若存在）
CONTRIBUTING.md（若存在）
.github/workflows/*
plugins/model/src/lib.rs
plugins/model/src/model/*
plugins/model/src/memory/*
plugins/model/src/proactive_chat/*
plugins/model/src/agent_runtime.rs
plugins/model/src/agent_tasks.rs
plugins/model/src/reminders.rs
plugins/model/src/mood_system/*
plugins/model/src/config/*
相关 tests
```

理解当前真实架构后再编码。

PRD 中伪代码是设计目标，不要求机械照抄。

如果现有代码已经有更合适的可靠抽象，应复用。

---

## 136.3 Git 安全

开始前检查：

```bash
git status
```

若存在用户已有未提交修改：

- 不覆盖；
- 不删除；
- 不 reset；
- 不 force checkout；
- 尽量绕开；
- 若无法安全继续，则停止并记录具体原因。

允许创建本任务 commit。

禁止：

- push；
- merge main；
- force reset；
- production deploy。

---

## 136.4 基线验证

编码前至少尝试：

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features
cargo test --workspace
```

以及仓库已有 PostgreSQL integration tests / CI 等价检查。

如果基线已有失败：

- 记录；
- 判断是否与当前任务无关；
- 不要为“变绿”随意改不相关代码；
- 后续必须确保不新增额外回归。

---

## 136.5 每个 Phase 的固定流程

严格：

```text
READ
→ PLAN
→ IMPLEMENT
→ FORMAT
→ TEST
→ REVIEW
→ FIX
→ RETEST
→ COMMIT
→ NEXT PHASE
```

每个 Phase 独立 commit。

建议 commit：

```text
feat(core): add platform-neutral identity model
feat(core): add world events and bounded runtime
feat(kovi): bridge qq identities into yunxi core
feat(core): add prospective open loops
feat(core): add proactive reach-out intents
```

---

## 136.6 每阶段测试

至少运行适用的：

```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features
cargo test --workspace
```

涉及 PostgreSQL 时必须运行对应 integration tests。

不得：

- 删除测试来通过 CI；
- 降低断言严格度掩盖问题；
- 无理由大量使用 `#[allow(...)]`；
- 修改 CI 以跳过失败测试。

---

## 136.7 Review 要求

每个 Phase 完成后，在 commit 前必须检查：

- race condition；
- lock across await；
- stale decision；
- unbounded channel / Vec / HashMap；
- DB full scan；
- missing index；
- scope leak；
- cross-user data leak；
- incorrect identity mapping；
- permission bypass；
- duplicate side effects；
- restart replay；
- retry loop；
- panic；
- blocking IO in async；
- model-call multiplication；
- broken cooldown；
- broken ReplyTicket；
- destructive migration。

发现问题先修，再重新测试。

---

## 136.8 自动停止条件

无人值守不等于无条件继续。

遇到以下情况必须停止后续 Phase：

1. 当前 Phase 在合理修复后仍无法通过测试；
2. 需要 destructive database migration；
3. 需要生产 Secret / production DB / deploy 权限；
4. 用户未提交修改导致无法安全继续；
5. 必须大规模重写成熟模块才能继续；
6. 基础架构与现有代码严重冲突，需要重新设计；
7. 持续编译失败且无法确定根因；
8. 存在跨用户数据泄漏、权限越权、发错消息对象等高风险；
9. 出现明显“修一个坏两个”的退化。

停止时：

- 保留已经验证通过的 Phase commits；
- 不回滚独立且已通过的阶段；
- 不提交失败中的半成品 Phase，除非明确 WIP 且确有必要；
- 最终报告阻塞原因。

---

# 137. 非目标 / 当前阶段禁止事项

当前架构重构阶段不要优先实现：

- Desktop / Mobile / Web / Server 产品 Host、协议层和 UI；
- App 登录、跨设备同步、推送通知产品链路；
- Live2D；
- TTS；
- STT；
- 游戏控制；
- 桌面控制；
- 摄像头；
- 持续截图；
- 强化学习；
- 自训练模型；
- 大型 actor framework；
- Kafka；
- RabbitMQ；
- pgvector 强制迁移；
- Tauri 产品开发；
- Mobile App 产品开发；
- 为新的落点、媒介或承诺新开 Core 动作变体或能力变体——表达与作为各只有一个
  （`Speak` / `Act`）：新落点/新媒介是数据，承诺走状态更新通道（台账 §1、§13）。

上述项目均是未来方向，不是当前 Phase 0～12 的缺陷或完成阻塞项。App 事件/Action 名称和
架构图只表达可扩展性，不构成实现承诺。当前阶段也不以高级能力演示替代生产 Memory、真实
第二宿主、长期行为和跨平台连续性的人工验收。

这些未来都应该成为：

```text
Sensor
或
Effector / Adapter
```

而不是修改 Yunxi Core 的基础认知模型。

---

# 137.1 当前实现状态（2026-08-30，Phase 表 2026-09-16 按收口后形态就地改写）

> 本表写的是**当前代码里的名字**，不需要换算：表达动作是 `Speak`（目标 × 媒介是数据，
> 不是一个落点一个变体），作为动作是 `Act`，能力枚举是 `{ Speak, Act }`；承诺（未结之事 /
> 目标 / 提醒）**不再有动作变体**，改由 `StateUpdateProposal` 在状态更新阶段写 store。
> 详见台账 §13。

本节记录仓库当前实现，不改变前文的长期目标。状态中的“部分完成”表示领域类型或
基础设施已经存在，但部分专用行为仍由 Kovi/QQ Host 承担，不能据此视为迁移完成。
本次审计的非数据库自动测试已通过；需要 `DATABASE_URL` 的 PostgreSQL fixture 在当前环境中
未执行，自动测试也不能替代下文列出的生产数据、真实宿主和长期运行人工验收。

本轮升级把五个能力指标对应的共享机制补齐到可持续演进的基线：Core 新增
`ChannelAdapter`/`CoreHost` 组合根，QQ 只实现该适配器；`ConversationLifecycle` 提供可序列化、
无固定回合上限的私聊/群聊连续会话语义；Planner 上下文携带平台无关的群成员与角色投影；Mind
上下文继续由 Core 读取并参与决策。这里的“约 90%”表示共享领域边界和自动化回路已经具备，
不表示真实微信 Host、跨进程恢复或跨天人工体验已经验收。

| Phase | 状态 | 当前实现与剩余工作 |
| --- | --- | --- |
| 0 Core crate | 已完成 | `yunxi-core` 已独立成 crate，可离线测试；`ChannelAdapter` 与 `CoreHost` 提供不含 QQ 类型的 Host 组合根；CI 检查 Kovi、QQ、SQL 存储依赖边界。 |
| 1 Identity | 已完成 | 已有 Core ID、PostgreSQL identity/conversation mapping、`ConversationMember` 懒 upsert、附件归一化和 identity unlink；Person import、direct route 与删除固定采用 `Person -> route -> Conversation` 锁序，删除按 canonical membership 枚举跨平台 direct conversation、保留 Group，并拒绝误删其他 Person 的 direct route；一致性 export/import 携带 Person Memory/Relation/Affect/OpenLoop/Goal，超限与跨 Person 冲突均 fail-closed。仍需真实跨平台 host 验收。 |
| 2 Core Runtime | 已完成 | QQ ingress 会生成通用 `WorldEvent`，进入 bounded runtime、Attention 和 WorkingState。 |
| 3 OpenLoop | 基础完成 | 已有平台无关领域模型、PostgreSQL store、去重、容量、atomic claim、lease recovery 和到期调度。Person 到期生成目标为该 `Person` 的 `Speak`（主动接触：`is_turn_output = false`，必须带 `motive`），Conversation 到期生成同一 `ConversationId` 的非引用 `Speak`（`reply_to = None`，仍是本会话的产出所以 `is_turn_output = true`），Global 无安全路由时恢复为无 `due_at` 的 `Open`；真实 QQ 投递、跨重启和长时间运行仍需人工验收。 |
| 4 Memory Bridge | 已完成 | `MemoryStore` port 已接入现有记忆系统，并提供规范化 Core 存储。 |
| 5 Proactive | 当前范围完成 | Core 已有 motive/candidate/opportunity，以及主动接触用的表达动作 `Speak`；旧主动聊天也会投影到 Core，canonical owner 路由已用于 owner 主动聊天；`ConversationLifecycle` 在 Core 内统一 idle/cooldown、Continue/Wait/End 和并发 claim 语义，不再使用群聊固定回合上限；真实调度、画像/冷却策略和投递仍由 Host/Adapter 驱动。 |
| 6 Intent / Action | 当前范围完成 | 已接通 Planner、表达动作 `Speak`、作为动作 `Act`、ActionArbiter、DeliveryResolver 和 QQ ActionPort；能力枚举是 `{ Speak, Act }`，**承诺（未结之事 / 目标 / 提醒）没有动作变体**——它由 `StateUpdateProposal` 在状态更新阶段写 store，所以 `ActionClass` 只有 表达 / 作为 / 沉默 三类。普通 action 使用 event-local deterministic idempotency key；`Act` 要求 actor 与唯一 QQ 路由，并由有界 one-shot Host capability 将 exact key + tool envelope 指纹绑定原 `ReplyTicket`，副作用 builtin/MCP 在 dispatch 前重验 ticket、actor route、membership/route、管理员、群授权和 context，缺失时 fail-closed。`Speak` 使用 PostgreSQL delivery ledger，以业务 key 和完整 envelope 指纹持久化 `Committed`/`Sent`/`Unknown`/`Failed`，跨重启阻止重放（账本里的 `action_kind` 按 §5.1 冻结为旧拼写 `send_message` / `reach_out`，它是指纹的哈希输入）；不可确认的投递返回非成功终态 `ExpressionOutcome::DeliveryIndeterminate`，`Act` 侧对应 `ActOutcome::Indeterminate`，两者都不会伪造成功事件。Person 数据删除在同一事务内清理可归属账本，snapshot 不携带 Host 投递证据；详细合同见并发规范。 |
| 7 Conversation | 当前范围完成 | 私聊安全纯文本/普通图片及群聊普通文本/普通图片默认由 Yunxi Core 接管。普通群聊先作为有界观察写入 WorkingState，不申请回复 admission，也不会打断正在生成的回复；明确 `@`、文本点名和本地限流抽中的未点名消息才进入 Planner。Planner 同时读取有界、平台无关的 `ConversationMember` 身份与角色投影；群聊近期上下文保留匿名成员 `speaker_id` 与 Core 自身成功回复，图片由 Host 安全物化后作为同一轮视觉输入交给主模型或独立视觉 Provider。Core 是支持事件的唯一可见回复 owner，入队失败时丢弃并释放 admission，不回退到 Host。`ConversationLifecycle` 统一私聊/群聊的语义续聊、环境活动取消、租约恢复和可序列化状态形态，不把一次思考拆成固定消息数。Core ingress admission 绑定 exact `MessageId`，同一次模型回复会读取与 exact frozen ticket/reservation 绑定、最多 4096 字符的非可信 Prepared preview，并以受限 `incoming_impact` sidecar 精化为 `Keep / Rewrite / Merge / Defer`；普通可见回复只要求模型输出自然正文，回复动作、气泡数量、顺序和会话状态由宿主决定；模型取消、协议异常、空计划或本地模型不可用时静默记录并等待后续唤醒，不发送固定保底文案。直接回复场景下，`Unrelated` 对 proactive 使用 `Defer`、对 reactive 使用 `Rewrite`；缺失或非法分类按 `Unknown` fail-closed，不增加第二次模型调用。runtime 拒绝 collision 会原序恢复未提交尾部，`RejectedState` 会释放 exact admission。命令、管理员控制面、引用回复、音视频/文件、表情协议及 coalescing/queue 保留在成熟 Kovi Host/Adapter。 |
| 8 Affect | 部分完成 | Core state/port 和 PostgreSQL store 已有；结构信号和有界 `InteractionCues` 会缓慢更新 state。legacy `MessageUnderstanding` 的 mood/confidence/gratitude 已归一化并 best-effort 投射，Core 直聊也可复用同一次模型回复的受限 cue sidecar，不增加一次模型调用。Core 已提供确定性时间衰减，PostgreSQL 读取时按 `updated_at` 应用并忽略负时间差和 60 秒内抖动。legacy mood 只填充缺失行；global `BotPersonality`/mood 兼容策略留在 Host 不阻塞当前 DoD，剩余项是长期人工验收。 |
| 9 Relation | 部分完成 | Relation 绑定 `PersonId`；**五个维度各有唯一写者**——`familiarity`/`comfort` 由回合的结构演化写（递减步幅、按会话类型），`tension`/`affinity`/`trust` 由相处证据的 delta 通道写（`relation_evidence_nudge` 把一条有符号证据同时折成短期冷暖与长期好感/信任，锚点与半衰期都在 Core）。语义 cues 只改情绪，不改关系：回合收尾回写的是回合开始时的快照，它一旦也写那三列就会覆盖掉回合期间到账的证据。`affinity` 驱动语气档与群聊未点名放行，`tension` 驱动语气档与静默门控。PostgreSQL 读取时应用确定性时间衰减（`relation_half_lives` 是唯一来源），每个写者的 UPDATE 都把别列的漂移一起落库；legacy profile 只填充缺失行且不再给新用户负好感。错误 Person 的已加载状态不会传播；读取失败（而非"没有行"）时本轮不回写。跨天、跨重启和跨平台人工验收仍待完成。 |
| 10 Memory v2 | 基础完成 | 新表、双读/双写、按批次 backfill、数量/哈希校验、审计记录、rollback 和独立 migration CLI 已完成；仍需生产数据抽样、生产回滚演练和真实第二宿主导入的人工验收。 |
| 11 Goal Event Integration | 已完成 | Reminder、`agent_tasks`、tools 已投射为 Core `WorldEvent`/Goal 事件，runtime 会加载有界 Goal context；后台投影仍是 best-effort，旧状态保持权威。 |
| 12 CLI Host | 当前范围完成 | `yunxi-cli` 已用 FakeModel/FakeEnvironment 跑通 Core 回路；`YUNXI_CLI_STATE` 提供单个有界 JSON snapshot 和稳定 Core ID，并接入 Memory/Affect/Relation/OpenLoop ports；FakeModel 会读取恢复后的 context、提交有界 Affect/Relation 更新，`/todo`、`/done` 经管理 Action 操作 OpenLoop。`YUNXI_CLI_JOURNAL` 可独立启用同步 JSONL turn 审计。它只证明离线边界，不算真实第二宿主或生产携带性验收。 |
| 13 App 预留 | 未来 / 非目标 | 当前通用 Event/Action 边界可供新 host 接入；Desktop/Mobile/Web/App 产品、协议层和 App 专属事件/Action 均未实现，也不属于当前阶段完成条件。 |

Mind v2 的默认影响模式现为 `active`：有界 SelfModel、Belief、Preference、Interest、
OpenQuestion 与 Agenda 会进入 Core 决策上下文；`shadow` 仅保留为显式诊断模式。

仍未完成的当前迁移工作：

- 历史 Memory migration 的生产数据抽样与生产 rollback 演练；
- 使用非 Kovi/QQ 的真实第二宿主完成 snapshot 导入、稳定身份和数据携带性验收；
- Affect/Relation、主动行为和 OpenLoop 调度的跨天、跨重启长期行为人工验收。

QQ 到未来 App 的同一 Person/Memory/Relation/OpenLoop 连续性只能在真实 App Host 存在后
人工验收，当前没有完成。Desktop/Mobile/Web/App 产品和高级多模态/具身能力属于未来 /
非目标，不计作当前迁移缺陷。

现有 Kovi 命令、管理员控制面、引用回复、音视频/文件、视觉命令与视觉 Provider 适配、
表情协议、coalescing/queue 和主动投递可以继续作为 Host/Adapter 能力。普通群聊文本与图片
已由 Core 观察并选择性接话，Host 侧只负责安全取图和平台适配。把剩余兼容层进一步变薄是
可选后续，不是当前 DoD 未完成项。

## 137.2 当前 Core / Adapter 边界

前文大部分边界描述是目标规范；仓库当前已由 Core 负责支持事件的可见回复，Host/Adapter 仅保留未支持能力：

| 层 | 当前职责 | 当前限制 |
| --- | --- | --- |
| `crates/yunxi-core` | 平台无关 ID、Event、Runtime、Planner、Affect/Relation/OpenLoop/Goal、Intent/Action、Ports 和确定性领域规则；不依赖 Kovi、OneBot、QQ 或 SQL 实现。 | 不负责 provider 配置、SQL、QQ 路由、权限和真实发送。 |
| `plugins/model/src/yunxi` | Kovi Host bridge/adapter：QQ identity/conversation mapping、PostgreSQL stores、到期 scheduler、旧 ModelGateway 适配、Action 仲裁与 QQ delivery。 | 这是宿主集成，不是第二套 Core；出现 QQ/SQL 属于预期边界。 |
| `plugins/model` Host 兼容层 | 仍承载命令、管理员控制面、引用回复、音视频/文件、视觉命令与 Provider 适配、表情协议、提醒、Agent Task、主动调度、部分画像/冷却和 global `BotPersonality`/mood 兼容策略；普通群聊文本/图片由 Core 观察并选择性接话，Host 仅提供安全取图和 Provider 适配。 | 这些成熟 Host/Adapter 能力可按当前范围保留；其中可跨宿主复用的领域规则可在长期迁移，进一步变薄不是当前 DoD 缺口。 |
| Desktop/Mobile/Web/App | 尚无真实 Host。 | 产品、协议、同步、认证、通知和 UI 全部是未来工作。 |

`KoviModelBackend` 复用现有 ModelGateway 的 provider 与工具策略，并把结果翻译成声明式 Core
plan；这是 Host adapter，不是 Core 对旧模型模块的依赖。当前 Core 接管私聊安全纯文本/普通
图片以及群聊普通文本/普通图片；未点名群聊采用本地抽样后由 Core 决定回复或沉默。命令、
引用回复、音视频/文件和表情协议等专用入口继续由 Host/Adapter 处理。

## 137.3 OpenLoop 到期 owner 路由合同

生产调度必须遵守以下规则：

- `Person` owner 生成 person-scoped `ProspectiveMemoryDue`，模型生成目标为 `Person` 的
  `Speak`（主动接触：`is_turn_output = false`，必须带 `motive`）；
- `Conversation` owner 生成 conversation-scoped `ProspectiveMemoryDue`，模型生成同一
  `ConversationId` 的 `Speak`（`reply_to = None`；它仍是本会话的产出，所以
  `is_turn_output = true`）；
- Conversation 的 QQ 路由优先使用持久化唯一映射。只有持久层暂时不可用时，才允许
  回退到有界进程内缓存；权威查询无映射或映射歧义时不得使用旧缓存；
- `Global` owner 在当前 host 没有安全投递路由，因此不向 runtime 提交到期事件。
  scheduler 必须调用 `defer(id, None, now)`，将记录恢复为 `Open`、清除 `due_at` 和
  `triggered_at`，避免重复 claim 和反复占用 lease；
- 已越过不可逆边界但平台是否接收无法确认时，adapter 返回
  `ExpressionOutcome::DeliveryIndeterminate`；runtime 只生成
  `ActionFailed(delivery_indeterminate:*)`，不生成 `ActionSucceeded`/`MessageSent`。
  `Act` 侧有**另一件事**无法确认——副作用可能已经跑了：它编码成
  `ActOutcome::Indeterminate`，runtime 生成 `ActionFailed(tool_indeterminate:*)`，与"话没送到"
  分开，因为模型该据此判断要不要换个办法；
- `ExpressionOutcome::DeliveryIndeterminate`、`ActOutcome::ToolFailed`、
  `ActOutcome::Indeterminate`、non-retryable `ActionPortError`、
  `TargetUnavailable` 和 `DeliveryResolutionFailed` 都是 terminal
  non-success；本次到期 OpenLoop 必须调用 `defer(id, None, now)`，既不宣称 resolve，也不再
  进入 lease recovery 循环；retryable `ActionPortError` 仍走有界重试；
- runtime 关闭或事件未被接收属于临时失败，保留有界延迟重试，不得与“不支持 owner”
  混为一类。

以上是当前代码合同和自动测试覆盖的行为，不代表真实 QQ 投递、进程重启、lease recovery
和多日运行已经完成人工验收。

## 137.4 必须保留的人工验收

以下项目不能由单元测试、Fake Host 或本地空数据表替代，目前不得标为“已验收”：

| 项目 | 人工验收门槛 |
| --- | --- |
| 生产 Memory migration | 先备份，在生产数据上 dry-run/抽样核对数量、内容与 hash；选择受控批次执行 rollback，确认只删除该批次新写记录且 legacy 数据不变。 |
| 真实第二宿主 | 用非 Kovi、非 QQ 的真实 Host 导出/导入同一 versioned Person snapshot，核对稳定 `PersonId`、Memory、Affect、Relation、OpenLoop 和 Goal；`yunxi-cli` Fake Host 不计。 |
| 长期行为 | 跨天和跨进程重启观察时间衰减、主动冷却、到期投递、失败重试、Global 停止重占 lease，以及无重复/错投。 |
| QQ 到未来 App 连续性 | App Host 存在后，以同一用户完成 identity link，核对 QQ 历史数据在 App 中归属同一 Person，并验证后续双向更新；当前只能保留场景，不能宣称通过。 |

## 137.5 当前并发与删除不变量

- Prepared 正文只可在 exact frozen `ReplyTicket` 和 pending-inbound reservation 同时匹配时，
  以最多 4096 字符的非可信 JSON Data 进入同一次语义调用；不得增加第二次分类调用或读取
  更新后的 envelope。
- 回复仍在生成时，新的入站先保留当前 active ticket 并等待既有语义结果：`None`、`Unrelated`
  和 `Unknown` 保留旧回复，`ExtendsPendingTopic` 合并生成，`InvalidatesPendingContent` 才替换；
  语义等待期间阻止 proactive 抢占，但不阻塞当前 Core FIFO 轮次提交，超时则 fail-closed 推进代数。
- 需要直接回复时，`Unrelated` 对 proactive Prepared 使用 `Defer`，对 reactive Prepared 使用
  `Rewrite`；无需回复的观察才允许 `Keep`。
- runtime 关闭或容量拒绝 collision 投影时，当前项和未提交尾部按原序恢复；若 erasure 已清
  scope 则不得重建。Core `RejectedState` 必须释放 exact `MessageId` admission。
- Group 删除由 Core FIFO/WorkingState、Host cache + legacy handler gate、PostgreSQL owner-lock
  transaction 三层共同阻断。`scope_epoch` 确保旧发送完成不能恢复被删除状态；barrier cleanup
  失败时继续 blocked。
- ConversationCoordinator 或 route cache 均不是持久投递证据。Core 的表达动作（`Speak`；
  投递账本里的 `action_kind` 仍是 `send_message` / `reach_out`）必须先完成内存 precommit，
  再写 delivery ledger 的 `Committed`，最后才调用 OneBot；
  `Unknown` 和既有 `Committed` 都是跨重启 replay barrier。
- 普通事件 action 使用 `event:{EventId}:intent:{index}`，到期 action 使用稳定 open-loop key。
  `Act` 还必须以 exact key + scope/name/input 指纹一次性领取原 `ReplyTicket`；副作用 builtin
  与 MCP 在 dispatch 前重验 canonical actor route、membership/route、管理员、群授权、暂停
  状态、工具 context 和 ticket，guard 不得跨外部 I/O。

---

# 138. 最终实施哲学

不要把芸汐实现成：

```text
收到消息
↓
调用大模型
↓
回复
↓
结束
```

而要逐步实现：

```text
芸汐持续存在
        │
        ├── 世界不断产生事件
        ├── 她只能注意其中少数
        ├── 她记得重要的事情
        ├── 她会忘记不重要的事情
        ├── 她有当前情绪
        ├── 她与不同人的关系不同
        ├── 她有没做完的事情
        ├── 她会在未来重新想起一些事情
        ├── 她可以选择沉默
        ├── 她可以主动说话
        ├── 她可以使用工具
        └── 她会看到自己行为造成的新结果
```

最终闭环：

```text
WORLD
  ↓
EVENT
  ↓
ATTENTION
  ↓
WORKING STATE
  ↓
MEMORY / AFFECT / RELATION / GOALS / OPEN LOOPS
  ↓
DECISION
  ↓
INTENT
  ↓
ACTION
  ↓
PLATFORM ADAPTER
  ↓
WORLD
```

---

# 139. 一句话架构铁律

> **Yunxi Core 决定芸汐想做什么；Platform Adapter 决定这个环境里具体怎么做。**

如果一个新的认知领域类型必须知道“QQ 号”“QQ群号”“Kovi RuntimeBot”才能工作，那么这个抽象大概率放错了层。

---

# 140. 接入一个新宿主：清单

**前提**：Core 的寿命长过任何一个宿主。QQ 是第一个宿主，不是 Core 的定义——换成微信 /
Telegram / Discord 时，**Core 一行都不该改**。这一章是这条要求的操作版：接一个新宿主时照着做，
做不下去的地方就是设计缺口（见 §140.7）。

| | 提供什么 |
| --- | --- |
| **Core** | 认知回路（知觉 → 注意力 → 工作状态 → 决策 → 意图 → 动作）、领域规则、端口定义、`CoreHost` 组合根。**不认识任何平台词** |
| **宿主** | 平台收发、模型后端、存储实现、动作执行；自己专有的概念以**声明**进入 Core |

## 140.1 三件套（编译期强制）

| 接缝 | 位置 | 要实现什么 |
| --- | --- | --- |
| `ChannelAdapter` | `crates/yunxi-core/src/channel.rs` | `platform_id()`：小写、稳定的平台名（`telegram`）。`PlatformId`（类型在 `crates/yunxi-core/src/identity.rs`）的格式是刻意收窄的 `[a-z][a-z0-9_-]*`——它是存储层用来比较的键，不是显示名，所以大写会被拒绝。`capabilities()`：声明这个宿主**真能执行**的动作（`{Speak, Act}` 的子集）以及它在这个平台上提供的工具 |
| `ActionPort` | `crates/yunxi-core/src/arbiter.rs` | **就两个方法**：`execute_expression(&SpeakAction)` 把话（或通话）送出去，**不可确认时必须返回 `ExpressionOutcome::DeliveryIndeterminate`，不许伪造成功**；`execute_act(&ActAction)` 执行宿主声明的能力。**Core 不会逐条通知"这条动作没跑到"**——宿主要为任何自己投机领走的预留（一次性票据、已占路由、已预留会话槽位）**自带租期与自愈**（台账 §17）：放弃路径有几十条，指望每一条都记得通知，等于把泄漏写进架构 |
| `DeliveryResolver` | `crates/yunxi-core/src/delivery.rs` | `resolve(person_id)`：把 Core 的 `PersonId` 解析成本平台上的投递目标。权威查询没有映射时返回 miss，**不要拿进程内缓存去猜** |

表达与作为是**两个方法、两种返回形状**（台账 §6.4）：它们的失败语义不同，所以"把工具的结果
交给一条要说话的动作"在类型上写不出来，不需要运行时的形状校验。

## 140.2 注入的服务

`CoreServices`（`crates/yunxi-core/src/ports.rs`）：`memory` / `identity` /
`conversation_members` / `open_loops` / `relations` / `affect` / `goals` / `model`，
可选 `mind_snapshot_provider`。

- **存储可以直接复用**：`plugins/model/src/yunxi/*_store.rs` 是这些 Core 端口的 PostgreSQL
  实现，本身平台无关。新宿主只需要自己那份 **identity / conversation 的外部 id 映射**
  （`PlatformId` + 平台自己的外部 id 字符串）。
- `ModelBackend`（`crates/yunxi-core/src/planner.rs`）：实现 `plan` 或 `complete` 之一，
  返回声明式计划；Core 不认任何厂商协议。

## 140.3 组装与回路

`CoreHost::new(config, services, adapter)`（`channel.rs`）跑的就是同一套回路：入站事件提交给
runtime，出站动作走 `adapter`。两份参考实现：QQ 宿主
`plugins/model/src/yunxi/delivery.rs`（`QqActionAdapter`）、假宿主
`apps/yunxi-cli/src/lib.rs`（`FakeEnvironment` + `CliHost`）。

## 140.3.1 别忘了把人物档案渲染出来

Core 会把**当前发言人**的常驻档案放在 `PlannerInput.person_profile`（`MemoryScope::Person` +
`MemoryKind::Profile`，见 `MemoryQuery::profile`）：那是"他自己提出的、必须一直遵守"的稳定
事实（怎么称呼他、别提什么），**每轮无条件在场**，不参与相似度检索——因为稳定事实与当前这句话
没有理由相似，放进检索就只在"它还新"的时候侥幸在场（台账 §18）。

新宿主必须把它渲染成独立一段（形状用 `yunxi_core::profile_lines`，措辞自己定；参考实现：
`core_model.rs` 的档案块），否则 Core 取到了、模型也看不到，等于没做。作用域按**发言人**取：
群聊里只带提问者自己的档案。

写入侧同样不要自己造约定：`kind=profile` 的长期要求交给 `yunxi_core::remember_standing_requirement`
——作用域（人）、类别、重要度（保护阈值）、同 `subject` 覆盖都在 Core。宿主只回答"**是谁说的**"
（把发言人放进 `ToolExecutionContext.speaker_person_id`）。按投递目标决定作用域会让"群里说的长期
要求"永远进不了档案（台账 §19.1）。

## 140.4 知觉：**不要动 Core**

平台上的每一种"事情发生了"（成员加入、被戳、构建失败、通话结束……）都走声明通道：

```rust
WorldEventKind::HostDeclared(HostDeclaredEvent::new(
    "telegram.group.member_joined",     // 宿主自己的键：小写、点分
    AttentionDisposition::ObserveOnly,  // 宿主声明它占多少注意力（Core 拥有四档的语义与后果）
    "有位新成员进了群",                   // 有界散文；Core 不解析，把它带进这一轮
)?)
```

Core 只做长度与字符校验，**不认识 `kind` 里的名字**。所以加一个新种类 = 一条声明，Core 零改动；
`qq.call.ended` 就是参照实现（它搬上来之后，Core 侧连变体带结局枚举都没有了，台账 §14.2）。

要"等某一种宿主事件"用 `PlanExpectation::ExpectHostEvent { kind, within_secs }`——只等
`EventType::HostDeclared` 太粗，它会把"构建失败"和"传感器触发"当成同一种。

## 140.5 表达与作为：也不该动 Core

新的**落点**或**媒介**如果只是"宿主怎么把它送出去"，那它属于：

- **作为**（`Act`）：宿主声明的能力。具体动作靠工具名区分——`call.start` 这类仍然是
  `ActionCapability::Act` + 工具名，不是新的能力变体（`EnvironmentCapabilities` 的注释写着
  这条）；
- **`SpeakMedium::HostDeclared(HostMedium)`**：新的**媒介**（电话 / 视频通话 / 弹窗…）。
  宿主声明名字与属性，Core 只拥有"属性意味着什么"（会响 ⇒ 目标必须是人；只能出声 ⇒
  不能带说得出来的内容以外的东西）。加一个新媒介只动宿主一个文件；
- **`MessageContent::with_form(HostForm)`**：新的**内容形态**（语音条 / 唱歌 / 表情包…）。
  同样是宿主声明名字与属性（`speech_compatible` 能不能搭在只能出声的媒介上、
  `stands_alone` 自己算不算一条完整回复、`history_label` 进历史与记忆时怎么标），
  载荷 `detail` 是 Core **只透传不解释**的不透明串。
  ⚠️ **2026-09-17 起**：这三个具体形态的名字（`qq.voice`/`qq.sing`/`qq.sticker`）
  **不在 Core 里**，只在 `plugins/model/src/yunxi/host_mediums.rs`。此前它们是
  `MessageContent` 上的三个 typed 字段（`voice`/`sing`/`sticker`），那是把单个宿主的
  媒介分类固化进了 Core 的对外领域类型——见 `docs/code-review-2026-09-17-core-purity.md`。

只有 **Core 必须自己拿它推理**的东西才配成为 Core 的枚举。`SpeakMedium` 之所以保留
`Message` 这一档，是因为 Core 确实要拿它做判断："本轮的产出"只能是发给某个会话的消息
（`TurnOutputMustBeAMessageToAConversation`）；`HostMedium` 那半边则由宿主声明属性，
Core 用 `rings_peer()`（怎么送）与 `speech_only()`（能带什么）判。`SpeakTarget` 同理
封闭成 `{Conversation, Person}`（§13.4 第 9 条），其余落点走作为。

**新增形态的自检**：加一个内容形态时，Core 的改动处数应当是 **0**（只动
`host_mediums.rs`）。如果你发现必须改 Core，那不是接入步骤，是设计缺口（§140.7 第 3 条）。

## 140.6 验收（不能跳）

按 §137.4：真实第二宿主（**非 Kovi / 非 QQ**）的 snapshot 导入导出、稳定 `PersonId`、
Memory / Affect / Relation / OpenLoop / Goal 一致性；以及跨天、跨进程重启的长期行为。
`yunxi-cli` 是 Fake Host，**不算**这项验收。

## 140.7 自检：有没有把宿主概念漏进 Core

1. `grep` 平台名（`telegram`…）应当只命中测试夹具，不命中 `crates/yunxi-core` 的生产代码。
   **注意这条只查"名字"，抓不到"按能力泄漏"**：`voice`/`sing`/`sticker` 这类字段里没有
   任何平台名，却同样是单宿主词汇。按能力查一遍：`grep -rniE
   "sticker|\bsing\b|\bvoice\b|^\s*(pub )?(fn|const) .*(qq|call|group|friend)" crates/yunxi-core/src`
   应当只命中测试夹具与注释。
2. 新增任何 Core 类型或枚举之前，先过 §1.1 的四个问题；
3. **"必须改 Core 才能接这个宿主"不是接入步骤，是设计缺口**——记进台账，并按 §1.2.1 的两半
   机制补上（分类点不留兜底 match + 逐变体配对测试），而不是在宿主里绕过去。
