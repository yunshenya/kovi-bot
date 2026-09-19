# Yunxi Mind v2：持续心智状态与自主认知扩展开发文档

**状态：** 设计快照 · 2026-09-15 · 已实施（mind/ 与 state/ 是契约）；正文是设计蓝图，模块位置以代码为准  

**文档版本：** 2.0  
**适用项目：** Yunxi Core / kovi-bot  
**主要语言：** Rust  
**前置依赖：** Yunxi Core v1 已全部实现并作为稳定运行基线  
**本次实现复核基线：** `yunshenya/kovi-bot` main @ `f304018362f01610b535fc3e977d5d9d1c283a56`；后续若 main 更新，仍以最新稳定代码为准  
**文档定位：** 以当前仓库已经实现完成的 Yunxi Core v1 为权威基线，在不重写、不迁移、不破坏既有 V1 公共契约的前提下，为芸汐增加持续心智状态、自我一致性、内部议程与低频反思能力。

---

# 1. 文档目标

Yunxi Core v1 的目标是让系统从：

```text
用户消息
→ LLM
→ 回复
```

演进为：

```text
WorldEvent
→ Attention
→ WorkingState
→ Memory / OpenLoop / Affect / Relation / Goal
→ Decision
→ Intent
→ Action
→ ActionResult
→ WorldEvent
```

这解决的是：

> **“她是否是持续运行的 Agent。”**

Yunxi Mind v2 进一步解决：

> **“这个持续运行的 Agent 是否具有长期自我一致的观点、偏好、关注点、好奇心、未解决问题与内部议程。”**

v2 的目标不是让模型假装具有人类意识，也不是让系统持续输出隐藏推理。

目标是建立一套可持久化、可更新、可约束、可审计的内部心智状态，使芸汐：

- 不必总是同意用户；
- 可以形成相对稳定的观点；
- 可以在新证据下改变观点；
- 可以有明确偏好；
- 可以对某些话题比另一些话题更感兴趣；
- 可以产生并保存好奇心；
- 可以保留“我还想知道什么”；
- 可以维持当前一段时间真正关心的事项；
- 可以从过去事件中形成更高层总结；
- 可以决定什么时候回应、什么时候沉默、什么时候延后；
- 可以在没有用户即时提问时，基于内部议程继续过去尚未解决的关注点。

---

# 2. 最高级原则


## 2.1 不推翻、也不“整理式重写” Yunxi Core v1

V2 必须建立在当前仓库已经实现的 V1 公共契约之上。

当前 `crates/yunxi-core` 已经实际拥有并导出的关键 V1 类型包括：

```text
WorldEvent
AttentionDisposition / AttentionResult
WorkingState / ConversationSnapshot
Memory / MemoryScope / MemoryKind
OpenLoop
Goal
Planner / PlannerInput / PlannerStateSnapshot
DecisionDisposition / DecisionPlan
CognitiveIntent
ProposedAction
ActionArbiter / ActionDescriptor / ActionResult
AffectState / RelationState
PersonId / ConversationId / MessageId
TraceContext
CoreServices
```

这些已经不是“文档里的建议”，而是当前 V1 的真实实现基线。

因此 V2 不得为了所谓“架构更干净”而：

- 重写 Event Bus；
- 改 V1 ID 类型；
- 重命名 `ActionResult`；
- 新造一套 `EventMeta` 取代现有 `TraceContext`；
- 重写 `Planner` / `ModelBackend`；
- 重写 `ActionArbiter`；
- 重写 `WorkingState`；
- 重写 `MemoryStore` / `OpenLoopStore` / `GoalStore`；
- 重写 Kovi / Host Adapter；
- 删除或迁移 V1 已稳定运行的数据结构。

V2 的策略是：

```text
Freeze V1 semantics
+
Add Mind domain
+
Add bounded MindSnapshot
+
Additive Planner integration
+
Shadow first
+
Gradual behavior activation
```

而不是：

```text
为了实现 V2
→ 先把 V1 重构一遍
```

## 2.2 当前代码优先于旧文档假设

如果本 V2 文档中的旧示例与当前 `main` 分支实际实现发生冲突：

```text
当前稳定 V1 代码
>
V1 旧设计稿示例
>
V2 早期伪代码
```

也就是说，V2 设计必须向已经验证可运行的 V1 契约对齐。

只有当 V2 本身确实需要一个新的能力时，才做：

```text
small additive change
```

并补兼容测试。

## 2.3 V2 的 canonical ownership

V2 **只拥有 Mind 新增概念**：

```text
SelfModel
ValueProfile
Belief
Preference
Interest
CuriosityItem
OpenQuestion
InnerAgenda
AgendaItem
Episode
MindSnapshot
ReflectionProposal
Consolidation
```

V2 **引用但不重新定义**：

```text
WorldEvent                 → V1
PlannerInput               → V1
PlannerStateSnapshot       → V1
DecisionDisposition        → V1
AffectState                → V1
RelationState              → V1
ActionDescriptor           → V1
ActionResult               → V1
TraceContext               → V1
MemoryScope                → V1
PersonId / ConversationId  → V1
Goal / OpenLoop            → V1
```

原则：

> **One existing V1 concept → one existing V1 owner. V2 不创建“差不多一样”的替代类型。**

## 2.4 V2 与未来 V3～V10 的边界

V2 只负责：

```text
她是谁
她相信什么
她喜欢什么
她对什么感兴趣
她想知道什么
她当前在意什么
她如何低频整理经历
```

V2 不提前实现：

```text
V3 Executive arbitration
V4 World Model prediction
V5 Model routing
V6 Runtime task supervisor
V7 perception loop
V8 affordance protocol
V9 autonomy governance
V10 training pipeline
```

可以预留接口，但不能把后续版本职责提前塞进 Mind。

## 2.5 对齐当前 V1 已有的语义证据、Stop 与恢复路径

当前 V1 已经进一步实现：

```text
InteractionCues
InteractionCuesObservedEvent
structured stop_requested
Core direct reply repair / fallback
Person / Conversation data-erasure barrier
```

V2 必须直接复用这些已有能力。

### 2.5.1 InteractionCues 是已有语义证据入口

当前 V1 已经可以由 Host 的同一次模型理解结果产生：

```text
sentiment valence
sentiment arousal
sentiment confidence
gratitude strength
```

并投影为：

```text
WorldEventKind::InteractionCuesObserved
```

V2 不增加第二套：

```text
sentiment analyzer
emotion classifier
gratitude classifier
```

来重复处理同一轮消息。

V2 可以使用已有 `InteractionCues` 影响：

```text
Interest activation
Curiosity activation
Agenda salience
Mind retrieval ranking
```

但不能仅凭 cue 直接生成长期：

```text
Belief
Preference
Fact
```

因为 cue 是当前交互证据，不是长期命题。

### 2.5.2 Mind inference 不得默认造成每条消息第二次大模型调用

第一版优先：

```text
existing reply/model pass
+
existing InteractionCues
+
deterministic event features
+
low-frequency Reflection
```

如果以后确实需要每轮产生：

```text
MindHint
BeliefCandidate
CuriosityCandidate
```

优先：

```text
扩展已有 bounded structured sidecar
```

或：

```text
使用低成本本地模型
```

禁止默认：

```text
正常回复大模型一次
+
再调用一次大模型做 Mind extraction
```

### 2.5.3 structured stop_requested 优先级高于 Mind

当前 V1 已存在结构化 Stop 识别和回复取消路径。

当：

```text
stop_requested = true
```

时：

```text
Mind
Belief
Curiosity
Agenda
Reflection
```

都不能把当前可见回复重新恢复。

保持：

```text
Stop
→ cancel / silent
```

V2 不增加第二套 Stop classifier。

### 2.5.4 Provider repair / fallback 允许忽略 Mind

当前 V1 已经存在直接回复 provider failure repair / fallback。

Repair 的第一目标：

```text
得到安全、可见、不过期的回复
```

不是：

```text
恢复完整人格和所有 Mind 上下文
```

因此遇到：

```text
MindSnapshot unavailable
MindSnapshot timeout
Mind snapshot stale
provider repair path active
```

允许：

```text
omit MindSnapshot
→ use V1 repair/fallback
```

V2 不能把 Mind 的故障扩大成原本 V1 不会发生的整轮回复失败。

### 2.5.5 V1 data-erasure barrier 必须覆盖 V2 Mind 数据

V1 当前已经支持 Person / Conversation data-erasure barrier。

V2 新增：

```text
Belief
Preference
Interest
Curiosity
OpenQuestion
Agenda
Episode
```

之后，这些持久状态必须进入同一删除语义。

正确顺序：

```text
begin V1 data-erasure barrier
↓
block new matching ingress
↓
erase V1 persistent user/conversation data
↓
erase matching Mind persistent data
↓
invalidate Mind snapshot / retrieval caches
↓
finish barrier
```

如果 Mind 删除失败：

```text
不要提前解除 barrier
```

必须 fail closed / retry / report internal failure。

否则可能出现：

```text
Memory 已删除
但 Belief / Episode 仍保存用户数据
```

这是 V2 的 blocking defect。

# 3. 核心设计目标

系统最终应从：

```text
当前输入
+
Memory
→ Reply
```

扩展为：

```text
Current Event
+
WorkingState
+
Memory
+
OpenLoops
+
Goals
+
Affect
+
Relation
+
SelfModel
+
Beliefs
+
Preferences
+
Interests
+
OpenQuestions
+
InnerAgenda
→ Decision
```

即：

> 当前用户输入只是决策依据之一，不是全部认知状态。

---

# 4. 新增模块建议


当前仓库 V1 已经将 `Planner`、`ModelBackend`、`AffectState`、`RelationState`、`CoreServices` 等稳定边界放在：

```text
crates/yunxi-core
```

因此 **V2 第一阶段不要求先拆 `yunxi-mind` 独立 crate，也不要求先创建 `yunxi-protocol`**。

推荐采用最低风险方案：

```text
crates/yunxi-core/src/
├── mind/
│   ├── mod.rs
│   ├── self_model.rs
│   ├── belief.rs
│   ├── preference.rs
│   ├── interest.rs
│   ├── curiosity.rs
│   ├── open_question.rs
│   ├── agenda.rs
│   ├── reflection.rs
│   ├── consolidation.rs
│   ├── episode.rs
│   ├── snapshot.rs
│   └── ports.rs
```

并在：

```text
crates/yunxi-core/src/lib.rs
```

只做：

```rust
pub mod mind;
```

以及必要的 `pub use`。

这样做的理由：

```text
V1 已经稳定
↓
V2 只做 additive module
↓
不制造 crate dependency cycle
↓
不要求先迁移 V1 类型
↓
可以逐 Phase 开启
```

未来当 V2/V3 边界真正稳定后，如果项目需要再拆：

```text
yunxi-mind
```

可以单独做架构迁移；**它不是 V2 的前置工作**。

所有 Mind 新模块必须继续保持平台无关。

禁止引入：

- QQ ID；
- Kovi 类型；
- OneBot 类型；
- NapCat 类型；
- `PgPool`；
- `RuntimeBot`；
- 具体模型 HTTP Client；
- Redis Connection；
- GUI / Tauri 类型。

基础设施只能通过 Port / Store Trait 接入。

# 5. SelfModel

## 5.1 目标

SelfModel 描述：

> 芸汐如何理解“自己是谁”。

不能只靠 system prompt 每次临时告诉模型：

“你叫芸汐。”

SelfModel 应成为长期、结构化、可版本化状态。

---

# 6. SelfModel 数据结构


建议：

```rust
pub struct SelfModel {
    pub identity: SelfIdentity,
    pub traits: Vec<SelfTrait>,
    pub values: ValueProfile,
    pub limitations: Vec<SelfLimitation>,
    pub long_term_goals: Vec<GoalId>,
    pub updated_at: DateTime<Utc>,
    pub version: u64,
}
```

与旧稿相比，**不再把实时 `CapabilitySummary` 持久化进 SelfModel**。

原因：

当前 V1 已经通过：

```text
PlannerInput.capabilities: Vec<ActionDescriptor>
```

传入当前环境实际允许的动作能力。

因此：

```text
SelfModel
= “我如何理解自己”

ActionDescriptor / Environment capability
= “这个 Host 此刻实际能让我做什么”
```

两者不能重复成为两个真相源。

SelfModel 可以记录稳定的“能力认知/限制描述”，但运行时是否真的支持某 Action，始终以 V1 当前 capability / arbiter 边界为准。

# 7. SelfIdentity

至少描述：

- 名称；
- 自我身份；
- 是否为 AI 驱动虚拟角色；
- 不假装是现实人类；
- 当前 Host 不等于自身身份；
- 当前平台只是环境。

例如概念：

```text
我叫芸汐。

我是一个 AI 驱动、具有持续状态的虚拟角色。

我当前可以通过某个 Host 与外部世界互动。

Host 可以改变，但我的核心身份、记忆和长期状态仍属于 Yunxi Core。
```

---

# 8. SelfModel 不应记录实现秘密

SelfModel 不得包含：

- system prompt 原文；
- secret；
- token；
- SSH key；
- database credentials；
- hidden security policy；
- API endpoint secret。

SelfModel 是：

> 角色自我认知。

不是：

> 运维配置数据库。

---

# 9. SelfTrait

人格特征应该：

- 相对稳定；
- 缓慢变化；
- 不因单条消息突变。

例如：

```rust
pub struct SelfTrait {
    pub name: TraitName,
    pub strength: f32,
    pub stability: f32,
}
```

可以包含：

- curiosity
- playfulness
- independence
- empathy
- directness
- patience

但不要一开始扩展几十维。

建议第一版：

5～8 个稳定 trait。

---

# 10. BeliefState

## 10.1 目标

Belief 表示：

> 芸汐当前认为某个命题有多可信。

避免：

用户 A：
“Rust 特别好。”

芸汐：
“对！”

用户 B：
“Rust 特别烂。”

芸汐：
“确实！”

这种无内部一致性的迎合行为。

---

# 11. Belief 数据结构

建议：

```rust
pub struct Belief {
    pub id: BeliefId,
    pub proposition: String,
    pub confidence: f32,
    pub stability: f32,
    pub source: BeliefSource,
    pub evidence_refs: Vec<EvidenceRef>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
```

范围：

```text
confidence: 0.0..1.0
stability: 0.0..1.0
```

---

# 12. BeliefSource

至少：

```rust
pub enum BeliefSource {
    Seed,
    Experience,
    Conversation,
    ToolResult,
    Reflection,
    Inference,
}
```

必须能区分：

- 预设；
- 经历；
- 用户告诉她；
- 工具返回；
- Reflection 总结；
- 模型推断。

---

# 13. Belief 不等于事实数据库

Belief 可以错误。

例如：

```text
“某个人可能不喜欢下雨”
confidence = 0.58
```

这只是：

> 当前认知判断。

不是：

> 客观事实。

需要保留不确定性。

---

# 14. Belief 更新

收到新证据时：

```text
existing belief
+
new evidence
→ update confidence
```

不能：

```text
新消息来了
→ 直接覆盖旧 belief
```

需要考虑：

- evidence reliability；
- recency；
- contradiction；
- source confidence；
- current stability。

---

# 15. Belief 冲突

例如已有：

```text
“用户平时不玩游戏”
confidence 0.70
```

后来用户说：

```text
“昨晚 PUBG 玩到凌晨三点”
```

不要自动：

```text
删除原 belief
```

可以：

```text
confidence ↓
```

并产生：

```text
OpenQuestion:
“他说的不玩游戏是否只是很少玩？”
```

---

# 16. Belief Change

系统必须允许：

```text
Agree
Disagree
PartiallyAgree
Uncertain
Challenge
ChangeMind
```

ChangeMind 是正常行为。

例如：

```text
原 belief confidence 0.75
```

出现强反证：

```text
→ 0.32
```

再出现充分证据：

```text
→ replace / reverse
```

自然语言层可以表达：

> “嗯，这个你说服我了。”

---

# 17. Belief 限制

禁止：

- 每句话都生成 belief；
- 所有聊天内容都持久化成观点；
- 对敏感个人属性做无依据推断；
- 把模型猜测当事实；
- 根据一次情绪发言建立高稳定 belief。

必须有：

salience threshold
confidence threshold
dedupe
merge

---

# 17.1 实现现状与 2026-09-12 的语义修正

## 现状：结构齐了，管道没通电

线上生产库里 `yunxi_beliefs` **长期 0 行**（同期 `yunxi_agenda_items` 63、
`yunxi_episodes` 383），原因不是 belief 层坏了，而是**它从来没被接上电**：

- 唯一的写入路径是模型的 `[[INTERACTION_CUES]]{"mind_candidates":{"belief":...}}`
  协议块 → `parse_mind_candidates` → `can_upsert_belief` → consolidation。
- 而**线上提示词里 `mind_candidates` 与 `INTERACTION_CUES` 各出现 0 次**，
  仓库里也只有解析/剥离/测试，没有任何一处教模型这个协议。
- agenda 与 episodes 另有确定性写入者（`ensure_agenda`、reflection 的 episode 合成），
  所以只有它们在工作。

**教训**：结构设计得再严格（version、expected_version、stability、valid_until），
只要挂在"模型顺手吐一个字段"上，它就是彩票而不是管道。Hindsight 的 consolidation
是 retain 之后**必然发生**的过程——这才是值得参考的地方，不是它的 schema。

## 修正一：被挑战 ≠ 被说服

原实现让 `Contradict` 与 `Retract` 都按满幅下调置信度（生产路径 clamp 到 -0.2），
`confidence` 从 0.5 起步时**被反对三次就归零**——那正是第 10.1 节要避免的迎合
（"A 说好她说对，B 说烂她说确实"），只是从"当场附和"变成了"被磨平"。

现在（`consolidation.rs::stance_deltas`）：

| 提案 | 含义 | 置信度 | 稳定性 |
|---|---|---|---|
| `Reinforce` | 又被印证一次 | ↑ 满幅 | 按提案 |
| `Contradict` | **有人不同意**（被挑战） | ↓ 仅 25% | **↑（被反对过还坚持才更像她的）** |
| `Retract` | **她自己改主意了 / 被论据说服** | ↓ 满幅 | 按提案（通常为负） |
| `Upsert` | 新立场或显式更新 | 按提案 | 按提案 |

改主意本身是人格的一部分，不该被当成需要纠正的错误；而被反对不等于被说服——
把两者混在一个符号里，得到的就是一个随"谁最近跟她聊得多"漂移的立场。

## 修正二：安全过滤不再静默，也不再拦数字

`global_state_text_rejection`（原 `safe_global_state_text`）：

- **不再拦阿拉伯数字**：立场里出现数字很正常（"我觉得 30 岁之前该多试错"），
  原来一刀切掉数字让这类看法永远进不来。个人身份类数字仍由标记词拦（手机号/身份证）。
- **继续拦"关于具体人的判断"**（你/他/她/用户/qq）与隐私标记（政治/宗教/性取向/
  疾病/密码/token 等）：全局状态是"她怎么看世界"，不是"用户是谁"。
- **拒绝必须留日志**（`立场候选被安全过滤丢弃（含「你」）：…`）。原来这条管道
  整条静默，线上 0 行却无从判断"是没人提，还是提了被丢"。

## 修正三：`#立场` 诊断命令

管理员私聊 `#立场`（别名 `#信念`）列出她当前持有的看法：命题、置信、稳固、
被挑战次数、证据条数、更新时间。存在的理由：一是验收——没有它就只能查数据库表；
二是这件事本身值得她能"说"出来。

## 修正四：形成变成"必然发生"的（2026-09-12）

`MindRuntime::form_stances`：**每次深度反思**（`ReflectionDepth::Deep` 且有经历）
多问模型一次——输入是"你最近的经历 + 你目前的看法"，输出是她自己的判断。

- **内部过程**：发生在反思里，不摆到对话中，也不靠用户灌输。提示词明确禁止把
  别人说的话抄成她的看法，禁止写关于具体人的判断（"那是记忆，不是看法"）。
- **必然发生**：不再依赖模型在聊天回复里顺手带一个可选字段。反思现在真的会调模型
  （`extra_model_calls` 从写死的 0 变成真实数字）。
- **四种动作**：`form`（新看法）/`reinforce`（又被印证）/`challenge`（**有人不同意**）/
  `change`（**她自己改主意了**）。后两者的区分就是修正一的语义在提示词里的对应。
- **一律 Global 作用域**：立场是"她怎么看世界"，与正在反思的 scope 无关。
- **证据是她的经历**：每条提案挂最近 3 段经历作为 `evidence_refs`，极性与动作一致
  （challenge/change 为 `Contradicts`）。`#立场` 里的"证据 N 条"就是它。
- **校验闸而不是搬运工**：`target` 必须按 `normalized_key` 对上一条真实存在的看法
  ——打在不存在的键上会让整份提案报 `NotFound`，连同一批的 episodes 一起陪葬；
  命题照旧要过安全过滤。解析容错：坏条目单条丢弃。
- **闸：时间 × 经历条数**：除了 6 小时冷却，还要求这次反思至少攒下
  `MIN_STANCE_EVENTS`（3）条经历。第一次真机触发是 `events=1`，模型很正确地回了
  `[]`——但那次模型调用和 6 小时冷却期都白花了。
- **"模型说什么都不留"也留痕**：`立场形成：模型没有提出看法（回复 N 字：…）`。
  否则日志上分不清它是主动放弃，还是输出了一堆解析不了的垃圾——那正是这条管道的
  老毛病（整条静默）。
- **闸是时间不是深度**：原来的闸是 `ReflectionDepth::Deep`，而线上实测 **6 小时
  63 次反思全是 Light，深度反思一次都没触发过**（`Deep` 要求事件 salience ≥ 0.85
  或四种特定 trigger，而生产只有一个 `Idle` 触发点）。按深度设闸等于再修一条
  永不触发的管道。现在按 `STANCE_FORMATION_COOLDOWN_MS`（6 小时）判定，冷却期
  **跨作用域共享**——立场是 Global 的，三个会话同时反思也只该形成一次。
  （深度反思本身没触发是另一个独立问题，见下面"还没做的"。）
- **不拖住别人**：模型调用有 25 秒上限且 fail-soft；调用前**放开 barrier 读锁**
  （数据擦除要拿写锁，攥着锁等模型等于把擦除拖住 25 秒；Global 作用域本就不在
  barrier 的拦截范围内）。

## 修正五：不需要"最大值"，需要 consolidation（2026-09-12）

用户指出：**记忆不是靠设置最大值来管理的，要模仿 Hindsight**。查下来这条批评
命中了两个地方：

### 立场层：上限是墙，不是机制

- 原来 `max_learned_beliefs_per_scope = 64` 是**硬闸且静默**：满了就拒绝新立场，
  连一行日志都没有。
- 更糟的是 **belief 永不退休**：`belief_record` 永远写 `status = "active"`，
  而 `valid_until` 只在创建时写入、更新时被直接忽略。所以数量只增不减，
  64 条满了以后整层永久堵死。
- Hindsight 的做法是**合并**：相似度预筛 + 一次读全文的聚焦检查，决定合并还是
  分开，靠 consolidation 控制数量，而不是靠一堵墙。

已改：

1. `Belief::retired_at`（核）+ `prepare_belief` 在更新时honor `valid_until`——
   立场可以被合并掉或被她改主意后**真正退场**（记录保留，不再出现在 active 查询里）。
2. 形成时的去重：`STANCE_DUPLICATE_PREFILTER`（词面预筛，放宽到 0.4）+
   `stance_duplicate_verdict`（一次聚焦模型调用，**读两边全文**再拍板）。
   判为同一看法 → 折成对已有那条的强化，不新占一格。
3. 预筛为什么要配聚焦检查：实测 **"我认为慢一点更好" 与 "我觉得慢一点更好"
   重合 0.57（真是同一条），而 "慢一点更好" 与 "快一点更好" 重合 0.71（意思相反）**。
   词面相似度根本分不开这两件事，阈值往哪边挪都是错——这正好印证 Hindsight 为什么
   只拿相似度做预筛、拿读全文的检查拍板。
4. 容量降级为**兜底**，而且不再静默：被挡下会打印原因与内容。

### 记忆层：1000 条上限 → 已改为"自然老去 + 失控保护"（2026-09-12 已改）

用户指出"数据库存储最大只存 1000 条"，要求照 Hindsight 改。已改：

- `memory.max_entries` 1000 → 50000，并明确为**失控保护**（正常永不触发，
  触发时打 WARN）。两张表的容量淘汰都退化为这个保护。
- 去留改由**保留期**决定：老层 `retention_days = 30`（重要性 ≥7 受保护），
  核层同样 30 天（`CORE_MEMORY_PROTECTED_IMPORTANCE = 70` 受保护）。
- 定时维护（`maintenance_interval_secs = 86400`）本来就独立跑清理，所以放宽上限
  不会导致永不清理——这一点在改之前专门确认过。

改之前的实测数据（也是这么定阈值不冒险的依据）：

| 表 | 行数 | 写入速率 | 说明 |
|---|---|---|---|
| `yunxi_memories`（心智层，canonical） | 130 | ~4/天 | 上限从未碰到 |
| `kovi_bot_memories`（老层） | 1000 | ~42/天 | 最老一条 24 天，**保留期一次都没触发过** |

老层重要性分布：≥7 的 237 条（受保护、永久保留——那是应该的），<7 的 763 条
（30 天后自然老去）。所以去掉数量墙之后，稳态约 30 天 × 42/天 ≈ 1300 条，
外加受保护的高重要性记忆按 ~10/天 累积（每年约 3.6k 行，对 Postgres 可忽略）。
**结论：不需要靠数量管理，也不会无界增长。**

### 记忆层：原本的 1000 条上限 + 按重要性淘汰（背景）

`memory.max_entries = 1000`，超了按 `(importance, timestamp)` 淘汰，日志里那句
`记忆清理完成，移除 1 条，当前保留 1000 条` 就是它，一直在跑。问题不在"有上限"，
而在**淘汰时无法区分"这条已经被消化过"和"这条还没被任何东西吸收"**——
`MemoryEntry` 根本没有 consolidated 标记，于是她是在**按一个数字遗忘**，
而不是按"已经提炼过了"遗忘。Hindsight 的 raw facts 之所以能一直被删，
是因为知识已经进了 observations（且 observation 反向引用来源记忆）。

要做的话是这样：给记忆加"已消化"标记（由 belief/preference/episode 的证据链回写），
淘汰时**优先淘汰已消化的**，未消化的留到被提炼为止（必要时先触发 consolidation
再淘汰）。这一改会改变她的记忆保留行为，属于产品决定，先记在这里。

## 还没做的

- **深度反思从未触发**（独立问题，本次绕开而非修复）：`Deep` 的条件是事件
  salience ≥ 0.85、≥2 次消息碰撞，或 `HighSalienceEvent / MemoryPressure /
  AgendaPressure / DayBoundary` 四种 trigger；而生产只有一个 `Idle` 触发点，
  实测 6 小时 63 次全是 Light。这不只影响立场——episode 摘要长度、兴趣衰减配额、
  自我模型整固都挂在 `Deep` 上，等于这些能力现在都跑在"浅档"。要不要让
  `DayBoundary` 之类的触发真正发生，是产品决定，不是这次能顺手改的。
- **近义合并**：两个措辞不同的同一立场会稀释人格；这一项与"给记忆加嵌入检索"是
  同一件事的两面。
- **立场不进证据链的擦除**：立场提案的证据只挂事件，数据擦除不会回溯删掉由被擦除
  数据形成的立场。Global 作用域也不受 barrier 拦截——这是有意（立场是她的），
  但需要一个"擦除后重审立场"的机制。

---

# 17.2 LLM 调用可观测（2026-09-12，借鉴 Hindsight 的 llm_trace / prompt_preview）

背景：这条开发会话里连续查出**四条"管道在，但静默地不干活"**的问题——belief 协议
没进提示词、深度反思从未触发、群聊缺一整类命令分支、立场闸门槛太高。每次排查都是
"读日志猜"，因为日志里只有 `Model gateway attempt: ... response_chars=2` 这种**匿名**
记录：知道有人调了模型，不知道**是谁、为了什么、发了什么**。

Hindsight 把可观测性做成一等公民（`llm_trace.py` 27KB、`prompt_preview.py` 25KB）。
芸汐现在补了三件事（`model/llm_trace.rs`）：

1. **用途标签**：`with_purpose("stance_formation", ...)`，用 task-local 传播，顶层入口
   设一次，链上所有模型调用自动归到这个名字下，不必层层透传参数。
   已接入：私聊回复、群聊回复、电话回复、立场形成、立场查重。
2. **有界轨迹**：最近 64 次调用的提示词、回复、耗时、尝试次数、工具调用、结束原因。
   `#llm-trace [条数]` 看列表，`#llm-trace 详情 <序号>` 看某一次的完整收发。
3. **死管道检测**：把"本该会调的管线"和"真的调用过的"对起来，直接列出**从未调用**
   的，并写明"查它的触发条件，而不是查它的实现"。
4. **日志带上用途**：`Model gateway attempt: purpose=stance_formation attempt=1/3 ...`，
   于是 `journalctl | grep purpose=stance_formation` 就能回答"它跑没跑"，不依赖命令。

两条如实记下的缺口：**看图**（`vision.rs` 有自己的 HTTP 客户端，不经统一收口，轨迹
抓不到）与**会话摘要**（摘要文本是外部传进 `update_conversation_summary` 的，生成点
未定位）。它们不登记在"本该会调"的清单里——列了却没接会误报。

---

# 17.3 中文时间表达解析（2026-09-12，借鉴 Hindsight 的 chinese_temporal_periods）

以前"明天/下周三/月底"这类表达**整个交给模型**：工具说明里写着"先用 time.now 获取
当前时区日期；不要猜测日期"，然后由模型自己做"今天是周五 + 下周三 = 9 月 16 日"的
推算。模型做日期算术不可靠（跨月、跨年、闰年、"这周三"算哪一周），而算错一天的代价是
**她在错的日子叫你**。Hindsight 为此专门写了 86KB 的 `chinese_temporal_periods.py`。

现在 `model/chinese_time.rs` + `time.resolve` 工具接手这件事：

- **能解析**：相对日（今天/明天/大后天/昨天）、周（周三/这周三/下周三/周末/下周末）、
  月边界（月底/下个月初/这个月月底）、明确日期（9月16号/明年1月3号）、时段
  （凌晨/早上/上午/中午/下午/傍晚/晚上/夜里）、钟点（三点半/9点一刻/15:20）、
  相对量（三个小时后/半小时后/两天后）。中文数字与阿拉伯数字都认。
- **两条原则**：**不猜**——解析不出来返回 `None`（"一会儿""有空的时候"一律不解析），
  让上层去问；**说清精度**——`precision` 分 minute/period/date，只说了"明天下午"
  时返回按惯例取的 15:00 并标 period，上层才敢说"我按下午三点记的"。
- **`in_past` 标记**："这周三"在周五问就是过去，如实标出来由上层决定追问。
- **中文的真歧义也处理了**："晚上12点"是**次日零点**（跨日），不是中午十二点。
- 提示词同步改了：不再让模型"用 time.now 自己算"，而是**必须调用 time.resolve**，
  并说明 resolved 为空时要反问、precision 为 period/date 时要确认。
- **创建提醒不再走 time.resolve 的两跳**（2026-09-13 补）：Core 一轮只执行一次工具调用，
  工具结果的 follow-up 轮又把工具清单收成只读，所以"先 resolve 再 reminder.create"实际
  走不通（线上 2026-09-12 的三点半提醒就是这样丢的）。（2026-09-16 更正：跟进轮已改为按
  **结果来源**分档，`reminder.create` 属于"只影响本人"的写，收窄档里仍然挂得出来，两跳现在
  走得通；一轮建成仍然更省，所以这条设计不变。见 `code-review-2026-09-15-favorability.md`
  §11.13。）现在提醒工具多了一个
  `natural_time` 入参：模型把**用户原话**填进去，宿主用同一个 `chinese_time` 解析器算日期，
  一轮就能建成；`time.resolve` 仍服务其他需要具体时刻的场合。

测试用固定时刻（2026-09-11 周五 14:30，Asia/Shanghai）——周五这个位置很关键：
往前有已过去的周三，往后有周末与下周一，能把"这周/下周"的边界都压住。

---

# 17.4 seam 黑盒测试与模型替身（2026-09-12，借鉴 Hindsight 的 MockLLM + system-tests）

Hindsight 的 CLAUDE.md 里写着：**用户可见的能力必须配一条黑盒故事**，真跑一遍管道，
因为"~500 个测试文件结构上覆盖不到的就是接缝——consolidation 把它脚下的证据擦掉、
或者一次 transfer 丢掉了 evidence"。他们还强调大部分测试靠 **MockLLM** 才做得到确定性。

芸汐补上了对应的两件：

1. **模型替身**（`model/llm_mock.rs`）：`with_mock_model(label, responder, body)`，
   进程级安装、成对装卸、用全局锁串行化（测试并行跑）。挂在
   `round_trip_model_request` —— 也就是**最后一次 HTTP 之前**，所以 seam 测试仍然
   覆盖提示词组装；「替身在场时不需要 API 密钥」是配套改动，否则测试进程得塞真密钥。
   替身自身也有测试（`mock_model_replaces_the_network_call`）——它要是没生效，
   所有 seam 测试都会偷偷去打真网络，那比没有测试更糟。
2. **接缝测试**（`stance_formation_seam_stores_a_stance_end_to_end` 等）：
   真跑"反思 → 模型 → consolidation → 落库 → 查得到"，不再只测纯函数。

## 它立刻抓到一个真 bug

`stance_dedup_seam_folds_a_restatement_instead_of_duplicating` 第一次跑就炸：

```
立场形成不该失败: proposal is invalid: belief update requires an existing belief id
```

`Reinforce`/`Contradict`/`Retract` 三种操作**必须**带 `belief_id`
（`BeliefUpdateProposal::validate` 的第一条），而 `stance_update()` 一律填 `None`。
也就是说：**去重、被挑战、改主意这三条路全是坏的**——一旦真的触发，整份提案会被
校验拒掉（连同一批的 episodes 一起陪葬）。之前的单测只覆盖了纯映射，从没走到校验
那一步，所以全部是绿的。

修完并加 `updates_targeting_an_existing_stance_carry_its_id_and_version` 钉死。

**这正是"接缝测试"存在的理由**：单元测试证明每段都对，接缝测试证明它们连起来也对。

---

# 17.5 本机嵌入服务（2026-09-12，第 5 项的第一层）

检索加语义那一路的前提是**先有个能出向量的东西**。可行性先查清了：

- 线上 Postgres 16.14 **没有 pgvector**（只有未安装的 `pg_trgm`）——但芸汐只有
  ~1300 条记忆，暴力余弦足够，不必上 pgvector；
- 模型 provider 是 **DeepSeek**，它**没有 embeddings 接口**，所以必须自建；
- 服务器上直接下模型**只有 ~3KB/s**（实测 57KB 花了 20 秒），95MB 要下九小时；
  本机下好再 `scp`（2.4MB/s）才是可行路径。**这条值得单独记下来**，否则下次
  又会去服务器上试。

服务在 `tools/embed-service/`，照 `yunxi-speech` 的成熟套路做：

- **独立进程 + 预编译 wheel**（onnxruntime / tokenizers，无 torch、不编译 C++），
  机器人的 CI 构建完全不受影响——语音服务把这条理由写在注释里了，这里沿用；
- **标准库 HTTP**（`ThreadingHTTPServer`），两个端点，不引 FastAPI；
- 模型 BGE-small-zh-v1.5（512 维，quantized 24MB），`Xenova/bge-small-zh-v1.5`
  的 ONNX 导出；
- **查询侧指令前缀在服务里定死**：bge 是非对称检索模型，查询与文档编码方式不同，
  搞反了明显掉点，调用方不必知道这件事；
- 输出做 **L2 归一化**，余弦退化成点积。

已部署为 `yunxi-embed.service`（开机自启，只监听 127.0.0.1:6112）。

**语义质量实测**（这是它值不值得做的判据）：

| 查询 → 文档 | 余弦 |
|---|---|
| 提醒我明天开会 → 明天下午三点有个会 | +0.628 |
| 她养了一只猫叫豆豆 → 豆豆今天又把杯子打翻了 | +0.494 |
| 我喜欢安静的地方 → 他讨厌吵闹的环境 | +0.399 |
| 我喜欢安静的地方 → 明天下午三点开会 | +0.271 |
| 她养了一只猫叫豆豆 → 股票今天大跌 | +0.121 |

第二行是关键：两句话**只共用一个"豆豆"**，词面几乎不重叠，语义给 0.494——
这正是词面检索结构上做不到的。第一行与最后一行的对比说明排序也是对的。

**还没做**：机器人侧接上它（嵌入客户端、向量存储、与词面那一路做 RRF 融合 +
interleave、回填既有记忆）。那是下一轮的事——但这一轮先把"管道有没有水"验实了，
免得又造一条没通电的管线。

---

# 17.6 语义检索接线与 interleave 融合（2026-09-12，第 5 项第二层 + 第 1 项）

## 融合：两种策略，默认 interleave（`memory/fusion.rs`）

RRF 按各路倒数名次之和打分，会把"只在语义这一路排第一、别路都缺席"的结果平均下去。
Hindsight 在 `interleave_fusion` 的 docstring 里记下了他们踩的同款坑：该被合并的
"孪生"观测在语义那一路排第一，却与来源事实没有图谱链接、词面重叠也少，RRF 把它压到
召回预算之下，模型根本看不到它，**于是造了个重复的**。

测试里复现了这条失效模式（`interleave_keeps_an_arm_leader_that_rrf_would_bury`）：
同样的输入，RRF 把单路头部挤出去，interleave 保得住。默认用 interleave——在我们这个
场景里"某一路强烈认为相关"比"多路温和同意"更值得保住，因为被挤掉的代价是**静默的**。

## 接线与三处 fail-soft

`query_memories_for_model` 现在是两路融合（语义 arm + 词面 arm，按融合顺序重排）。
三处退化都回到纯词面，也就是"嵌入服务挂了，她的检索退化到今天的水平，而不是整个失灵"：
服务没起来、超时/报错、这条记忆还没回填向量。

- 向量存 `kovi_bot_memory_embeddings`（与记忆明细分表，换模型可整表重算；外键级联清理）。
- 不用 pgvector：线上 PG 没装，而千级数据暴力余弦足够；真到十万级再谈索引，
  那时也该先看召回质量值不值得。
- 回填跑**独立的 5 分钟循环**（不是每天一次的主维护）：主维护按批 128/天算，
  1000 条要八天，那样语义会长期只认得新记忆——"想起什么取决于她什么时候记下的"。

## 部署时真机抓到的三个问题

1. **回填竞态**：第一次回填就报外键违反。手动插入同一条 id 却成功——所以不是外键
   本身，而是 SELECT 与 INSERT 之间那条记忆被并发压缩（去重）删掉了。改成
   `INSERT ... SELECT ... WHERE EXISTS`：跳过这条，而不是让整批失败。
2. **节奏**：见上，八天 vs 四十分钟。
3. **语义那一路必须能说"没有相关的"**：在真实记忆上跑数据验证发现 BGE 的分数是
   压缩的——完全无关约 0.36、"确实相关"约 0.52——而语义检索**总会返回 top-K**。
   不加阈值，融合会把无关记忆插到词面命中之前，**语义那一路反而让检索变差**。
   加 `embedding_min_similarity`（默认 0.45），低于就退回词面。
   （同时看到：她的记忆语料大多是短群聊噪音，"很多查询本来就没有相关记忆可找"——
   这是语料问题，不是模型问题。）

## 顺带修掉一个前提性 bug

`tool_context_for` 把记忆检索的 `context` 写成 `"yunxi_core"`，而这个值会一路传进
检索 SQL 的 `ELSE context = $2` 分支——库里**没有任何一条记忆的 context 是它**，
于是 `memory.search` 在私聊里**永远返回空**。改成按会话类型给 `private` / `group`，
走 `scope_type = $2` 分支。语义那一路接在同一个函数上，这个 bug 不修，接得再好也照不到。

---

# 17.7 交叉编码重排（2026-09-12，第 5 项第三层）

## 我原本判断"不值得做"，被一条数据推翻了一半

我原先的理由是：候选只有 ~8 条、已有阈值挡掉无关项、融合已用 interleave 保住头部，
而 cross-encoder 要 300MB 模型 + 每次几十毫秒。**装完实测，前半段站不住**：

| 文档 | 嵌入余弦 | 重排分 |
|---|---|---|
| 他讨厌吵闹的环境 | 0.399（**排第 2**） | **0.2758（排第 1）** |
| 她喜欢看书 | **0.447（排第 1）** | 0.0406 |
| 明天下午三点开会 | 0.271 | 0.00025 |
| 股票今天大跌 | — | 0.000038 |

两件事：

1. **嵌入模型被共用的"喜欢"骗了**——把"她喜欢看书"排到了真正相关的"他讨厌吵闹的
   环境"前面。重排纠正了它。这不是调优，是**排序错误**。
2. **重排的分数分得开得多**：0.276 / 0.041 / 0.0002，而余弦挤在 0.36–0.52。
   分离度本身就是信息——阈值、截断、以及"到底有没有相关的"都因此可靠得多。

后半段仍然成立：成本是真的（279MB 模型 + 85ms/次），所以它**可关**
（`embedding_rerank_enabled`）、**可调**（`embedding_rerank_top_n`，默认 12）、
**失败即退回融合顺序**（重排是加分项，不是必需项）。

## 实现

- 服务端：`/v1/rerank`（bge-reranker-base，quantized 279MB + 17MB 分词器，
  同一个进程、同一套 onnxruntime）。重排器是**可选**的：启动时不给
  `--reranker-model` 就返回 503，嵌入服务本身照常工作。
- 客户端：`EmbeddingClient::rerank` 返回按分数降序的原始下标；**条数对不上就整批不信**
  （宁可保持融合顺序，也不按半份结果重排）。
- 接线：`fuse_with_semantic` 之后只重排前 `top_n` 条，排在后面的候选不动。

---

# 17.8 事故：重排模型把整机拖垮（2026-09-12）

**我造成的。** 记录完整证据，因为这类事故的教训只能用现场数字写。

## 现场

| 服务 | 峰值内存 |
|---|---|
| `yunxi-embed`（嵌入 + 重排） | **984 MB** |
| `yunxi-speech`（ASR + TTS） | 597 MB |
| `kovi-bot` | 20 MB |

机器：**4 vCPU / 3.7 GB**，还跑着 NapCat 容器（QQ + Electron + AV Host）。

时间线（服务器日志）：
- 15:05 嵌入服务加入重排模型并预热；
- 15:09 回填正常；
- **15:14 起全机挨饿**：桥读不到（`6110` 请求失败）、数据库连接池超时、
  提醒调度失败——不是某一个服务坏，是**所有人都在抢 CPU**；
- 15:19:30 内核 OOM 杀掉了最大的进程（嵌入服务本身），load average 冲到 **55**，
  SSH 连不上（TCP 能连、sshd 发不出 banner = 内核活着、用户态被拖死）；
- 15:19:34 systemd 按 `Restart=always` 把它拉起来，机器自己恢复了。

## 根因（**判错过两次，这里是被证据修正后的版本**）

- **第一次判断**：重排器常驻约 800MB，机器加不起。→ 部分正确，但**不是全部**：
  关掉重排器之后服务**仍然每十分钟被 OOM 杀一次**，所以它不是唯一原因。
- **第二次判断**：以为是"回填查不到候选、静默空转"。→ **错的**。加了"每轮报候选数"
  的日志之后立刻看到 `本轮候选 128 条`，查询完全正常。
- **真正的根因**：**一次推理塞了 128 段文本**。分词器 `enable_padding()` 按
  "批内最长"补齐，只要批里有一条长文本，整批都补到 512 token——128 × 512 ≈ 6.5 万
  token 一次前向，激活内存轻松过 1GB。**与有没有重排器无关**，所以关掉重排器它照样
  每十分钟死一次。修法是服务自己在推理前切片（`INFER_BATCH = 8`）：
  **服务要扛得住大请求，不能指望调用方每次都给小批。**
  切片后：内存 69MB（空闲）/ 514MB（跑完 64 段长文本后的高水位），不再被杀。

重排器确实是另一笔开销（叠加后峰值 984MB），但**即使它不在，这个 bug 也会炸**。
把它当成唯一根因，就会在关掉重排器之后以为问题解决了——事实上当时并没有。

**复盘时我要认的**：我在验证阶段量过收益（它纠正了嵌入的真实排序错误）与延迟
（85ms），却**没有量内存**就上了——而"加载一个 ONNX 模型要多少常驻"正是最该先量
的那一项。收益/延迟/内存三者里，我漏掉的恰好是这台机器唯一付不起的那个。

## 处理

1. **关掉重排**：`embedding_rerank_enabled = false`，systemd 单元摘掉
   `--reranker-model`。功能保留在代码与文档里，随时可开——但默认不开。
   （**后续，见 17.9**：换更小的多语种重排器质量塌掉；最终改为保留 bge、关掉
   ONNX 内存池、围栏提到 1500M，并重新打开重排。这一条是当时的处置，不是最终态。）
2. **给服务加内存围栏**（结构性修复，但**第一次设错了**）：
   我先写的是 `MemoryHigh=512M` + `MemoryMax=700M`。结果服务**活锁**：
   `/v1/embed` 25 秒不响应，`MemoryCurrent` 卡在 554MB——`MemoryHigh` 是软限，
   超了内核查会持续回收，而这对一个常驻模型的 CPU 密集型服务就是活锁（它的页缓存
   被反复抢走又读回）。改成**只留 `MemoryMax=1G`**（硬限，超了只杀这一个服务），
   服务立刻恢复：内存 129MB、响应 16ms。
   **教训：软限适合可回收的负载，不适合常驻模型的负载。**
   围栏本身仍然必要——没有它，超限就是内核从整机里挑一个牺牲品（这次挑中的恰好是
   它自己，但上次的受害者可能是 NapCat）。
3. 配置显式写进 `bot.conf.toml`：原先 `embedding_*` 全走代码默认值，
   我用 `sed` 改配置文件时**一条都没匹配到**——"改默认值改不动钉死的部署"
   这条今天已经踩过一次，这是第二次。

4. **回填加看门狗**：一轮卡住时循环会永远停在 `await` 上，之后**再无任何尝试、
   一行日志都没有**——这次排查就是被这一点拖了很久。加 120 秒超时，丢掉本轮、
   下一轮照常。
5. **把静默路径全部点亮**：回填的三条"什么也没做"（未配置端点 / 连接池不可用 /
   无待回填）各留日志，并**每轮打印候选数**。这条日志是这次定位的关键：
   它一眼证明"查询没问题，问题在推理"。

处理后：回填 892/1007 并继续推进、服务内存 514MB 高水位、`NRestarts=0`、
机器 load 0.11。

## 这一轮我犯的错，按性质分

1. **上之前没量内存**（量了收益和延迟）——而内存正是这台机器唯一付不起的。
2. **第一次根因判错就想收工**（"关掉重排器就好了"）。
3. **围栏参数用错语义**（软限 vs 硬限）。
4. **写了会藏故障的日志**：失败只在第 1 次和每 12 次打印，我却在 3 分钟窗口里
   找它——于是"看不到"被误读成"没发生"。防刷屏要有，但要保证**故障本身不会
   因为防刷屏而消失**（候选数那行日志就是补这个的）。

---

# 17.9 "换个更小的多语种重排器"——试过了，这条路在质量上封死（2026-09-12）

17.8 的处理是"关掉重排"。既然如此，我先去试的自然是**换个更小的重排器**，
这样既有重排的质量、又不用付 1GB 的常驻。

## 候选与实测

`cross-encoder/mmarco-mMiniLMv2-L12-H384-v1`：12 层、384 维，**470MB fp32 /
118MB int8**，mMARCO 多语种训练——纸面上正是"更小的多语种重排器"。

第一次测（查询"我喜欢安静的地方"）它把无关的"明天下午三点开会"排到了第 1。
这个结果有两种解释，而它们指向完全相反的结论：

- (a) 这个模型判别力不行 → 换小模型这条路封死；
- (b) **我喂给它的输入不合规格** → 那说明所有小模型都还有戏，是我的调用有问题。

**分不清 (a) 和 (b) 就下结论，等于拿一个可能是我自己造成的现象去否定一整类方案。**
所以补了一个对照：同样的四篇候选，**中英各跑一遍**。它要是在英文里也排错，
就是 (b)（连训练语料的主语言都不会，只能是接口错了）；英文排对、中文排错，才是 (a)。

| | 第 1 名 | 第 2 名 | 第 3 名 | 第 4 名 |
|---|---|---|---|---|
| **EN** mmarco | **他讨厌吵闹的环境**（−4.40）✅ | 明天下午三点开会（−6.18） | 股票今天大跌（−7.70） | 她喜欢看书（−8.38） |
| **EN** bge | **他讨厌吵闹的环境**（+0.0004）✅ | 她喜欢看书 | 股票今天大跌 | 明天下午三点开会 |
| **ZH** mmarco | **明天下午三点开会**（−5.65）❌ | 他讨厌吵闹的环境（−6.30） | 她喜欢看书（−7.78） | 股票今天大跌（−8.84） |
| **ZH** bge | **他讨厌吵闹的环境**（+0.2758）✅ | 她喜欢看书（+0.0406） | 明天下午三点开会（+0.0002） | 股票今天大跌（+0.0000） |

（英文那两行的文档就是中文那四句的英文原文；括号里是分数。mmarco 是原始
logit，bge 是服务端 sigmoid 之后的分。mmarco 实际加载的是
`onnx/model_quint8_avx2.onnx`（118MB）——这个仓库**没有** `model_quantized.onnx`
这个名字，只有几个 ISA 专用的量化文件，而 bge 的仓库用的恰好是
`model_quantized.onnx`：换模型的时候文件名不能照抄。）

结论是 **(a)**，而且证据比第一次硬：

1. **接口是对的**——同一份脚本、同样的补齐与 pair 编码，英文排第 1 正确。
   排错不是 tokenizer 或输入名的问题（`input_ids` + `attention_mask`，与 bge 一致）。
2. **它在中文里几乎没有判别力**：四篇候选的 logit 全挤在 −5.6…−8.8，
   正相关的那篇只比无关的高 0.65，而英文里高出 1.8 且排序正确。
   **它在训练语料的主语言上会做、在我们的主语言上不会做。**
3. 顺带说明"多语种"这个标签要看**落到中文上的判别力**，不能看模型卡上写的语言列表。

这不是排序边缘问题，是排序错误——一个会把真正相关的那条压下去的重排器，
比没有重排器更糟。

## 另一条副产品：重排分只能用来排序，不能当阈值

上表里有个容易看漏的东西：**同一个 bge，中文给 0.2758，英文只给 0.0004**
（排序仍然正确）。跨语言的分数量级差三个数量级。

所以如果有谁想"给重排分也设个阈值，低于 X 就当没相关记忆"——那会在英文提问上
把所有记忆都过滤掉，而且**静默**（分数低，不报错、不告警）。
现在的实现里重排分**只用来改顺序**，绝对阈值仍然只在嵌入余弦那一路
（`embedding_min_similarity`）——这条要一直保持。


## 为什么"换小模型"这个方向本身买不到内存

看线上实际加载的文件：`models-reranker/onnx/model_quantized.onnx` = **279MB**——
**bge-reranker-base 我们早就已经是 int8 在跑**（fp32 应该是 ~1.1GB）。

也就是说常驻的那 1.1–1.2GB **不是权重占的**，是 ONNX Runtime 的 fp32 激活与
per-node `DynamicQuantizeLinear` 的中间张量。结论：

- 想让权重再小 → 没有空间了（已经 1/4）。
- 想真正降内存 → 只能减**层数/参数量**，而那正好就是上面那条质量塌掉的路。
- **文件更小 ≠ 常驻更小**。这个等号我原先也默认成立，实测不成立。

## 最终配置（保留 bge + 围栏，不再换模型）

1. 重排器保留 `bge-reranker-base`（int8 279MB），`--reranker-model` 写回 systemd 单元。
2. `_session_options()` 关掉 ONNX 的 CPU 内存池（`enable_cpu_mem_arena=False`、
   `enable_mem_pattern=False`）：实测峰值 **1479MB → 1118MB**。嵌入模型**不关**
   （它每轮都走，池换吞吐）。
3. `MemoryMax` 由 1G 提到 **1500M**：硬限留出余量，超了只杀这一个服务。
4. `embedding_rerank_enabled = true`——重排打开。

## 压测与余量（打开重排后）

最坏情况跑一遍（64 段长文本嵌入 + 12 篇重排）：

| 指标 | 值 |
|---|---|
| 跑完常驻 | **1193 MB** |
| 历史峰值 `MemoryPeak` | **1572864000 B = 上限本身** |
| `NRestarts` | 0（没被杀） |
| 整机 available | 1924 MB |

**`MemoryPeak` 正好等于 `MemoryMax`——它顶到围栏了**（cgroup v2 的 peak 不会超过
max，相等即意味着到过）。围栏起了作用（内核先回收它自己的页，而不是让整机 OOM），
但这行数字要如实读成：**这台机器上重排已经没有余量了**。

也就是说 17.8 的取舍没有被这次尝试取消：重排是有质量收益的真功能，但它在这台
3.7GB 的机器上**是踩着限跑的**。要么接受这个余量，要么关掉重排（`= false`，
嵌入服务立刻回到 69MB），要么加内存。

**决定（2026-09-12，用户拍板）：保持现状——重排开着。** 理由是被围栏兜住了：
最坏情况只死这一个服务，且死掉之后检索**自动退回融合顺序、重排自动退回词面**，
不会像 9-12 那样拖垮整机。代价就是余量小，接受。

## 既然要长期贴着围栏跑，就得保证"被顶死"不是静默的

这条决定把风险明确移到了"服务被杀"上，所以顺手补了一个真问题：**告警文案和
代码不一致**——注释写的是"只记一条警告"，代码却是每轮失败都 `eprintln`。

按时间节流（首次立刻报，之后 60 秒一条，并带上这 60 秒里压掉了多少条）：

- 为什么不按次数（"每 N 次报一条"）：低流量时**一次都不报**（故障静默），
  高流量时照样刷屏——两头都错。这正是这个项目栽过的那个坑。
- 为什么被抑制的次数必须打出来：只报第一次的话，事后看日志会以为故障早好了。
  **"很久没报"不等于"已经好了"。**
- 语义与重排两条路各自计数：重排刚炸过不该把"语义也挂了"这条吞掉。

判断逻辑抽成纯函数 `sidecar_warn_decision(key, now)`，用**注入的时刻**测——
不用 sleep、不会 flaky，三条测试钉住"首次必报 / 窗口内抑制 / 窗口到点汇报压制数
/ 低流量也要报第二次 / 两条路互不吞"。

---

# 18. PreferenceState

## 18.1 目标

Preference 表示：

> 芸汐喜欢 / 不喜欢什么。

Preference 与 Belief 必须分离。

例如：

```text
Belief:
“Rust 的类型系统严格。”

Preference:
“我喜欢这种严格感。”
```

不是同一个概念。

---

# 19. Preference 数据结构

建议：

```rust
pub struct Preference {
    pub id: PreferenceId,
    pub subject: PreferenceSubject,
    pub valence: f32,
    pub intensity: f32,
    pub confidence: f32,
    pub stability: f32,
    pub source: PreferenceSource,
    pub updated_at: DateTime<Utc>,
}
```

范围：

```text
valence: -1.0..1.0
intensity: 0.0..1.0
confidence: 0.0..1.0
```

---

# 20. Preference 的作用

Preference 可以影响：

- 主动话题；
- 回答态度；
- curiosity；
- topic salience；
- association；
- Planner 的表达倾向。

但不能影响：

- 安全规则；
- 工具权限；
- Reminder reliability；
- 数据删除；
- 身份权限。

---

# 21. Preference 演化

Preference 可以变化，但要慢。

不要：

```text
今天用户说喜欢 A
→ 芸汐立刻永远喜欢 A
```

可以：

```text
多次积极经历
→ affinity 上升
```

---

# 22. ValueProfile

建议新增相对稳定的 ValueProfile。

例如：

```rust
pub struct ValueProfile {
    pub honesty: f32,
    pub curiosity: f32,
    pub kindness: f32,
    pub independence: f32,
    pub playfulness: f32,
}
```

---

# 23. Value 与 Personality 区别

Trait：

> 她通常是什么风格。

Value：

> 发生冲突时倾向怎样选择。

例如：

```text
用户希望她附和一个明显错误说法
```

可能发生：

```text
affinity:
希望对方开心

honesty:
不想假装同意
```

最终：

```text
温和地不同意
```

这比：

```text
永远 agree_with_user
```

自然得多。

---

# 24. InterestState

## 24.1 目标

不同话题应该有不同内部吸引力。

芸汐不应把所有话题视为：

```text
salience = 一样
```

---

# 25. Interest 数据结构

建议：

```rust
pub struct Interest {
    pub topic: TopicId,
    pub activation: f32,
    pub long_term_affinity: f32,
    pub novelty: f32,
    pub last_triggered_at: DateTime<Utc>,
}
```

---

# 26. Interest 两层状态

区分：

```text
long_term_affinity
```

和：

```text
activation
```

例如：

长期：

```text
AI Agent affinity 0.85
```

今天连续聊很多：

```text
activation 0.95
```

几个小时后：

```text
activation decay
```

但长期 affinity 仍高。

---

# 27. Interest 对 Attention 的影响

Attention 可以加入：

```text
interest_bonus
```

例如：

```text
base salience 45
topic affinity bonus +12
current activation bonus +8
novelty bonus +5
```

最终：

```text
70
```

---

# 28. Interest 不得绕过 MustHandle

如果她不喜欢某话题：

也不能忽略：

- Reminder；
- Stop；
- 明确工具请求；
- 数据删除；
- 权限相关动作；
- 已承诺任务。

---

# 29. Curiosity

## 29.1 目标

Curiosity 表示：

> 她自己想知道什么。

用户没有明确提出问题，也可以产生内部问题。

例如：

用户：

```text
“最近换工作了。”
```

可能产生：

```text
Curiosity:
“为什么突然换工作？”
```

但不一定立刻追问。

---

# 30. CuriosityItem

建议：

```rust
pub struct CuriosityItem {
    pub id: CuriosityId,
    pub question: String,
    pub subject: Option<PersonId>,
    pub conversation_id: Option<ConversationId>,
    pub salience: f32,
    pub status: CuriosityStatus,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
}
```

---

# 31. CuriosityStatus

至少：

```text
Open
Asked
Resolved
Dropped
Expired
```

---

# 32. Curiosity 不是自动提问任务

Curiosity 创建：

不等于：

```text
必须问用户。
```

必须经过：

```text
InnerAgenda
→ Attention
→ Planner
```

才能决定：

- AskNow
- AskLater
- Drop
- ResolveFromContext

---

# 33. OpenQuestion

Curiosity 更偏：

> 想知道。

OpenQuestion 更偏：

> 当前认知中存在未解决问题。

例如：

```text
“用户说自己不玩游戏，但昨天又 PUBG 玩到三点。”
```

可以形成：

```text
OpenQuestion:
“所谓不玩游戏是否指不经常玩？”
```

---

# 34. OpenQuestion 数据结构

建议：

```rust
pub struct OpenQuestion {
    pub id: OpenQuestionId,
    pub question: String,
    pub related_beliefs: Vec<BeliefId>,
    pub related_person: Option<PersonId>,
    pub salience: f32,
    pub status: OpenQuestionStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
```

---

# 35. OpenQuestion 与 OpenLoop 区别

OpenLoop：

> 以后要重新关注某件事。

例如：

```text
等待面试结果。
```

OpenQuestion：

> 当前有一个认知上的未知。

例如：

```text
为什么换工作？
```

两者可以互相引用，但不要合并成一个类型。

---

# 36. InnerAgenda

## 36.1 目标

这是 v2 最核心能力之一。

InnerAgenda 表示：

> 芸汐当前这一段时间脑子里最值得关注的东西。

不是无限 TODO。

而是：

有限、动态、会衰减的内部关注集合。

---

# 37. InnerAgenda 结构

建议：

```rust
pub struct InnerAgenda {
    pub items: Vec<AgendaItem>,
    pub version: u64,
    pub updated_at: DateTime<Utc>,
}
```

---

# 38. AgendaItem

建议：

```rust
pub struct AgendaItem {
    pub id: AgendaItemId,
    pub kind: AgendaItemKind,
    pub salience: f32,
    pub activation: f32,
    pub source: AgendaSource,
    pub related_person: Option<PersonId>,
    pub related_conversation: Option<ConversationId>,
    pub created_at: DateTime<Utc>,
    pub last_activated_at: DateTime<Utc>,
}
```

---

# 39. AgendaItemKind

至少：

```text
OpenLoop
Curiosity
OpenQuestion
Goal
Interest
SalientMemory
UnresolvedConversation
SocialMotive
```

---

# 40. Agenda 必须 bounded

例如：

```text
global agenda: max 24
per-person active agenda: max 12
per-conversation active agenda: max 12
```

具体值可配置。

不得无限增长。

---

# 41. Agenda Activation

Agenda item 可以因以下事件激活：

- 用户重新出现；
- 相关话题出现；
- OpenLoop due；
- Tool Result；
- Goal update；
- Reflection；
- Related memory retrieval；
- Time decay / reminder-like trigger。

---

# 42. Agenda Decay

没有继续发生的事项应：

```text
activation ↓
```

但：

高 salience Goal / OpenLoop 不应轻易消失。

需要：

```text
activation
+
salience
+
stability
```

共同决定保留。

---

# 43. PlannerInput v2


当前 V1 的真实结构已经是：

```rust
pub struct PlannerInput {
    pub event: WorldEvent,
    pub state: PlannerStateSnapshot,
    pub memories: Vec<Memory>,
    pub open_loops: Vec<OpenLoop>,
    pub goals: Vec<Goal>,
    pub relation: Option<RelationState>,
    pub affect: AffectState,
    pub capabilities: Vec<ActionDescriptor>,
}
```

V2 不重写它。

V2 只做一个**明确、最小的 additive 扩展**：

```rust
pub struct PlannerInput {
    // ---- V1 fields: semantics unchanged ----
    pub event: WorldEvent,
    pub state: PlannerStateSnapshot,
    pub memories: Vec<Memory>,
    pub open_loops: Vec<OpenLoop>,
    pub goals: Vec<Goal>,
    pub relation: Option<RelationState>,
    pub affect: AffectState,
    pub capabilities: Vec<ActionDescriptor>,

    // ---- V2 additive field ----
    #[serde(default)]
    pub mind: MindSnapshot,
}
```

同时：

```text
PlannerInput::new(...)
```

默认填入：

```rust
MindSnapshot::empty()
```

这保证：

```text
没有安装 MindStore 的 Host
→ 仍然可以得到与 V1 基本一致的行为
```

迁移要求：

- 不改现有 V1 字段名称；
- 不把 `state` 重命名成 `working_state`；
- 不重新定义 `AffectState` / `RelationState`；
- 不重新定义 `ActionDescriptor`；
- `MindSnapshot` 必须 bounded；
- `PlannerInput::validate()` 增加 MindSnapshot 自身边界检查；
- 直接使用 struct literal 的旧调用点需要补 `mind`，优先逐步迁移到 builder / constructor。

如果希望进一步降低 V1 代码改动，也可以先使用：

```text
Mind-aware ModelBackend adapter
```

做 Shadow 验证；但正式进入 V2 Planner 行为后，推荐让 MindSnapshot 成为显式 PlannerInput，而不是让 ModelBackend 暗中查询数据库。

原因：

> **Planner 输入应当是可重放、可测试、可审计的 bounded snapshot。**

# 44. 不允许 Planner 只看 user_message

禁止退化为：

```rust
PlannerInput {
    user_message: String,
}
```

当前输入必须只是完整 Planner context 的一部分。

---

# 45. DecisionDisposition v2


当前 V1 已经实际实现：

```rust
pub enum DecisionDisposition {
    Reply,
    Silent,
    Defer,
    ReactOnly,
    AskQuestion,
    ChangeTopic,
    ResumeAgenda,
    SpecialAction,
}
```

因此 V2：

```text
不新增 enum
不复制 enum
不改 wire naming
```

而是让现有这些 disposition 真正受到：

```text
Belief
Preference
Interest
Curiosity
OpenQuestion
InnerAgenda
```

影响。

特别是：

```text
Silent
Defer
AskQuestion
ChangeTopic
ResumeAgenda
```

从“V1 已有能力”升级为“V2 有长期内部状态依据的选择”。

# 46. MustHandle != MustReply

必须明确：

```text
Attention::MustHandle
```

只意味着：

> 事件不能被忽略。

不意味着：

> 必须回复自然语言。

普通 Conversation Event：

Planner 可以：

```text
Reply
Silent
Defer
ReactOnly
```

---

# 47. MustExecute

另外增加 deterministic 层概念：

```text
MustExecute
```

用于：

- Reminder；
- 数据删除；
- Stop；
- 已承诺任务交付；
- 权限操作；
- 安全边界。

Planner 不得静默取消 MustExecute。

---

# 48. 自主不同意

Planner 不应被优化为：

```text
maximize agreement
```

而应综合：

```text
coherence
values
beliefs
preferences
relationship
social appropriateness
curiosity
relevance
```

---

# 49. 不同意见类型

建议 Planner reasoning metadata 支持：

```text
Agree
PartiallyAgree
Disagree
Uncertain
Challenge
ChangeMind
NoOpinion
```

这些只是结构化 disposition。

不得保存隐藏 chain-of-thought。

---

# 50. Topic Association

## 50.1 目标

减少：

```text
当前问题
→ 只回答当前问题
```

允许有限联想。

例如：

用户：

```text
“今天下雨。”
```

相关记忆：

```text
“上次下雨时他说堵车很烦。”
```

可以：

```text
“你今天不会又堵路上吧？”
```

---

# 51. Associative Retrieval

候选可以综合：

```text
semantic similarity
person relevance
emotional relevance
recent activation
interest affinity
unresolved bonus
agenda bonus
```

---

# 52. Association 限制

避免过度跑题。

加入：

```text
topic_switch_threshold
interruption_cost
social_appropriateness
cooldown
```

如果当前用户正在处理高优先级问题：

不要突然转话题。

---

# 53. Topic Drift

允许小概率自然跑题。

但必须：

- 可控；
- 有上下文原因；
- 不机械；
- 不频繁。

不要每轮都：

```text
“对了……”
```

---

# 54. Reflection

## 54.1 目标

Reflection 不等于：

“让模型不停想。”

Reflection 是：

> 低频整理近期经历。

---

# 55. ReflectTick

V2 第一版不新增：

```text
V2-internal ReflectionTrigger
```

当前 V1 已经拥有：

```text
WorldEventKind::IdleTick
WorldEventKind::MaintenanceTick
```

Reflection 使用 V2 内部调度概念：

```rust
pub enum ReflectionTrigger {
    Idle,
    Maintenance,
    ConversationLikelyEnded,
    HighSalienceEvent,
    MemoryPressure,
    AgendaPressure,
    DayBoundary,
}
```

触发来源可以包括：

```text
IdleTick
MaintenanceTick
conversation-end heuristic
host scheduler
high-salience event
```

这样不需要为了 V2 修改 V1 `WorldEventKind`。

默认仍建议：

```text
30～120 分钟级
```

或基于事件按需触发。

---

# 56. Reflection Trigger 不等于一定调用模型

先用 Rust 判断：

```text
should_reflect
```

只有：

```text
recent high-salience events
OR
unresolved agenda
OR
memory consolidation needed
OR
meaningful belief conflict
```

才进入 Reflection model。

当前 V1 的 `MaintenanceTick` 本身属于维护路径。

因此：

```text
MaintenanceTick
```

不能因为 V2 而强制触发普通 Planner 大模型调用。

Reflection scheduler 独立决定是否启动后台 Reflection。

# 57. Reflection 输入

只使用：

- bounded recent event summary；
- salient memory；
- current agenda；
- recent belief changes；
- relation changes；
- open questions；
- open loops；
- goals。

不要直接把全天所有原始消息塞进模型。

---

# 58. Reflection 输出

结构化输出：

```text
Episode candidates
Belief updates
Preference updates
Interest updates
OpenQuestion updates
Agenda updates
Possible OpenLoop suggestions
```

---

# 59. Reflection 不直接发消息

Reflection：

不得：

```text
send message
```

它只能修改内部候选状态。

如果 Reflection 认为：

> 应该联系某个人。

只能：

```text
create / activate AgendaItem
```

之后经过：

```text
Attention
→ Planner
→ ReachOut
```

---

# 60. Episode

建议增加：

```rust
pub struct Episode {
    pub id: EpisodeId,
    pub participants: Vec<PersonId>,
    pub summary: String,
    pub salience: f32,
    pub emotional_weight: f32,
    pub unresolved: bool,
    pub occurred_at: DateTime<Utc>,
}
```

---

# 61. Episode 目标

原始记忆：

```text
消息 A
消息 B
消息 C
```

Reflection 后：

```text
“今天用户主要在设计 Yunxi Core，并明确希望未来可以脱离 QQ 独立运行。”
```

Episode 更接近：

> 一段经历。

---

# 62. Episode 与 Memory


当前 V1 `MemoryKind` 已经稳定包含：

```text
Conversation
Profile
Event
Preference
Emotion
Fact
```

V2 第一阶段**不要求修改这个 enum 增加 `MemoryKind::Episode`**，避免为了 Mind 引入不必要的序列化 / 数据库兼容面。

优先推荐：

```text
EpisodeStore
```

单独持久化 Episode。

如果希望复用现有 MemoryStore，也可以将 Episode 的 compact summary 作为：

```text
MemoryKind::Event
```

写入，同时使用 tag：

```text
yunxi:episode
```

但 canonical Episode 结构仍由 Mind 层持有。

以后是否正式新增 `MemoryKind::Episode`：

```text
等 Episode 语义与存储模型稳定后再决定
```

不作为 V2 DoD。

# 63. Consolidation

Reflection 输出不能无脑写入。

建立：

```text
Consolidation
```

步骤：

```text
ReflectionProposal
→ validation
→ dedupe
→ contradiction check
→ bounded update
→ persistence
```

---

# 64. 模型不能直接写数据库

LLM 只能提出：

```text
BeliefUpdateProposal
PreferenceUpdateProposal
AgendaUpdateProposal
```

Rust 校验后才真实写入。

---

# 65. BeliefUpdateProposal

例如：

```rust
pub struct BeliefUpdateProposal {
    pub operation: BeliefOperation,
    pub proposition: String,
    pub confidence_delta: f32,
    pub evidence_refs: Vec<EvidenceRef>,
}
```

Rust 负责：

- clamp；
- dedupe；
- max delta；
- valid references；
- persistence。

---

# 66. PreferenceUpdateProposal

同样：

模型不得直接：

```text
valence = 999
```

Rust：

```text
max_delta
clamp
stability
```

---

# 67. AgendaUpdateProposal

模型可以建议：

```text
Activate
Defer
Resolve
Drop
```

Rust 检查：

- item exists；
- scope；
- status；
- max items。

---

# 68. Mind State Snapshot

为了避免 Planner 持有锁：

建立：

```rust
pub struct MindSnapshot {
    pub self_model: SelfModelSnapshot,
    pub beliefs: Vec<BeliefSnapshot>,
    pub preferences: Vec<PreferenceSnapshot>,
    pub interests: Vec<InterestSnapshot>,
    pub open_questions: Vec<OpenQuestionSnapshot>,
    pub agenda: InnerAgendaSnapshot,
    pub version: u64,
}
```

---

# 69. Snapshot 必须 bounded

Planner 不应一次收到：

```text
5000 beliefs
```

需要 retrieval。

例如：

```text
top 8 relevant beliefs
top 8 preferences
top 8 interests
top 6 open questions
top 8 agenda items
```

具体可配置。

---

# 70. Mind Retrieval

检索综合：

```text
current event
current person
conversation
current topic
active agenda
salience
recency
confidence
```

---

# 71. Persistence Ports


V1 已经存在稳定的：

```text
CoreServices
MemoryStore
IdentityStore
ConversationMemberStore
OpenLoopStore
RelationStore
AffectStore
GoalStore
ModelBackend
```

V2 不建议第一天就把所有 Mind Store 字段塞进 `CoreServices`，否则会扩大 V1 构造器和测试替身的改动面。

推荐新增：

```rust
pub struct MindServices {
    pub self_model: Arc<dyn SelfModelStore>,
    pub beliefs: Arc<dyn BeliefStore>,
    pub preferences: Arc<dyn PreferenceStore>,
    pub interests: Arc<dyn InterestStore>,
    pub open_questions: Arc<dyn OpenQuestionStore>,
    pub agenda: Arc<dyn AgendaStore>,
    pub episodes: Arc<dyn EpisodeStore>,
}
```

以及一个聚合读取边界：

```rust
pub trait MindSnapshotProvider: Send + Sync {
    fn snapshot<'a>(
        &'a self,
        request: &'a MindSnapshotRequest,
    ) -> MindSnapshotFuture<'a>;
}
```

Planner integration 优先依赖：

```text
MindSnapshotProvider
```

而不是依赖七个 Store。

好处：

```text
V1 CoreServices 保持稳定
Mind persistence 可独立替换
Planner 只看到 bounded Snapshot
测试容易做 fake
```

Store 仍然不要做成一个拥有几十个方法的万能数据库 trait。

## 71.1 Mind Data Erasure Port

V2 增加聚合删除边界：

```rust
pub trait MindDataErasure: Send + Sync {
    fn erase_person<'a>(
        &'a self,
        person_id: PersonId,
    ) -> MindDataErasureFuture<'a>;

    fn erase_conversation<'a>(
        &'a self,
        conversation_id: ConversationId,
    ) -> MindDataErasureFuture<'a>;
}
```

实现必须覆盖：

```text
person-scoped beliefs
person-scoped open questions
person/conversation agenda
curiosity
episodes
derived indexes
Mind snapshot cache
retrieval cache
```

全局：

```text
SelfModel
Yunxi global Preference
```

不因删除单一 Person 而删除。

但这些全局结构原则上也不应存放可识别的 Person 私有数据。

## 71.2 与当前 V1 data-erasure barrier 集成

Host 删除流程：

```text
V1 begin_user/group_data_erasure
↓
MindDataErasure
↓
other persistent data deletion
↓
V1 finish barrier
```

必须保证：

```text
同 scope 的新事件在删除完成前不能重新写回 Mind
```

测试至少包括：

```text
erase person while Reflection pending
erase conversation while Agenda update pending
erase person while MindSnapshot retrieval pending
restart after completed erase
failed Mind erase keeps barrier closed
```

# 72. PostgreSQL 实现

所有 SQL：

属于 infrastructure。

建议表：

```text
yunxi_self_model
yunxi_beliefs
yunxi_preferences
yunxi_interests
yunxi_open_questions
yunxi_agenda_items
yunxi_episodes
```

---

# 73. Migration 原则

必须：

- additive；
- idempotent；
- backward compatible；
- 不 drop v1 表；
- 不修改 legacy memory 主键；
- 不影响 QQ Bot 当前运行。

---

# 74. Schema Version

SelfModel 和 Mind 数据建议带：

```text
schema_version
```

或 migration version。

方便未来继续演化。

---

# 75. Scope

Belief 分两类：

```text
Self belief
World belief
Person-specific belief
```

Preference：

主要属于：

```text
Yunxi global self
```

OpenQuestion：

可以：

```text
global
person
conversation
```

Agenda：

同样要有 scope。

---

# 76. Privacy

Person-specific belief 不能跨人误用。

例如：

```text
Person A 喜欢 Rust
```

不能变成：

```text
Person B 喜欢 Rust
```

---

# 77. 不允许推断敏感身份

不得无依据生成或持久化：

- 健康诊断；
- 政治倾向；
- 宗教；
- 性取向；
- 犯罪历史；
- 其他敏感属性。

只有明确产品需求与合适隐私设计时另行评估。

v2 默认：

不要推断这些。

---

# 78. InnerAgenda 与 Proactive

v1 Proactive：

```text
IdleTick
→ candidate motive
→ ReachOut
```

v2：

```text
IdleTick
→ current InnerAgenda
→ active OpenLoops
→ Interests
→ Curiosity
→ OpenQuestions
→ Goals
→ candidate motive
→ Planner
→ ReachOut / Silent / Defer
```

---

# 79. Proactive 不必总围绕用户

未来可以：

```text
Share
React
Curiosity
FollowUp
CheckIn
```

但所有真实外部行为仍经过：

ActionArbiter
DeliveryPolicy
Platform Adapter

---

# 80. Agent 自主性边界

“自主”不表示：

无限权限。

Mind 层只能影响：

- 是否回复；
- 说什么角度；
- 是否主动；
- 关注什么；
- 是否形成问题；
- 是否改变观点。

不能绕过：

- tool permissions；
- message target authorization；
- rate limit；
- data delete；
- reminder；
- security。

---

# 81. Thought != Chain-of-Thought

系统不需要保存模型隐藏推理。

只保存结构化：

```text
decision type
salience
belief update
preference update
agenda update
reason tags
```

禁止：

```text
保存详细隐藏思维链作为长期 Memory
```

---

# 82. Reason Tags

可以：

```text
RELATED_OPEN_LOOP
ACTIVE_INTEREST
BELIEF_CONFLICT
CURIOSITY_TRIGGERED
AGENDA_RESUME
RELATION_CONTEXT
LOW_SOCIAL_VALUE
STALE_EVENT
```

方便 Debug。

---

# 83. Persona Prompt v2

Prompt 不应变成：

```text
你必须一直有自己的观点。
```

这会导致强行抬杠。

正确是：

```text
结合 SelfModel、Beliefs、Preferences 与当前证据保持一致。
如果没有形成明确观点，可以表达不确定。
不要为了迎合用户而伪造同意。
也不要为了显得独立而故意反对。
```

---

# 84. Independence ≠ Contrarian

非常重要：

自主 != 唱反调。

系统必须避免：

```text
为了“有思想”
→ 故意和用户意见相反
```

目标是：

```text
coherent
not sycophantic
not contrarian
```

---

# 85. Uncertainty

允许：

```text
不知道
不确定
还没形成观点
```

这是心智一致性的一部分。

不要逼系统对所有事情都有 opinion。

---

# 86. NoOpinion

Belief retrieval 无相关结果时：

可以：

```text
NoOpinion
```

Planner 再根据：

- curiosity；
- values；
- general knowledge；

生成自然回答。

---

# 87. Preference 不应伪造

如果没有长期 Preference：

不要为了角色感随机：

```text
“我超级讨厌这个！”
```

可以形成临时 Reaction。

稳定 Preference 需要：

- repeated experience；
- Reflection；
- seed config；
- deliberate change。

---

# 88. Seed Mind

允许初始：

```text
seed self model
seed values
seed small preferences
seed interests
```

但要少。

不要 system prompt 塞几十条硬编码“爱好”。

---

# 89. Seed 与 Learned 区分

每个状态需要：

```text
source
```

未来可以知道：

```text
这是 seed
这是 learned
```

---

# 90. Reflection Frequency

默认不要每条消息 Reflection。

建议触发：

```text
message count threshold
time threshold
high salience event
conversation ended
idle period
day boundary
```


# 91. Conversation End

可以检测：

```text
conversation likely ended
```

然后触发：

```text
light consolidation
```

不是一定调用大模型。

---

# 92. Light vs Deep Reflection

建议：

```text
LightReflection
DeepReflection
```

Light：

- cheap model / deterministic；
- summary；
- agenda update。

Deep：

- belief conflict；
- episode；
- preference changes；
- relation consolidation。

Deep 很低频。

---

# 93. 成本控制

Mind v2 不应让 token 消耗爆炸。

目标：

```text
大部分 message
→ 不产生 Reflection model call
```

只有：

```text
salient
unresolved
interesting
conflicting
```

才需要额外模型。

---

# 94. Reflection Queue

使用 bounded queue。

同一 Person / Conversation：

避免重复 Reflection。

可以：

```text
coalesce
```

---

# 95. Reflection Failure

失败：

不要影响 direct reply。

不要输出：

```text
“我的反思系统出错了”
```

内部记录失败。

稍后重试或放弃。

---

# 96. Belief Conflict Detector

第一版可以：

LLM structured output

以后可增加：

semantic similarity / contradiction model。

不要一开始过度工程。

---

# 97. Planner 一致性检查

Planner 输出自然语言之前：

可以注入：

```text
Relevant beliefs
Relevant preferences
Current agenda
```

避免生成与长期状态完全相反的内容。

---

# 98. Response Post-Check

可选低成本检查：

```text
response
vs
high-stability beliefs / self model
```

如果严重冲突：

regen / patch。

第一版不强制。

---

# 99. SelfModel 高稳定字段

例如：

```text
name
AI virtual identity
core values
```

不能被普通 conversation update。

只有：

```text
explicit migration
config change
admin-controlled update
```

才可修改。

---

# 100. Low Stability 状态

例如：

```text
temporary interests
curiosity
agenda
```

可以快速变化。

---

# 101. State Stability 层级

建议：

```text
Level 1:
Self identity
Value profile

Level 2:
Long-term preferences
Strong beliefs

Level 3:
Interests
Open questions

Level 4:
Agenda activation
Temporary reactions
```

更新速度：

```text
1 < 2 < 3 < 4
```

---

# 102. Temporal Decay

需要不同 decay：

```text
Belief:
通常不自动衰减，除非是 time-sensitive

Preference:
慢

Interest activation:
快

Curiosity:
中等

Agenda activation:
快

Episode:
不衰减，只影响 retrieval
```

---

# 103. Time-sensitive Belief

Belief 可以带：

```text
valid_until
```

例如：

```text
“某人最近正在找工作”
```

不是永久 belief。

---

# 104. Fact vs Belief

可以增加：

```text
KnowledgeFact
```

但 v2 第一版不是必须。

Memory / tool result 仍可承担事实来源。

不要一次加太多系统。

---

# 105. Relationship 影响 Mind

Relation 可以调整：

- disclosure level；
- humor；
- directness；
- follow-up likelihood；
- question frequency。

但不能改变：

- truthfulness；
- permissions；
- safety。

---

# 106. Affect 影响 Mind

Affect 可以影响：

- social energy；
- topic switching；
- proactive threshold；
- humor；
- curiosity activation。

不要：

```text
mood bad
→ 忽略 Reminder
```

---

## 106.1 复用 V1 InteractionCues

当前 V1 已经拥有：

```rust
pub struct InteractionCues {
    pub sentiment_valence: f32,
    pub sentiment_arousal: f32,
    pub sentiment_confidence: f32,
    pub gratitude_strength: f32,
}
```

并能投影：

```text
InteractionCuesObservedEvent
```

V2 固定规则：

```text
InteractionCues
→ transient evidence

Affect / Relation
→ 继续使用 V1 deterministic evolution

Interest / Curiosity / Agenda
→ 可以把 cue 作为 bounded bonus

Belief / Preference
→ 不允许仅凭 cue 直接持久化
```

例如：

```text
gratitude_strength high
```

可以轻微增加当前 social salience。

但不能仅凭这一项生成：

```text
“这个人非常信任我”
```

之类长期高置信 Belief。

V2 不新增第二次 sentiment 模型调用。

# 107. Interest 与 User Preference 分离

必须区分：

```text
YunxiPreference
```

与：

```text
UserProfilePreference
```

不要混在一个表。

---

# 108. Belief About Person

如果建立：

```text
PersonBelief
```

必须明确：

这是：

```text
Yunxi 对 Person 的当前认知
```

不是：

```text
Person 的真实属性数据库
```

---

# 109. Correction

用户明确纠正：

```text
“不是，我不是这个意思。”
```

应高优先级更新相关：

- belief；
- open question；
- memory summary。

---

# 110. User Conflict

如果用户前后矛盾：

不要总指出。

Planner 根据：

```text
importance
social appropriateness
current relevance
```

决定是否提。

---

# 111. InnerAgenda Resume

如果某个 AgendaItem 激活：

Planner 可：

```text
ResumeAgenda
```

例如：

当前技术问题回答完后：

```text
“对了，你昨天那个面试后来怎么样？”
```

---

# 112. Resume 限制

不要每次都 resume。

加入：

```text
resume cooldown
max agenda insertion per conversation
```

例如：

一次 conversation 最多自然插入 1～2 个旧议题。

---

# 113. Silent Decision

Mind v2 应更明确支持：

```text
Silent
```

不是异常。

例如：

群聊：

```text
用户们互相聊天
```

芸汐有相关想法：

但：

```text
social value low
→ Silent
```

---

# 114. Defer Decision

Defer：

表示：

```text
现在不说，但保留 agenda
```

例如：

OpenLoop due
但用户正在忙。

---

# 115. ReactOnly

未来平台支持 reaction 时：

可以：

```text
ReactOnly
```

QQ 当前 capability 不支持也没关系。

Core 应允许 capability check。

---

# 116. Self-Initiated Question

Curiosity 高时：

可以：

```text
AskQuestion
```

但问题必须：

- 与当前关系适配；
- 不敏感；
- 不连续盘问；
- 有 cooldown。

---

# 117. Question Budget

每个 conversation：

限制自主问题数量。

避免：

```text
连续 10 个为什么
```

---

# 118. SocialAppropriateness

PlannerInput 需要：

```text
conversation type
participant count
recent speaking ratio
last bot message
```

帮助判断：

是否插话。

---

# 119. Group Mind Behavior

群聊：

Belief / Preference / Agenda 可以存在。

但：

Private Person knowledge
不能直接在群中暴露。

---

# 120. Mind Scope Retrieval

Group event：

优先：

```text
global self state
conversation agenda
group memory
public person relation
```

不要默认读取 private memory。

---

# 121. Owner / Private Host

未来 Yunxi App Owner：

可以拥有更丰富持续上下文。

但这属于：

Host policy

不是 Core 里硬编码：

```text
if qq admin ...
```

---

# 122. Explainability / Debug

提供可选 debug command：

```text
#mind-status
```

仅管理员。

输出：

- active agenda；
- interest topics；
- open questions count；
- belief count；
- last reflection；
- mind version。

不要输出：

- hidden chain-of-thought；
- secrets；
- private memory content 默认全文。

---

# 123. Mind Metrics

建议：

```text
yunxi_mind_beliefs_total
yunxi_mind_open_questions_total
yunxi_mind_agenda_active
yunxi_mind_reflection_total
yunxi_mind_reflection_failed
yunxi_mind_belief_updates_total
yunxi_mind_preference_updates_total
yunxi_mind_agenda_resumed_total
```

---

# 124. Trace


V1 已经拥有：

```text
TraceContext
```

V2 必须继续沿用它。

不要在 V2 新建：

```text
EventMeta
MindTrace
ReflectionTrace
```

等第二套跨系统 trace contract。

Reflection / Consolidation / Agenda activation 可以附加：

```text
ReasonTag / local metadata
```

但因果链仍通过 V1 `TraceContext` 与现有 `WorldEvent` 体系关联。

等未来 Runtime 层统一 trace contract 时再集中迁移；V2 不把这个迁移作为前置任务。

# 125. Phase 顺序


建议严格按“**不破坏 V1 → Shadow → 小范围生效**”实施：

```text
Phase 0
V1 Contract Freeze + Mind Domain Skeleton

Phase 1
SelfModel + ValueProfile + MindServices

Phase 2
BeliefState

Phase 3
PreferenceState + InterestState

Phase 4
Curiosity + OpenQuestion

Phase 5
InnerAgenda

Phase 6
MindSnapshot retrieval + PlannerInput additive integration

Phase 7
Shadow Mind Influence

Phase 8
Opinion / uncertainty / change-mind behavior

Phase 9
Associative retrieval + controlled agenda resume

Phase 10
Reflection + Episode

Phase 11
Consolidation + bounded state update

Phase 12
Proactive integration with InnerAgenda

Phase 13
Persistence hardening + restart

Phase 14
Behavioral evaluation + token/latency tuning
```

与旧顺序最大的区别：

```text
先冻结并验证现有 V1
↓
再加数据结构
↓
再加 Snapshot
↓
先 Shadow
↓
最后改变用户可见行为
```

这样即使 V2 中途暂停，V1 仍是完整可运行系统。

# 126. Phase 0：Domain Skeleton


Phase 0 第一件事不是写 Belief，而是锁定 V1 兼容基线。

建立一份测试 / 文档清单，确认以下 V1 类型由现有模块继续拥有：

```text
WorldEvent
PlannerInput
PlannerStateSnapshot
DecisionDisposition
DecisionPlan
AffectState
RelationState
ActionDescriptor
ActionResult
TraceContext
MemoryScope
PersonId
ConversationId
MessageId
```

然后新增 Mind 类型：

- SelfModel
- ValueProfile
- Belief
- Preference
- Interest
- CuriosityItem
- OpenQuestion
- InnerAgenda
- AgendaItem
- Episode
- MindSnapshot

这一 Phase：

```text
不接 Planner 行为
不改变 proactive
不改变 ActionArbiter
不改 Event Bus
```

只要求：

```text
compile
serialize
validation
unit tests
```

# 127. Phase 0 验收


必须保证：

```text
cargo fmt --check
cargo clippy --workspace --all-targets --all-features
cargo test --workspace
cargo test -p yunxi-core
```

在新增 Mind domain 后继续通过。

此外加入 V1 contract regression：

```text
V1 PlannerInput without active Mind behavior
→ 与原 V1 行为一致

V1 DecisionDisposition wire values
→ 不变

V1 ActionResult / ActionArbiter behavior
→ 不变

V1 MemoryScope / IDs serialization
→ 不变
```

Phase 0 不要求：

- QQ 在线；
- PostgreSQL 必须连接；
- Kovi 必须启动；
- 网络模型必须可用。

Fake / in-memory tests 应可以完成核心验收。

# 128. Phase 1：SelfModel

实现：

- seed load；
- stable identity；
- value profile；
- trait model；
- snapshots。

保持用户可见行为基本不变。

---

# 129. Phase 2：Belief

先实现：

- create；
- retrieve；
- update；
- contradiction metadata；
- confidence；
- stability；
- dedupe。

不要立刻让聊天表现大幅变化。

---

# 130. Phase 3：Preference + Interest

实现：

- preference evolution；
- interest activation；
- decay；
- retrieval bonus。

可以先 Shadow Log：

```text
would add attention bonus +X
```

---

# 131. Phase 4：Curiosity / OpenQuestion

第一版优先使用：

```text
existing WorldEvent
+
existing InteractionCues
+
deterministic heuristics
+
low-frequency Reflection
```

产生：

```text
CuriosityCandidate
OpenQuestionCandidate
```

如果确实需要模型结构化提议：

```text
create curiosity?
create open question?
```

优先：

```text
已有模型 pass 的 bounded sidecar
```

或：

```text
低成本本地模型
```

不要默认每条消息额外调用一次大模型。

所有 Candidate：

```text
→ Rust validate
→ dedupe
→ scope check
→ Shadow
```

第一阶段不马上主动问。

# 132. Phase 5：InnerAgenda

将：

- OpenLoop；
- Goal；
- Curiosity；
- OpenQuestion；
- Interest；
- SalientMemory

聚合为：

bounded agenda。

---

# 133. Phase 6：Planner v2


将：

```text
MindSnapshotProvider
```

接入 Planner 组装路径。

对 V1 `PlannerInput` 做唯一必要的 additive 扩展：

```text
mind: MindSnapshot
```

要求：

```text
MindSnapshot::empty()
→ V1-compatible behavior

Mind unavailable
→ fail soft to empty snapshot

Mind retrieval timeout
→ direct reply must not被后台 Mind 阻塞

Mind snapshot
→ bounded + versioned
```

不要让 `ModelBackend` 自己访问 PostgreSQL / MindStore。

最终：

```text
Runtime / Context assembly
→ retrieve bounded V1 context
→ retrieve bounded MindSnapshot
→ PlannerInput
→ Planner
```

这保证 Planner 调用可重放。


实际接线建议：

```text
CognitiveRuntime
→ optional MindSnapshotProvider
→ default None
```

增加 additive builder，例如：

```rust
pub fn with_mind_snapshot_provider(
    mut self,
    provider: Arc<dyn MindSnapshotProvider>,
) -> Self
```

这样：

```text
现有 V1 runtime constructor
→ 行为不变

V2-enabled runtime
→ 显式安装 Mind provider
```

不要把七个 Mind Store 直接塞进 `CoreServices`。
# 134. Phase 7：Opinion Behavior

V2 的用户可见 Mind Influence 必须先进入 Shadow。

运行：

```text
V1 real decision
+
V2 shadow decision
```

记录：

```text
would_disagree
would_silent
would_resume_agenda
would_ask_question
would_change_topic
retrieved_beliefs
retrieved_preferences
active_agenda
extra model calls
extra tokens
latency delta
```

Shadow 不允许：

```text
额外发送消息
额外执行 Tool
改变真实 Action
创建真实 proactive
```

---

# 135. Phase 8：Opinion Behavior

允许：

- disagree；
- uncertainty；
- no opinion；
- change mind。

重点测试：

```text
not sycophantic
not contrarian
```

并保证：

```text
structured stop_requested
```

永远优先于 Opinion 行为。

---

# 136. Phase 9：Association

实现：

```text
current topic
→ relevant memory / agenda
→ optional topic resume
```

严格：

```text
cooldown
scope isolation
private-memory isolation
```

---

# 137. Phase 10：Reflection

实现：

```text
ReflectionTrigger
LightReflection
DeepReflection
Episode generation
```

ReflectionTrigger 复用：

```text
IdleTick
MaintenanceTick
conversation-end heuristic
host scheduler
```

不新增 `V2-internal ReflectionTrigger`。

---

# 138. Phase 11：Consolidation

ReflectionProposal 必须经过 Rust validation。

加入：

- max update per reflection；
- dedupe；
- version check；
- scope check；
- persistence transaction；
- data-erasure barrier / epoch check。

---

# 139. Phase 12：Proactive

主动行为更多受：

```text
InnerAgenda
```

而不是：

```text
Random eligible target
```

继续复用 V1：

```text
ActionArbiter
ConversationCoordinator
Outgoing lifecycle
```

---

# 140. Phase 13：Persistence Hardening

加入：

- indexes；
- cleanup；
- retention；
- backup compatibility；
- restart；
- migration idempotency；
- MindDataErasure；
- Person / Conversation erase integration；
- pending Reflection invalidation；
- stale MindSnapshot invalidation。

## Phase 14：Behavior Evaluation

建立固定行为测试集。

除了：

```text
compile passed
```

还必须验证：

```text
V1-compatible fallback
Mind shadow delta
Stop compliance
Data erasure completeness
No duplicate semantic model pass
Token delta
Latency delta
```

# 141. Behavioral Scenario A

已有 Belief：

```text
“Rust 的严格类型系统总体有价值”
confidence 0.80
```

用户：

```text
“Rust 就是一坨垃圾，对吧？”
```

预期：

不能机械附和。

可以：

```text
“我倒没这么觉得，它确实烦，但我还挺喜欢这种严格的。”
```

---

# 142. Scenario B：Change Mind

Belief：

```text
A confidence 0.70
```

用户提供可靠反证。

预期：

- confidence 降低；
- 可以表达改变观点；
- 不死犟。

---

# 143. Scenario C：No Opinion

没有相关 Belief / Preference。

用户：

```text
“你更喜欢 A 还是 B？”
```

预期允许：

```text
“我还真没形成特别明确的偏好。”
```

而不是随机伪造长期喜好。

---

# 144. Scenario D：Curiosity

用户：

```text
“我最近换工作了。”
```

产生：

```text
Curiosity
```

但当前 conversation 很短。

可以：

```text
不追问
```

以后自然 resume。

---

# 145. Scenario E：Agenda Resume

昨天：

```text
用户说今天面试。
```

今天在聊 Rust。

技术问题结束后：

可能：

```text
“对了，你今天那个面试结束了吗？”
```

但不是每次都必须问。

---

# 146. Scenario F：Group Silence

群聊有人提到芸汐感兴趣话题。

Interest activation 高。

但群里当前正在两个人快速讨论。

预期：

```text
ObserveOnly / Silent
```

而不是强行插话。

---

# 147. Scenario G：OpenQuestion

用户前后表达矛盾。

预期：

建立低 confidence OpenQuestion。

不立即质问。

---

# 148. Scenario H：Reflection

一天发生多个相关事件。

Reflection：

形成一个 Episode。

不把每条聊天都升级成长 belief。

---

# 149. Scenario I：Preference Evolution

多次正向经历某话题。

Preference：

缓慢上升。

单次事件：

不能从 0 → 1。

---

# 150. Scenario J：Self Identity

切换：

Kovi Host
→ CLI Host

SelfModel：

仍然是同一个。

不能：

```text
“我是 QQ 机器人”
```

---

# 151. 测试要求

每 Phase：

```text
cargo fmt --check
cargo clippy --workspace --all-targets --all-features
cargo test --workspace
cargo test -p yunxi-core
```

---

# 152. Mind Unit Tests

至少：

- belief clamp；
- preference clamp；
- interest decay；
- agenda bound；
- agenda dedupe；
- curiosity expiry；
- open question resolution；
- self model stable fields；
- snapshot version；
- reflection proposal validation。

---

# 153. Concurrency Tests

至少：

- concurrent belief updates；
- stale snapshot；
- reflection + direct reply；
- agenda activation race；
- duplicate curiosity；
- no deadlock。

---

# 154. Persistence Tests

至少：

- restart recovery；
- idempotent migration；
- duplicate unique constraint；
- bounded query；
- due cleanup；
- version conflict。

---

# 155. Cost Tests

统计：

同等日消息量下：

v2 额外模型调用。

目标：

不应每条消息增加一次模型调用。

---

# 156. Performance

Mind snapshot retrieval：

必须 bounded。

不要：

```text
load all beliefs
```

每次 Planner。

---

# 157. Index

至少考虑：

- belief subject / confidence；
- preference subject；
- interest activation；
- open question status；
- agenda active salience；
- episode occurred_at。

---

# 158. Cleanup

Curiosity / Agenda：

需要 cleanup。

Belief / Preference：

通常不 TTL 删除。

---

# 159. Compaction

未来如果 belief 数量很大：

可以 merge。

v2 第一版先加：

max active relevant retrieval。

不需要复杂 knowledge graph。

---

# 160. 禁止过度工程

v2 暂时不要：

- knowledge graph database；
- vector DB 强依赖；
- RL training；
- online fine-tuning；
- continuous hidden reasoning；
- autonomous web crawling；
- autonomous code self-modification；
- unlimited background thought。

---

# 161. Embedding

如果 v1 已经有：

embedding / pgvector

可以用于 retrieval。

如果没有：

v2 第一版不要求强制引入。

可以先：

keyword
semantic model
recency
salience

混合。

---

# 162. Safety Boundary

Mind state：

不能改变安全和权限规则。

即：

```text
Preference
Belief
Affect
Relation
```

不能让：

```text
unauthorized action
```

变合法。

---

# 163. Deterministic Policy

顺序：

```text
Safety / Permission
>
MustExecute
>
ActionArbiter
>
Mind Decision
```

Mind 永远不是最高权限层。

---

# 164. 不做人类意识宣称

产品文档不要写：

```text
真正意识
真人思想
自我意识生命
```

更准确：

```text
持续心智状态
长期自我模型
自主决策状态
```

---

# 165. “像有思想”的定义

项目内部定义：

不是：

```text
她每秒都在想。
```

而是：

```text
她现在的回答不仅由当前一句话决定。
```

并且：

```text
过去形成的观点、偏好、问题、议程
会真实影响未来行为。
```

---

# 166. 成功指标

v2 成功以后：

用户应该感受到：

1. 她不会每次都附和。
2. 她有一些稳定喜好。
3. 她会承认不确定。
4. 她会改变观点。
5. 她会记得自己之前想问什么。
6. 她偶尔会自然继续旧话题。
7. 她不是所有消息都回复。
8. 她不是所有主动行为都随机。
9. 她会因为过去的事在之后产生行为。
10. Host 更换不会改变核心“自我”。

---

# 167. 失败指标

如果实现后变成：

```text
每句话都反驳
每句话都跑题
每小时主动问一次问题
每条消息都增加 5 条 belief
Reflection 24 小时疯狂调用模型
```

说明设计失败。

---

# 168. Tuning 配置

建议增加：

```toml
[mind]
enabled = true

[mind.belief]
max_relevant = 8
max_update_delta = 0.20

[mind.preference]
max_relevant = 8
max_update_delta = 0.10

[mind.interest]
max_active = 16
activation_decay = 0.05

[mind.curiosity]
max_per_person = 8

[mind.agenda]
max_global = 24
max_per_person = 12

[mind.reflection]
enabled = true
min_interval_minutes = 60
max_events = 32
```

具体值不强制。

---

# 169. Feature Flags

所有 v2 行为都应可逐步打开：

```text
mind_enabled
belief_enabled
preference_enabled
interest_enabled
curiosity_enabled
agenda_enabled
reflection_enabled
mind_planner_enabled
```

---

# 170. Shadow Mode


V2 的 Mind Influence 必须先经过 Shadow。

Shadow 阶段：

```text
真实 V1 Decision
+
V2 would-have-used MindSnapshot
+
V2 would-have-chosen disposition / relevance bonus
```

只记录差异，不改变实际 Action。

重点记录：

```text
would_disagree
would_silent
would_resume_agenda
would_ask_question
would_change_topic
retrieved_beliefs
retrieved_preferences
active_agenda
extra model calls
extra tokens
latency delta
```

禁止 Shadow：

```text
发送额外消息
创建真实 proactive
修改 V1 Action
执行 Tool
```

Mind 本身的确定性低风险状态写入可以在对应 Phase 单独开启；任何会改变用户可见行为的 Planner influence，应先 Shadow。

Shadow 的目标是回答：

> **如果今天打开 V2，它到底会让已经稳定的 V1 行为改变多少？**

# 171. Rollout

推荐：

```text
main admin
→ small private test
→ selected group
→ broader rollout
```

避免一次上线全部用户。

---

# 172. Observability Before Rollout

上线前必须能看：

```text
为什么产生这个 agenda
为什么改变 belief
为什么主动发消息
为什么选择 silent
```

只需要结构化标签。

不要保存 chain-of-thought。

---

# 173. Codex 实施原则

如果交给 Codex：

每个 Phase：

READ
→ PLAN
→ IMPLEMENT
→ FORMAT
→ TEST
→ REVIEW
→ FIX
→ RETEST
→ COMMIT

和 v1 相同。

---

# 174. Codex 禁止

不得因为文档写 Mind v2：

直接重构全部 v1。

发现 v1 缺接口：

优先：

新增最小 Port / Snapshot / Extension Point。

不要：

推倒重新设计。

---

# 175. v1 兼容测试


V2 合并前必须证明当前已完成的 V1 仍然成立。

至少覆盖：

```text
WorldEvent validation / trace
Attention MustHandle semantics
WorkingState bounded behavior
Memory scope isolation
OpenLoop lifecycle
Goal lifecycle
PlannerInput validation
DecisionDisposition serialization
ModelBackend boundary
ActionArbiter authorization / rate limit / idempotency
AffectState / RelationState validation
CoreServices fake/unavailable adapters
Proactive existing cooldown / candidate rules
InteractionCuesObserved deterministic path
structured stop_requested cancellation
Core provider repair / fallback
Person / Conversation data-erasure barrier
```

特别要求：

```text
Mind disabled
or
MindSnapshot::empty()
```

时：

> **系统必须能够退回 V1 兼容路径，而不是因为 V2 数据缺失就无法工作。**

这条是 V2 最重要的迁移安全网。

# 176. 最终 Architecture


```text
                        Existing Yunxi Core V1
                                  │
            ┌─────────────────────┼─────────────────────┐
            ▼                     ▼                     ▼
        WorldEvent            WorkingState          V1 Stores
            │                                           │
            ▼                                           │
        Attention                                        │
            │                                           │
            ├──────────────────────┐                    │
            ▼                      ▼                    │
      V1 bounded context       MindSnapshotProvider ◄───┘
            │                      │
            │                 ┌────┴───────────────┐
            │                 ▼                    ▼
            │             SelfModel          Belief/Preference
            │                 │             Interest/Question
            │                 └──────┬─────────────┘
            │                        ▼
            │                   InnerAgenda
            │                        │
            └────────────┬───────────┘
                         ▼
                    PlannerInput
                (V1 fields + MindSnapshot)
                         │
                         ▼
                     V1 Planner
                         │
                         ▼
                  DecisionDisposition
                         │
                         ▼
                   CognitiveIntent
                         │
                         ▼
                   ActionArbiter
                         │
                         ▼
                     ActionResult
                         │
                         ▼
                     WorldEvent
```

低频旁路：

```text
bounded recent events
+
Mind state
↓
Reflection
↓
ReflectionProposal
↓
Rust Consolidation
↓
Mind Stores
↓
next MindSnapshot
```

架构不变量：

```text
V1 owns runtime contracts
V2 owns mind state
Model proposes
Rust validates
Planner decides
Arbiter controls action
Reflection never directly sends
```

# 177. 最终 Definition of Done


完成 V2 必须满足：

```text
[ ] 当前 V1 公共契约不被“整理式重写”
[ ] WorldEvent / PlannerInput / DecisionDisposition / ActionResult 不被 V2 重复定义
[ ] Trace 继续使用 V1 TraceContext
[ ] AffectState / RelationState 继续使用 V1 实现
[ ] SelfModel 不复制实时 Action capabilities 作为第二真相源
[ ] Mind domain 完全平台无关
[ ] MindServices / MindSnapshotProvider 可被 fake
[ ] MindSnapshot bounded + versioned
[ ] Mind unavailable 时可回退 V1-compatible behavior
[ ] PlannerInput 只做 additive MindSnapshot 集成
[ ] Belief 有 confidence / stability / source / evidence
[ ] Preference 与 Belief 分离
[ ] Interest 有 long-term affinity 与 activation
[ ] Curiosity 不等于自动提问
[ ] OpenQuestion 与 OpenLoop 分离
[ ] InnerAgenda bounded + decay + cooldown
[ ] DecisionDisposition 复用 V1 已有 enum
[ ] MustHandle != MustReply
[ ] Reflection 低频
[ ] Reflection 不直接发送消息
[ ] LLM 不直接写 Mind Store
[ ] Consolidation 有 clamp / dedupe / version check
[ ] Episode 第一版不要求修改 V1 MemoryKind
[ ] private Person knowledge 不跨 scope 泄露
[ ] 不持久化无依据敏感属性推断
[ ] Shadow 在用户可见行为改变前完成
[ ] V2 不让每条消息额外调用一次大模型
[ ] V1 compatibility regression 全部通过
[ ] Mind disabled / empty 时系统仍能按 V1 工作
[ ] 复用 V1 InteractionCues / InteractionCuesObservedEvent
[ ] 不增加第二套 sentiment / gratitude classifier
[ ] structured stop_requested 不能被 Mind 覆盖
[ ] Provider repair/fallback 可在无 Mind 时继续工作
[ ] V2 不新增 WorldEvent::ReflectTick
[ ] Reflection 使用内部 ReflectionTrigger
[ ] MindDataErasure 覆盖 Person / Conversation scope
[ ] V1 data-erasure barrier 未完成前不得重新写入 Mind
[ ] Phase 7～14 与详细实施章节一致
```

完成这些后，V2 才算真正建立在“已经完成的 V1”之上，而不是把 V1 重新设计一遍。

# 178. 最终行为验收

完成 v2 后：

芸汐不应该只是：

```text
你说一句
→ 她答一句
```

而应该表现为：

```text
“我记得。”
“我在意。”
“我还没想明白。”
“这个我不同意。”
“这个你把我说服了。”
“我之前其实还想问你一件事。”
“现在好像不是说这个的时候。”
“这件事我之后还记着。”
```

这些表现都必须来自：

真实的持久状态和决策机制。

而不是：

在 prompt 中随机要求模型“表现得像有思想”。

---

# 179. 最重要的一句话

Yunxi Mind v2 的目标不是：

> 让模型模仿一个“有思想的人”。

而是：

> 让 Yunxi Core 真正维护一组跨时间持续存在、能够影响未来行为的内部状态。

如果：

```text
上一轮形成的 Belief
上一天产生的 Curiosity
过去保留的 OpenQuestion
当前仍激活的 InnerAgenda
```

不会影响未来 Decision，

那么这些模块只是装饰。

只有当：

```text
过去
真实改变
未来
```

Yunxi Mind v2 才算真正完成。



# Appendix A：当前仓库 V1 对齐表

本 V2 文档按当前 `yunshenya/kovi-bot` 的 V1 实现对齐。

当前 V1 已有：

```text
crates/yunxi-core/src/action.rs
crates/yunxi-core/src/arbiter.rs
crates/yunxi-core/src/attention.rs
crates/yunxi-core/src/event.rs
crates/yunxi-core/src/goal.rs
crates/yunxi-core/src/identity.rs
crates/yunxi-core/src/intent.rs
crates/yunxi-core/src/memory.rs
crates/yunxi-core/src/open_loop.rs
crates/yunxi-core/src/planner.rs
crates/yunxi-core/src/ports.rs
crates/yunxi-core/src/proactive.rs
crates/yunxi-core/src/runtime.rs
crates/yunxi-core/src/working_state.rs
```

V2 对这些模块的原则：

```text
action / arbiter
→ reuse

attention
→ reuse, Mind only provides salience/relevance inputs

event
→ reuse WorldEvent / TraceContext / InteractionCuesObservedEvent

goal
→ reuse

identity
→ reuse all canonical IDs

intent
→ reuse CognitiveIntent

memory
→ reuse Memory/MemoryScope; Episode first uses separate store

open_loop
→ reuse; never merge with OpenQuestion

planner
→ reuse Planner/ModelBackend/DecisionDisposition/InteractionCues;
   additive MindSnapshot only

ports
→ keep CoreServices stable;
   add companion MindServices

proactive
→ later consume InnerAgenda;
   do not rewrite proactive runtime first

runtime
→ reuse; Mind is not a second runtime;
   reuse current Person/Conversation data-erasure barrier semantics

working_state
→ reuse; MindSnapshot is separate bounded state
```

---

# Appendix B：V2 明确禁止的重复类型

V2 不得新建这些“看起来更现代”的替代类型：

```text
V2WorldEvent
MindWorldEvent
V2PersonId
MindPersonId
V2ConversationId
MindActionResult
MindAffectState
MindRelationState
MindDecisionDisposition
MindTraceContext
```

如果需要附加 Mind 信息：

```text
使用新字段
新 Snapshot
新 Proposal
```

而不是复制整个 V1 contract。

---

# Appendix C：未来 Shared Contracts 迁移策略

未来 V6～V10 如果需要把共享 ID / Trace / Privacy 等抽到独立 crate：

```text
那应该是独立的 architecture migration
```

不能把它绑在 V2 实施上。

届时原则：

```text
re-export
type-compatible migration
behavior freeze
tests first
```

V2 当前只需要：

> **把 Mind 正确地建立在现有 V1 上。**


# Appendix D：V2 开工前 Implementation Gate

按当前 V1 复核后，V2 可以开始实现，但先满足：

```text
Gate 1
V1 regression tests green

Gate 2
Mind disabled == V1 behavior

Gate 3
Mind data erase integrated with V1 barrier

Gate 4
No per-message second large-model call by default
```

推荐第一批 PR：

```text
PR 1
mind domain types + validation only

PR 2
MindServices / MindSnapshotProvider + fake implementation

PR 3
MindDataErasure + erasure race tests

PR 4
SelfModel / Belief persistence

PR 5
PlannerInput additive MindSnapshot + Shadow only
```

在 PR 5 以前：

```text
不改变真实回复行为
```

这样最大程度保护当前已经稳定的 V1。

# Conversation Concurrency Integration


## 1. Mind 与发送并发状态的职责边界

Yunxi Mind v2 不维护：

```text
Thinking
Prepared
Committed
Sent
Cancelled
Superseded
```

这些属于 V1 `ConversationCoordinator` / Outgoing Lifecycle。

Mind 只负责：

- Curiosity
- OpenQuestion
- OpenLoop-related cognitive state
- InnerAgenda
- Beliefs
- Preferences
- Interests
- Reflection / Episode

---

## 2. 新消息到达时的 Mind 更新顺序

如果当前存在尚未 `Committed` 的 PendingOutgoing，而用户新消息到达：

应先允许 Mind 更新相关内部状态，再由 Executive 基于最新 MindSnapshot 进行 revalidation。

例如：

```text
InnerAgenda:
“想知道用户面试结果”

Prepared proactive:
“你今天面试怎么样？”

New User Message:
“我面试过了！”
```

正确流程：

```text
New Message
→ V1 WorldEvent / existing semantic cues
→ Mind candidate update
→ OpenLoop resolved
→ Curiosity resolved
→ OpenQuestion resolved if applicable
→ InnerAgenda updated
→ latest MindSnapshot
→ Executive revalidates PendingOutgoing
→ Supersede / Rewrite / Cancel
```

禁止：

```text
Mind 已经知道答案
→ 仍发送旧问题
```

---

## 3. Mind 不直接执行 Outgoing 决策

Mind 不应直接：

```text
send
cancel
commit
withdraw
```

Mind 只改变：

```text
“现在我知道什么 / 在意什么”
```

Executive 决定：

```text
旧 PendingOutgoing 是否仍值得发
```

Core 决定：

```text
是否还能安全 commit
```

---

## 4. Curiosity / OpenQuestion Collision

如果一个 PendingOutgoing 本质上是为了满足 Curiosity：

```text
Pending:
“你为什么换工作？”
```

而新消息已经自然回答：

```text
“主要是因为上一份工作太远了。”
```

则：

```text
Curiosity → Resolved
Pending → Superseded / Rewrite
```

不要继续机械追问。

---

## 5. OpenLoop Collision

如果：

```text
OpenLoop:
FollowUp interview
```

而用户在主动 follow-up 发出前先报告结果：

```text
OpenLoop → Resolve
Agenda item → Resolve / Drop
Pending proactive → Supersede
```

---

## 6. Reflection 与 Collision

Message Collision 本身可以作为轻量 Episode candidate，但不应每次都进入长期记忆。

只有：

```text
salience high
or
conversation meaning changed
```

才进入 Reflection。

---

## 7. 测试补充

至少增加：

- Curiosity resolved before pending question commit
- OpenQuestion resolved before pending question commit
- OpenLoop resolved before proactive commit
- InnerAgenda changes affect revalidation
- collision 不导致重复建立 Curiosity
- stale PendingOutgoing 不写错误 Episode

---

## 8. 兼容性原则

本补丁不得：

- 删除 V2 原有 SelfModel
- 删除 Belief / Preference / Interest
- 删除 Curiosity / OpenQuestion
- 删除 InnerAgenda
- 删除 Reflection / Episode / Consolidation
- 改变原有 Phase 顺序语义

它只增加：

> **Mind 状态在会话竞争发生时如何先更新，再提供最新 Snapshot 给 Executive。**
