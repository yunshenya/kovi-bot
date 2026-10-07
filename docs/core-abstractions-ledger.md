# Core 抽象收口台账：知觉 / 表达 / 作为 / 承诺 / 沉默

> **状态：** 台账 · 2026-09-17 · 追加式执行台账，行号与模块位置按写入当时；最新状态看文末，现状见 yunxi-core-boundary.md

**这份台账是给"下一个对话"用的执行计划，不是设计散文。** 它记录 2026-09-16 我们关于
`ActionCapability` 的讨论结论、已核实的现状与硬约束，以及分步迁移方案。执行时请逐步
核对"现状"一节的行号——代码会漂移，台账里的事实要重新验一遍再动手。

## 0. 起点：一句话

> Core 目前对外的抽象收成五个：**知觉、表达、作为、承诺、沉默**，命名也改成这几个。

发起时的原始问题：*"如果之后有一个类似 send message 这样的工具，是不是又要重新写一个
分支了，而不是泛化？"* —— 是的，会。这份台账就是要把那个轴换掉。

---

## 1. 五个抽象的**类别**（先看这张表，它防的是重复犯同一个错）

**先说范围**：这五个是 Core 的**接口面**（进什么、出什么、改什么、以及不做什么），
**不是"她这个人"的完整模型**。情绪、关系、记忆、时间感、习惯、人格都在别的子系统里
（Mind / affect / relation / temporal …）。把它们当成完整的人模型会误导后续设计——例如
试图把情绪塞进"表达"。**改的是接口的词表，不是她的全部。**

把五个平铺成"五个动作变体"就是把 `StartCall` 的错误放大五倍。它们的类别不同：

| 抽象 | 是什么类 | 方向 | 谁的载体 |
|---|---|---|---|
| **知觉** | 输入 | 进 | `WorldEvent` + 注意力（`AttentionSystem`） |
| **表达** | **对外动作** | 出 | 目标（本会话 / 某人 / 某处）× 媒介（文字 / 语音 / 图片 / 电话）× 内容 |
| **作为** | **对外动作** | 出 | 宿主声明的能力名（今天的 `UseTool`，已经是泛化的模板） |
| **承诺** | **Core 自己的状态** | 内 | 未结之事 / 目标 / 提醒（走状态更新通道）。**注意**：情绪、关系、话题是**状态**不是承诺——见下方注记 |
| **沉默** | 输出为零 | — | 不是动作，是"没有表达、没有作为" |

所以 `ActionCapability` 的终态是 **`Speak` + `Act` 两个**；承诺走状态通道（不是动作）；
知觉与沉默本来就不在动作枚举里。

**但"承诺"这个标签目前偏宽，是误名**（2026-09-16 写台账时发现，需要在下一轮定）：

```rust
pub enum StateUpdateProposal {          // 今天承诺类的唯一通道
    Affect(AffectState),                // 情绪  ← 是"状态"，不是承诺
    Relation(RelationState),            // 关系  ← 是"状态"，不是承诺
    SetTopic { .. },                    // 当前话题 ← 是"状态"，不是承诺
    ConversationDirective { .. },       // 她下次何时再说话 ← 更像"未来行为的指令"
    ResolveOpenLoop { .. },             // 未结之事 ← 这个才是承诺
    DeferOpenLoop { .. },               // 把未结之事推后 ← 也是承诺
}
```

按语义细分，这里至少有三类：**状态**（情绪/关系/话题）、**承诺**（未结之事；宿主侧的提醒与
Agent Run 也是承诺，只是走声明）、**未来行为指令**（`ConversationDirective`）。
所以**"五个"这个数字本身有两条路，必须选一条**：

- **路 A**：把"承诺"放宽成"改她自己"（自省面），六个变体都归它。名字松，但数字保持五个。
- **路 B**：承认"状态"与"承诺"是两个类别 → **就是六个**：知觉、表达、作为、状态、承诺、沉默。

我倾向 **路 B**（"她现在的状态"和"她答应过的未来"是两种东西，混在一起会让"承诺"这个
概念没法用来推理——而 `ProactiveMotive::FollowUp`、未结之事、提醒恰恰都需要它准确）。

### 1.1 任何"新东西"先过这四个问题

这是本台账的可复用判据，也是 `StartCall` 那次错误的补救：

1. **它是朝外的吗？** 是 → 它是 `Speak` 或 `Act` 的**数据**，不是新变体。
2. **它改的是 Core 自己的状态吗？** 是 → 走承诺（状态更新）通道。
3. **它有独有语义吗**（档位豁免、专属协议门、专属授权位）？有 → 那是**属性**，不是**种类**。
4. **它只是新媒介或新落点吗？** 是 → 只加数据 + 一条声明。

四条都过不了，才考虑动 Core 的类型。

---

### 1.2 判据：**载荷语义归谁** → 决定 Core 的介入程度

"表达 vs 作为"不是"说什么 vs 做什么"，而是**谁拥有载荷的语义**。类型里就写着：

```rust
// 表达：Core 认识形状
SendMessageAction { conversation_id: ConversationId, content: MessageContent, reply_to: Option<MessageId> }
// 作为：Core 只认识一个名字 + 一条声明
ToolAction        { tool_name: String, input: String, scope: ActionScope }   // input 是不透明 String
```

**这条判据决定 Core 能介入多少**——也就是整个抽象值不值得的关键：

| | Core 能管什么 | 靠什么管 | 管不到什么 |
|---|---|---|---|
| **表达** | 目标、内容、是否本轮产出、记账、档位豁免 | Core **自己的类型** | ——（判断力**完整**） |
| **作为** | 授权、声明效果（档位）、收到结果 | 宿主的**声明** | 目标与语义 → **必须在效果边界由宿主复核**（`revalidate_tool_effect` 就是这件事） |

推论，都要当规则用：

- **规则 A**：Core 必须对"目标或内容"有判断力的 → 必须是**表达**；只能授权和路由的 → **作为**，
  并接受"细节委托给宿主复核"。
- **规则 B**：**表达侧的安全性自足**（内容由 Core 自己 typed，不依赖宿主）；**作为侧的安全性
  等于声明的诚实度**（宿主把 `Outbound` 谎报成 `ReadOnly`，档位防线就没了）。
  两侧这个不对称是本质的，不是缺陷——但必须写下来，否则"新东西默认归哪"会变成看方便。
- **规则 C**（防垃圾桶）：声明很便宜，于是所有难的都容易被塞进"作为"，Core 的 typed 表面
  随之萎缩、她的判断力退化成"转发给宿主"。**Core 必须对目标或内容有判断的，不许图省事
  走作为。**

### 1.2.1 判据怎么强制：**照搬仓库已有的两半机制**，别指望文档

"Core 必须对目标或内容有判断的才配表达"这条判据，写在文档里是挡不住人的。仓库里已经有
现成的强制手段，**照搬**即可——它是**两半**，缺一半都不行：

**第一半：无 `_` 兜底的 match（编译器逼你决定）。** 现成范例在宿主的
`plugins/model/src/model/tool_access.rs`（`BuiltinTool::write_scope`）：

```rust
/// 这个 `match` **故意不留 `_` 兜底**：新加一个内置工具时编译器会在这里拦住，
/// 逼着人当场判一遍"它的副作用波及到谁"。留兜底看着省事，但无论兜到哪一档都是错的
/// ——兜到只读，一个没人审过的写工具就会在工具结果之后被放出去；兜到对外写，一个
/// 纯查询工具会在试跑里莫名其妙地消失。
fn write_scope(self) -> WriteScope {
```

Core 侧已经有同样的东西：`arbiter.rs:1401` 的 `capability_for` 与 `permits` 都列全了每个
变体、没有 `_`——**加一个动作变体会编译失败，逼着人当场判"它是表达还是作为"**。

**第二半：配对测试，逐项钉住决定（决定错了会红）。** 范例是同一文件里的
`write_scope_policy_requires_explicit_safe_annotations_and_builtin_review`：**每一个工具
一行断言、附一句理由**（"「只影响本人」与「对外可见」必须分开"…）。

**两半分工不同，别混：**
- 无兜底 match 只保证"有人**做了**决定"，不保证决定**对**；
- 配对测试才能抓住"编译得过但归错了档"。
- 两半都过不了"有人把测试改成迎合错误行为"——但那时他必须**把预期写下来**，
  这正是评审能抓住的东西。**这是这个机制的诚实上限**，不要假装它更严。

**Core 现在只有一半**：`capability_for` / `permits` 无兜底（第一半有了），但**没有**一条
逐变体钉住"动作 → 能力 / 授权位"的测试（第二半缺）。补上它应该是第一步的一部分。

**新的检查点放哪：**
- **Core**：动作的**分类点**（"这是表达还是作为？它有哪些属性？"）用无兜底 match，
  注释直接指向本台账 §1.2；
- **宿主**：新工具已有 `write_scope`（无兜底）与 `result_may_carry_foreign_text`
  （**默认不可信**——机制不同，是有意的 fail-safe，不是遗漏）；
- 两边都配一条逐项测试。

### 1.2.2 媒介也是宿主声明的（2026-09-16 解耦，用户提醒"Core 不能耦合任何一个 host"）

§1.2 的判据在**媒介**这条轴上当时只做了一半：`SpeakMedium` 是 Core 的封闭枚举
`{Message, Call}`，而 `Call` 是**宿主能力**——四条证据：

1. Core **生产代码从不构造** `Call`（`runtime.rs` 四处全是 `Message`），媒介由宿主的
   `proactive_chat` 决定；
2. Core 对 `Call` 的全部认知是**两条规则、三行代码**（"会响的必须有被叫"、"只能出声的
   不能带图"），其余 60 处引用都在测试里；
3. 对比 `Message`：Core 有全套 typed 知识（`MessageContent` 的附件/`voice`/`sing`/`sticker`、
   引用关系、投递结果语义）。**这个不对称才是判据**——Core 并没有把通话当"普适媒介"，
   它只是一个透传的名字；
4. 代价：下一个媒介（视频通话/弹窗/屏幕显示）都要改 Core，而 `SpeakMedium` 在 Core 里
   有 62 处引用。

**这和我删掉的 `StartCall` 是同构的**：删掉了一个"通话"的**能力变体**，重构又在**媒介**
这一层把"通话"加了回来——同一个错误换了一条轴，而这条轴是 Core 的对外接口，比能力变体更要紧。

**现在**：`SpeakMedium::{Message, HostDeclared(HostMedium)}`。`Message` 留着（Core 自己
typed 的那一个）；其余媒介是 `HostMedium { name, rings_peer, speech_only }`——宿主声明
名字与属性，**Core 拥有属性意味着什么**（会响 ⇒ 目标必须是人；只能出声 ⇒ 不能带图/表情/唱歌）。
加一个新媒介因此只动宿主一个文件（`plugins/model/src/yunxi/host_mediums.rs`），Core 零改动。

两个实现决定值得记住：

- **属性放动作上、不查能力快照**：`SpeakAction::validate()` 与上下文无关，而反序列化也会
  走到它（本仓规矩："反序列化不能比意图路径宽松"）。放快照就要把校验拆成两层，且反序列化
  那条路会漏掉"媒介与内容配不配"。宿主声明自己的媒介属性，与它声明工具 `effect` 是同一套
  信任模型。
- **宿主按自己的媒介名分派投递**（`is_call`），**不**按 Core 的 `rings_peer`：后者是 Core
  判"要不要要求一个人作为目标"用的。按 `rings_peer` 分派的话，哪天宿主再加一个"会响但走
  另一条路"的媒介（视频通话）会错误地走进拨号通道。

### 1.3 知觉侧是**同一个问题**，而且已经落盘

`EventType`（`crates/yunxi-core/src/event.rs:977`）是个封闭枚举，**没有任何宿主扩展点**：

```rust
// 当时（2026-09-16 上午）的形态；`CallEnded` 当天晚上随通话种类一起删掉了，见 §15。
pub enum EventType { MessageReceived, ..., CallEnded, IdleTick, MaintenanceTick, HostStarted, HostStopping }
```

不用推演——**2026-09-16 加 `CallEnded` 时亲手走过同一串流水线**（commit `4ffa137`）：
`WorldEventKind` 变体 + `EventType` 变体 + `event_type()` 映射 + 注意力档 +
`baseline_disposition` + 路由解析 + 提示词分支 + 落盘取值。**与 `StartCall` 同构的 6–8 处。**

所以：**`StartCall` 不是偶发失误，是"封闭枚举"这个设计在输入与输出两侧各犯了一次。**
只改输出侧等于只做了一半。对称的形态：

| | 种类（**宿主声明**） | 类别/属性（**Core 拥有**） | Core 的介入 |
|---|---|---|---|
| **知觉** | 宿主声明的事件种类（"电话结束了""构建失败""传感器触发"） | Core 拥有：注意力档（忽略/观察/关注/必办） | 按**属性**决定要不要花一轮，不认识每种 kind |
| **表达** | 宿主声明的通道与媒介 | Core 拥有：目标、内容、是否本轮产出 | 完整理解 + 记账 |
| **作为** | 宿主声明的能力 | Core 拥有：声明效果、授权 | 授权 + 档位；细节宿主复核 |
| **承诺** | 宿主声明的提醒/存储 | Core 拥有：目标、未结之事的语义 | Core 自己的状态 |
| **沉默** | —— | Core | 无动作 |

第一行是重点：今天"这个事件值不值得花一轮"是 Core **认识每一种 kind** 才算出来的
（`AttentionSystem::evaluate` 的 match）。对称之后应该由**声明的属性**决定，就像输出侧
"这个工具能走多远"由声明的 `effect` 决定。那样加一个新事件种类就是加一条声明。

**"Core 拥有注意力档"的确切含义**（2026-09-16 落地时定，因为这一行有歧义）：Core 拥有
**这四档本身**——它们的名字、语义与后果（哪一档会花一轮规划）；**由宿主声明它的种类落在
哪一档**，和输出侧 `effect` 由宿主声明是同一件事。所以"宿主声明种类 / Core 拥有档位"不
矛盾：宿主给值，Core 给含义。写在载荷里而不是写在一张注册表里，是因为那样没有"未声明"
状态可漏——构造一个宿主事件就必须带上声明，正合 §1.2.1 要的"逼人决定"。

**额外约束**：`EventType` 的取值**已经在落盘数据里**（`yunxi_expectations.expected_event`，
且 `expires_at` 可为 NULL）。知觉侧一旦改成宿主声明，必须回答"历史取值怎么读"（见 §5.2）。

## 2. 为什么改：三条已核实的证据

### 2.1 `StartCall` 是这条流水线的证明

2026-09-16 我给"她能打电话"加了 `ActionCapability::StartCall`，然后**全部拆掉**
（commit `f2b3e13`）。加的时候改的是：

```
arbiter.rs  枚举变体 + as_str + capability_for + AuthorizationPolicy 字段
            + allow_* + allow_all/deny_all + permits 分支 + EnvironmentCapabilities::all()
宿主        capabilities()
```

而同样的功能用**工具**实现只需要在宿主写一个 `ToolDefinition` + 几个 `scope`/`schedule`
分支——Core 那侧的 `declared_effects` 是通用的。**这就是"轴的选错了"的实证**：能力枚举
按"她做的每一件事"开变体，于是每加一件对外的事都要动 Core。

并且它**零独有语义**：核过之后它唯一的活消费者是一个可以改问"工具声明了吗"的闸门。

### 2.2 "表达"今天被拆成五套机制

| 机制 | 归属 | 档位 | 落点 |
|---|---|---|---|
| `SendMessage`（回复） | **能力** | **豁免** | 本会话 |
| `ReachOut` | **能力** | **不受约束**（见 §6.1） | 某人（`ReachOutMedium::Call` 是电话） |
| `group.message.send` | 工具 | 受约束 | 别的群 |
| `private.message.send` | 工具 | 受约束 | 别人 |
| `call.start` | 工具 | 受约束 | 本会话那个人（电话） |

五套机制里做的事是同一件：**把某个东西说出来，给某个目标，用某种媒介**。它们之所以
分裂，是因为枚举按"落点"开变体。**同一个"打电话"在两条路上档位待遇不同**
（`reach_out` 不受约束、`call.start` 受约束，见 §6.1）——这就是分裂的代价。

（`message.recall` 不在上表：它是"表达的逆"，按 §1.2 的判据归**作为**——Core 只需授权
与路由，不需要理解内容语义。）

### 2.3 "承诺"有两套通道

```
StateUpdateProposal:  Affect / Relation / SetTopic / ConversationDirective
                    / ResolveOpenLoop / DeferOpenLoop     ← 已有一套
ProposedAction:       CreateOpenLoop / ResolveOpenLoop
                    / StartGoal / CancelGoal              ← 又来一套
```

核实过（2026-09-16，可复现）：

```bash
for v in send_message reach_out use_tool create_open_loop resolve_open_loop start_goal cancel_goal; do
  printf '%s: ' "$v"
  grep -rc "CognitiveIntent::$v\|ProposedAction::$v\|::$v(" \
    plugins/model/src/yunxi/core_model.rs plugins/model/src/yunxi/delivery.rs \
    plugins/model/src/proactive_chat/mod.rs | paste -sd+ | bc
done
# send_message: 1   reach_out: 1   use_tool: 7
# create_open_loop: 0   resolve_open_loop: 0   start_goal: 0   cancel_goal: 0
```

宿主**一次都没有**构造过那四个承诺类动作。它们是 Core 内部记账，而同一批语义在
`StateUpdateProposal` 里已经有了。

---

## 3. 现状（2026-09-16 核实，动手前重验）

- `ActionCapability`（`crates/yunxi-core/src/arbiter.rs:39`）：`SendMessage` / `ReachOut` /
  `UseTool` / `CreateOpenLoop` / `ResolveOpenLoop` / `StartGoal` / `CancelGoal`。
- `ProposedAction`（`action.rs:782`）：上面七个各一个变体 + `Noop`。
- `CognitiveIntent`（`intent.rs:28`）：同样七个 + `Noop`，带手写 Wire 枚举（`deny_unknown_fields`）。
- `ActionDescriptor`（`arbiter.rs:73`）：`capability` / `allowed_scopes` / `tool` /
  `effect` / `may_carry_foreign_text`。**`ActionDescriptor::tool(...)` 里 `capability` 恒为
  `UseTool`**，工具名放在 `tool` 字段——工具那条路已经是泛化的。
- `EffectScope`：`ReadOnly` / `UserScoped` / `Outbound`。它把两个轴混在一起：
  "读还是写" 与 "波及多远"。
- 档位检查**只有两处**，且**两处都被 `if let ProposedAction::UseTool(_)` 守着**：
  `arbiter.rs:1034`、`runtime.rs:1822`。档位只卡工具。
- `AuthorizationPolicy`（`arbiter.rs:304`）：七个能力各一位 `allow_*`，
  外加 `allowed_actors` / `allowed_people` / `allowed_conversations` / `owner` / `admin_override`。
- `DecisionDisposition`（`planner.rs:993`）：`Reply` / `Silent` / `Defer` / `ReactOnly` /
  `AskQuestion` / `ChangeTopic` / `ResumeAgenda` / `SpecialAction`。
- `TurnReport.delivered_replies`（`driver.rs:65`）：Core 侧"这一轮她说了什么"的账。

---

## 4. 目标形态（建议的标识符，待定名）

| 抽象 | 建议标识符 | 取代 |
|---|---|---|
| 知觉 | `Perception`（宿主声明种类+属性，Core 拥有注意力档） | **不取代任何东西——今天它和输出侧是同一种病**，见 §1.3 / 第六步 |
| 表达 | `Speak` / `SpeakAction` | `SendMessage` + `ReachOut` |
| 作为 | `Act` / `ActAction` | `UseTool` |
| 承诺 | `Commitment` + 只留 `StateUpdateProposal` | 四个动作变体 + 两套通道 |
| **状态**（**待定**，见 §10 第 13 条） | 若走"路 B"则单列：`State` | 今天混在 `StateUpdateProposal` 里 |
| 沉默 | `Silence` | `Noop` + `DecisionDisposition::Silent` |

`Speak` 的载荷建议：`target`（本会话 / 某人 / 某处）× `medium`（`Text` / `Voice` / `Image` /
`Call`）× `content` × **`is_turn_output: bool`**（见 §6.2）。

**这张表的行数取决于 §10 第 13 条**：选"路 A"（承诺泛指"改她自己"）就是五行；
选"路 B"（状态与承诺分开）就是六行。**先定那个，再定名。**

---

## 5. 硬约束：**改名会撞上落盘数据**

这是这份台账里最要紧的一节。改枚举名不只是代码改动。

### 5.1 数据库 CHECK 约束里硬编码了能力名（红线②）

`plugins/model/src/yunxi/delivery_ledger.rs:241`（CHECK 在 249） 建的表：

```sql
action_kind      TEXT NOT NULL CHECK (action_kind IN ('send_message', 'reach_out')),
target_kind      TEXT NOT NULL CHECK (target_kind IN ('conversation', 'person')),
status           TEXT NOT NULL CHECK (status IN ('prepared','committed','sent','unknown','failed')),
```

表名 `yunxi_action_delivery_ledger`，**是活表、有数据**。`send_message` / `reach_out` 这两个
取值同时来自代码（`DeliveryActionKind`）。改名的代价是：
`ALTER TABLE ... DROP CONSTRAINT` + 回填 + `ADD CONSTRAINT`——属于五类红线里的
**数据库迁移**，必须单独审批、单独一步、有回滚脚本。

顺带注意：`target_kind IN ('conversation','person')` **已经就是"表达"的目标轴**——
数据模型比代码更早承认了这件事。

> **2026-09-16 执行第五步时核实出的一条，反过来推翻了这一节的前提：这里的取值不该改名。**
>
> `DeliveryActionKind` 的拼写**不只是这一列的值**，它还是
> `FingerprintEnvelope` 的 JSON 字段，而那份 JSON 的 SHA-256 就存在
> `envelope_fingerprint` 里，是**跨重启的重放屏障**（`row_matches_attempt` 要比对
> 指纹与列值，不一致就 `EnvelopeConflict`、不可重试地拒发）。所以：
>
> - 改一个字母 ⇒ 生产库 1997 行历史（`sent` 1687 / `unknown` 193 / `failed` 117）
>   算出来的指纹全部对不上 ⇒ 任何重放都被判成"另一个信封"而拒发；
> - 而且**指纹无法重算**：哈希输入里有 `content`，而正文刻意不落盘
>   （"The plaintext content is deliberately absent"）；
> - `send_message` 与 schema 版本号 `yunxi-qq-delivery-envelope-v1` 自建表以来从未
>   变过（`git log -S` 只有 `b2f7e2f` 一次提交），所以历史行的输入可以确定。
>
> **结论：这是一份持久化的哈希输入，不是可以随便改的名字。** 想统一词汇要改别处
> （Core 的动作轴、决策记录、能力枚举），这一列保持冻结，并由
> `the_delivery_fingerprint_input_is_frozen` 逐字钉住。于是"第五步需要数据库迁移"
> 这个前提也就不成立了——见 §13.2 第九步。

### 5.2 JSONB 里存了会被改名的枚举

| 表 / 列 | 存的内容 | 风险 |
|---|---|---|
| `yunxi_decision_records.record` (JSONB) | `DecisionRecord { disposition: DecisionDisposition, selected_action: Option<DecisionActionKind>, .. }` | 改名即老记录读不出。**有 `expires_at`**，可倚赖过期 |
| `yunxi_expectations.expected_event` / `.payload` (JSONB) | `PlanExpectation::ExpectEvent { event_type: EventType, .. }` | `EventType` 取值已落盘（**全库唯一落盘 `EventType` 的列**，§15）。**`expires_at` 可为 NULL**（可长期存活）→ 改这个枚举的取值会影响长期存活的期望，不能只靠过期 |
| `yunxi_plans.payload` (JSONB) | 计划载荷 | 需查是否含动作种类 |
| `yunxi_executive_snapshots.snapshot` (JSONB) | 执行态快照 | 需查是否含期望/计划 |

### 5.3 已核实**不会**受影响

- `ActionCapability` / `ProposedAction` / `CognitiveIntent` / `DecisionPlan`：全仓库
  **没有任何 sqlx / redis 写入**它们（`grep -iE "sqlx|query!|redis|INSERT"` 为空）。
- **能力快照不落盘**：每轮现建（`bridge.rs` 里 `adapter.capabilities()` →
  `ActionArbiterConfig::with_capabilities(...)`），没有 store/save/load。
  所以**删**一个能力变体是安全的（`StartCall` 那次已按此核实）。

**结论**：删变体安全，**改名不安全**。所以"改名"必须是最后一步，且与数据库迁移同批审批。

---

## 6. 不能破的不变量

### 6.1 回复必须永远发得出去

"她读过外人文字之后，仍然必须能回答正在跟她说话的人"——今天这条**隐式**地靠
"档位只检查 `UseTool`"实现（`runtime.rs:1822` 那段注释写明了意图：
*"may still read and may still change its own person's state, but must not speak in her name"*）。

重构后这条必须有**名字**，不能继续靠"恰好只检查了某一种动作"。同时要修一处现存不一致：
**`ReachOut` 走的是 `ProposedAction::ReachOut`，因此完全不受档位约束**，而同样"打电话"
走 `call.start` 时就受。今天不可达（`reach_out` 只有宿主 `proactive_chat` 会构造，模型
不能提出 `ReachOut`；那条路是定时器 + 记忆生成话题，不读外人文字），但形状上不一致。

### 6.2 Core 必须知道"这一轮她说了什么"

`TurnReport.delivered_replies`、`directive=Wait/Continue`、turn shape 分析都依赖它。
**这就是我不建议把回复做成普通注册表工具的理由**（详见 §9）。回复是 `Speak` 的一个
实例（目标＝本会话），"是本轮产出"是它的**属性**。

### 6.3 表达的目标集**若封闭，病就搬到目标层**

桌面通知 / TTS / 屏幕输出**没有 `ConversationId`**。两条路，必须选一条并写下来：

1. 目标集是 Core 知道的**有限枚举**（`Conversation | Person | Channel`）——表达仍然是 typed 的，
   但每出现一种新通道就要动 Core：**这是 `StartCall` 的错误在目标层的复刻**；
2. 或者这类输出只能走"作为"——**那么"回复"在某类宿主上就变回工具，"本轮说了什么"的记账
   分裂成两套**（正是 §9 反对"回复即工具"的理由在新宿主上重演）。

倾向：目标集**限定在 Core 真正会推理的东西**（本轮所属的会话、以及人），其余一律走"作为"；
将来要扩，也必须是一次**有理由的 Core 改动**，而不是默认行为。

### 6.4 两套契约 = 两套失败语义

表达失败 = **她什么都没说**（对外表现是沉默）；作为失败 = **她报告一次失败的动作**。
两者不能混。而今天 `ActionPortOutcome` 把两者塞在一个枚举里，载荷形状都不同：

```rust
Delivered { external_reference, message_id, conversation_id }   // 表达形状
DeliveryIndeterminate { reason, conversation_id }                // 表达形状
ToolCompleted { operation, output }                             // 作为形状
ToolFailed { operation, error_category, detail }                // 作为形状
Deferred { reason }                                             // 两者共用
```

这不是必须改的 bug，但它是一个**症状**：两个契约今天共用一个出口类型。收口时要明确
"哪种动作产出哪种结果"，别让"沉默"和"报错"在某个分支上等价。

> **已收口（2026-09-16）。** `ActionPortOutcome` 现在是
> `Expression(ExpressionOutcome) | Act(ActOutcome) | Deferred { reason }`：
> 表达只有 `Delivered` / `DeliveryIndeterminate`，作为只有 `ToolCompleted` /
> `ToolFailed` / `Indeterminate`，而 `Deferred` 按上面那张表的原话留在顶层——两种
> 契约共用**且含义完全相同**（没有执行、没有副作用、没有跨过边界），复制成两份
> 只会让人以为它们不一样。
>
> 两件事因此变成机制而不是措辞：① `ActionArbiter::dispatch_at` 在解读结果之前先查
> `ActionPortOutcome::belongs_to(action)`，宿主答非所问时**记终态 Failed、返回不可
> 重试的端口错误**——既不算成功也不算平台报错；② 终态由**契约**决定而不是由"哪些
> 变体碰巧长这样"决定，`Deferred`、表达的不确定、作为的不确定各有各的说法。
> 作为侧因此第一次有了自己的"结果未知"（`ActOutcome::Indeterminate`），事件类别名
> 也从 `delivery_indeterminate` 改成它自己的 `tool_indeterminate`——**工具超时不再
> 冒用投递的说法**。
>
> **再进一步（同一次收口的第二步）：错配现在在类型上写不出来。** 当时那版还留着
> 运行时的形状校验，因为端口只有一个 `execute(&ProposedAction)`。现在端口是两个
> 方法：
>
> ```rust
> fn execute_expression(&self, &SpeakAction) -> ExpressionPortFuture   // 只回 ExpressionOutcome
> fn execute_act(&self, &ToolAction)          -> ActPortFuture          // 只回 ActOutcome
> ```
>
> 共同的"此刻不行"由 `PortAnswer::{Outcome, Deferred}` 承载（泛型在外，`Deferred`
> 仍只有一份）。分流点是唯一的 [`ProposedAction::port_call`]，无兜底 match；
> **把一份表达的结果交到作为那一侧不是"写错了"，是没有语法能写**——试过，编译错误
> 是 `E0308 mismatched types`（见 §13.2 第八步的变异记录）。运行时的形状校验因此
> 删掉了：不可能发生的事不需要判据，留着它还多一条测不到的路径。

### 6.5 "作为"不能变成垃圾桶

见 §1.2 规则 C。这条**不能靠类型防**——只能靠判据写下来 + 评审时问一句。
它是这次重构最大的风险，而且是文化性的，不是技术性的。

### 6.6 别动的那些

- 宿主侧的回复协议：气泡切分、`[[VOICE]]` / `[[SING]]` / `[[STICKER]]` 标记、
  `reply_action` 的 @ / 引用 / 条数契约、沉默与空回复修复、语义解析与围栏。
- 工具侧：未声明工具 fail-closed；档位收窄；`may_carry_foreign_text`。
- 电话侧：只拨名单内的人、如实回报 AVSDK 回执（不假装成功）、三道闸门默认放开但生效、
  开场白与通话知觉（`qq.call.ended`，宿主声明的那种）。
- 投递侧：幂等键语义、投递账本的状态机、`prepared_outgoing` 竞争处理与路由复核。

---

## 7. 迁移计划（六步：①–④ 必做，⑤ 可选，⑥ 独立）

**接手须知**：①–⑤ 是**输出侧**，⑥ 是**知觉侧**（独立决定）。每步一个语义完整的提交、
单独可回滚；不要把它们合成一次大改。**第一次提交应该是第一步。**

### 本次执行方向（来自用户 2026-09-16）

1. **结构上走最佳实践**，不要以"改动最小"为由保留错的结构。开放问题（§10）一律选
   最佳实践那一侧；**若最佳实践会改变对外行为，允许改**，但必须**单独一步、单独提交**，
   并在报告里单独列出"改了什么行为、谁受影响、怎么回滚"。
2. **给她的权限取最大**：任何涉及"她能做什么 / 能对谁做"的取舍，取宽的那一侧。
   具体三条：
   - **三道外呼闸门（静默时段 / 每日上限 / 最短间隔）保持默认放开，本次不启用**——
     那是用户明确的选择，不是漏项，别顺手打开；
   - 不要新增她没要求过的限制（新的限额、新的白名单、新的"仅管理员"）；
   - 但**不得以"给她更多权限"为名放宽下面 §7.1 那三条完整性边界**。
3. 因此第一步里"`ReachOut` 绕过档位"那处，**按"把豁免写成显式属性"处理，不按"把 ReachOut
   也纳入档位"处理**——后者是收紧她的权限，而且 §6.1 已经论证它在可达路径上不带来安全收益
   （`reach_out` 只有宿主定时器会构造，那条路不读外人文字）。要的是"有名字的豁免"，
   不是"多一道闸门"。

### 7.1 三条**不是权限**的边界（不得为"最大权限"或"最佳实践"放宽）

这三条保护的是**她被第三方文字操纵**的风险，不是"我们对她的信任程度"。放宽它们不等于
给她更多自由，等于给注入她上下文的人更多自由：

1. **未声明的工具 fail-closed**（`arbiter.rs` 里"tool is not declared by this host"那条）；
2. **效果档位**（读过外人文字之后不得对外动作）——但表达/本轮产出按第 3 条**豁免**，
   这正是"显式化"要写下来的东西；
3. **`result_may_carry_foreign_text` / `write_scope`**：新工具的默认必须仍是"不可信 /
   有副作用"，不许改成默认放行。

### 第一步：属性显式化（无对外行为变化）

> **状态：✅ 已完成。** 改动：`EffectScope` 从三档枚举拆成 `Access { Read, Write }` ×
> `Reach { Own, ThisConversation, Elsewhere }` 两个轴 + `ProposedAction::classify()`
> 分类点（无兜底 match，带 `is_turn_output`）；§1.2.1 缺的第二半（逐变体配对测试）已补。
> 对外行为无变化。变异验证 5 处、全绿；记录见 §13.2。

把"波及范围"和"是不是本轮产出"变成显式属性，而不是靠"是不是 `UseTool`"隐式表达。

今天的 `EffectScope { ReadOnly, UserScoped, Outbound }` **把两个轴揉在一起**——它自己的文档
注释写着"deliberately about *reach*"，可 `ReadOnly` 根本不是"波及范围"，是"有没有副作用"：

- **有没有副作用**：`ReadOnly` vs 有副作用
- **波及多远**：`UserScoped`（只她自己）vs `Outbound`（对外）

拆成两个轴（建议 `Access { Read, Write }` × `Reach { Self, ThisConversation, Elsewhere }`），
再加"是不是本轮产出"（`is_turn_output: bool`）。

**两个实现上的坎，必须先知道：**

1. **它今天是靠全序工作的。** `EffectScope` derive 了 `PartialOrd, Ord`，档位检查写的是
   `effect > ceiling`（`arbiter.rs:1034`、`runtime.rs:1822`）。拆成两个轴之后这就不是
   全序而是**偏序**，`>` 不再成立，两处检查都要改成**逐轴比较**。
2. **必须保住"只读工具永不被档位拒"**：今天 `ReadOnly < UserScoped ≤ ceiling` 恒真，
   所以查询类工具从来不会因为档位消失。拆轴时这条要显式测。

**顺带把 §6.1 那处豁免写成显式属性**——注意方向：是"给豁免一个名字"，
**不是**"把 `ReachOut` 也纳入档位"（后者是收紧她的权限，且 §7 执行方向第 3 条已论证
它在可达路径上不带来安全收益）。今天的问题是"回复为什么豁免"没人说得清，
不是"豁免得太宽"。

`Reversible` / `Visible` 这类属性**这一步不需要**——只有真出现依赖它的判据时再加，
别在第一步就把属性集铺开。

- 验证：现有测试全绿 + 新增"**表达/本轮产出在读过外人文字后仍可发**"（靠**显式属性**，
  不再靠"恰好只检查了 `UseTool`"）与"只读工具永不被档位拒"两条。
- **同时补上 §1.2.1 缺的那一半**：一条逐变体钉住"动作 → 能力 / 授权位"的配对测试
  （Core 今天只有无兜底 match，没有这条测试）。
- 回滚：这一步不动枚举与 wire 格式。

### 第二步：表达收口成 `Speak`

> **状态：✅ 已完成。** `SendMessage` + `ReachOut` 合成 `Speak(SpeakAction)`：目标
> （`SpeakTarget::{Conversation, Person}`）× 媒介（`SpeakMedium::{Message, Call}`）是
> **数据**，`is_turn_output` 是显式属性；`ReachOutAction` / `ReachOutIntent` /
> `ReachOutMedium` 三个类型删除（§10 第 7 条：名字多余了）。**对外行为无变化**：
> 线上升级与落盘取值一个没动（`ActionCapability` 仍是 `send_message` / `reach_out`，
> `DecisionActionKind` 与投递账本的 `action_kind` 取值照旧），零数据库迁移。
> 变异验证 5 处、全绿；记录见 §13.2。

`SendMessage` + `ReachOut`（含 `ReachOutMedium::Call`）合成一个动作，目标与媒介为数据。
**对外行为与回复协议保持不变**；`group.message.send` / `private.message.send` / `call.start`
先不合并（它们是"作为"里的能力名，只是恰好也在表达——是否归并见 §10）。

- 验证：回复链路端到端不变（气泡数、@、引用、语音/唱歌/表情标记、`delivered_replies`）；
  主动接触的电话路径不变。
- 回滚：合成前的能力变体保留为别名一段时间。

### 第三步：承诺只留状态更新通道

> **状态：✅ 已完成（含一处对外行为变化，见下）。** 删掉四个动作变体、四个能力、
> 四位授权位、四个意图变体；承诺改由 `StateUpdateProposal` 承载（补上
> `CreateOpenLoop` / `StartGoal` / `CancelGoal`，`ResolveOpenLoop` / `DeferOpenLoop`
> 本来就有），由 Core 在状态更新阶段自己写进 store。`DecisionActionKind` 的四个取值
> **保留**（它们在 `yunxi_decision_records.record` 与执行态快照里，删掉就要迁移 →
> 属于第五步那条红线）。变异验证 3 处、全绿；记录见 §13.2。
>
> **对外行为变化**：承诺的写入从"动作分发阶段（在回复之后）"变成"状态更新阶段
> （在回复之前）"，所以一笔承诺写失败时这一轮在回复发出前就结束了。影响与回滚
> 见 §13.2。

删掉 `CreateOpenLoop` / `ResolveOpenLoop` / `StartGoal` / `CancelGoal` 四个动作变体、
`permits` 的四个分支、`AuthorizationPolicy` 的四位，以及 `DecisionActionKind` 里对应的取值
（**注意 §5.2 的落盘风险**）。

- 验证：目标/未结之事的创建、解析、延后全链路测试；`#立场` / 执行态自检不变。
- 回滚：这一步要迁数据，回滚脚本必须同批准备。

### 第四步：收口能力枚举（**保留线上取值，零数据库迁移**）

> **状态：✅ 已完成。** `ActionCapability` → `{ Speak, Act }`；`permits` →
> `allow_speak` / `allow_act`（表达一位、作为一位）。**线上取值一个没动**：
> `Speak` 序列化成 `send_message` 并把 `reach_out` 作为可读别名，`Act` 仍是
> `use_tool`，`as_str` 也仍是旧拼写（日志也是 wire）。不碰数据、不碰 schema。
> 变异验证 4 处、全绿；记录见 §13.2。

`ActionCapability` → `{ Speak, Act }`；`permits` → `allow_speak` / `allow_act`。
**类型名换新、线上升级与落盘取值全部保持旧名**（`#[serde(rename = "send_message")]` 等，
先例见下方"为什么第四步与第五步要分开"）。这一步因此**不碰 wire、不碰数据、不碰 schema**。

### 第五步（可选，**红线②，单独审批**）：连线上取值也改名

> **状态：✅ 已完成，且没有出现台账预想的数据库迁移。** 逐条核实之后，
> 需要改名的落盘取值只有 `DecisionActionKind`，它在 JSONB 里、没有取值 CHECK，
> **serde 别名就能读兼容**（不回填、不停写、不改 schema）；而台账原先点名的
> `yunxi_action_delivery_ledger.action_kind` **不能改**——它是持久化指纹的哈希输入
> （见 §5.1 的注记）。另把 `ActionCapability` 与 `ProposedAction::UseTool` /
> `CognitiveIntent::UseTool` 一并换成 `speak` / `act`（都不落盘、不进提示词）。
> 变异验证 5 处；记录见 §13.2 第九步。

只有想把 `send_message` / `reach_out` 这些**落盘取值**也换掉时才需要：按 §5 处理
`CHECK` 约束、四处 JSONB、以及 16 个文档章节。**价值是词汇统一，代价是数据库迁移**，
所以它是独立决定，不是收口的必要部分。

### 第六步（**与输出侧并行，但是独立决定**）：知觉侧同样收口

> **状态：✅ 已完成（只加声明通道，现有取值一个没动）。** `WorldEventKind::HostDeclared`
> + `HostDeclaredEvent { kind, attention, summary }`：宿主声明种类的名字与它落在哪一档，
> Core 不认识 kind，只按声明的档位处理；`AttentionSystem::evaluate` 的 match 现在**不留
> `_` 兜底**。新增 `EventType::HostDeclared`（线上取值 `host_declared`，是**新**取值），
> 现有 19 个 `EventType` 取值逐条钉住未变。要精确等待某一种宿主事件用
> `PlanExpectation::ExpectHostEvent` / `ExpectedEventPattern::HostEvent`。
> 变异验证 6 处、全绿；记录见 §13.2。

§1.3 已经说明知觉侧是同一个问题。它**不在第一到第五步里**，因为：

- 它的接口不同（宿主声明"种类 + 属性"，Core 拥有"注意力档"），
- 它**已经落盘**（`EventType` 在 `yunxi_expectations` 里，且 `expires_at` 可为 NULL），
- 它需要先定"事件属性都有哪些"（注意力档是最少的一个；可能还需要"是否要求她回应"）。

要做的话建议**先只加声明通道、不动现有 `EventType` 取值**（与第四步同样的手法：
类型侧可扩展、线上取值不变），这样它和输出侧的收口可以互相独立地回滚。
**如果这一轮不做，台账要在 §12 里写明"知觉侧尚未动"，否则下一个人会以为已经做完了。**

---


**本次执行结果**：①②③④ 与 ⑥ 已完成（第三步含一处对外行为变化；第六步只加声明通道、
现有取值未动），另加做了一步不在原计划里的 §6.4 收口（拆开 `ActionPortOutcome` 的两种
出口形状，见 §13.2 第七步）。第五步**未做**——它是红线②（数据库迁移），需要单独审批。
详见 §13。

**第六步已完成之后仍然成立的一条**：知觉侧的"加一个新种类 = 0 处 Core 改动"这条度量
现在有测试守着，但**还没有任何宿主种类真的迁到那条通道上**（见 §13.3 第 4 条）。

**顺序建议**：第一到第四步必做（完全不碰数据），第五步单独一批、可无限期推迟；
`CHECK` 约束的过渡策略见 §10。

**为什么第四步与第五步要分开**：**风险全部来自"改名"**（数据库 CHECK 约束、落盘 JSONB、
16 个文档章节），而**价值全部来自"结构收口"**。两者可以解耦——第四步用
`#[serde(rename = "send_message")]` / `rename = "reach_out"`（以及日志里的显示名）
**保留线上取值不变**，于是**零数据库迁移、零落盘兼容问题**。

**这不是新发明，仓库里已有先例**（`planner.rs:1017`）：

```rust
impl DecisionDisposition {
    /// Compatibility spelling for callers that use "respond" in their
    /// product language while the wire representation remains `reply`.
    pub const Respond: Self = Self::Reply;
    pub const Ignore: Self = Self::Silent;
}
```

"产品语言里叫新名字，线上取值保持旧名"已经是这里的做法。沿用它，第四步就不必是红线。

**如果新对话只做了改名而没做判据与结构收口，结果会比今天更差**（多了一层间接性，
封闭枚举的行为一模一样，只是换了个名字）。

## 8. "泛化成功"的度量

两个方向都要量，缺一个就是只做了一半（§1.3）：

- **加一个新的对外能力**（"视频通话""发朋友圈""发语音条"）：**Core 改动处数 = 0**，
  只写一条声明 + 数据。今天基线 **8–10 处**。
- **加一个新的知觉种类**（"构建失败""传感器触发"）：同样 **0 处**，只写一条声明
  （种类 + 属性）。**2026-09-16 晚起基线也是 0 处**：原先那个 6–8 处的反例（`CallEnded`）
  已经搬上这条通道，成为它的第一个真实使用者（§13.5）。

---

## 9. 我明确不建议做的事

**不要把"回复"变成 `time.now` 那样的普通注册表工具。** 理由不是"现状也能用"：

Core 必须知道**这一轮她说了什么**（§6.2）。如果回复变成普通工具，Core 就得从工具结果里
**反推**这件事，那比留一个概念更差。正确做法是：回复是 `Speak` 这个动作的一个实例
（目标＝本会话），"本轮产出"是它的属性。

这样两边都满足：新媒介/新落点零 Core 改动（泛化拿到了），而"本轮说了什么"仍然是 Core
的一等事实。

---

## 10. 需要新对话定的开放问题

1. **五个的最终标识符**：台账给的是建议（`Perception` / `Speak` / `Act` / `Commitment` /
   `Silence`）。定名后所有文档与代码一起改。
2. **`message.recall` 归哪**：它是"表达"的逆操作。倾向放在"作为"（她是用能力撤销，不是
   在说话），但语义上贴着表达。
3. **`group.message.send` / `private.message.send` 是否也并进 `Speak`**：并入后
   "表达"只剩一个入口，但这两者今天受档位约束、而回复豁免——并入意味着一部分 `Speak`
   受约束、一部分不受，属性要能表达这件事。
4. **`CHECK` 约束怎么过渡**：过渡期"同时接受新旧值"（宽松、可回滚），还是"回填 + 切换"
   （干净、但需要停写窗口）？
5. **`EventType` 改名怎么办**：用 serde alias 读兼容，还是只改文档、线上取值不动？
   后者会留下"名不副实现"，与本仓库其它文档惯例冲突。
6. **沉默的载体**：今天 `Noop` 与"没有意图"都存在。终态留一个还是两个？
7. **`ReachOut` 这个概念名是否保留**：它其实是"表达给某人"，并入 `Speak` 后名字就多余了；
   但它在事件、执行态、文档里到处都是。

---

8. **知觉侧要不要一起做**：如果要，是"宿主声明事件种类 + 声明属性（注意力档）"，
   还是先只把输出侧做完？只做输出侧等于只做了一半（§1.3）。
9. **表达的目标集封闭还是有限开放**（§6.3）：这是"病会不会搬到目标层"的分水岭。
10. **两套失败语义要不要拆开出口类型**（§6.4）：`ActionPortOutcome` 今天混着两种形状。
11. **历史落盘取值怎么办**（§5.2 + §1.3）：`EventType` 与 `DecisionActionKind` 都在 JSONB 里，
    是 serde alias 读兼容，还是保留线上取值只改类型名（见 §7"为什么第四步与第五步要分开"）。
12. **Core 缺的那半强制机制什么时候补**（§1.2.1）：`capability_for`/`permits` 今天有
    无兜底 match、但没有配对测试。我建议**在第一步就补**——现在补最便宜（变体还只有七个），
    等收口成 `{Speak, Act}` 之后再补，那条测试的覆盖面就小得多。
13. **五个还是六个**（§1 那条说明）：把"承诺"放宽成"改她自己"（路 A，五个），
    还是承认"状态"与"承诺"是两类（路 B，六个）？我倾向路 B，理由是"她现在的状态"与
    "她答应过的未来"混在一起会让"承诺"没法用来推理，而未结之事/提醒/主动跟进恰恰需要它准确。

## 11. 验证协议（沿用本仓库既有习惯）

### 11.1 CI 里"按名字跑的测试"必须断言它真的跑了（2026-09-16 修）

`cargo test <名字>` 与 `cargo test ... -- --exact` 在**名字不存在**时都会跑 **0 个测试**并以
**退出码 0** 结束——CI 一片绿，覆盖已经没了。实测：

```
$ cargo test -p yunxi-core --lib "no_such_test_name_exists_xyz" -- --exact
running 0 tests
test result: ok. 0 passed; ...      [exit 0]
```

这不是假想风险：本仓因为一次测试改名真的发生过（`95fde03` 才把 CI 的名字跟上），而 CI 里
按名字跑的门禁有 **13 处**，其中一批是**唯一**在真库上验证迁移与幂等守卫的地方。

现在每一步都过 `scripts/ci-assert-tests-ran.sh`，它检查**两层**（缺一层都不够）：
1. 至少有一条测试通过（挡住"0 个测试"）；
2. 输出里出现**就是这个名字**的那一行 `test <名字> ... ok`（挡住"名字打错但恰好匹配到
   别的测试"）。

**写这类断言时的两个坑（实测踩到）**：`$name：` 这种"变量后紧跟全角字符"在非 UTF-8
locale 下会被当成变量名的一部分，`set -u` 直接报 unbound——变量一律写 `${name}`；
`fail()` 里的 `$*` 是 `fail` **自己的**参数，不是外层命令，要先把命令存进变量。

**推广**：任何"按名字/按标签选一小撮测试"的门禁（含 `-k`、`--tag`、脚本里的测试名清单）
都有这个失败模式。判据永远是"**它真的跑了**"，不是"它没报错"。

### 11.2 一次性迁移：按**路径**锚定，并用路径级断言兜住

第五步那份迁移（`scripts/migrate-step5-decision-vocabulary.sql`）用的是"**形状**锚定"的
文本替换：把 `"selected_action": "旧值"` 这个完整形状换掉（刻意不按裸词换）。这一步已经
在生产上跑过、数据已归一化，所以**没有改写它**——把一份执行完的迁移换成另一种没在同样
数据上验证过的形式，风险大于收益。事后加强的是**断言**。

**它真正的短板（在本机夹具上复现过）**：文本替换只认形状、不认路径，因此会改写文档里
**别的**同名键。夹具里 `{"active_plan": {"selected_action": "send_message"}}` 被一起改成
了 `speak`；而**字符串值里的诱饵是安全的**（jsonb 会把内层引号转义成 `\"`，形状匹配不上）。
结论：这类替换**今天等价**（当前只有 `DecisionRecordSnapshot` 用这个键），但它不可证明。

**规则（下次写迁移照这个办）**：

1. **能按路径锚定就按路径锚定**。注意 PostgreSQL 的实际情况（别照着直觉写）：
   **没有 `jsonb_path_replace`**（只有 `path_exists` / `path_match` / `path_query*`）；
   `jsonb_set` 要**具体下标**，所以 `recent_decisions[*]` 需要按下标折叠，或者写一个递归
   函数。顶层字段（`record->selected_action`）用 `jsonb_set` 就是精确的。
2. **断言必须分两层，缺一层就查不出对应的问题**：
   - 全局层："整个文档里不再有旧值" → 挡住**漏掉某个位置**；
   - 路径层（`jsonb_path_exists(..., 'strict $.recent_decisions[*].selected_action ? (...)')`）
     → 挡住**过度改写**，并让"改的确实是那个字段"可审计。
   全局层对过度改写是瞎的——它无法区分"我改对了"和"我把别的同名字段也改了"。
3. 一次性、不可逆、又已经跑过的迁移：**保留原样 + 加强断言 + 写下规则**，不要回头重写。

### 11.2.1 通话桥有了测试替身（2026-09-16）

`qq_call` 的桥路径此前**一条测试都没有**，而"她能不能打电话"整条链都压在它上面（解耦媒介
那次改动碰的正是它）。现在有了：

- **替身是真 HTTP 服务**（axum 起在 `127.0.0.1:0`），不是给 `BridgeClient` 加 trait seam。
  加 seam 要改生产代码的形态；真服务顺带验证了客户端实际用的**路径、鉴权头与 JSON 形状**
  ——"到底拨没拨出去"这条判据就落在解析出来的 `dialedUin` / `dialReachedAt` 上。替身也认真
  鉴权（token 不对返回 401），否则客户端带错 token 时测试会静默通过。
- **替身同时是记录器**：`dialed()` 记下每一次真实的拨号请求。于是"被拒绝时一次都不许拨"
  才咬得住——只断言返回值的话，那种测试是空转的。
- 覆盖：有回执 → `Dialed`；无回执 → `NoReceipt`（**短窗口**，见下）；名单外 → `NotAuthorized`
  且未拨号；通话中 → `AlreadyInCall` 且未拨号；静默时段 → `QuietHours` 且未拨号；
  `can_dial`（选媒介时用的判据）与真拨号结论一致。
- 为测试把确认窗口做成 `dial_peer_inner` 的**参数**（生产两个入口都传 `DIAL_CONFIRM_WINDOW`）：
  否则"没回执"那条路每个用例都要等满 6 秒。
- `reach_out_medium` 的**纯判据**抽成 `call_medium_wanted(motive)`（动机白名单 + 通道开关）
  并测了；剩下的 `can_dial` 那半由替身测试覆盖。

**顺带修掉两处**：

1. **桥客户端漏了 `.no_proxy()`**：它只监听回环（配置层强制），却又带控制 token，走代理既连不上
   宿主自己的回环、也等于把 token 交给代理。网页工具客户端一直有 `.no_proxy()`，这里漏了。
   本机没设代理所以此前没暴露——有代理的开发机上，连"拨号"都会失败。
2. **配置测试锁**：配置是进程级全局，而四个测试各装各的、没有串行化（都在别人的配置窗口里跑）。
   新增 `config::config_test_lock()` 并让全部装配置的测试都拿它。

**写这段测试时我自己踩的两个坑**（一并留档）：第一版把 `call_motives` 追加到了 `[qq_call]`
段（它属于 `[proactive]`），于是"清空白名单"那条断言读到的还是默认白名单——顺带查清了
"未知配置键被忽略"是**有意**的（`config/mod.rs` 注释写明：存量 `bot.conf.toml` 里的旧 section
必须还能加载），不是我该报的缺陷；clippy 对"跨 await 持锁"的告警也是对的，我加了显式豁免并把
"为什么在这里安全"写进注释，而不是默默 allow。

### 11.3 偶发失败的定位：先问"这条判据本身可靠吗"

2026-09-16 全量跑测试时 `conversation_focus_tracks_who_and_how_many_without_capping`
失败过一次，之后 8 次以上都没复现——**单独跑永远不复现**。查下来是判据本身不可靠：

`group_conversation_focus_state_now` 用 **`try_lock`**，抢不到锁就返回 **0**。这在生产里
是对的（"抢不到锁就当没有焦点"= fail-safe），**但拿它断言精确正值就是竞态**：并行跑测试时
另一个线程只要恰好持锁，读回来就是 0，而真实值是 1。**已确定性复现**：另一任务持锁期间读，
读回 0 而值是 1（新测试
`the_focus_read_port_treats_lock_contention_as_no_focus` 把这个语义钉住了）。

**修法**：测试改走 awaited 锁读，不再依赖 `try_lock` 成功。

**顺带一条教训**：写那条"证明竞态"的测试时，我自己第一版就用了那个不可靠读口去断言真值，
于是**它自己偶发失败**；第二版又用 `sleep(10ms)` 等另一任务拿锁（反向竞态），改用
oneshot 握手才确定。**"证明别人有竞态的测试"同样要经得起竞态**——不然你会以为是环境抖动。

**推广**：任何"抢不到就用默认值"的读口（`try_lock` / `try_recv` / 计数快照 / 采样），
生产里当 fail-safe 用没问题，**测试里不能拿来断言精确正值**。遇到偶发失败，先怀疑判据，
再怀疑环境。

- 每步：`cargo test --workspace`、`cargo clippy --workspace --all-targets`、`cargo fmt --all --check`。
- **关键判据必须做变异验证**：把实现改回旧行为，确认对应测试变红。没有变异验证的"新测试"
  不算证据。
- 断言要断言**行为**而不是**形状**：本仓库已经栽过两次——拿常量跟常量比、
  用单元测试里永远为 `None` 的全局注册表导致断言空转。
- **上线后必须用真实消息验证**：这是最高流量那条路（每一轮可见回复都走它），
  自动化只能验到"没坏"，验不到"她还是她"。参照 2026-09-15 那次：`5eeff5b` 上线后
  第一个真实回合就 400，而单测全绿。
- 数据库迁移那一步：先在生产快照上演练 `ALTER`，准备回滚脚本。

---

## 12. 文档改动清单

`docs/yunxi-core-architecture.md` 里有**专门章节规定现在这个 `ProposedAction`**，
所以这次不是"改代码"，是**改架构文档**。

> **下表里的 `§` 编号指的是 `docs/yunxi-core-architecture.md` 的章节，不是本台账的章节。**

受影响的章节（编号按当前版本）：

| 章节 | 为什么受影响 |
|---|---|
| §24 WorldEvent / §25 EventScope / §26 WorldEventKind | **知觉侧**：种类与声明属性（若做第六步） |
| §28 Environment Capability | 能力/声明的形态 |
| §29 Action 也必须平台无关 | **就是现在这个枚举** |
| §30 SendMessage | 并入表达 |
| §31 ReachOut | 并入表达 |
| §32 DeliveryResolver | 投递按"目标 × 媒介"而不是按动作种类分发 |
| §41–43 Attention / AttentionDisposition / MustHandle | 知觉的命名与档位 |
| §47–52 OpenLoop 系列 | 承诺只留状态通道 |
| §67 Intent 与 Action 分开 | 意图枚举同步收口 |
| §69 Action Arbiter | `permits` 与授权位 |
| §71 Goal | 承诺 |
| §79–80 Tool / 环境专属 Tool | "作为"的模板 |
| §94 Phase 6：Intent / Action | 阶段计划要对齐 |
| §100 Phase 11：Goal Event Integration | 同上 |
| §104 App 所需未来 Action | 未来动作清单要按新轴重写 |
| §133 目标 Definition of Done | 验收项 |
| §137 非目标 / 当前阶段禁止事项 | 可能要新增"禁止为新动作开能力变体" |

另：`README.md` 的文档索引表加一行指向本台账。

---

## 13. 执行记录（2026-09-16，无人值守）

本次按 §7「本次执行方向」执行，全程没有停下来等确认。本节分三块：
**13.1 我替你定了什么、为什么**（本该问你拍板的事）；**13.2 每一步怎么验的**；
**13.3 红旗、跳过项与遗留**。

> **时点说明**：13.1 记录的是**无人值守那一轮结束时**的判断。此后你逐项放开了三件当时
> 被列为"未做/需请示"的事，并已全部执行完：①**第五步**（线上取值改名 + 数据库迁移），
> 见 §13.2 第九步及其收尾；②**部署到服务器**（`scripts/deploy-local.sh`，线上版本
> `e1f88ec`）；③**推送**（`origin/main` 已同步）。13.1 第 5、7 条的原文保留不改，作为
> 那一轮的决策留档；实际落点以本节引用的位置为准。

### 13.1 我替你定了什么、为什么

1. **§10 第 13 条「五个还是六个」→ 按五个（路 A）。** 你原本倾向六个，但你说的是五个，
   无人值守不该改你明确说过的话；而且这条只影响命名与文档——代码上两条路走同一个
   `StateUpdateProposal`。
   **已知张力（路 B 的理由仍然成立）**："她现在的状态"（情绪 / 关系 / 话题）与
   "她答应过的未来"（未结之事 / 目标 / 提醒）混在一个通道里，会让"承诺"这个概念没法
   用来推理——而 `ProactiveMotive::FollowUp`、未结之事、提醒恰恰需要它准确。本次按五个
   收口，但 `StateUpdateProposal` 的变体没有被合并、也没有被改名，所以将来要拆成六个
   只是一次纯文档 + 命名决定，不会撞上本次的任何结构。
2. **§10 第 12 条「Core 缺的那半强制机制」→ 第一步就补，已补。** 现在只有七个动作变体，
   补最便宜；等收口成 `{Speak, Act}` 之后再补，那条测试的覆盖面就小得多。新增
   `arbiter::tests::action_classes_and_authorization_slots_are_decided_per_variant`，
   逐变体一行断言 + 一句理由，就是 §1.2.1 说的"第二半"。
3. **§10 其余开放问题 → 一律选最佳实践那一侧**（§7 执行方向第 1 条），逐条见 13.4。
4. **§10 第 6 条「沉默的载体」→ 两个都留、并给出名字。** `Noop` 与
   `DecisionDisposition::Silent` 不是重复：前者是"动作层面什么都不做"，后者是"这一轮
   计划层面决定不说话"。终态用 `ActionClass::Silence`（动作侧）与
   `DecisionDisposition::Silent`（计划侧）两个名字区分，不合并——合并会逼着计划层去
   构造一个假动作。
5. **§10 第 5 / 11 条「历史落盘取值怎么办」→ 只改类型名、线上取值不动**（与 §7"为什么
   第四步与第五步要分开"一致）。因此第五步（连线上取值一起改名，需数据库迁移）本次
   **明确不做**。
6. **三条外呼闸门保持默认放开、本次不启用**（§7 执行方向第 2 条）：是你明确的选择，
   不是漏项。本次没有新增任何她没要求过的限制（没有新限额、新白名单、新的"仅管理员"）。
7. **未做的事（红旗，未请示）**：第五步（线上取值改名 + 数据库迁移）；部署到服务器；
   引入新的第三方依赖；推送（只 commit，不 push）。

### 13.2 每一步怎么验的

**第一步：属性显式化（无对外行为变化）**

- 结构改动：`EffectScope` 从 `{ ReadOnly, UserScoped, Outbound }` 拆成
  `Access { Read, Write }` × `Reach { Own, ThisConversation, Elsewhere }`；类型上
  **去掉了 `Ord`/`PartialOrd`**（两个轴是偏序，`effect > ceiling` 这种写法从此不可能再
  写出来），改判据 `EffectScope::within(ceiling)`；两处档位检查
  （`arbiter.rs` 与 `runtime.rs`）改成逐轴判，并且只对**作为**（`ActionClass::Act`）生效。
- 分类点：新增 `ProposedAction::classify() -> ActionClass`（表达 / 作为 / 承诺 / 沉默，
  表达带 `is_turn_output`），**故意不留 `_` 兜底**，注释指向 §1.2。
  `ActionClass::Expression` 就是 §6.1 那条豁免的名字——以前它只是"恰好只检查了
  `UseTool`"。`runtime.rs::action_delivers_to_target` 也改成问分类点，不再抄变体清单。
  **方向按 §7 执行方向第 3 条：给豁免一个名字，不是把 `ReachOut` 也纳入档位**（后者是
  收紧她的权限）。
- §5 三处不变式仍成立：只读永不被档位拒（现在是 `within` 里的显式分支）、未声明工具
  fail-closed、`result_may_carry_foreign_text` / `write_scope` 的默认仍然不可信。
- 新增测试（`crates/yunxi-core/src/arbiter.rs`、`runtime.rs`）：
  `effect_scope_axes_are_compared_per_axis`、`reading_tools_are_never_refused_by_a_ceiling`
  （含一个 `{Read, Elsewhere}` 的对抗用例——只看 `reach` 的判据会把它拒掉）、
  `turn_output_still_leaves_after_reading_foreign_text`、
  `action_classes_and_authorization_slots_are_decided_per_variant`（§1.2.1 的第二半）、
  `runtime::tests::a_task_that_read_foreign_text_may_still_reply`（端到端：**同一轮**里
  回复送达 + 对外写被档位挡下，两件事同时成立才算证明豁免是给表达的）。
- **变异验证（5 处，都先确认改动确实落到源码、再跑测试）**：
  1. `within` 去掉"读永远放行" → `reading_tools_are_never_refused_by_a_ceiling`、
     `effect_scope_axes_are_compared_per_axis` 变红；
  2. `classify` 把 `SendMessage` 判成 `Act` → 配对测试、`turn_output_...`、
     端到端 runtime 测试变红，两条只读测试保持绿（有区分度）；
  3. `permits` 把 `SendMessage` 接到 `allow_reach_out` 上 → 配对测试变红；
  4. `capability_for` 把 `SendMessage` 接成 `UseTool` → 配对测试变红；
  5. `effect_ceiling_for` 去掉"读过外人文字就收窄" → 端到端两条 runtime 测试变红。
- `cargo test --workspace` / `cargo clippy --workspace --all-targets` /
  `cargo fmt --all --check` 全绿。

**第二步：表达收口成 `Speak`（对外行为不变）**

- 结构改动：`ProposedAction::Speak(SpeakAction)` 取代 `SendMessage` + `ReachOut`；
  `CognitiveIntent::Speak { target, medium, content, is_turn_output, reply_to, motive }`
  取代 `SendMessage` + `ReachOut` 两个意图变体。目标与媒介成为**数据**——这正是
  §2.2 五套机制分裂的根（枚举按"落点"开变体），也是"加一个新的对外能力 Core 改动
  处数 = 0"的前提。
- 删掉的类型：`SendMessageAction`、`ReachOutAction`、`ReachOutIntent`、
  `ReachOutMedium`（改名为 `SpeakMedium`，搬到 `action.rs`——媒介是表达的性质，不是
  主动接触的性质）。`ReachOutIntent` 携带的 `source_open_loop_id` 在删之前**全仓库没有
  读者**（只有写与 `into_parts` 里被丢弃），随之删除；`ProactiveOpportunity` 上那个同名字段
  仍在，它才是"这条机会由哪条未结之事引出"的事实所在。
- **有意不做的合并**：§10 第 3 条问 `group.message.send` / `private.message.send` /
  `call.start` 是否也并进 `Speak`。**不并**——按 §1.2 判据它们的载荷语义归宿主（Core 只
  授权与路由），所以它们是"作为"。是否用工具实现"给别人发消息"是宿主的能力问题，不是
  Core 缺少表达入口。并进来会让"一部分 `Speak` 受档位约束、一部分不受"，把刚理清的
  属性重新搅浑。
- **零数据库迁移**（§5 红线②不触碰）：`DecisionActionKind::{SendMessage, ReachOut}` 的
  线上取值与投递账本 `action_kind IN ('send_message','reach_out')` 都没变，改的只是
  "从哪个属性推出来"（`is_turn_output` → 前者，否则后者，见
  `runtime.rs::decision_action_kind_for_expression`）。`ActionCapability` 也仍是旧名，
  第四步才收口。
- 新增测试：`only_the_turns_own_output_counts_as_a_delivered_reply`（主动接触不进
  `delivered_replies`，§6.2）、`expression_still_stores_the_legacy_decision_action_kind`
  （线上取值不变，零迁移）、`a_speak_action_cannot_be_both_output_and_proactive`、
  `an_intent_cannot_be_both_output_and_proactive`（`is_turn_output` 与目标/媒介/动机的
  自相矛盾组合构造不出来）、`the_speak_target_and_medium_survive_a_round_trip`。
- **变异验证（5 处）**：① `collect_delivered` 去掉 `is_turn_output: true` 判据 →
  本轮产出测试变红；② 决策取值映射两个分支对调 → 新测试与既有 runtime 决策记录测试同时
  变红；③ `capability_for` 对表达恒返回 `SendMessage` → 配对测试变红；④ `permits` 把
  主动接触也接到 `allow_send_message` 上 → 配对测试变红；⑤ `SpeakAction::validate` 去掉
  "本轮产出必须是本会话的一条消息" → 动作与意图两条形状测试变红。无关测试全程保持绿。
- 回复链路端到端不变的证据：宿主侧 1194 条测试（气泡切分、@、引用、语音/唱歌/表情标记、
  主动接触的电话路径）**一行断言没改**就是全绿；`data-target` 相关的端到端测试
  （`cli_delivers_each_message_in_a_multi_action_plan` 等）也只改了变体名。

**第三步：承诺只留状态更新通道（含一处对外行为变化）**

- 台账 §2.3 的证据是"宿主一次都没构造过那四个承诺动作"。核实后更强：**生产代码里
  一个构造点都没有**，只有测试与 CLI 那个演示模型在构造。所以这一步删掉的是死管道。
- 台账在这一步里有一个**事实错误**，已按实际情况修正（见 13.3 第 1 条）：它说
  "同一批语义在 `StateUpdateProposal` 里已经有了"，实际上只有 `ResolveOpenLoop` /
  `DeferOpenLoop` 有；**创建**（未结之事、目标）与**取消目标**根本没有状态侧通道。
  直接删动作变体等于把"能建"这件事删掉。因此补了三条提案：
  `CreateOpenLoop { draft }` / `StartGoal { draft }` / `CancelGoal { goal_id, owner }`，
  载荷就是被删掉的那四个动作原有的字段——这是**搬运**，不是新发明。
- 谁写：以前是宿主适配器拿 `open_loop_store` / `goal_store` 替她写；现在由 Core 在
  `apply_state_updates` 里通过 `CoreServices` 上的同一个 store 写。两个宿主都已经把
  这两个 store 挂在 `CoreServices` 上（`bridge.rs` 的 `with_open_loops` / `with_goals`、
  CLI 的 `core_state`），所以这是把**主人**换对，不是换实现。适配器上那两个字段随之删除。
- 授权：四位 `allow_*` 一起删。承诺既然是 Core 自己的状态、不再是动作，就轮不到
  动作授权位管它——这是**放宽**，与 §7 执行方向第 2 条一致。
- 判据：承诺只能写在本轮属于她的落点上（`scope_matches_action_scope`），而且这条校验
  在**第一笔写入之前**跑完（沿用 `apply_state_updates` 既有的"先校验全部、再落盘"）。
- **对外行为变化（本步唯一一处，单独列出）**：
  - **改了什么**：承诺的写入时机从"动作分发阶段、排在回复之后"变成"状态更新阶段、
    排在回复之前"。因此当承诺写失败时（例如未结之事容量满），这一轮在回复发出**之前**
    就失败了——她不会再说一句"记下了"然后报失败。
  - **谁受影响**：CLI 宿主的
    `secondary_open_loop_failure_is_not_reported_as_delivered` 由"投递 1 条 + 报错"
    变成"投递 0 条 + 报错"，并且错误从 `CliError::Port` 变成 `CliError::Runtime`
    （planner 错误被 CLI 的 observer 压成字符串，这是既有行为）。QQ 宿主今天没有生产
    构造点，因此不受影响。
  - **为什么接受**：这是"把承诺搬进状态通道"的必然结果，而这个通道一直是 fail-fast
    且在回复之前（`Affect` / `Relation` / `ResolveOpenLoop` 一向如此）。搬进去之后
    承诺的行为与同通道的其它更新**一致**了，而且更诚实：没记下就不说"记下了"。
  - **怎么回滚**：回滚这一步的提交即可（动作通道与状态通道会一起退回）；不需要数据
    迁移，因为 `DecisionActionKind` 的取值没有动。
- 新增测试：`commitments_are_written_through_the_state_update_channel`（三条承诺
  一起验：建未结之事、起目标、取消目标，且断言真的落到了那两个 store 上）、
  `a_commitment_outside_this_turn_is_refused_before_any_write`（校验先于写入）。
- **变异验证（3 处）**：① 去掉 `open_loops.create` 调用 → 承诺测试变红；
  ② 去掉取消目标时的状态流转 → 承诺测试变红（校验测试保持绿）；③ 去掉
  `CreateOpenLoop` 的落点校验 → 两条测试都变红。
- `#立场` / 执行态自检：`Goal` / `OpenLoop` 的水合与快照路径没动，相关测试全绿
  （它们本来就不经过动作通道）。

**第四步：收口能力枚举（零数据库迁移）**

- `ActionCapability` 从 `{ SendMessage, ReachOut, UseTool }` 收成 `{ Speak, Act }`，
  授权位从三位收成两位（`allow_speak` / `allow_act`）。
- **零迁移的做法**：`#[serde(rename = "send_message", alias = "reach_out")]` 与
  `#[serde(rename = "use_tool")]`，`as_str` 也返回旧拼写。新加
  `the_capability_wire_names_are_unchanged` 逐条钉住：`Speak` 序列化成
  `send_message`、`send_message` 与 `reach_out` 都能读回 `Speak`、`Act` 仍是
  `use_tool`、显示名不变。这是"第四步不碰 wire"的证据本身。
- 全仓库只有 `ActionCapability::Act` 会被 `supports()` 查询（工具那条路），
  表达能力从来只被准入检查用；`allow_*` 更是**全仓库没有任何宿主设置过**
  （都用 `AllowAll`）。所以这一步的收口对外行为为零变化。
- 表达的两位授权位合成一位是**放宽**（§7 执行方向第 2 条）：回复与主动接触
  都是"她把自己的话说出去"，档位豁免由 §6.1 的判据管，不靠授权位再分一次。
- 配对测试里表达的两个变体现在共用一位，所以那条"只开这一位"的断言对它们只
  证明"这位开着就过得去"——已在测试注释里写明，区分两张嘴靠的是"授权位全关时
  必须被拒"与能力断言。
- **变异验证（4 处）**：① 去掉 `reach_out` 别名 → wire 测试变红；② 把线上名改成
  `speak` → wire 测试与 planner 序列化测试同时变红；③ `capability_for` 把工具接成
  `Speak` → 配对测试变红；④ `permits` 的工具分支改用 `allow_speak` → 配对测试变红。

**第六步：知觉侧收口（只加声明通道）**

- 新增 `HostDeclaredEvent { kind, attention, summary }` 与 `WorldEventKind::HostDeclared`。
  `kind` 是宿主自己的键（有界、非空、不含 NUL），`summary` 是宿主自己写的摘要（有界），
  Core 一个都不解析；**注意力档由宿主声明**——只有它知道"构建失败"该马上处理还是记一笔
  就够（§1.3 的歧义已澄清，见该节）。
- `AttentionSystem::evaluate` 现在是**无兜底 match**：新增一个 Core 认识的事件种类会编译
  失败，逼人当场判档。原来那条 `_ if priority == High` 兜底按类拆成了显式分支
  （`MessageSent` / `MessageCollisionDetected` / `GoalUpdated` / `ActionSucceeded` /
  `ActionFailed` / `ActionRejected` / `HostStarted` / `HostStopping`），行为逐条钉住不变。
  `EventPriority::Critical` 仍然是硬判据：它把任何声明覆盖成必办。
- **零迁移**：`EventType` 只**新增** `HostDeclared`（线上取值 `host_declared`），19 个既有
  取值一个没动，测试 `existing_event_type_wire_names_are_unchanged` 逐条钉住——这一列的
  历史行可以长期存活（`expires_at` 可为 NULL），所以"顺手改个名"必须在这里变红。
- `EventType` 仍是 `Copy`：具体是哪一种由载荷携带，`EventType::HostDeclared` 只说"这一类"。
  这带来一个真实的粗糙处：期望模式光比 `EventType` 会把"构建失败"和"传感器触发"当成同一
  种，于是"我在等构建结果"会被任意一条宿主事件兑现。所以补了
  `ExpectedEventPattern::HostEvent { kind }` 与 `PlanExpectation::ExpectHostEvent`——
  **§8 的度量不是"能收到事件"，而是整条流水线都不必认识那个 kind。**
- **§8 的度量有测试**：`a_new_perception_kind_costs_core_nothing` 用两个 Core 从没听过的
  种类（`build.failed` / `sensor.tripped`）验证四档各自生效、要不要花一轮只看声明。历史基线
  是 `CallEnded` 那次的 6–8 处（`WorldEventKind` + `EventType` + 映射 + 注意力档 + 默认决心 +
  路由 + 提示词 + 落盘取值），这里一处都没有——而那个基线本身也已经归零（§13.5）。
- **变异验证（6 处）**：① 宿主分支改用固定档位 → 度量测试变红；② `event_type()` 映射错 →
  度量测试变红；③ 期望模式忽略 kind → 精确匹配测试变红；④ 去掉种类名的非空/NUL 校验 →
  有界性测试变红；⑤ 给一个既有 `EventType` 加 `rename`（模拟"顺手改名"）→ wire 测试变红；
  ⑥ **删掉 `HostDeclared` 分支** → 编译失败 `non-exhaustive patterns`（这是 §1.2.1 第一半
  在知觉轴上生效的直接证据）。
- **还没有宿主种类迁到这条通道上**：今天宿主的每一种事件（`ReminderDue`、`IdleTick`、
  `HostStarted`、`ActionFailed`…）语义都是 Core 认识的，迁过去只会改线上取值（第五步的
  红线）。这条通道是为**下一个**知觉种类准备的——那是 §8 度量的意义所在。

**第七步（§6.4 的收口，用户点名加做）：拆开 `ActionPortOutcome` 的两种出口形状**

- 形状：`ActionPortOutcome::Expression(ExpressionOutcome) | ::Act(ActOutcome) |
  ::Deferred { reason }`。表达与作为的载荷不再共用；`Deferred` 留在顶层（两者共用、
  含义相同）。作为侧多出 `Indeterminate`——**以前工具超时拿到的是表达形状的载荷**
  （一个只有 `conversation_id` 的"工具结果"），那正是两个契约混在一起的证据。
- **机制（不是改名）**：`belongs_to(action)` 逐条判"这个形状能不能回答这个动作"，
  派发时先查它。答非所问 → 记终态 `Failed` + 返回不可重试的端口错误：既不能说成功、
  也不能说"平台报错"，因为这一轮的结果**未知**。
- 编译器逼出来的四处决定（都是原本含糊、现在必须写明的地方）：
  1. `driver.rs::autonomous_action_needs_retry`——结果未知的**作为**同样不自动重放；
  2. `runtime.rs::terminal_non_success`——两种契约的不确定都算"没办成"，但表达那一档
     仍然只叫 `delivery_indeterminate`（它确实在说投递）；
  3. `action_result_event` / `bridge.rs` 的同名映射——作为的不确定有自己的类别名
     `tool_indeterminate`；
  4. `tool_failure_follow_up_event`——工具动作拿到表达形状的那条分支现在是**纵深**
     （派发已按契约拒），保留并记成"答非所问"，绝不落进成功。
- **顺手抓到并修掉一个真 bug（我自己第一版写出来的）**：契约违反原来用提前 `return`
  实现，跳过了终态记账，于是那次派发占着的幂等键**永远不释放**，要等容量淘汰才会
  消失——一个看不见的泄漏。是 `a_port_that_answers_with_the_wrong_contract_is_refused`
  断言终态时抓到的。
- 迁移规模：`ActionPortOutcome` 的构造/匹配共 135 处（机械改写 + 编译错误逐处收口），
  42 个 `ActionPort` 实现**一个都没改**：出口类型的拆分不改端口签名，所以宿主侧零改动。
- **对外行为变化**（一处，与第六步同批复核）：工具动作"结果未知"的**事件类别名**
  从 `delivery_indeterminate:<reason>` 变成 `tool_indeterminate:<reason>`，而且它现在
  是 `ActOutcome::Indeterminate` 而不是 `DeliveryIndeterminate`。它出现在跟进事件的
  `error_category` 里，模型看得见；这是**有意的**：工具不确定和投递不确定要问的问题
  不同。回滚=回滚本提交（形状与类别名一起退回）。
- 新增测试：`only_the_matching_contract_may_answer_an_action`（6 种形状 × 两类动作的
  矩阵）、`a_port_that_answers_with_the_wrong_contract_is_refused`（fail-closed +
  终态 + 只调用一次）、`each_outcome_shape_maps_to_its_own_terminal_state`（逐档终态）、
  `the_two_contracts_report_indeterminacy_differently`（模型看到的说法确实分开）。
- **变异验证（5 处）**：① 去掉契约校验 → 拒绝测试变红（纯矩阵测试保持绿，有区分度）；
  ② 校验恒真 → 两条都变红；③ 契约违反不记终态 → 拒绝测试变红（就是上面那个泄漏）；
  ④ 作为的不确定冒用投递类别名 → 契约区分测试变红；⑤ 把共用的 `Deferred` 拆成只认
  表达 → 编译失败 `non-exhaustive patterns`（无兜底 match 生效）。

**第八步（用户点名加做）：端口拆成两个方法，错配在类型上不可表达**

- `ActionPort` 从 `execute(&ProposedAction) -> Result<ActionOutcome, _>` 变成
  `execute_expression(&SpeakAction) -> Result<PortAnswer<ExpressionOutcome>, _>` 与
  `execute_act(&ToolAction) -> Result<PortAnswer<ActOutcome>, _>`。共同的那一档
  `Deferred` 由 `PortAnswer<T>` 承载，**仍然只有一份**（泛型在包裹层外面）。
- 记录出口的类型也跟着改名：`ActionPortOutcome` → **`ActionOutcome`**。名字原来
  指着"端口返回的东西"，而端口已经不返回它了——留着就是下一个"名不副实"。
- `ProposedAction::port_call()` 是**唯一的分流点**（无兜底 match），
  `classify()` 变成它的投影；§1.2.1 要的"逼人决定"因此集中在**一处**而不是两处。
- **两个方法的默认实现都是拒绝**（不可重试的端口错误），不是"当作成功"：没实现
  表达的宿主不该能让她以为话已经说出去了。测试
  `an_unimplemented_port_method_fails_closed` 把两个默认值都钉住。
- 删掉了第七步那个运行时形状校验（`belongs_to`）。理由：**不可能发生的事不需要
  判据**，留着它只会多一条永远走不到的路径、且无法测试。它的守卫转移到了签名上。
- 迁移规模：**42 个 `ActionPort` 实现全部改写**（每个从"一个 match 分派"变成"各自
  实现自己的契约"）；两个契约的助手函数（QQ 适配器的 `send_to_destination*` /
  `place_reach_out_call` / `execute_tool` / `recorded_delivery_outcome`）也按契约
  分了返回类型。顺带修掉三处"用同一个 body 顶替两个契约"的测试端口——那正是旧形态
  才允许的写法。
- **变异验证（4 处）**：① 去掉 `port_call` 的一个分支 → 编译失败
  `non-exhaustive patterns`（分流点的机制）；② 把表达分流到"沉默"（能编译、但分流
  错）→ `each_action_goes_to_its_own_port_method` 变红；③ 默认实现改成"成功"→
  fail-closed 测试变红；④ **把 `SpeakAction` 送进 `execute_act`** → 编译失败
  `E0308 mismatched types`——**这条就是"不可表达"的直接证据**。
- 对外行为零变化：所有既有测试（含宿主侧 1194 条）一行断言没改就是全绿；唯一的
  语义变化来自第七步（`tool_indeterminate` 类别名）。

**第九步（用户点名加做，台账原定为红线②）：连线上取值也改名**

- **先侦察，再动数据**。只读核过生产库（2026-09-16）：投递账本 1997 行
  （全部 `action_kind='send_message'`、`target_kind='conversation'`，没有一行
  `reach_out`）、决策记录 1572 行（`selected_action` 只有 `send_message` 762 /
  `use_tool` 18 / NULL 792）、执行态快照 1 行（内嵌 8 条决策，取值同上）、
  `yunxi_expectations` 与 `yunxi_plans` 各 0 行。**没有 `reach_out`，也没有四个
  承诺类取值**——因为它们从来没有被产出过（第二、三步已经证明）。
- **发现并推翻了一个前提**：投递账本的 `action_kind` 拼写是**持久化指纹的哈希输入**
  （§5.1 的注记）。改名会让 1997 行历史的重放屏障失效，而且指纹无法重算（正文不落盘）。
  所以**不改**，并加一条逐字钉住的测试 `the_delivery_fingerprint_input_is_frozen`。
- **先纠正一句我在这一步写错的结论**：我一开始判定"零迁移"，理由是"JSONB 没有取值
  CHECK，serde 别名就能读兼容"。**读**确实是这样，**写**不是——上线后立刻出现每秒一次的
  `Executive persistence failed: executive state version conflicts with the stored version`。
  根因：执行态快照的乐观写对同版本要求 `snapshot = EXCLUDED.snapshot`（jsonb **值**相等），
  而新二进制把同一条记录重新编码成新词汇，于是同版本幂等重存永远判成冲突。**所以那一步
  迁移是必需的**，见本节末尾。教训：**改一个落盘类型的编码，读兼容不等于写兼容。**
- **真正改掉的**（代码侧，不需要 DDL）：
  - `ActionCapability`：`speak` / `act`（旧 `send_message` / `reach_out` / `use_tool`
    当时保留为读别名，**§15 已删**）。它从不落盘（§5.3），`PlannerInput` 也不进提示词——核过了。
  - `ProposedAction::UseTool(ToolAction)` → **`Act(ActAction)`**、
    `CognitiveIntent::UseTool` → **`Act`**（§4 目标表里一直写着 `Act` / `ActAction`，
    第二步只做了表达那一半）。线上 tag 从 `use_tool` 变 `act`，旧 tag 仍可读。
  - `DecisionActionKind`：`SendMessage`/`ReachOut` → **`Speak`**（两者都读回它）、
    `UseTool` → **`Act`**；四个承诺类当时是**历史取值，保留可读**（**§15 已删**）。JSONB 无取值 CHECK，
    所以 serde 别名就是全部代价：**零迁移、零回填、零停写**。
    （**2026-09-16 晚起这条不再成立**：数据归一化之后别名与历史变体都已删除，Core 侧
    不留任何读兼容。见 §15——历史记录保留原样，不回头改写。）
- **一处有意的信息收窄**：决策记录不再区分"回复"与"主动接触"（两者都记 `speak`）。
  这个区分正是"同一个动作两个变体"的产物（§2.2）；"送给谁"从来不在这条记录里，
  真正发出去了的东西由投递账本记（`target_kind`）。已写进 `runtime.rs` 的注释。
- **不动的**：`EventType`（19 个取值没有一个是过时词汇，而且改它会撞上
  `yunxi_expectations`；**§15 之后是 18 个**——`call_ended` 随通话种类删除，那不是改名
  而是这个取值不再存在）、`DecisionDisposition`、`target_kind`（`conversation`/`person`
  本来就是目标轴）、以及投递账本那两个冻结拼写。
- **变异验证（5 处）**：① 能力线上名改回旧词 → wire 测试红；② 去掉能力的读别名 →
  同一个测试红；③ 去掉四个历史取值的 snake_case 拼写（真去掉了 `rename_all` 与显式
  rename）→ "老记录读得出"测试红，报 `create_open_loop 读不出来`——**这条变异在实现
  过程中真的抓到过一次**：我先只给两个新变体加了显式 rename，忘了 enum 级的
  `rename_all`，四个历史取值的拼写就漂了；④ 去掉 `reach_out` 别名 → 同一个测试红
  （生产库里的老取值）；⑤ 改投递账本的冻结拼写 → 指纹测试红。
- **对生产数据的证据**：别名覆盖的取值集合与生产库实测集合**完全一致**
  （`send_message` / `use_tool` / NULL）——测试里逐个读的就是它们，所以"老记录读得出"
  不是推断，是对着真实取值集合验的。

**第九步的收尾：落盘词汇归一化（这次是真的数据库迁移）**

- 症状（上线后立刻出现，每秒重试）：`Executive persistence failed: executive state version
  conflicts with the stored version`。
- 根因：`yunxi_executive_snapshots` 的乐观写只允许两种更新——版本更高，或
  `snapshot = EXCLUDED.snapshot`（jsonb 值相等）。新二进制把**同一条**已落盘记录重新编码
  成 `speak` / `act`，字节不同、版本相同 ⇒ 永远冲突。**这不是守卫错了**：它挡的是"两个写者
  对同一版本给出不同状态"，我这边只是编码变了——而它分辨不出这两者，所以正确的做法是把
  **库里的编码**改成与代码一致，不是把守卫放宽。
- 测绘（只读，改之前）：全库 JSONB 列里带旧词的只有两处——执行态快照 7 个嵌套的
  `selected_action`（6×`send_message` + 1×`use_tool`）与决策记录 780 行；`expected_event` /
  `payload` / `plans` / `plan_steps` 全为 0；投递账本按设计不动。
- 做法（`scripts/migrate-step5-decision-vocabulary.sql`，单事务、带备份、带事务内断言）：
  先 `CREATE TABLE ..._backup_step5 AS TABLE ...`（1 + 1572 行），再按**完整的
  `"selected_action": "旧值"` 形状**替换（绝不按裸词替换），最后在事务内断言"旧值剩余 0"，
  否则 `RAISE EXCEPTION` 整体回滚。
- **先在生产库上演练**：同样的语句放在事务里跑完再 `ROLLBACK`，实测 1 + 780 行被改、
  旧值归零、回滚后原样——这是 §11 要求的"先在生产快照上演练 ALTER"。
- 执行结果：1 + 780 行更新，旧值剩余 0，新值 762 `speak` + 18 `act`。
- **验证**（不是"看起来对了"）：① 那条 warn 的最后一次是迁移提交那一刻，之后 15 秒内
  0 次（此前每秒一次）；② 快照的 `updated_at` 从 `09:24:41` 推进到 `09:28:36`——**正是那次
  被拒的同版本幂等写成功了**。影响窗口约 3 分钟，期间执行态只在内存里、没有数据丢失。
- **备份表事后已删**（明确授权）：删之前先做了等价比对——迁移时已存在的每一行，线上与备份
  **只差词汇替换**（差异 0）；线上的 1579 条 vs 备份的 1572 条是迁移后真实回合新增的 7 条；
  快照那 1 处差异是线上那份**合法往前走**了（version 3370 → 3379，含迁移后被拒的那次幂等写
  成功落盘）。即备份除"旧编码"外不含任何独有信息，而旧编码已无用（新代码两者都能读，旧代码
  不再运行）。删除后复核：备份表 0 张、旧词汇 0 行、新词汇 786 行、账本 2002 行、快照 1 行
  version 3379、冲突 0。
- 回滚：**不再依赖备份表**（已删）。回滚 = 先把代码退回旧版本，再跑反向替换
  `"selected_action": "speak"` → `"send_message"`、`"act"` → `"use_tool"`（迁移时 `reach_out`
  为 0，故映射唯一）。脚本末尾写的就是这条无备份回滚路径。

**上线验证（台账 §11 要求的真实消息验证，2026-09-16 09:31–09:32）**

自动化只能验到"没坏"，验不到"她还是她"——所以这一条必须用真实回合验。这一轮真的发了消息，
结果如下（只记结论与计数，不记任何消息正文、昵称或群名）：

- **没有 400**：`Model gateway attempt ... status=200 terminal=success`（三次
  `core_reply` 全部 200）。§11 点名的那个失败形态（`5eeff5b` 上线后第一个真实回合 400）
  没有复现。
- **回复真的发出去了**：`[send] [to private ...]: [reply]...`，两轮各 1 个气泡；
  turn shape 正常（`bubbles=1`、`directive=Continue` / `Wait`）。
- **投递账本**：`created_at > 部署时间` 的新行 3 条，全部 `status='sent'`，总量 1997 → 2000
  （正正好 +3）。其中 `action_kind` 仍然是 `send_message`——**这是设计**：那一列的拼写是
  冻结的指纹输入（§5.1），不该跟着第五步改名。
- **第五步的写入侧生效**：部署之后产生的决策记录 3 条 `selected_action='speak'` + 1 条
  NULL（`disposition` 为 `reply`×3 / `silent`×1）；库里旧取值剩余 **0**。
- **执行态持久化恢复**：快照 `version` 从 3370 推进到 3374、`updated_at` 到 09:32:00——
  真实回合之后它照常落盘了，那条每秒重试的冲突彻底结束。
- **日志**：启动以来 194 条 warn/error **全部**是修复前那段 persistence 循环
  （09:25:23–09:28:35），迁移之后 0 条，包括这一轮真实消息期间。

结论：收口后的二进制在最高流量那条路上（每一轮可见回复都走它）行为正常，且第五步的
落盘词汇、冻结的投递指纹、执行态持久化三件事同时成立。

### 13.3 红旗、跳过项与遗留

**明确没做（红旗，未请示）**

1. **第五步**（线上取值也改名 + 数据库迁移）：涉及 `CHECK` 约束、四处 JSONB 与 16 个
   文档章节，属于五类红线里的"数据库迁移"，无人值守不该动。
2. **部署到服务器**；**引入新的第三方依赖**；**推送**（只 commit，不 push）。

**台账没预料到、本次处理掉的问题**

1. **台账 §2.3 有一处事实错误。** 它说那四个承诺动作"同一批语义在
   `StateUpdateProposal` 里已经有了"——实际上只有 `ResolveOpenLoop` / `DeferOpenLoop`
   有；**创建**（未结之事、目标）与**取消目标**根本没有状态侧通道。直接删动作变体
   会把"能建"删掉，所以补了三条提案（§13.2 第三步）。这不是扩大范围，是让 §1 那句
   "承诺走状态更新通道"成立。
2. **第三步带来一处对外行为变化**（承诺的写入时机），已在 §13.2 单独列出影响、理由
   与回滚。
3. **删掉 `ReachOutIntent` 时发现它的 `source_open_loop_id` 全仓库没有读者**（只有
   写入与 `into_parts` 里被丢弃），随类型一起删除。`ProactiveOpportunity` 上那个同名
   字段仍在，那才是"这条机会由哪条未结之事引出"的事实所在。
4. **顺带删掉的死代码**（都是本次收口直接造成的）：
   - `proactive.rs` 的 `validate_message` 与 `MAX_REACH_OUT_MESSAGE_BYTES` /
     `MAX_REACH_OUT_MESSAGE_CHARS`、`ProactiveValidationError` 的四个消息类变体——
     它们与 `action.rs` 的 `validate_message` 是同一套判据的副本，收口后没有调用点；
   - 宿主适配器的 `open_loop_store` / `goal_store` 字段与 `store_action_error`——
     承诺改由 Core 写之后适配器不再需要它们（两个 store 仍然挂在 `CoreServices` 上）。
5. **`ActionClass::Commitment` 随第三步消失**：动作轴只剩 表达 / 作为 / 沉默。
   "承诺"作为抽象仍在（台账 §1），只是它不落在动作变体上——这正是第三步要证明的事。

**还剩下什么**

1. ~~第五步~~ —— **已做**（§13.2 第九步），而且没有出现数据库迁移。留下的两类"旧词"
   都是**有理由的例外**，不是未完成：
   - `DecisionActionKind` 的四个承诺类取值：**历史事实**，保留可读（生产库实测 0 行，
     但删掉会让任何一条老记录读不出）；
   - 投递账本的 `send_message` / `reach_out`：**持久化指纹的哈希输入**，冻结（§5.1）。
2. ~~出口类型已拆开，但错配仍然"可表达"~~ —— **第八步已经做掉了**：端口是两个方法，
   错配在类型上不可表达（见 §6.4 的注记与 §13.2 第八步）。
3. **宿主侧仍有一批"主动接触"的词汇**：`ProactiveDecision::ReachOut`、
   `ReachOutDeliveryOutcome`、`PlannedPrivateReachOut`、`send_reach_out`、
   `compatibility_reach_out_key`。**决定保留**：它们命名的是"主动接触"这个流程（决定、
   投递结果、投递函数），不是 Core 的动作抽象——那个已经没有 `ReachOut` 了。一个描述领域
   概念的名字不需要跟着类型改名；要统一是一次纯改名，没有语义收益。
4. ~~宿主还没有任何知觉种类迁到声明通道上~~ —— **2026-09-16 晚做掉了**：通话结束
   （`qq.call.ended`）成了通道的第一个真实使用者，Core 侧的变体连结局枚举一起删掉。
   当时以为"迁过去等于改线上取值（第五步）"，实测不用：全库扫下来 `call_ended` **0 处**
   落盘，而且 `host_declared` 本来就是一个已存在的取值。见 §13.5。
5. **一条锋利的边（这次踩到了，留着记录）**：改任何**落盘类型**的编码——serde 改名、
  改拼写、加别名——都会让 `yunxi_executive_snapshots` 的同版本幂等重存判成冲突，症状是
   每秒一次的 `Executive persistence failed`，直到下一次真实回合把版本推进。它不会丢数据
   （状态还在内存里、下次写入即恢复），但会静默地让执行态短时间不落盘。**改编码时要么同时
   归一化库里的值，要么先接受这段窗口。**
   为什么不把守卫改宽松（比如"解码后相等就算幂等"）：那会削弱一个防丢更新的检查，而它
   **在当前环境里无法验证**——store 的测试都要 `DATABASE_URL`，而拿生产库跑写测试是不行的。
   **2026-09-16 晚推翻了这条取舍**：本机有 PostgreSQL，那份测试补上了（§13.5），于是守卫
   按正确的方式改了——判据从"字节相等"变成"读回来重新编码是否等于我要写的"，边自己愈合，
   而防丢更新那一侧由兄弟测试钉着。
6. **一条验证教训**：部署后我第一遍查日志用的是 `grep -E "^\[(WARN|ERROR)\]"`，漏掉了
   kovi 实际写的 `[Warn]` 大小写形式，差点把"0 条"当成干净。查日志的过滤器要按真实格式写，
   不能用想当然的模式。PR #34 之后 tracing 走 Kovi 的 `log` logger，生产行是
   `[Warn] [MM-DD HH:MM:SS]: …` / `[Error] […]: …`，info 则是不带级别标签的
   `[MM-DD HH:MM:SS] …`；本仓库残留的 `println!` 仍是 `[WARN]` / `[ERROR]`。
   journal 默认还带 `kovi-bot[PID]:` 前缀，所以不要用 `^` 锚定（除非先 `-o cat`）。
   现行匹配器在 `scripts/log-problem-pattern.sh`，部署与验收脚本共用它。

### 13.4 §10 开放问题的落点

| §10 | 问题 | 本次落点 |
|---|---|---|
| 1 | 五个的最终标识符 | 动作轴：`Speak` / `Act`；沉默：`ActionClass::Silence` + `DecisionDisposition::Silent`；承诺：不作动作类型，就是 `StateUpdateProposal`；知觉：`Perception` 仍是建议名，未落地 |
| 2 | `message.recall` 归哪 | **作为**（按 §1.2：Core 只需授权与路由，不需要理解内容语义）。今天它是宿主工具，本次未改 |
| 3 | `group.message.send` / `private.message.send` 是否并进 `Speak` | **不并**。见 §13.2 第二步 |
| 4 | `CHECK` 约束怎么过渡 | **不需要过渡**：核实后发现唯一有 CHECK 的那张表（投递账本）的取值是指纹哈希输入，不该改名（§5.1）。决策记录在 JSONB 里、无取值 CHECK，serde 别名即可 |
| 5 | `EventType` 改名怎么办 | **19 个既有取值不动**：逐个核过，没有一个是过时词汇（都描述事件本身），改它只会撞上 `yunxi_expectations`。知觉侧改为只**新增** `HostDeclared`。**2026-09-16 晚修正**：`call_ended` 随通话种类删除，剩 18 个——它不是"改名"，是这个取值不再存在（见 §15） |
| 6 | 沉默的载体 | **两个都留、各给名字**：`ActionClass::Silence`（动作侧）与 `DecisionDisposition::Silent`（计划侧）。合并会逼计划层构造假动作 |
| 7 | `ReachOut` 这个概念名是否保留 | **Core 抽象里不保留**：`ReachOutIntent` / `ReachOutAction` / `ReachOutMedium` 已删。宿主侧"主动接触"的词汇保留（见 13.3 第 6 条） |
| 8 | 知觉侧要不要一起做 | **做了**（第六步）：只加宿主声明通道，现有取值一个没动。见 §13.2 |
| 9 | 表达的目标集封闭还是有限开放 | **封闭**：`SpeakTarget::{Conversation, Person}`，只含 Core 真正会推理的东西；其余落点走"作为"（§6.3 的倾向） |
| 10 | 两套失败语义要不要拆开出口类型 | **拆了**（`Expression(ExpressionOutcome) \| Act(ActOutcome) \| Deferred`），并配了"形状必须匹配动作类别"的 fail-closed 校验。见 §6.4 的注记与 §13.2 第七步；编译期不可表达仍留作独立决定 |
| 11 | 历史落盘取值怎么办 | **分两类**：能改的（决策记录）先改成新词、**把数据归一化掉**，然后再**删掉别名与四个历史变体**——Core 不留读兼容；不能改的（投递账本）冻结并加测试钉住。第四步"只改类型名"是因为还没查过数据，第五步查清并迁移，收尾时清掉兼容层（见 §15） |
| 12 | Core 缺的那半强制机制什么时候补 | **第一步就补了**，见 §13.1 第 2 条 |
| 13 | 五个还是六个 | **五个**（路 A），见 §13.1 第 1 条 |
| — | **知觉的注意力档归谁定**（§1.3 的歧义） | **宿主声明它落在哪一档，Core 拥有四档的语义与后果**——与输出侧 `effect` 由宿主声明对称。见 §1.3 的注记与 §13.2 第六步 |

---

## 14. 收尾三件（2026-09-16 晚，用户点名）

§13.3「还剩下什么」里剩下的三条，一次做完。共同的前提是**本机有 PostgreSQL 18 在跑**
（`kovi_bot_test` 库），所以那份"要 `DATABASE_URL` 才能验证"的 store 测试这次真的跑起来了——
其中一条取舍因此被推翻。

### 14.1 架构文档的影响面清单就地改写

§137.1 的 Phase 表原先靠一条横幅让读者把 `SendMessage` / `ReachOut` / `UseTool` 自己换算成
`Speak` / `Act`——**影响面留给读者，等于没改**。现在表的第 3 / 5 / 6 行、§137.3 的到期路由与
终态、§137.5 的工具 tick 链都写成当前名字；横幅改成"读它不需要换算"。
顺带修掉横幅里一句已经过时的话（"第五步仍未做"）：第五步早已上线并完成落盘归一化，
现在只有投递账本的 `action_kind` 按 §5.1 冻结。

- commit `11a61ea`（docs）。
- 验证：`grep` 该节范围内不再有旧动作名（只剩两处**故意**保留的账本拼写，且都带解释）。

### 14.2 通话结束迁到宿主声明通道（第一个真实使用者）

**做了什么。** 通话结束原先是一处 Core 专用变体，这次整个搬回宿主：

- Core **删除**：`WorldEventKind::CallEnded`、`CallEndedEvent`、`CallOutcome`（结局枚举）、
  `event_type()` 映射、注意力分支，以及随类型一起失效的两个测试。
- ~~Core **保留** `EventType::CallEnded` 作读兼容令牌~~ —— **当天的判断是错的，已删**：
  我当时以为"部署前的二进制可能刚把一条 `call_ended` 写进有界工作状态，删掉整份快照就
  读不出来"。事后核实，`EventType` **根本不落盘**：有界工作状态只在内存（CLI 的本地状态
  文件只存 memories/open_loops/affects/relations），唯一持久化 `EventType` 的地方是
  `yunxi_expectations.expected_event`，而生产库 0 行。所以删除它是零代价的，见 §15。
- 宿主**新增** `plugins/model/src/yunxi/host_perception.rs`：一张宿主自己的声明表——种类名
  （`qq.call.ended`）、档位判据、摘要、以及"要她做点什么时"的话术。`CallOutcome` 也搬到这里。
- 宿主三个消费点（`baseline_disposition`、路由、提示词）全部改成**读声明**，不再各自读一个
  Core 类型；"该不该产出一句话"收成一个判据 `wants_a_visible_reply`，两处共用。
- 顺带修一处**死载荷**：`HostDeclared` 的 `summary` 原先根本没进工作状态（`CompactEvent` 的
  `_ => String::new()` 把它吞了）。现在接上并加了测试——声明通道的意义就是把"Core 不认识的
  这件事"用宿主的话带进上下文，丢掉摘要等于只剩一个 Core 同样不认识的名字。

**为什么不需要数据库迁移**（这是当初没做这条的理由，实测不成立）：全库扫描所有 text/jsonb
列，`call_ended` **0 处**；而 `host_declared` 本来就是一个已存在的取值，所以既没有新取值上线，
也没有需要回填的旧数据。（扫描用 `information_schema` 生成 SQL 逐列跑，只读。）

**怎么验的。** 3 处变异验证，逐个确认对应测试转红后再恢复：
① 宿主档位判据改成恒为 `MustHandle` → 档位测试 + 声明测试 2 条红；
② `wants_a_visible_reply` 改成恒为 `true` → 判定测试与**基线档**测试同时红（证明基线档真的
读到了声明）；③ Core 工作状态的摘要分支改回 `_ => String::new()` → 摘要测试红（`left: None`）。
另外宿主侧原先对通话这一路**没有测试**，这次补了基线档的守卫测试。

**行为是否变了。** 对外可见行为不变，两处口径更精确：
- Core 的注意力理由从 `ReliableTask` 变成 `HostDeclared`，显著度从 `must_handle` 的默认值变成
  `host_attention_salience(MustHandle)`——都只进日志/诊断，不影响"要不要花一轮"或"要不要回"。
- 模型上下文里，通话结束那条事件的 `text` 从空变成宿主写的摘要（原先只有类型名，等于什么都
  没带）。

- commit `e65230f`（core + host + `docs/qq-call.md`）、`af70323`（架构文档与本节）。

### 14.3 落盘编码变化不再卡死同版本幂等写

**做了什么。** §13.3 第 5 条那条"锋利的边"——改任何落盘类型的编码都会让执行态快照的同版本
幂等重存判成冲突，每秒一次 `Executive persistence failed`，只能人工跑一次归一化——**按正确
的方式修掉了**：

- 判据从**字节相等**改成**语义相等**：把库里那一份用当前编码器解码、重新编码，等于这次要写的
  值就算幂等重存；写下去顺带把库里的旧编码归一化成当前编码，边自己愈合。
- 实现上两条写路径的 upsert 各加一个 `OR $6`（`$6` 是 Rust 侧算好的布尔量），行锁仍在同一个
  事务里；**没有放松防丢更新**——两个写者状态确实不同时，读回来重新编码仍然不同，照样冲突。
- 新增回归测试：往库里插一行**旧形态**的原始 JSONB → 读出来 → 同版本重存必须成功，且顺手
  补成当前编码；同版本不同状态仍然冲突。夹具是"落盘文档缺一个带 `#[serde(default)]` 的字段"
  ——**2026-09-16 晚 §15 删掉全部读兼容之后改的**：最初那版夹具用旧拼写（`send_message`）
  模拟旧编码，别名一删它就再也读不出来了。也就是说，"可读但字节不同"这一类现在只剩**字段
  演化**这一条路（未知取值直接读失败），夹具跟着换成了它，测试名也改成
  `postgres_a_document_written_before_a_field_existed_restores_at_the_same_version`。
- CI 补上 executive store 的 6 个集成测试——**原先一个都没跑**（CI 的名字清单里没有
  `executive_store`），这条边之所以能长期存在，跟"没人跑它"是同一件事。

**怎么验的。** 本机 PostgreSQL 上真跑：6/6 通过（含新测试与兄弟测试）。再加 2 处变异验证：
把判定函数改成恒 `false` → 新测试以**线上那个症状**（`Conflict`）转红；改成恒 `true` →
防丢更新的兄弟测试转红。两侧都被钉住。（换夹具之后又重跑了一遍：恒 `false` 仍然以
`Conflict` 转红，见 §15.3 第 ④ 条。）

**取舍被推翻的记录。** 原先不修的理由是"无法验证"；这次先补验证手段（本机库 + CI），再改守卫。
顺序不能反。

- commit `97a451a`（store + CI）。

### 14.4 还剩下什么（这一轮之后）

1. **`HostDeclared` 的摘要只进了有界工作状态，还没有进模型的历史上下文**：宿主拼提示词时只从
   `recent_events` 里取 `MessageReceived` / `MessageSent`，所以摘要进的是状态而不是这一轮或之后
   几轮的历史。要不要让"宿主声明的知觉"也进历史，是一个**产品决定**（会改变模型看到的东西），
   不是漏项。当时的通话那一路靠自己的任务提示覆盖了本轮，不受影响。
2. **还没有第二个宿主知觉种类**：通道现在有一个真实使用者，其余候选（群成员变动、戳一戳、
   消息撤回、通话中途状态、世界传感器）都还没接。接一个的成本是**只动 `host_perception.rs`**。
3. **§137.2 / §137.5 之外没再逐句核对**：这一轮只改了§137 的动作名与受影响行。

---

## 15. Core 侧不留任何兼容（2026-09-16 晚，用户点名）

原则：**一个概念只有一个拼写**。Core 不是对外 API——能产出这些取值的只有本仓的宿主与
CLI，而且和 Core 同一个二进制一起发布。留第二套词汇、死变体和"缺字段就按缺省读"的写法，
换来的是"这个概念现在叫什么"没有唯一答案，以及升级窗口里两边语义分叉。

### 15.1 删掉的（词汇类兼容）

| 位置 | 删了什么 | 为什么可以删 |
|---|---|---|
| `event.rs` | `EventType::CallEnded` | 通话结束已走宿主声明通道，没有任何东西再产出它。**它也不落盘**：全库唯一持久化 `EventType` 的列是 `yunxi_expectations.expected_event`，生产库 0 行；有界工作状态只在内存（CLI 本地状态文件只存 memories/open_loops/affects/relations）。§14.2 当时"保留它作读兼容令牌"的理由是**错的**，这里更正 |
| `executive/decision_record.rs` | `DecisionActionKind` 的四个历史变体（`create_open_loop` / `resolve_open_loop` / `start_goal` / `cancel_goal`） | 第三步之后没有任何代码产出它们；生产库 0 行 |
| `executive/decision_record.rs`、`arbiter.rs`、`action.rs`、`intent.rs` | 全部 7 处 `serde alias`（`send_message` / `reach_out` / `use_tool`） | 第五步的数据归一化已经把库里已有的旧拼写全部改写过来（生产库旧值归零），别名不再有读者 |
| `event.rs` | 4 处只服务于旧载荷的字段缺省：`continuation_to_agent`、`visible_reply_allowed`、`ToolCompletedEvent.{output,requires_follow_up}`、`ToolFailedEvent.{detail,requires_follow_up}` | 字段是"总会序列化"的（没有 `skip_serializing_if`），所以缺省只在读旧载荷时起作用；宿主与 Core 同仓同发，没有旧载荷 |
| `action.rs`、`intent.rs` | `SpeakAction` / `CognitiveIntent` 的 `medium`、`notification_policy` 缺省 | 同上：动作与意图都是在线的，不落盘 |

**行为变化（一处，且是有意的）**：旧拼写与缺字段载荷现在**读失败**，而不是被宽容成某个
缺省。这不是退化——它把"库里还有没归一化的值"从一个静默的猜测量变成一个响亮的错误。

### 15.2 保留的（不是同一类东西）

- **21 处与 `skip_serializing_if` 配对的 `#[serde(default)]`**：序列化会省略它们，所以
  反序列化必须能补回来——这是**往返所必需**，不是兼容。`MessageContent` 的
  `attachments`/`voice`/`sing`/`sticker` 就在这一组里（`{"text":"x"}` 必须能读回一个纯文本）。
- **落盘文档里的字段缺省**（`working_memory`、`mind/snapshot`、`executive/{plan,outgoing,conflict}`、
  `SelfEfficacyEvidence` 等）：这是**状态文档长出字段的方式**。删掉它们等于宣布"任何一份
  旧状态文档都必须已经含有今天才加的字段"——那正是 §14.3 刚修掉的那种部署楔子，
  只不过换了个方向。
- **宿主的 `DeliveryActionKind`（`send_message` / `reach_out`）**：它不是兼容，是**持久化
  指纹的哈希输入**（§5.1），改了会让 1997 行历史账本无法重算指纹。而且它在宿主侧，不在 Core。

判据一句话：**`default` 与 `skip_serializing_if` 配对 ⇒ 结构性；单独出现在总会序列化的
字段上 ⇒ 兼容**。76 处"单独"里只有上表那几处是文档明说为旧载荷服务的,其余是落盘文档的
字段演化。

### 15.3 怎么验的

- **3 处变异验证**（都在删完之后再加回去，确认守卫会咬）：
  ① 给 `DecisionActionKind::Speak` 加回 `alias = "send_message"` → `decision_records_have_exactly_one_persisted_spelling_per_concept` 变红；
  ② 给 `ToolCompletedEvent.output` 加回 `#[serde(default)]` → `tool_events_require_every_field` 变红；
  ③ 给 `CognitiveIntent` 的 `Wire::Speak.medium` 加回缺省 → `tool_intents_have_one_spelling_and_no_field_defaults` 变红；
  ④ 把快照 store 的语义判据改回恒 `false`（等价于回到按字节比较）→ `postgres_a_document_written_before_a_field_existed_restores_at_the_same_version` 以线上症状 `Conflict` 变红（§14.3 的边在新夹具下同样钉得住）。
- **变异验证暴露了两个守卫自身的漏洞，都已修**：原来"一次删两个字段"和"手写一条本来
  就不合法的载荷"这两种写法，在只加回**一个**缺省时都不会失败（别的字段还缺着/载荷本来就
  不合法）。现在都改成**逐字段**、并且**从一条完整载荷里拿掉字段**。教训与 §1.2.1 的两半
  机制同源：守的是"逐个"，就不能图省事一次验一批。
- **数据面复核**（只读）：全库逐列扫描 `call_ended` = 0 处；`yunxi_expectations` 0 行；
  `yunxi_executive_snapshots` 1 行；有界工作状态不落盘（无对应表）。
- 全仓测试、`clippy`、`fmt` 全绿。

**唯一的上线前置条件**（因为它是"删除"，不是"新增"）：部署新二进制之前确认期望表里没有
指向 `call_ended` 的模式——

```sql
SELECT count(*) FROM yunxi_expectations WHERE expected_event::text LIKE '%call_ended%';
```

实测 0。若不为 0，那些期望永远无法被兑现（事件类型已经不存在），应删除这些行；这不是
"改写历史"，而是清掉一条不可能满足的等待。

### 15.4 这一轮之后剩下的

- **§15.2 那两类保留项**：它们是结构性的，不是兼容。若哪天要把落盘文档的字段缺省也去掉，
  那是一次**独立的、带数据核对**的改动（每一份历史文档都必须已经含有今天才加的字段），
  不该混在"清兼容"里做。

---

## 16. 宿主接缝上的最后一处兼容（2026-09-16 晚，用户点名）

> **已被 §17 取代**：这一节把 `release_unexecuted` 改成了必需方法，方向对但不够——它只让
> 编译器逼人写一行，不保证答对；而且它没有碰真正的隐患（Core 要在几十条放弃路径上记得
> 通知）。§17 把它整个删掉了。原文保留作决策留档。

## 16.1 改了什么

`ActionPort::release_unexecuted` 原来带一个**空实现**默认方法，注释写的是 *"The default is a
no-op so existing adapters remain source-compatible"*——Core 面向宿主的 API 里最后一处带兼容
味道的默认值，而且它的失败方向是**开的**：这个方法释放的是宿主自己领走的预留（一次性工具票据、
已占路由、已预留会话槽位），Core 只在动作根本没跑到执行边界时才调用它，所以漏实现不会以任何
可见形式冒出来，只会静默泄漏。

现在它是**必需方法**（无默认实现）。给"没有预留"的宿主留了 `yunxi_core::no_host_reservations()`
省掉重复的 `Box::pin(async {})`，但方法本身仍然要自己写出来——也就是每个适配器都要自己回答一次
"我的宿主有没有预留"。

## 16.2 影响面与验证

- 仓内 **38 处** `impl ActionPort` 全部补齐：Core 内部 35 个测试假实现（`runtime.rs` /
  `arbiter.rs` / `channel.rs` / `driver.rs`），宿主侧 3 处（`QqActionAdapter` 本来就有、
  `bridge.rs` 的测试假实现、`apps/yunxi-cli` 的 `FakeEnvironment` 与验收测试）。
- **仓外适配器会编译失败**——这是有意的：这是一次 API 变更，新宿主必须显式回答这个问题。
- **变异验证**：把 QQ 适配器（`plugins/model/src/yunxi/delivery.rs` 的 `QqActionAdapter`）的实现
  删掉 → `cargo clippy -p model` 报 `E0046: not all trait items implemented, missing:
  release_unexecuted`，并指到 `impl ActionPort for QqActionAdapter`；恢复后 clippy 干净。
  全仓测试（1201 + 418 + 14 + 10）与 `fmt`/`clippy` 全绿。

## 16.3 配套：接入新宿主的清单

同一轮里在架构文档加了 **§140 接入一个新宿主：清单**：三件套（`ChannelAdapter` /
`ActionPort` / `DeliveryResolver`）、要注入的 `CoreServices`、组装入口，以及两条"不该动 Core"
的路（知觉走 `HostDeclared` 声明；落点与媒介走 `Act` 或 `MessageContent` 的提示）。§140.7 是
自检：**"必须改 Core 才能接这个宿主"不是接入步骤，是设计缺口**。

写清单时当场核出并改正了两处自己想当然的说法：`PlatformId` 的格式是 `[a-z][a-z0-9_-]*`
（大写被拒），以及 `SpeakMedium` 封闭的真正理由是 Core 拿它判两件事
（`TurnOutputMustBeAMessageToAConversation`、`CallRequiresSpeech`），`rings_peer()` 是宿主侧
用来决定怎么送的——不是 Core 的静默门控。

---

## 17. 投机预留改成自带租期，端口不再有"释放"这个契约（2026-09-16 晚）

**起因**：§16 把 `release_unexecuted` 改成必需方法之后用户问"有没有更好的实现方式"。查完
代码，§16 的方向对但份量错——它只保证适配器**写过**这个方法，不保证**答对**（真有预留的
宿主照样可以写 `no_host_reservations()` 编译通过），而且真正的隐患在另一边。

### 17.1 查清的事实

宿主侧一共三处**投机预留**，都是宿主在**计划时自己领的**（Core 还没要求它做任何事）：

| 预留 | 领取点 | 原本的兜底 |
|---|---|---|
| 工具票（一次性 `ReplyTicket`） | `core_model.rs` 的 `register_batch_with_policy` | **只有容量淘汰**，而且按**年龄**扔——正好可能扔掉一张还在慢回合里活着的票 |
| Mind 围栏 | `register_mind_outgoing_fence` | 已有 `OUTGOING_FENCE_TTL_MINUTES` |
| 表达预备（`Prepared` outgoing） | `model/interrupt.rs` 的 prepare | 已有 `PREPARED_OUTGOING_LEASE`（5 分钟） |

释放却要 Core 在**每一条放弃路径**上记得通知：`runtime.rs` 里 `release_unexecuted` 出现
**41 处**。所以这套是"协作式清理 + 按年龄淘汰兜底"，两边都不是按**活性**判的。

### 17.2 做了什么

1. **工具票补上租期**（另外两处已经有）：`HostToolTurnCapability` 记 `registered_at`，
   `HOST_TOOL_TURN_LEASE = 5 分钟`，在每个入口（注册 / 批注册 / 认领）先清理过期项。
   5 分钟是算出来的：Core 把一轮的整个动作阶段限在 65 秒
   （`DEFAULT_PLAN_ACTION_DISPATCH_TIMEOUT`），所以它一定覆盖真实回合，又远短于"永远"。
   过期**直接丢**（不像表达预备那样转成"未知"）：票没被认领就意味着那个工具根本没跑，
   没有需要保留的观察窗口。**过期票不可认领**（fail-closed），迟到的调度认领不到它。
2. **删掉 `ActionPort::release_unexecuted` 整个契约**：trait 方法、`ActionPortReleaseFuture`
   类型、`no_host_reservations()` helper，以及仓内 **45 处**实现（Core 内部测试假实现 +
   QQ 适配器 + CLI + 验收测试）与 Core 侧 41 处调用点（含两个包装函数）。
   端口因此回到它本该有的**两个方法**（表达 / 作为），§16 那个"必需方法"义务也随之消失。
3. **三个断言"Core 通知了端口"的 Core 测试改写**为它们真正该钉的东西：预检失败**一次都不
   调度端口**（`calls == 0`）、端口失败仍是结构化结果、端口说"先不发"仍是结构化结果。

### 17.3 顺带查出的一个真回归（已修）

删掉通知之后出现一个新问题：票在租期内仍占着 key，而**批注册遇到重复 key 会拒绝整批**。
而"同一个事件被重新处理"这条路径真实存在（collision 投影被容量拒绝、或 runtime 关闭时，
未提交的尾部按原序恢复并重跑）——以前靠"放弃即通知"能重新注册，现在会被自己那张旧票挡住。

修法：**同一张票 + 同一个信封的重复注册算幂等重放**（`holds_identical`），接受它、且**不改动
原票**（不延长租期、不重新占容量）；**票不同就是抢占，仍然拒绝整批**——这与原有测试
`duplicate_tool_key_cannot_replace_a_ticket_and_newer_ingress_stales_it` 钉住的保证一致
（它钉的正是"更新的 ingress 不能顶掉原票"）。

### 17.4 怎么验的

- **变异 E**：把租期清理改成空操作 → `a_forgotten_tool_ticket_expires_instead_of_leaking`
  以"过期的票不该再占容量"变红。
- **变异 F**：把"同票重放"改成一律拒绝 → `replaying_the_same_tool_batch_is_idempotent_while_its_ticket_still_lingers`
  以"同一张票的重放必须被当成幂等，而不是被自己挡住"变红。
- 新增两条测试都覆盖两头：**没过期的票仍然占容量/仍可认领**（租期不是提前放行），
  **过期的票不可认领**（fail-closed），**新票照旧可认领**。
- 全仓测试（1203 + 418 + 14 + 10）、`fmt`、`clippy`（0 警告）全绿；本机 PG 上 store 集成
  6/6。删除通知后顺手修掉两处退化成 `if let Err(e) = ... { return Err(e) }` 的 clippy 警告
  （现在能写成 `?`）。

### 17.5 取舍（写清楚，不假装没有）

- **放弃不再立刻释放**：以前 Core 一放弃就通知宿主撤销，现在最长等一个租期（5 分钟）。代价
  是这段时间里那张票仍占一格容量、且**理论上**能被一次迟到的调度认领（认领仍要过信封指纹、
  actor 路由、成员/管理员等全部 fail-closed 检查）。收益是：漏掉任何一条放弃路径都不再永久
  泄漏——从"可能永远"变成"最多 5 分钟"。
- **端口少了一个方法**，但宿主多了一条硬要求：**你投机领的东西，寿命由你负责**。这条已经写进
  架构文档 §140.1 的接入清单，新宿主照着做。

## 18. 部署验证查出的一处真回归：桥的残留终态被当成了"刚发生的通话"（2026-09-16 晚）

### 18.1 现象

`f02b6bb` 上线后，服务每次启动约 5 秒都会多出一行：

    Yunxi call ended: peer=3052405886 person=f3d83f2c-… self_initiated=false outcome=unanswered duration_secs=0

它不是真有人打过电话：**最近一次真实通话是 09-13 01:40**（来电、进房），此后三天没有任何
真实通话，而 09-16 的三次重启各报了一通。日志里 24 小时重启 14 次，只有 3 次报——正是
带上这行代码的那几个版本（**同一个坑在不同版本上表现不同，别把两次观测当成同一份代码**）。

### 18.2 根因

两个事实叠加，缺一不可：

1. **桥是常驻进程**（QQ 客户端里的 AVSDK 插件，自 09-12 11:06 起没重启过，而 bot 重启了 14 次），
   它的通话状态**跨进程存活**。所以每次启动都会读到上一次通话的 `ended`——那行既有的
   `QQ 语音通话桥报告已挂断` INFO 一直如此，属正常噪音。
2. §14.2 把通话结束迁到宿主声明通道时，`record_core_call_ended` 挂在了 `CallPhase::Ended`
   分支上、**没有加守卫**；而同一个分支里的漏接通知 `is_missed_call` 早就有守卫（要求
   `previous.is_live()`，注释里写明正是 2026-09-12"把残留结束状态误判成漏接"的教训）。
   于是这份陈旧记忆被原样转成了 Core 的一条真实知觉事件。

影响：`initiated_by_self=false` → `ObserveOnly`，不跑规划、不发消息，但会进她的有界工作状态
（「对方打来一通语音通话结束了：未接听，通话 0 秒」）——**每次重启后她开头就以为你给她打过
电话而她自己没接到**，这会进上下文，可能在她下一条回复里冒出来。工作状态是进程内内存，
危害窗口＝该进程存活期。

潜在更重的变体：若重启时桥残留的 `dialedUin` 非空（上一通是她拨的），则
`initiated_by_self=true` + `unanswered` → **`MustHandle`** → 一开机就跑一轮规划，任务提示是
"你刚才主动打了一通语音电话，但没能接通"，她可能真的发出这条消息，且**每次重启都来一遍**。
可达性未能证明：`dialedUin` 由 QQ 客户端内的 AVSDK 插件产生，服务器上没有可读源码。

### 18.3 判据与改法

**只报这个进程亲眼见过的那一通**——这是对 §1.2 "声明的诚实性"的一次补课：宿主不能把桥的
跨进程记忆当成自己的观察。

`call_end_to_report(traced, state)` 两个来源二选一：见过它活跃（`traced`），或者这一通是
本进程拨出去的（新增进程内 `DIALED_THIS_PROCESS`，拿到 AVSDK 回执时写入、报收尾时消费）。
**不看桥的 `dialedUin`**——那正是不可信的陈旧记忆。呼出的通话不会进 ringing/connected，
所以自己拨的那一通永远走不到 `traced`，两条来源缺一不可（只留 `traced` 会把 T3 那条
"没接通就改发消息"的路整条废掉）。

`DIALED_THIS_PROCESS` 带 1 小时 TTL 与 64 条上限（与 `PENDING_OPENINGS` 同一套收口写法），
兜住"桥始终没报告收尾"的异常情形。

### 18.4 怎么验的

- **变异 G**：把 `call_end_to_report` 退回旧行为（信任 `state.dialed_uin`）→
  `a_call_this_process_never_watched_is_not_reported` 变红（`没见过的来电不该上报 left: Some(3052405886)`）。
- **变异 H**：删掉拨号回执处的 `remember_dial(peer)` → 既有端到端用例
  `dial_peer_dials_through_the_bridge_and_needs_the_receipt` 变红。接线本身也有断言，不靠
  新测试的间接覆盖。
- 新增三条：没见过的来电、桥残留的"她自己拨的"终态都不报；亲眼见过或本进程拨出去必须报、
  且只报一次；记录的过期与超量收口。
- 全仓：model 1211 / core 420 / CLI 10 / 验收 14 全绿，`fmt`、`clippy`（0 警告）。

### 18.5 留下的教训

**部署验证不是走过场。** 这次回归在单元测试、clippy、变异验证里全都看不出来——它只在
"常驻的外部桥 + 本进程重启"这个真实组合下出现。判据是"**这个进程观察到了什么**"，而不是
"系统里现在是什么状态"：凡是把**跨进程存活的外部状态**当作本进程观察的代码，都该在这里
过一遍。§14.2 当时的验收只覆盖了"事件能不能送进 Core"，没覆盖"这条事件凭什么是真的"。

## 19. 外呼接线判定：桥的相位是瞬时的，判据必须落在持久时间戳上（2026-09-16 晚）

### 19.1 现象（第一次真实外呼接通之后）

用户在私聊说"给我打电话"，她调 `call.start`，桥受理（`dialAcceptedAt`）、AVSDK 回了回执
（`dialReachedAt` + `dialPeerOnline=true`），她按设计回了"已经拨出去啦，你的手机应该正在响"。
随后：手机确实响了、用户也接了（他在私聊里打字"现在接通了"），但**她那侧全程没有声音**；
她还在文字里说"接通啦，听到你声音了""你说话我听着"——**一整套虚构的对话**。

日志里同一时刻的另一半：桥报 `phase=ended`，我们判"外呼已收尾、未接听、0 秒"，于是给她
触发了"没接通就改发一条消息"的收尾；而真正的通话结束（`endedAt` 又推进了一次）**没有任何
反应**，因为相位一直停在 `ended`，`phase != observed_phase` 再也没成立过。

### 19.2 根因：不是我们采样慢，是那个相位本来就只有 125 毫秒

桥插件的源码（`src/bridge/napcat-plugin/index.mjs`）写得清楚：

```js
} else if (command === 20004) {                                  // 进房
    state.avHost.enterRoomOutputAt = new Date().toISOString();
    state.call.phase = Array.isArray(value) && value[0] === 0 ? "connected" : "ringing";
} else if (lowerName === "ons2cactiontoavsdK" && ... destroyReason ...) {   // 房间销毁
    state.call = { ...state.call, phase: "ended", endedAt: now, endReason: args[0].destroyReason };
}
```

外呼接通时：`20004` 把相位设成 `connected`，**125 毫秒后**一条 S2C destroy 又把它改写成
`ended`。250 毫秒的轮询几乎必然只看到 `ended`——于是"接通"被读成了"没接通"，
`docs/qq-call.md` 里"呼出的通话不进 ringing/connected"这条旧结论，本来就是**采样造成的
错觉**，不是桥的行为。

而她"虚构对话"也不是模型凭空的：宿主没有把"这通到底通没通"如实交给她——她说"已经拨出去
了"是基于回执（真的），说"听到你声音了"则是没有任何音频会话时的想象。会话没起来，
因为她那条启动判据也是 `phase == Connected`。

### 19.3 判据与改法（外呼只认时间戳）

- **接通**：`avHost.enterRoomOutputAt` 晚于本次 `dialedAt`。前者在 `/v1/status`（`call`
  对象里没有），所以只在"有外呼在飞"时按 1 秒节流去问它——这个端点比
  `/v1/calls/current` 重。
- **结束**：进房之后**又出现**一条 `endedAt`，且它距进房已出宽限窗
  （`OUTGOING_END_GRACE = 3s`，用来把那条 125 毫秒的建立期 destroy 排除掉）。
  会话里记的是"开始时的 `endedAt`"，此后**再变**才算结束。
- **会话存活**：`SessionLiveness::{IncomingPhase, OutgoingRoom}`。来电照旧看相位，
  外呼看上面那条规则；外呼的会话寿命就是通话寿命，收尾时把**真实时长**写进诊断
  （改之前外呼没有 `begin_call`，`finish_call` 改不到记录，报到 Core 的永远是"0 秒"）。
- **去重**：`enterRoomOutputAt` 是时间戳，通话结束后**不会清空**。所以调度器按
  `dialedAt`（缺失退回 `dialReachedAt`）记住"这一通已经收尾过"，否则下一轮会把它再当成
  "刚接通"，同一通电话被反复开会话。
- **陈旧状态不许当作"刚刚发生"**（与 §18 同一条判据，**这条是改的过程中自己撞出来的**）：
  调度器记下自己的启动时刻，`dialedAt` 早于它的一通一律记为"已收尾、不处理"——否则每次
  重启开机第一轮都会拿上一通去开会话。另加一档 `OutgoingDisposition::Over`：进过房、
  且 `endedAt` 已出宽限窗＝"接通了但已经结束"，**绝不能开会话**（那是对着没人的房间说
  几十秒），按桥的时间戳把真实时长写给 Core，并在日志里明说"本进程未参与会话"。
- **桥抖了不下结论**：探测失败时既不说接通、也不说没接通（尤其不能报"没接通"）。

### 19.4 怎么验的

- 新增四条用例：用**线上真实时间戳**钉住"相位说 ended 也不能推翻真实进房"
  （`dialedAt=04:42:12.710` / `enterRoomOutputAt=04:42:22.264`）、宽限窗内外两条
  `endedAt`（125 毫秒 vs 72 秒）、陈旧通话不会被当成"刚接通"（`Live`/`Over`/新鲜度）、
  进房时间从 `/v1/status` 的 `avHost.enterRoomOutputAt`
  读出来（替身把路径与形状一起钉住，替身也照旧认真鉴权）。
- **变异 I**：把 `outgoing_answered` 改成恒假（等价于"只看相位"的旧行为）→
  `a_phase_that_says_ended_does_not_undo_a_real_room_entry` 变红。
- 全仓：model 1215 / core 420 / CLI 10 / 验收 15 全绿，`fmt`、`clippy`（0 警告）。
- 线上复核（部署后）：日志应出现 `QQ 语音通话外呼已接通（进房 …）`，通话结束后一次
  `Yunxi call ended: … self_initiated=true outcome=completed duration_secs=<真实秒数>`；
  她在那通里说的话才算真的说给用户听过。

### 19.5 留下的教训

**同一个字段，对不同的通话形态可能根本不是同一件事。** 来电的 `phase` 是可信的状态机，
外呼的 `phase` 是一个会被下一条信令覆盖的瞬时值——把两者当同一种东西读，得到的是
"看起来有判据、其实是采样噪声"的代码。凡是桥/宿主这类**跨进程、异步、事件流**的接口，
判据要落在**单调、只增不减、不会被覆盖**的量上（时间戳、计数器），而不是"当前值"。

### 19.6 同一个坑的第二次：证据必须能**归属到本通**（2026-09-16 13:07，已修）

`8388e3e` 上线后的第一次验证就翻车，而且翻在同一个根上：**桥的 `endedAt` 与
`enterRoomOutputAt` 都是"最近一次"的值，不随通话结束清空**。这一轮我只想到
"进房时刻要晚于本次拨号"，却漏了 `endedAt`——于是新旧证据混在一起：

- 新的一通刚拨出去（`dialedAt=05:07:04.098Z`，回执 `dialPeerOnline=true`），上一通的
  `endedAt=04:43:34.946Z` 还在桥里；
- `looks_over` 看到 `endedAt` 有值就成立 → 去问进房时间 → 拿到的是**上一通的**
  `enterRoomOutputAt=04:42:22.264Z` → 早于本次拨号 → 判"没进过房" → **同一秒**报出
  `QQ 语音通话外呼无人接听`，并把这一通标记成已收尾。

现场数据说明这一通**其实接通了**：`enterRoomOutputAt=05:07:07.568Z`（拨号后 3.5 秒，
用户接起来了），157 毫秒后那条建立期 destroy 才是 `endedAt=05:07:07.725Z`。按修好后的
判据，这一通正好落在 `Live` 上，该起会话——它本该是第一次她真的开口。

修法：新增 `outgoing_end()`，**结束证据与进房证据都必须晚于本次 `dialedAt`**；
`looks_over` 也不再问相位（相位对外呼本来就是上一通留下的陈旧值），只认"属于本通的
`endedAt`"。回归用例用线上这两组时间戳钉住。

**教训**：判据不是"这个字段有没有值/变了没有"，而是"**这个值属于我正在处理的那一个
对象吗**"。只要数据源是"最近一次的聚合状态"（而不是一次调用一份），每条证据都必须
带归属，否则旧值会冒充新值——这与 §18 那条（跨进程的陈旧状态）是同一个错误的两个面：
一个是**跨进程**，一个是**跨通话**。

## 20. 通话中对方打字：进电话，用语音回（2026-09-16 晚，用户点名）

### 20.1 问题

用户实操时在通话里打字，她的回复落到**聊天窗口**而不是电话里：

```
13:14:51  用户（通话中打字）：你在电话里说你好
13:14:52  [send] [to private …]: [reply]你好呀，能听到说话真好。      ← 回到聊天里去了
13:15:07  用户：别发聊天说，在电话里说
13:15:10  [send] [to private …]: [record]                          ← 她只好在聊天里发语音消息
```

两条路本来就各走各的：电话那条（采集 → ASR → 模型 → TTS）只吃音频；私聊文本走 Core，
回复自然从聊天出去。于是通话中会出现"电话里沉默、聊天窗口里却在说话"的割裂。

### 20.2 改法：让打字从**同一条门**进电话

- `Job::Message(String)`：一个不用识别的"对端说了一句话"。
- 把"对端说了一句话"之后的整段（挂断关键词、写进电话历史、生成回复、TTS 说出来、
  把这一轮真跑过的工具钉进历史）抽成 `handle_peer_turn()`，语音那条路与打字那条路
  **共用同一段**。分开写迟早出现"打字那条少了挂断或工具证据"的偏差——而这类偏差
  在电话里表现为"她说发了、其实没发"（§12 的老毛病）。
- 注册表 `ACTIVE_CALL = (对端 QQ 号, 送话通道)`，会话开始登记、退出时由 `Drop` 守卫摘掉；
  `deliver_typed_line(peer, text)` 供私聊入口调用。
- 私聊入口的接管条件：**纯文本** + **非 `#` 命令** + **正在和这个人通话** +
  **真的送进去了**。任一条不满足就照常走文字路——**宁可回一条文字，也不要吞掉这句话**。

### 20.3 怎么验的

- 新增用例：没在通话不接管；正在和他通话时原话进电话；别人的消息不接管；空白不送；
  队列满时退回文字（不吞）；会话收尾后不再接管。
- **变异**：把 `deliver_typed_line` 改成"永远返回 true"（也就是"不管送没送进去都
  当接管了"）→ 该用例以"队列满时退回文字路"变红。
- 全仓：model 1218 / core 420 / CLI 10 / 验收 15 全绿，`fmt`、`clippy`（0 警告）。

### 20.4 取舍（写清楚）

- **只接管文本**：图片/语音/表情不接管（没法"说"）；
- **命令不接管**：`#打给我` 这类控制指令必须在电话中也能用；
- **不额外发文字**：用户点名的就是"在电话里说"，所以被接管的那条不再从聊天回；
  要留文字记录时改这一处即可（一行）。

## 21. "让她挂电话，她不挂"：一个 clone 把通道寿命拖长了 15 秒（2026-09-16 晚）

### 21.1 现象

用户让她挂电话（通话中打字"好了好了你挂了吧"），她识别到了、也道别了，但**真正挂断
发生在 19 秒之后**——用户等不及，自己挂了。日志：

```
13:41:54  QQ 通话对方要求挂断，播报道别后收尾
13:42:13  [WARN] QQ 通话回复链未在限定时间内收尾     ← 15 秒的 RESPONDER_DRAIN 白等
13:42:13  已请通话桥挂断这通电话（AVSDK Close）
```

桥那边其实是好的：`hangupAcceptedAt` 在请求后 3 毫秒、`endedAt` 再 0.87 秒后，`endReason=1`。

### 21.2 根因：是我 §20 那个改动引入的

通话会话收尾靠 `drop(job_tx)` 关闭任务通道，回复链在 `recv()` 上收到 `None` 才退出。
而 §20 加的通话登记表里**存了一份 `job_tx` 克隆**，它一直活到 `run()` 返回——于是：

    drop(job_tx) → 通道没关（还有登记里那份克隆）→ 回复链一直阻塞在 recv()
                 → 15 秒 drain 超时 → 才去挂电话

时间线可以印证：13:15 那通（改动前收尾）**没有**这条 WARN；13:33 部署了 §20 之后，
13:41 这通就有了。同一份代码、同一个收尾路径，差别只有那次部署。

### 21.3 改法与验证

- 收尾时**先摘登记**（`drop(active_call.take())`）**再关通道**；`Drop` 守卫仍留着兜底
  （提前 `return` 的路径）。
- 顺手加一道保险：道别最多播 `FAREWELL_SPEAK_TIMEOUT = 8s`，合成/播放卡住也必须走到
  `request_end`——否则对方要求挂断后这通电话永远不会被我们挂断。
- 回归用例钉住机制：**登记活着时通道不会关闭**（有界等待断言它"没关"），摘掉之后
  才关；并用有界等待，保证变异时是**失败**而不是把测试挂死（第一版就写成了无界
  `recv().await`，变异下直接把测试挂住——顺带记一笔：测试里的等待都要有界）。
- 变异：把 `ActiveCallGuard::drop` 改成不清登记 → 该用例变红。

### 21.4 教训

**往全局登记里存 clone，等于悄悄延长那个资源的寿命。** 通道/锁/句柄这类东西的
生命周期一旦被"登记表"接管，所有依赖"最后一个持有者释放"的收尾逻辑都会静默失效——
而它失效的样子是"什么都没坏，只是慢了 15 秒"，比直接报错难查得多。加这类登记时，
必须同时想清楚"谁负责提前摘、摘的时机相对于别人的收尾逻辑在哪"。

## 22. 刚通过电话她却不记得：记录写错了库 + 一道该按口径收窄的闸门（2026-09-16 晚）

### 22.1 现象与根因（两层，缺一不可）

用户刚和她通完电话，转头在**群聊**里问她，她一点都不记得。查下来是两件事叠在一起：

1. **记录写错了库**：`archive_call` 只写 legacy 的 `MEMORY_MANAGER`，而生产回复路径读的是
   **Core 的 Postgres 记忆**（Core 侧的兼容读路径按 §15 已删）。所以那份通话记录对生产
   路径**完全不可见**——不只是群聊，私聊里也问不出来。
2. **群聊的隐私闸门**：即使写进 Core，`planner_input_with_context` 里的 person 作用域召回
   原本只在"只属于他"的场合展开（`event_is_private_to`），群聊里一条都不取。这道闸门是
   有意的（注释写明"群聊是公开场合"），所以这一步必须由用户定口径，不能自己拍。

### 22.2 改法

- `archive_call` **两处都写**：新增 `remember_person_memory()`（QQ 号 → Person 作用域 +
  `write_memory`）写进 Core 的记忆库；legacy 那份保留（旧路径与旁路工具仍读）。
- **口径（用户 2026-09-16 选定）**：群聊里允许召回**提问者本人**的 person 作用域记忆——
  即"他自己跟她说过的话"，含刚通过的电话。实现上是把 person 作用域的记忆召回移出
  `event_is_private_to` 闸门；**作用域按发言人取**，所以别人的私聊记忆一条也进不来。
- **仍未放开**：他名下的未完结线索与目标（那是她的行为状态，不是"他记起自己说过什么"，
  在公开场合展开会改变她在群里的行为）。
- 隐私文档 `docs/privacy.md` 写明这条口径**及其后果**：在群里问，她可能当着其他人复述
  **提问者自己**说过的内容；要完全不外露就去私聊问。

### 22.3 怎么验的

- Core 里原本有一条正好钉住旧口径的用例 `group_turns_never_load_the_speakers_private_person_context`，
  改写成 `group_turns_load_the_speakers_own_memories_but_not_his_loops_or_goals`：断言被召回的
  作用域**恰好是** `[Conversation, Person(发言人)]`，且该人的线索与目标**仍然不进**群聊回合。
- **变异**：把召回重新塞回 `event_is_private_to` 闸门内 → 该用例变红。
- 全仓：model 1218 / core 420 / CLI 10 / 验收 15 全绿，`fmt`、`clippy`（0 警告）。

### 22.4 遗留

- **已经在 legacy 里的历史通话记录**不会自动出现在 Core 记忆里（迁移是 CLI 一次性回填）。
  部署后**新的**通话会被记住；要把旧的补进去，需要跑一次回填（属数据库操作，另行确认）。
- 这条口径只覆盖"记忆"。Mind 那条路对私聊作用域的整体恢复仍走 `ConversationKind::Direct`
  （群聊不恢复），本次没有动它。

## 23. 12:17"工具失败后她全程沉默"：端口不返回 = 整个世界停摆（2026-09-16 晚，结案处理）

### 23.1 先把事实钉死

12:17 那次的日志里有一条**关键缺失**（当时没注意）：没有 `Yunxi silent turn memory
recorded`。那条记录是回合**收尾**时写的（`on_turn` → `record_planned`），而 12:42、13:14
两次成功的外呼都在工具调用后 1 秒出现了它。`record_planned` 内部没有提前返回，所以：

> **那个回合根本没跑完。** 不是"跟进轮被拒"、也不是"规划器选择沉默"——是动作派发返回
> 之后卡住了。而且 12:17 之后 6.5 分钟一条日志都没有（连反思、健康行都没有），
> 与"Core 的认知循环是一个任务、卡住就整个停摆"完全吻合。

对照：`ToolCompleted` 那两次一切正常。差别只有失败分支（`NoReceipt` 走 `Err` →
`succeeded = false`），以及"卡住"恰好只在这一支出现。

### 23.2 找到并修掉的两处结构性缺陷

**一、失败分支的旁路记账同步跑在 async 路径上。** `execute_inner` 里：

```rust
// Never blocks the tool path (v4 §248).   ← 这句承诺以前只是写着的
if result.is_err() { world_model::record_tool_failure(...); }
else { world_model::record_tool_retry_outcome(...); }
```

这两个函数内部会拿世界模型的**全局 `std::sync::Mutex`**（`with_world`，一次失败要拿两次）。
放在 async 路径上时，只要那把锁被别的线程占着，这个工具动作就永远不返回；而 **Core 平台
中立、连超时设施都没有**——端口不返回就等于整个认知循环停摆。更要命的是：同步等
`std::sync::Mutex` 是**不可被 async 超时打断**的。现已挪到 `spawn_blocking`：记账是旁路，
工具路径绝不因此等待（恢复它注释里承诺的语义）。

**二、端口对自己的动作没有任何上限。** 现在 `execute_tool` 整段（工具执行 + 票释放）套上
`CORE_TOOL_ACTION_TIMEOUT = 90s`：超时**回一个 `ToolFailed{host_action_timeout}`**，让 Core
照常收尾、照常给她一轮跟进；票释放单独限 `10s`（票自带租期，宁可让它过期也不拖住回合，
台账 §17 的口径）。

### 23.3 怎么验的

- 新增用例 `a_stuck_tool_action_becomes_a_failed_result_instead_of_hanging_the_turn`：喂一个
  永不完成的 future → 必须在 30 毫秒内变成 `ToolFailed{host_action_timeout}`；正常返回原样透传。
- **变异**：把超时映射改成 `ToolCompleted` → 该用例变红。
- 全仓：model 1219 / core 420 / CLI 10 / 验收 15 全绿，`fmt`、`clippy`（0 警告）。

### 23.4 诚实交代（还没证到的那一步）

**具体是哪个 await 卡住的，仍没有直接证据**：本地没有能复现"卡住"的脚手架（要起完整宿主
栈），而当时代码里也没有端口侧日志。现在的兜底把结果**从"静默 + 全停摆"改成"一次正常失败
+ 明确日志"**——下一次任何工具失败都会二选一地留下证据：

- `QQ 工具动作超过 90 秒未返回` → 卡在工具执行或票释放里（并已自动降级成失败）；
- `QQ 工具票释放超时` → 卡在释放那一步；
- 两条都没有、却仍然沉默 → 说明卡点在 Core 内部，得换一处兜底。

要继续收紧的话，最直接的验证是复现失败分支（把手机 QQ 下线一分钟，让她打电话——拨号拿不到
回执就是 12:17 那一支），届时日志会直接告诉我们是哪一类。

## 24. legacy 库退役第一步：拆掉 Core↔legacy 的兼容层（2026-09-16 晚）

### 24.1 背景

数据已经全部迁进 Core（§22 的通话记录 + 本次的 2494 条记忆、130 份用户档案、5 群档案、
5 会话摘要）。但 `kovi_bot_memories` 仍在增长——因为 V2 存储每次写入都会**在同一个事务里**
往 legacy 表投一份兼容副本，召回时又把 legacy 的行**合并**回来，删除/清理时还要删双胞胎。
"两个库"的耦合就在这一层。

### 24.2 拆掉了什么（`yunxi/memory_store.rs`）

| 位置 | 旧行为 | 新行为 |
|---|---|---|
| `remember` | 写 Core + 同事务 upsert legacy 副本 + commit 后 publish 缓存 | **只写 Core** |
| `recall` | 读 Core + 合并 legacy 表的行、按 id 去重 | **只读 Core** |
| `forget` | 删 Core + 按 subject/context 谓词删 legacy 双胞胎 | **只删 Core** |
| `cleanup` | 删过期/超量行 + 逐个删 legacy 双胞胎 | 只删 Core（并改为用 `rows_affected` 计数） |

随之删掉：`migration_inserted_legacy_ids`、`delete_legacy_copy`、`legacy_scope(_in_transaction)`、
`legacy_kind`、`importance_to_legacy`、`matches_text`、`to_core_memory`、`core_kind`、
`DeletedCoreMemory` 及七个 legacy 专用常量；`MemoryManager` 那边删掉六个只服务投影的
`pub(crate)` 方法（upsert/publish/find_duplicate/两个按作用域删/一个按作用域读）。
`archive_call` 里我上一轮加的 legacy 那一半也去掉了（冗余且还在写 legacy 表）。

**一处语义变化（有意）**：以前"QQ 映射畸形"会让 `remember/recall/forget` fail-closed——
那是**兼容层**的约束（解析不出作用域就不敢往 legacy 写）。兼容层没了，Core 记忆只认调用方
给的作用域 id，删除也带 scope 谓词，构造不出跨作用域误删。集成测试已按新契约改写。

### 24.3 怎么验的

- 本机 PG（`kovi_bot_test`）跑 **被 `#[ignore]` 的 store 集成测试**：`DATABASE_URL=… cargo test
  -p model --lib yunxi::memory_store -- --ignored` → 全过。它现在断言的是**相反**的东西：
  Core 写入之后 `kovi_bot_memories` 里**没有**那一行；错作用域的 forget 不能删掉 Core 行；
  畸形映射不再挡住 Core 的写/读/删。
- 删掉两条主题已退役的测试（`external_numeric_mapping_…`、`direct_external_keys_…`、
  `fact_kind_and_importance_keep_a_bounded_legacy_projection`、`postgres_cleanup_uses_migration_proof_…`）；
  顺带修掉一处被自动改写弄成恒真的空转断言（`lexical_matching_…` 改为只测仍然存在的
  `text_relevance`）。
- 全仓 model 1219 / core 420 / CLI 10 / 验收 15 全绿，`fmt`、`clippy`（0 警告）。

### 24.4 更正：**legacy 库现在还不能删**

原计划是"停双写 → 归档 → 删表"。拆完兼容层才发现：`MemoryManager` **不是**只剩投影，
它仍被这些活路径读写，删表会直接打断它们：

- `proactive_chat`（主动消息的上下文与用户档案，4 处写）；
- `agent_runtime`、`model/group.rs`、`model/memory_repository.rs`（旧版聊天路径）；
- `#删除我的数据` / `#删除本群数据`（隐私删除的 legacy 一半）；
- 管理后台"记忆"页的四张表与健康/容量显示。

所以正确的顺序是：**先把这些读者迁到 Core（或明确接受失去它们），再归档、再删表**。
这一步只完成了"两个库不再需要互相同步"——这才是耦合本身；剩下的是一次真正的
`MemoryManager` 退役，单独立项。

## 26. 口径 1/2/3 的落地（2026-09-16 第二轮）

§25 交接出去的三条口径**都已拍板并落地**，台账仍是
[`docs/legacy-memory-retirement.md`](legacy-memory-retirement.md)（§2.7 有逐条落点）。
这里只记**会影响后续判断**的三件事：

1. **她自己的状态现在有两张新表**：`yunxi_bot_state`（单行：mood / 三个水位 /
   `last_mood_change` / traits）与 `yunxi_proactive_states`（主动限频账本，
   主键 `(scope, scope_id)`）。前者替代 `kovi_bot_personality`，后者替代
   `kovi_bot_proactive_state`；静态人格不在这两处——那是配置的 `prompt.persona`。
2. **`yunxi_proactive_states` 的全局行用 `i64::MIN` 占位而不是 NULL**：PG 的唯一约束
   默认把 NULL 当互不相同，`(global, NULL)` 能插无数行、`ON CONFLICT` 也匹配不上，
   "全局只有一个账本"这条不变量根本不被数据库保证。负占位撞不上真实 QQ 号。
   没有用 PG15+ 的 `NULLS NOT DISTINCT`——不必要地抬高部署的数据库版本门槛。
3. **Core 的召回不再是纯词面**：`yunxi_memory_embeddings`（主键
   `(memory_id, model)`）+ `read_core_memories` 的第三条候选来源。语义是**候选发现**，
   `rank_memories` 的排序口径没动。嵌入服务不可用时逐级降级（编码失败退回词面、
   未启用则完全不发起）。历史记忆的向量由 `lib.rs` 里 5 分钟一批的回填补上。

**下一轮注意**：`proactive_chat` / `topic_generator` 已经完全不碰 `MemoryManager`，
所以 §2.2 里"删表会打断它们"这条对这两个子系统不再成立；剩下的读者是旧版聊天路径
（`model/utils.rs`、`model/group.rs`、`memory_repository`）、隐私删除的 legacy 一半、
后台页与健康检查。

## 28. legacy 记忆库：彻底退役完成（2026-09-16）

§27 之后又把最后一步做完了：生产上那八张 `kovi_bot_*` 记忆表已归档并 `DROP`。
**生产代码现在不再引用任何 legacy 记忆表**（`identity_store` 里最后两个按人清旧表的
函数也随这次删除消失了——表已不存在，留着只会在解绑时报 42P01）。

三条留给后续的判断：

1. **有一处内容丢失，是用户明确接受的**：旧的 `group_observation` 是逐条记群消息，
   新代码的群写入有门控，"未被回应的消息不进长期记忆"是新设计。同时段对照过：
   旧表里确实有 Core 全库都不存在的消息。台账 §2.9 记了完整的账与恢复途径
   （`pg_dump`）。**别把这次丢失当成 bug 去"修"**——要改的是设计而不是这段历史。
2. **`yunxi-memory-migrate` 与 `legacy_payload` 留着，且是有意的**：它们是这次不可逆
   操作的可审计依据（账本 + 回放/再校验能力），离线运行、不进运行时。
   `export-unowned` 的 55/8 守卫是"这一个实例"的实测值，换实例要先实测再改。
3. **`kovi_bot_*` 这个前缀现在只剩非记忆业务表**（agent / reminders / sticker /
   authorized）。看到这个前缀别再条件反射地当成"legacy 记忆库"。

## 27. legacy 记忆库退役：代码侧完成（2026-09-16）

`MemoryManager` 与 `plugins/model/src/memory/` 已整体删除。生产代码**不再引用任何
`kovi_bot_*` 记忆表**；唯一还引用它们的是 `identity_store` 里两个"按人清旧表"的函数，
它们陪到 `DROP` 为止（见 runbook）。

留在台账里的三条判断，后续动这块时要记住：

1. **连接池不归记忆**：它在 `yunxi::database`（全进程共享的基础设施）。任何新子系统
   要拿池都走 `pool_ref()` / `pool()`，别再引入第二个入口。
2. **`memory.recall` 的协议在 `yunxi::memory_lookup`**：模型能提交的查询参数是受限
   协议（`deny_unknown_fields`），作用域由宿主强制指定——模型改不了自己能看到谁。
3. **旧表的 JSON 形状在 `yunxi::legacy_payload`**：只服务离线迁移器，字段不许现代化。
   `DROP` 之后这个模块整段删除。

剩下的一步（生产归档 + `DROP`）写在
[`docs/legacy-memory-retirement-runbook.md`](legacy-memory-retirement-runbook.md)：
改名可逆、`DROP` 不可逆，`pg_dump` 是唯一安全网。

## 25. 交接：legacy 记忆库退役（新开一轮，见独立台账）

§24 拆掉了 Core↔legacy 的兼容层，但**不能删表**：`MemoryManager` 仍被 `proactive_chat`、
`topic_generator`、旧版聊天路径、隐私删除、后台页读写。那是一次**功能迁移 + 代码退役**，
已单独写成交接台账：

> **`docs/legacy-memory-retirement.md`**

里面有：现状与实测规模、已完成项（迁移 2494 条记忆 + 130 档案 + 5 群档案 + 5 摘要、兼容层
拆除）、**还没处置的 64 项无归属数据**、按 `文件:行` 列出的全部消费者清单、开工前必须让用户
拍板的三个口径（无归属数据怎么办 / `proactive_chat`+`topic_generator` 迁去哪 / **Core 目前
只有词面召回，语义检索要不要补**）、六步执行顺序、验证与红线（含本机 PG 跑 `#[ignore]`
集成测试、CI 门禁 41 条按名字跑的测试要先核对），以及上一轮踩过的坑。

---

## 18. 人物档案：稳定事实不再靠检索（2026-09-17，用户点名）

**现象**：用户让芸汐"以后叫我 xxx"，几天后她忘了。

### 18.1 根因（先讲结论，含一处自我更正）

一开始我给的判断是"这类事实连候选都不是"，**这条不准确**，写测试时当场被推翻：
候选不足时 `backfill_recall_pool` 会用**最近的**记忆补满 32 条，所以刚写下的稳定事实确实
在场——靠的是"它还很新"。真实机制是三层：

1. **取**：召回是"拿这一轮这句话去找"（词面命中，或语义相似度过 0.45 阈值）+ 最近窗口补满。
   稳定事实只在**它还新**的时候侥幸在场，滑出最近 32 条之后就再也不进上下文。**重要度只决定
   "留不留在库里"，不决定"进不进这一轮"**。
2. **存**：机械留档重要度 40、模型自记缺省 50，都低于保护阈值 70 → 随 `retention_days`
   （默认 30 天）被清掉。
3. **结构错位**：`relation`/`affect`/`participants`/`mind` 是**每轮无条件注入的状态**，
   memory 是**检索结果**。"他让我叫他什么"是状态，却被放进了检索引擎。而 Core 里
   `MemoryKind::Profile` + `MemoryScope::Person` 早就有——`Profile` **一个写入者都没有**。

写入口那半其实早就通了：`memory.remember` 工具的描述里就写着要记"名字、称呼"。

### 18.2 做了什么（用户选了"Core 常驻人物档案 + 通用稳定事实"）

- **Core 取数**：`MemoryQuery` 增加类别过滤（端口契约同步写明"每次读都要应用它"），
  新增 `MemoryQuery::profile(scope, limit)`：**空文本、只看 `MemoryKind::Profile`**，
  上限 `MAX_PERSON_PROFILE_FACTS`（12）。`PostgresMemoryStore` 的三条取数分支**与补满那一路**
  都带上类别谓词——少一处就会把别的类别当成档案注进上下文（变异 M1 钉的就是这条）。
- **Core 注入**：`PlannerInput.person_profile`，运行时按**发言人**填（群聊同样只给他自己的，
  与 §13 那条口径一致）。它不参与相似度排名。
- **保护阈值归 Core**：`MEMORY_PROTECTED_IMPORTANCE = 70` 从 store 的私有常量提到 Core，
  store 清理与宿主写入用同一个数。
- **宿主写入**：`memory.remember` 工具加 `kind=profile` 与可选 `subject`（收口到标签限额内）；
  profile 的**重要度抬到保护阈值**（模型给更低也抬），同 `subject` 的旧条目**先写新的再作废旧的**
  ——顺序决定失败方向：中途挂掉最多留两条（下次自愈），反过来会先删掉要求又没写成。
- **宿主渲染**：档案块独立成段（"这个人自己提出的长期要求……必须一直遵守"），每条一行、有界；
  普通记忆块里**不再重复** profile 那几条。
- 写入仍走工具而非新契约：仓库里 `docs/yunxi-memory-v2-writeback.md` 已经为这个取舍写过对比表
  （权限闸门、回执、写入口唯一），照着走。

### 18.3 怎么验的

- **PG 回归测试**（`profile_facts_survive_the_recent_window_and_retention`，已进门禁名单）：
  新鲜时它在场 → 写 40 条更新的普通记忆把它挤出窗口 → **文本召回再也带不上它** →
  档案查询带得上 → 推进 31 天后普通记忆被清掉、档案还在。
- **5 处变异**，逐个确认对应测试转红后恢复：M1 词面分支去掉类别谓词；M2 保护阈值改 0；
  M3 不再抬 profile 重要度；M4 不再按 subject 作废；M5 运行时不填档案。
- Core 侧同时钉住"普通回忆不受影响"（类别过滤只在那一次档案查询上），
  宿主侧钉住 subject 截断、非 profile 给 subject 当没给、渲染条数与每行上限。
- 按 AGENTS.md 的 **CI 正本**跑完七步：fmt、`clippy --all-features -D warnings`、平台依赖边界、
  `ci-check-gate-names.sh`（47 条全在）、`cargo test --workspace --all-targets --locked`、
  SSRF 用例、黑盒集成；外加本机 PG 上那两条 `ignored` 用例。

### 18.4 剩下什么

1. **完全没跑模型的那一轮**（模型前判定的沉默、非 Core 接管的入口）不会产生
   `memory.remember` 调用——这类"他明确要求"的消息如果落在那里，仍然记不上。要不要为此加一条
   确定性的兜底识别（只在极窄的句式上），是独立决定。
2. **档案条数上限 12**：超了会按 `occurred_at` 取最新的 12 条。要不要按 subject 重要性排序，
   或者主动合并，看实际使用再定。
3. **群里别人的档案不进上下文**（按发言人取）。如果将来要"她主动称呼群里第三个人"，那是作用域
   与隐私口径的改动，不该顺手做。

---

## 19. 把"长期要求"的策略收回 Core：Core 不依赖宿主，也不该散在宿主里（2026-09-17，用户点名）

用户问"core 不能和宿主耦合，你觉得应该怎么优化"。查下来方向和我原先想的不同：**Core 里没有
平台词**（`qq`/`kovi` 只出现在测试夹具），所以"Core 依赖 QQ"并不成立。真正的问题是**反方向**——
Core 的领域规则要成立，得靠某个宿主恰好按约定调用。而这不只是风格问题，它已经产生了一个**功能洞**。

### 19.1 诊断：策略散在宿主里，并且漏了一处

`kind=profile` 的那套写入策略（类别、作用域、重要度、subject 约定、覆盖次序）当时全在宿主：

| 症状 | 证据 |
|---|---|
| **作用域由宿主按投递目标决定** → 群里说的长期要求永远进不了档案 | `model_memory_scope`：私聊 → `Person`、群 → `Conversation`；而档案块只读 `Person(speaker)` |
| 群里连"是谁说的"都没有 | `tool_context_for` 的 group 分支 `actor_user_id = 0`（上下文是按**会话**建的）；Core 事件里其实带着发言人，只是没往下传 |
| 写入策略要第二个宿主原样重写 | 类别/重要度/`profile:<subject>`/覆盖次序/subject 收口都在宿主；写错不报错，只是安静地不生效 |
| 同一个数字写死两处 | Core 的 `MEMORY_PROTECTED_IMPORTANCE = 70` 与工具描述里的字面「≥70」 |
| 档案块的形状规则在宿主 | ≤12 条、每条 ≤200 字、换行压平；漏了就是每轮多付上下文，且没有测试会发现 |

### 19.2 优化：Core 拥有策略，宿主只翻译参数

- **`subject` 升为 Core 的一等字段**（用户选定）：`MemoryDraft`/`Memory` 加 `subject`（非空、无 NUL、
  ≤64 字节的稳定键），落库加 `subject` 列。旧的状态文档里没有它也必须读得回来（`#[serde(default)]`
  ——落盘文档的字段演化，正是 §15.2 保留的那一类）。
- **Core 拥有写入操作** `remember_standing_requirement(store, person_id, subject, content)`：内部固定
  **作用域=人**、类别=`Profile`、重要度=保护阈值、同 subject 覆盖（先写新的再作废旧条）。宿主从此
  不再需要"记得"任何一条。
- **Core 拥有形状** `profile_lines(&[Memory])`：每条一行、有界、最多 `MAX_PERSON_PROFILE_FACTS` 条。
  提示词的**措辞**仍归宿主（那是平台的事）。
- **宿主只回答"是谁说的"**：`ToolExecutionContext` 新增 `speaker_person_id`，Core 事件的发言人
  一路传下来；群里没有发言人（她主动发起的回合）时**拒绝写入**，而不是退回会话作用域。
- 工具描述里的阈值从 `MEMORY_PROTECTED_IMPORTANCE` 生成，不再写死。

### 19.3 迁移（附加式，用户已点头）

`ALTER TABLE yunxi_memories ADD COLUMN IF NOT EXISTS subject TEXT` + 一个 `NOT VALID` 的 CHECK：
新写入照样校验，但**不在启动路径上全表扫描**（那会把一次全表扫描塞进开机）。历史行由 Rust 侧的
收口与读取兜底负责。迁移写在 `initialize_schema` 里（与 `executive_store` 同一套 house pattern），
幂等，且先跑迁移还是先上新二进制都不敏感。

### 19.4 怎么验的

- **6 处变异**全部确认对应测试转红后恢复：作用域写成 Global（模拟老 bug）、不再抬重要度、
  不再按 subject 覆盖、`profile_lines` 不限条数、群里没发言人也放行、落库不写 subject。
- 新增/搬移的测试：Core 侧钉"人是作用域 / profile 类别 / 重要度不低于阈值 / 同 subject 只留最新 /
  别的 subject 不牵连 / 形状有界 / subject 校验与旧文档可读"；宿主侧钉"归属判定三分支"。
- PG 回归测试扩了真 SQL 那一段：Core 操作 → 落库 → `subject` 往返 → 同 subject 覆盖后只剩最新一条。
- 按 AGENTS.md 的 CI 正本跑完七步（fmt、`clippy --all-features -D warnings`、依赖边界、门禁名 47 条、
  `--workspace --all-targets --locked`、SSRF、黑盒集成）。

### 19.5 又收了一处：模型参数的收口（用户选定）

上一节剩下的第 1 条说"只修了长期要求这条线"。用户接着问"这个兼容其他 host 还是只兼容 qq"，
核对下来 **Core 侧完全中立**（签名只吃 `PersonId`/`&str`；注入按 Core 事件的发言人取；Core 里
没有平台词——唯一的味道是我给测试辅助函数起名 `kovi_block_on`，已改成 `#[tokio::test]`，
commit `d341289`），而**参数收口**留在 QQ 宿主里：kind 白名单（`fact/preference/event/profile`）、
默认重要度、夹取、subject 边界与文案。那是**纯 wire 逻辑 + Core 的语义知识**，第二个宿主必须原样
抄一遍——抄的时候漏掉 `profile` 不会报错，只会安静地少一类（与"群里作用域"同一类失败形态）。

于是把它也收回 Core：`MemoryRequest::from_arguments(&Map) -> Result<MemoryRequest, MemoryRequestError>`
（常量 `MAX_MEMORY_REQUEST_CONTENT_CHARS` / `DEFAULT_MEMORY_REQUEST_IMPORTANCE`，
错误文案与原来逐字一致，所以模型看到的回执不变）。宿主现在只剩两件**平台的事**：
工具 schema/措辞、把"谁说的"翻译成 `PersonId`。

变异：白名单去掉 `profile`、不夹取 importance、subject 不截断——3 处全部让对应测试转红。
解析测试随之上移到 Core（宿主侧那四条删除）。

### 19.6 剩下什么

1. **别的"Core 规则散在宿主"的地方**这一轮只修了长期要求 + 模型参数收口这两处；要不要做一次
   系统审计（把同类的地方列全），我没有顺手扩大范围——用户选的是"一次做齐这一件"。
   另外：工具**描述文案**仍归宿主（用户没选"连文案片段也收"），这是刻意的边界。
2. 群里**别人**的长期要求仍不进上下文（作用域按发言人取，隐私口径不变）。要"她主动称呼群里第三个人"
   是另一件事。
3. 历史行里 `subject` 为 NULL 的（迁移前的档案）不会被校验，读取时按"没有 subject"处理。

---

## 20. 系统审计：Core 规则散在宿主的地方（2026-09-17，用户要求"把剩下的全部写完"）

### 20.1 怎么审的

§19.6 剩下的第 1 条是"同类地方没列全"。用两个并行只读审计把 `plugins/model`（QQ 宿主）翻了一遍，
分两条线（领域数据族 / 动作-知觉-投递族），判据是那条通用的：**第二条宿主会不会必须重写这条规则、
漏掉时会不会静默出错**。结论是反方向的耦合为零（Core 生产代码里没有平台词，CI 的依赖边界在守），
但"Core 的语义活在宿主里"有 20 多处。

### 20.2 已修（本轮四个提交）

| 审计项 | 问题 | 修法 |
|---|---|---|
| A1（HIGH） | `MemoryKind::Profile` 被三样东西共用：他的长期要求、迁移过来的旧画像（重要度 80）、宿主的会话摘要。后两样没有 subject，却被按类别取出来摆在"必须一直遵守"那一段里，旧画像甚至排在真要求前面 | 判据收回 Core：`MemoryQuery::profile` 只认**带 subject 的档案**，谓词在三条取数分支与补满那一路都应用（CLI 实现同步）。**无需迁移**：旧行留在库里当背景，普通回忆仍找得到 |
| A2（HIGH） | 共享召回入口用严格构造器，>512 字节即报错，而调用方 `.unwrap_or_default()` 吞掉 → "这一轮什么都想不起来"，静默无日志（中文约 170 字触发） | 改用 Core 早就为此写好的 `new_truncating` |
| (a)1-3、A5、A7 | Core 的策略值被宿主写成字面量：重要度 70/80/40/30、入站内容 8192/32768/附件 16、"这轮发 N 条"的区间（Core 2..=16 vs 宿主 16/8，已经漂开）、认领租约 `15*60` 三处 | 全部从 Core 派生：`MEMORY_PROTECTED_IMPORTANCE`、`MAX_MESSAGE_CONTENT_*`、`MAX_MESSAGE_ATTACHMENTS`、`REQUESTED_MESSAGE_COUNT_RANGE`（Core 新定义）、`DEFAULT_OPEN_LOOP_CLAIM_LEASE`；调度器轮询间隔改由 `store.claim_lease()` 派生（租约/30 夹 1..=30 秒） |
| F3 | "人作用域的动作必须由那个人自己发起"只写在 QQ 适配器里；Core 的 arbiter 对 `Person(other)` 照放 → 别的宿主漏掉它，模型就能动别人名下的提醒/档案/记忆 | 规则收回 Core 的 `AuthorizationPolicy::permits`；变异验证 |
| §14.4-1 | 宿主声明的知觉摘要只进有界工作状态，模型看不到（"半小时前刚打过电话"跨轮没记性） | 用户选定"进，但单独成段"：Core 定 `host_declared_history()`（只挑声明类、倒序、有界 6 条/160 字），宿主加自己的措辞；两处变异验证 |

### 20.3 待办（按"静默失败风险 × 第二宿主会不会撞上"排序，均未做）

1. **F1（最高）**："谁值得回一句"的基线写在宿主（`baseline_disposition`，`_ => Silent`），而 Core 的
   `attention.rs` 与 `mind/decision.rs` 各写了一遍同样的析取，`MindDecisionProjection::for_input`
   还把基线当**参数**要宿主算。第二条宿主漏掉 → 注意力说要办、基线说沉默：她想了一轮却不说话。
   建议：Core 拥有 `WorldEvent::baseline_disposition()`（无 `_` 兜底），`for_input` 去掉参数。
   **属 Core API 改动（medium）**。
2. **F2**：宿主自己有一套 `OutgoingSource{Reply,Proactive}`，而 Core 的
   `{Reply,Proactive,Reminder,TaskDelivery,System}` + `is_must_execute()` 导出了却没人用——提醒
   （以及提醒失败的告知）都按 `Proactive` 发，会话一忙就被取消/推迟，与"必须执行"矛盾。
   **会改投递行为**，需要你点头。
3. **F5/F6**：投递账本的状态机与"状态→`ExpressionOutcome`"的映射整个在宿主；第二条宿主不重写
   就会在崩溃/重启后重复发送。**large**，且涉及已冻结的指纹拼写（**不能改** `send_message`/`reach_out`）。
4. **A4**：世界模型 ~15 个 Core 枚举由宿主手写编解码，`enum_label` 用 `{:?}.to_lowercase()` 得到
   `toolresult`（Core serde 名是 `tool_result`），未知标签还会被强制成**某个具体错值**。改用 serde
   会**改变已落盘的字符串**（数据迁移）。
5. **A6**：OpenLoop 的 `defer`/过期回收语义在两个 store 里逐字重复（Core 只声明了端口操作，没声明
   语义）；漏掉过期分支会把已经错过的承诺重新打开并触发。建议 Core 提供
   `OpenLoop::deferred(...)`/`recover_stale(...)`（medium，无迁移）。
6. **A3**：`GoalKind`/`GoalState` 的存储拼写在宿主手写两遍（`MemoryKind`/`OpenLoopKind` 都有
   `as_str/FromStr`，这两个没有）；新增变体会编译通过、然后在读取旧行时运行时报错。small。
7. **A8**：`memory.search` 仍用旧的 0..10 重要度刻度（Core 是 0..=100），模型要"只看重要的"会拿到
   几乎不筛的结果；kind 也没有公开的 setter。small，但**改变模型能问什么**。
8. **A9**：SQL DDL 复述了 Core 的白名单/边界（kind 列表、8192、0..100、64），没有任何测试钉住 →
   新增一种 kind 会在首次写入时被 CHECK 拒掉。建议加一条"每种 kind 都能写进去"的钉子测试。small。
9. **A10/A11/A12/A13**：记忆行身份约定有第三个写法（`proactive_chat` 写裸 `message.to_string()`，
   检索按 `QQ=` 过滤会找不到）；关系/情绪 SQL 与 Core 内存路径对 <60 秒的衰减不一致；
   `profile_ttl_days`/`summary_ttl_days` 是死配置（没人读）；情绪重要度的 `/10→0..=100` 换算是宿主
   自创。都是 small。
10. **F4**：`ActionDescriptor.allowed_scopes` 装的是**具体作用域值**的白名单（按相等判断），所以审计
    建议的"把 Act 声明成只支持会话/人"**在当前类型上表达不出来**——要修得先给 Core 加"落点种类"的
    声明。设计项。
11. **F7/F8**：宿主声明的知觉"档位→说话"的后果仍在三处合成（`wants_a_visible_reply` + 路由 + 提示词）；
    宿主对 Core 枚举的 `_ =>` 兜底（`baseline_disposition`、`proactive_chat` 的结果映射、
    `intrinsic_*_eligible`）会把新增变体静默降级。F1 一并处理最自然。

### 20.4 用户这一轮的两个决定

- **"她完全没跑模型那一轮"不加确定性兜底**（用户选定）：写入仍然只有 `memory.remember` 一处入口，
  代价是那种回合里的"以后叫我 X"仍会漏——这是明确选择，不是漏项。
- **工具描述文案仍归宿主**（用户先前选定）：Core 只提供策略片段（阈值已从常量生成），措辞不搬。

---

## 21. 审计后续：收口进度（2026-09-17）

### 21.1 用户选定

小件（A3/A6/A8/A9/A10–A13）全做；**F1**（"该不该回一句"的基线）收回 Core；**F2**（提醒按
"必须执行"走）改。

### 21.2 本轮已完成

| 提交 | 内容 |
|---|---|
| `5a759f6` | **F1**：`WorldEvent::baseline_disposition()` 收回 Core（判据全来自 Core 自己的字段，**无 `_` 兜底**），`is_ambient_group_message` 一并收回；宿主只剩两类平台收窄（`#` 命令、宿主声明种类没写过话术）。宿主原来那张表连同它的三处测试一起由 Core 测试覆盖 |
| `e52b721` | F1 顺带暴露的未用 import（clippy `-D warnings` 报的） |
| `9198ecd` | **A3**：`GoalKind`/`GoalState` 的 `as_str`/`FromStr` 收回 Core（含错误变体与拼写稳定性测试），宿主四处手写表全部改成委托；**A13**：情绪刻度的换算归宿主，补注释说明它必然低于保护阈值 |

### 21.3 仍未做（连同原因，下一轮直接照这张单子做）

| 项 | 为什么还没做 / 下一步 |
|---|---|
| **F2** | 把宿主自己的 `OutgoingSource{Reply,Proactive}` 换成 Core 的五个变体，并在协调器里用 `is_must_execute()` 而不是 `source == Proactive`。**会改投递行为**（忙时提醒也发），涉及 `model/interrupt.rs` 的终态映射与 `advance_generation`，要单独一轮 + 投递侧验证 |
| **A6** | OpenLoop 的 `defer`/过期回收语义在两个 store 里逐字重复。建议 Core 给 `OpenLoop::deferred(...)` 与 `recover_stale(...)`，两个 store 只做 I/O |
| **A9** | 加一条钉子测试：每种 `MemoryKind` 与每个边界值都能写进 SQL（否则新增一种 kind 会在首次写入时被 CHECK 拒掉）。需要同时加进 CI 门禁名单 |
| **A8** | `memory.search` 仍用旧的 0..10 重要度刻度（Core 是 0..=100），模型要"只看重要的"几乎不筛；kind 也没有公开 setter。**会改变模型能问什么** |
| **A10** | `proactive_chat` 写群记忆时用裸 `message.to_string()`，与记忆行身份约定（`QQ=`）不一致，检索按人过滤找不到它 |
| **A11** | 关系/情绪 SQL 里的 `INTERVAL '60 seconds'` 与 Rust 常量各写一份；应绑定参数，或把死区收进 Core |
| **A12** | `profile_ttl_days`/`summary_ttl_days` 是死配置（校验了但没人读）。删键会动 `bot.conf.toml`（生产配置），要做就是一次带配置清理的改动 |
| F4/F5/F6/F7 | 见 §20.3：F4 需要 Core 先有"落点种类"的声明类型；F5/F6 是 large（投递账本收回 Core，**不能改**已冻结的指纹拼写）；F7 是给 `HostDeclaredEvent` 加 `task` 字段 |

**审计本身（§20）是这一轮的主交付**：20+ 处"Core 规则散在宿主"的地方已经列全、按静默失败风险
排序，其中风险最高的五族已修（§20.2 + §21.2），剩下的都在上面这张单子里，不再需要重新调研。

---

## 22. 审计后续：剩余清单全部做完（2026-09-17）

§21.3 那张单子（F2 + A6/A9/A10/A11/A8/A12）已经全部落地，逐项如下。**§21.3 自此作废，
不要照它再排一遍**；仍然开着的只有 §20.3 里那四项设计/large 项（F4、F5/F6、F7/F8、A4 数据迁移）。

| 提交 | 项 | 做了什么 |
|---|---|---|
| `ec75187` | **F2** | 宿主的 `OutgoingSource{Reply,Proactive}` 换成 Core 的五个变体；协调器用 `is_must_execute()`（提醒/任务投递/系统告知不可被冻结或取消），`advance_generation` 的终态映射一并改。**对外行为变化**：忙时提醒也发出去 |
| `c238b16` | **A6** | `OpenLoop::deferred()`（过期不复活）与 `OpenLoop::stale_recovery()`（卡住的认领：重开还是判过期）收回 Core；Postgres 与 CLI 两个 store 只做 I/O，`CLAIM_LEASE` 复用 `DEFAULT_OPEN_LOOP_CLAIM_LEASE` |
| `5b23a31` | **A9** | Core 新增 `MemoryKind::ALL`、`MemoryScopeKind`（含 `ALL`/`as_str`/`FromStr`）与 `MAX_MEMORY_IMPORTANCE`（原来 `100` 写了五遍）；建表语句的白名单与边界改成从 Core 插值，`subject` 边界同理；两条钉子：DDL 文本（免库）+ 真库上"每种 kind × 边界值都能写进去、且库里的既有约束与 Core 逐条对得上"（含反方向的"库里有 Core 不认识的取值"）。CI 门禁 +1 |
| `a4c193b` | **A10** | 删掉 `ProactiveChatManager::handle_user_response` 与它的 `record_gratitude`（全仓无调用方；群聊那支把用户原文当记忆行写，是身份约定的第三个写法，而且与正常入站链路重复写、道谢也重复记账）。真正还在线上漏标记的群印象行抽成 `memory_writeback::group_impression_line` 并带上 `QQ=<号码>`；`append_messages` 文档写明群作用域每一行都要有身份标记 |
| `453ca08` | **A11** | 漂移死区收进 Core（`MINIMUM_DRIFT`，与 `relation_half_lives` 同一条原则）；关系表 UPDATE 里的 `INTERVAL '60 seconds'` 改成绑定参数（`make_interval(secs => $n)`，`nudge`/`set` 各新增一个 bind）；新增"30 秒一点不减、61 秒立刻开始减"的真库边界用例。CI 门禁 +1 |
| `f33cf3c` | **A8** | `MemoryQuery::with_kinds` 成为类别的唯一写入口；`memory.search` 的类别与重要度下限**推给查询**（后置筛选会先被别类占满候选窗口）；删掉宿主的 `MemoryLookupType`，协议直接用 Core 的 `MemoryKind`；schema 单独成 `memory_search_schema()`，枚举生成自 `MemoryKind::ALL`、上限取 `MAX_MEMORY_IMPORTANCE`。**对外行为变化**：模型现在能问 `fact`，`user_profile`/`group_info` 不再接受，`min_importance` 变成 0..=100。顺带修：`since_days` 以前没人读，现在与配置上限取更紧的那个生效 |
| `c584b22` | **A12** | 删掉 `profile_ttl_days`/`summary_ttl_days`（零消费点）与两处配置里的键；留注释 + 两条测试：旧配置仍能加载、残留键会被往返判据报成未知键 |

### 22.1 这一轮的验证口径

按 `.github/workflows/ci.yml` 的七步在本地跑完（fmt --check、clippy `--all-features -D warnings`、
`cargo tree` 依赖边界、门禁名单 **50 条**、`cargo test --workspace --all-targets`、SSRF 用例、
`boundary_integration`），真库（本地 `kovi_bot_test`）上逐条单跑了**每一条能在本机跑的门禁用例**
（10/10 通过；Redis 那两条与黑盒那条本机没有 Redis，由 CI 的 service 容器覆盖）。
每一项都做了**变异验证**——把实现改回错误版本，确认对应钉子变红：

| 变异 | 变红的钉子 |
|---|---|
| `deferred` 不再看过期 / `stale_recovery` 不再区分过期 | `defer_and_recovery_decisions_are_core_rules` |
| `MemoryKind::ALL` 少一类 | Core 静态钉子 + 真库反方向比对 |
| DDL 里 kind 白名单写死漏一类 / 正文边界写死 4096 | `core_memory_ddl_lists_every_core_kind_and_bound` |
| 群印象行去掉 `QQ=` | `group_impressions_carry_the_identity_marker` |
| 死区绑定改成 0 / `INTERVAL '60 seconds'` 写回 SQL | 真库边界用例 / SQL 文本钉子 |
| `with_kinds` 变空操作 / `maximum` 退回 10 / 类别枚举退回旧拼写 | 真库排序用例 / schema 钉子 ×2 |
| 死键写回 `bot.conf.toml` / `MemoryConfig` 改成拒绝未知键 | 仓库配置一致性用例 / 容忍性用例 |

### 22.2 这一轮暴露并顺手修掉的两件事

1. **`memory.search` 的 `since_days` 从来没人读**（模型要求"只看最近 3 天"会被忽略，实际用的是配置
   上限）。它属于同一个工具、同一条"模型能问什么"的口径，所以并进 A8 一起修。
2. **死代码带着一个错误的身份约定**：`handle_user_response` 是 V1 主动链路的遗留入口，没有任何
   调用方，却仍在往群作用域写不带 `QQ=` 的裸文本。删掉比"把它的拼写改对"更彻底——A10 的第三个
   写法不是"写错了"，而是"不该有"。

### 22.3 仍然开着的（不在这一轮范围内）

- **F4**：`ActionDescriptor.allowed_scopes` 装的是具体作用域值（按相等判断），要表达"这个 Act 只
  支持会话/人"得先给 Core 加"落点种类"的声明类型。设计项。
- **F5/F6**：投递账本的状态机与"状态→`ExpressionOutcome`"映射整个在宿主；第二条宿主不重写就会在
  崩溃/重启后重复发送。**large**，且涉及已冻结的指纹拼写（`send_message`/`reach_out` **不能改**）。
- **F7/F8**：宿主声明的知觉"档位→说话"的后果仍在三处合成；宿主对 Core 枚举的 `_ =>` 兜底会把
  新增变体静默降级。
- **A4**：世界模型 ~15 个 Core 枚举由宿主手写编解码（`toolresult` 与 Core 的 `tool_result` 不一致），
  改用 serde 会**改变已落盘的字符串**，需要数据迁移。

### 22.4 发布记录（2026-09-17）

- 发布通道：`./scripts/deploy-local.sh`（本地交叉编译 → 服务端原子切换 → readiness 校验），
  revision `78afc31a5cfa6cfc509077255e32d7d101b97649`（= 当时 HEAD，工作区干净），
  上一版 `7b0d84e6`。发布后 `kovi-bot.service` active、readiness 文件已写、无回滚。
- **A12 的配置清理是同批做的**：新 release 的 `bot.conf.toml` 从上一版继承，因此里面仍留着
  `profile_ttl_days`/`summary_ttl_days`。已在服务端备份到
  `/var/backups/kovi-bot-toml-20260917-035612` 后删掉这两行，再 `POST /api/config/reload`
  （返回合并后的生效配置里已无这两个键），随后重启服务：启动日志里"配置键 … 不被识别"的
  两条 WARN 不再出现，启动至今无 WARN/ERROR。
- 生产库核对（只读）：`yunxi_memories` 的既有约束与 Core 的白名单/边界逐条一致
  （六种 kind、三种 scope_kind、正文 1..8192、重要度 0..100、subject 1..64 且仍为 `NOT VALID`）；
  `yunxi_memories` 285 行、`yunxi_relations` 133 行、`yunxi_expectations` 0 行（部署前置判据仍然成立）。

---

## 23. 代码审读：耦合与收口现状（2026-09-17，用户要求"耦合了吗，code review 一下"）

审读范围：`crates/yunxi-core`（是否被宿主/平台污染）+ 两个宿主（是否复述 Core 的规则）+
本轮 §21/§22 的改动本身。结论分三层。

### 23.1 结构上没有被污染

- **依赖方向干净**：`apps/yunxi-cli`（第二宿主）的依赖只有 `yunxi-core` + `chrono/serde/
  serde_json/thiserror`，**不认识** `plugins/model`；全仓只有根 crate 依赖 `model`。
  "换一个宿主"这件事在依赖图上已经成立。
- **Core 里没有平台词汇**：`qq`/`kovi`/`onebot`/`sqlx`/`postgres`/`redis`/`axum`/`reqwest`
  的命中全部落在测试夹具（`"qq-message:42"`）、doc 注释的举例（"such as `qq` or `wechat`"）
  与非法输入用例（`"QQ.Call"`）上，生产代码没有分支依赖平台。
- **CI 的依赖边界拦得住**：`cargo tree -p yunxi-core/yunxi-cli` 里出现 kovi/onebot/sqlx/
  postgres/sea-orm/diesel 即失败（AGENTS.md §1 第 3 步），本轮仍是绿的。
- CLI 宿主的源码里**没有**任何 Core 的枚举拼写字符串——它只用 Core 的类型与 API。

### 23.2 本轮改动自审发现并修掉的三处（各自一个提交）

| 提交 | 问题 | 性质 |
|---|---|---|
| `7a77427` | A6 把判据收回 Core 时，顺手把错误**变体**压成了字符串：PG 侧 `InvalidTransition` → `InvalidRequest`，CLI 侧 `OpenLoopTransition` → `Invalid`。判据对、接口退步，编译与测试都不会报 | **静默接口退步** |
| `0cff134` | A9 那条"第二份穷举列表"是**恒真**断言（`ALL` 映射回 `ALL` 再比一次），删掉一种类别照样绿——正是仓库里记过的"假保证" | 测试假保证 |
| `5465b5a` | A9 加了 `MemoryScopeKind` 却只在 `memory_store` 采用：同宿主里 `peer_context::scope_columns` 与它逐字重复（4 个调用点），`identity_store` 还手写解析这一列，而 Core 的 `FromStr` 当时**零消费点** | 收口只做了一半 |

三处都补了可判别的钉子，并做了变异验证（见 §22.1 的口径）。

### 23.3 仍然存在的耦合／重复（按风险排序，未改）

1. **`world_model_store` 手写枚举编解码 + 具体兜底值**（A4，未变）：`EntityKind::Unknown`、
   `ObservationKind::SystemState`、`SituationKind::Unknown`… 新增 Core 变体会被**静默降级
   成一个具体的错值**；标签还用 `{:?}` 小写（`toolresult` ≠ Core 的 `tool_result`）。
   修它要动已落盘的字符串（数据迁移）。
2. **`proactive_chat::bridge_reach_out_outcome` 的 `_ => Failed`**（F8 的一个实例）：
   `ActionOutcome` 上新增一种"送达但非消息"的结果会被当成投递失败 → 可能触发重试/重复发送。
3. ~~**owner-kind 拼写仍在宿主里复述**：`("person"|"conversation"|"global")` 在 `plugins/model`
   的 13 个模块里出现 58 次（`identity_store` 18、`open_loop_store`/`goal_store`/
   `memory_migration` 各 6…），而 Core 的 `OpenLoopOwner`/`GoalOwner` 只有 `person_id()`/
   `conversation_id()`、没有拼写表。~~ **2026-09-17 已收口**：两个逐字相同的 owner 类型
   合并成 `yunxi_core::Owner`，落盘拼写由 `Owner::kind()` / `parts()` / `from_parts()`
   唯一给出，`goal_store` / `open_loop_store` / `identity_store` 里那四份 match 全部删掉。
   `peer_context::deterministic_singular_id` 的 `person:<uuid>` 与 `memory_migration`
   读历史数据那两处**仍是冻结拼写**，未动。
4. **F5/F6：投递账本的状态机与"状态→`ExpressionOutcome`"映射整个在宿主**（large，且指纹
   拼写 `send_message`/`reach_out` 已冻结不能改）。本轮只把"哪些出站必须执行"收进 Core。
5. **F4**：`ActionDescriptor.allowed_scopes` 装具体值、按相等判断，表达不了"这个 Act 只支持
   会话/人"。
6. **`decay_sql` 的四个位置参数全是 `&'static str`**（列名 / 半衰期占位符 / 表限定符 / 死区
   占位符）+ 手写编号 `$1..$13`：本轮为死区又加了一个编号。目前只有真库用例能发现编号错位；
   建议改成命名结构体或至少加一条"占位符集合"断言。
7. **两个近义方法**：`PeerContext::recall_related` 与 `recall_filtered`（后者是前者 + 类别/
   重要度）。可以把前者实现成 `recall_filtered(target, text, limit, &[], None)`，只留一条构造路径。
8. **Core 不是纯领域 crate**：它带 `candle-core`/`tokenizers`/`image`/`tokio`/`sha2`/`toml`
   并直接读文件（`model/` 下的本地推理与 manifest）。这是既定设计（Core 拥有模型后端端口与
   本地引擎），但代价可测：`yunxi-cli` 因此被拉着链接 candle/tokenizers/image——依赖数
   211 vs Core 的 209（`model` 是 495）。若某天要让 Core 只做纯领域，"本地引擎"必须搬出去。
9. **`MemoryQuery` 没有时间维**：`memory.search` 的 `since_days` 只能召回之后收窄（本轮已让
   它真的生效）。要按时间取数（而不是事后裁）就得给 Core 的查询加 `since`。

---

## 24. 表情包"说了要发图却只发字"：判据里的"来源消息"取自事件载荷（2026-09-17）

**现场**（用户："看一下日志"）：`journalctl` 里 WARN/ERROR 只有两类，其中一类是**功能 bug**。
群 641996763 里用户要"给我看看你的照片"，她调 `sticker.list` 成功、跟进轮写了
`[[STICKER 芸汐的照片]]`，宿主把标记丢了，只发出"给你看，云深。"：

```
[Warn] Yunxi Core sticker marker dropped: ... label=芸汐的照片 has_message=false
       requested_tool_turn=true tool_follow_up=true library_available=true
```

同一形态在 `09-16 01:05:45` 还有一条（四个事实逐字相同）。09-15 19:58 那次丢图之后补的两条
WARN，本来就是用来定死"是谁挡的"——这次它给出的答案很明确。

**根因**：`sticker_delivery_allowed` 的第一项由调用方传 `message.is_some()`，而
`WorldEventKind::ToolCompleted`/`ToolFailed` 那条 match 分支绑的 `message` 恒为 `None`
（工具事件载荷里没有 message）。于是 09-15 那次"放开工具跟进轮"（`!requested_tool_turn ||
tool_follow_up`）在生产上**是空操作**——两个合取项里第一个恒假。当时的单测没接住，因为它按
布尔入参测真值表：`sticker_delivery_allowed(false, true, true)` 断言为 false，注释写的是
"自主续聊、定时任务"，可工具跟进轮不属于这两类——它**有**可回复的源消息。

"这一轮在答谁"的正确来源是事件因果链：`WorldEvent::derived_from` 会把 `source_message_id()`
从父事件复制下来，工具跟进轮就是 `MessageReceived` 的子事件；`source_message_id_for` 用的
也是这一份（它已经在跟进轮上用 `input.event.source_message_id()` 把回复绑回源消息）。

**改动**（`bc493ba`）：判据收**事件本身**而不是布尔，"有没有来源消息"只能从
`answers_a_source_message(event)` 问（`MessageReceived` → true；`ToolCompleted`/`ToolFailed`
→ `source_message_id().is_some()`；其余 → false，与以前以及"自主/定时不贴"的口径一致）。
调用方因此拿不到"用载荷蒙混过去"的机会。WARN 字段 `has_message` 随之改名
`answers_source_message`。

**验证**：
- 变异验证：把 `answers_a_source_message` 改回"工具事件恒 false"，两条钉子
  （`sticker_delivery_allows_the_turn_right_after_listing_labels`、
  `tool_follow_up_turns_answer_the_message_they_were_derived_from`）同时变红。
- 本地按 `ci.yml` 正本跑完：fmt、clippy（`--workspace --all-targets --all-features -D warnings`）、
  依赖边界、50 条门禁名单、`--workspace --all-targets`（1709 条通过）、SSRF、
  `boundary_integration`、三条需要改进程级配置的 `ignored` 门禁（world-model gating、表情包
  素材库端到端、表情包后台 HTTP），以及本机 PG + Redis 上**全部 46 条**真库/Redis 门禁。全绿。
- 产物自检：`answers_source_message` 与新 WARN 文本在二进制里，测试名与私有函数名未泄漏。

**发布**（2026-09-17 08:32）：`./scripts/deploy-local.sh`，revision `bc493ba`（工作区干净），
上一版 `78afc31`；服务 active、readiness 已写、启动 WARN/ERROR 0。启动日志里那条
`[TURNGATE] bundle 不可用（回退 lexical+MiniMind）` 仍在，是 §11.11 记过的环境事实，未变。
**同批带上**了并发会话的 A6/A9 自审三个提交（`7a77427`/`0cff134`/`5465b5a`，用户选定"照 HEAD 发"）；
本次不涉及配置键，`schema.rs` 的改动只是把 `MemoryScope` 落库拼写收进 Core
（真库那批门禁已覆盖）。部署脚本照例提示"继承的配置缺少模板里的键"，是本地通道的既有行为。

**线上实测**（2026-09-17 08:33，群 641996763，用户发"发一张你的照片"）：`sticker.list` 成功 →
跟进轮（`event_id=cbec6f65`，`kind=None`，与 08:17 那次丢图的形态逐项相同）直接带图：

```
[send] [to group 641996763]: 给，我的照片。[image]
[sent] message_id=1799051528 status=ok destination=group:641996763
```

没有 `sticker marker dropped`、没有 `not leading`；部署至今 WARN/ERROR 0。也就是说 09-15 那次
没能生效的行为，这次真的生效了。

**待观察**：部署后常驻内存约 1.03 GiB（上限 1.4 GiB），比上一版的 ~700 MiB 高一截。
本次两处改动都不该有这个量级的影响，先记为观察项——若继续爬升再查（上一版是跑了 4 小时的读数，
刚启动的读数本来就偏高，需要隔一段时间再取一次才算数）。

### 24.1 顺手记下的事故：并发会话把我变异验证中的临时版本提交了

这台机器上同时开着另一条会话（A6/A9/§23 那条线），它与我在**同一个工作区**里并行编辑。
它 08:23–08:24 连续提交时，把我工作区里**在途、正处于变异验证中间态**的 `core_model.rs`
一起卷进了 `5788c4a`（一个 docs 提交），其中包含 `ToolCompleted(_) | ToolFailed(_) => false`
这个**故意写错的临时版本**。发现时它已经进了 HEAD；线上仍是 `78afc31`（那条线没发布），
所以生产未受影响，已用 `bc493ba` 把正确实现提交回去并在提交信息里写明来龙去脉。

教训：**变异验证的中间态不能留在共享工作区里**。同一个 checkout 有别的会话在提交时，
"我马上改回来"不成立。正确顺序是先把**正确实现提交**，再在工作区改错跑变异，红了之后
立刻恢复并 `git diff` 自检——这样 HEAD 在任何时刻都是对的。要更保险就把变异做在
`/tmp` 的副本上。

---

## 25. 复盘："她记不住别人让她改的称呼"为什么还会发生（2026-09-17）

> 编号说明：上一节 §24 是并发会话的表情包线；本节原先也编成了 24，与它撞号，已改为 25。
> 这个文件里旧编号本来就有重复（§20 既有 09-16 的通话线、也有 09-17 的审计），按日期读即可。

用户问："现在还会出现'她记忆某个人的时候感觉记不住，比如那个人叫她以后叫她 xxx，但是现在又忘记了'吗？"
答案是**会**，而且原因不在记忆模块——**在工具通道的意图闸门**。§18 修的"写下来之后不会再忘"
那一半是成立的；缺的是"根本写不下来"那一半。

### 25.1 链路与实测证据

写入只有一条路：模型调用 `memory_remember` 工具 → `memory_writeback::remember_model_memory`
（`grep` 全仓只有一个调用点：`tool_access.rs:3115`）→ `kind=profile` + `subject` 时走
`yunxi_core::remember_standing_requirement`（人作用域、保护阈值、同 subject 覆盖）。

而工具**清单**只在下面这个条件下才下发给模型（`core_model.rs` 的回复回合）：

```
tool_protocol_authorized_for_turn = route_allows_tool_call && supports_tool && (tool_intent || tool_follow_up)
```

`tool_intent` 来自 `likely_requires_controlled_tool` → `model/utils.rs::likely_requires_tool_protocol`
—— 一张**查询/提醒/任务/媒介**类的关键词表（查一下、提醒我、每隔、发到群、天气、几点…）。
"以后叫我 X"这一类话术**不在表里**。

- 代码探针（临时测试，跑完已还原工作区）：`"以后叫我小明吧"`、`"以后叫我小明"`、
  `"麻烦你以后叫我小明"`、`"记住了，以后叫我小明"`、`"以后别叫我全名"`、
  `"从现在起叫我老板"` **全部 false**；对照 `"提醒我明天开会"`、`"帮我查一下天气"` 为 true。
- 生产实测（部署 `78afc31` 之后约 5.5 小时）：55 次模型调用里只有 4 次带工具调用
  （`sticker.list` ×2、`relation.lookup` ×2），**`memory_remember` 一次都没有**；
  `已记住` 日志 0 条；`yunxi_memories` 324 行**全是 conversation/emotion**，
  `fact/preference/profile` 一行都没有。

结论：§18 那套"长期要求"在**目标话术上根本进不了工具回合**，所以线上和修之前一样会忘。
`model_memory_enabled = true` 只是"工具已注册"，不等于"这一轮下发了它"。

### 25.2 已经成立的那一半（不必重做）

- 读路径每轮无条件注入：Core runtime 按 `MemoryQuery::profile(person_scope, 12)` 取，
  宿主用 `profile_lines` 渲染（`core_model.rs:6592`）。
- 写进去之后：保护阈值 70（保留期不清）、同 subject 覆盖（改口）、滑出最近窗口也不丢——
  这些由 `profile_facts_survive_the_recent_window_and_retention` 等真库用例钉住。
- 群聊里也按发言人取他自己那一份（2026-09-16 用户定的口径）。

### 25.3 三个残余缺口

1. **主因**：工具通道的意图闸门把这类话术挡在外面（见 24.1），模型连"能调"都看不到。
2. 即便通道打开，写不写仍取决于模型选 `kind=profile` + 一个稳定的 `subject`
   （写成 `kind=fact` 就又回到"会自然老去"的那一类）。
3. 完全没跑模型的那一轮仍然没有确定性兜底——这是 §20.4 用户明确选定的口径。

### 25.4 已修：长期要求话术现在能打开工具通道（用户选定方案 A）

`model/utils.rs` 新增 `requests_a_standing_requirement`，在 `likely_requires_tool_protocol`
里**排在否定表之前**判一次。判据分两族，故意比扁平关键词表紧：

- **长期口径词 + 行为动词**（"以后"／"从现在起"／"记住"…＋"叫我"／"别提"／"别说我"…）；
- **适用范围限制**单独成立（"别在群里…"／"别告诉别人…"）——它描述的就是一条持续策略，
  再要求同时出现口径词只会漏掉"别在群里叫我真名"这种最自然的说法。

为什么收紧而不是放宽：`tool_intent` 为真会把该轮从 Intrinsic 路径推回 Strong
（`intrinsic_turn_is_eligible` 因它而不合格），误报是一整次强模型调用的钱。所以
"我叫小明"（陈述）、"别忘了告诉我"（一次性）、"以后不要查天气"（否定的是工具）都留在外面。

守卫三条（都做了变异验证）：

| 守卫 | 变异 |
|---|---|
| `utils.rs::standing_requirement_phrases_reach_the_tool_turn`（10 条正例 / 8 条反例） | 删掉新分支 → 红 |
| `core_model.rs::a_standing_requirement_message_turn_authorizes_the_tool_protocol`（真实 `PlannerInput` 走两个判据） | — |
| `core_model.rs::the_reply_turn_still_takes_its_tool_intent_from_the_message_text`（读源码钉**接线**） | 把调用点改成 `false && …` → 红 |

第三条是补的：第二条单测只证明"两个判据接起来是对的"，抓不住"调用点不再用它们"
（实测把调用点改成常数它照样绿）。读源码那条只在 `mod tests` **之前**那一段里找——
第一版全文件 `contains` 会匹配到断言字符串自己，改坏生产代码照样绿（同一类"假保证"，
当场改掉了）。

尚未做（留给用户拍板的另两支）：把"只影响本人的写工具"从意图闸门里解耦（方案 B）、
宿主确定性写入（方案 D，与 §20.4 的既定口径冲突）。

---

## 26. "她看不到好感度"：从"被问才查"到"每轮拿着准数"（2026-09-17）

用户口径起于一句提问："看看日志她怎么看不到好感度"。结论是**她不是看不到，是那一轮没去查**；
顺着这条线做了三件事，最后把它从"靠她自觉"改成"宿主确定性给"。

### 26.1 现场与根因（先讲结论）

群 641996763，用户 @ 她"查看一下现在的好感度"（08:36:58）：

```
Yunxi relation tool offer: event_id=a970ab8f... reason=offered offered=true   ← 工具下发了
Model gateway attempt: purpose=core_reply ... tool_calls=0 finish_reason=stop  ← 她没调
[send] 云深，好感度我这边看不到一个准数呀，不是能查出来的分数…
```

同一句问法在 00:22:36 / 00:23:08 她**是查了的**，还报出了 `好感度是 0.00…熟悉度 0.07` 这种准数
（`tool=relation.lookup succeeded=true`）。所以链路、工具、返回内容都是好的。

根因是**两处触发口径都只覆盖"她要判断"的场景**：`CORE_ADDRESSED_RELATION_INSTRUCTION` 与
`relation.lookup` 的描述都写着"拿不准该不该接、该用什么语气时**可以**调用"，没有一条说
"有人直接问就去查"。对比表情包那条 `想发哪张就先调 sticker_list`——动作直接绑定工具，所以她
在普通回合里稳定会调；关系这条没有这一格，调不调全凭当轮裁量。

而"她只有一个感觉、没有数"是**如实描述自己的上下文**：每轮的 `affect_tone_guidance` 按设计
"never reveals internal numbers or state names"，数值只在 `relation_lookup` 里。

### 26.2 三个提交

| 提交 | 范围 | 内容 |
|---|---|---|
| `d2e6b6e` | 群聊 | 提示词与工具描述各补一句"有人直接问关系／好感度时先调再答，不要凭感觉、也不要声称看不到"；工具描述抽成 `RELATION_TOOL_DESCRIPTION` 常量（原来内联在 `initialize()` 里，测不到） |
| `3dae656` | 私聊 | `addressed_group_turn` → `addressed_turn`：原先判据要求 `QqConversation::Group`，私聊直接落 `NotAnAddressedTurn`，连工具都不下发。排除私聊的理由（"一对一没有要不要接的判断问题"）只对**判断**用途成立，**查看**用途恰恰相反。会话种类写成穷举 match，将来加种类会编译失败而不是静默收走工具 |
| `729a177` | 确定性 | `relation_values_messages` 把**当前**五维数值塞进每轮上下文，同批下发口径"给你自己判断语气用；**没人问就不必报具体数字**，被问到了照实说"；顺手把四段上下文组装收成 `reply_context_messages`，让"数值真的进了上下文"可被钉住 |

### 26.3 为什么要走到第三步：线上实测的"默认不调"

`relation_tool_offer` 每天的下发次数 vs `relation.lookup` 的真实调用（2026-09-17）：

- 下发 **20** 次（被点名群聊 + 私聊），真实调用 **4** 次；
- 那 4 次**全部**是用户明确问好感度的回合（00:22、00:23、09:16、09:20）；
- 其余 **16 次**普通闲聊（08:16、08:33–08:37 那一串、01:16–01:36 等）**一次都没调**。

也就是说"需要时查得到"实际等于"平时没有"。原因是自评式触发（"拿不准…可以先调用"）＋每轮
已经有一句定性语气（"感觉够用"）＋关系值单轮变化小。这直接对应不上用户 09-16 的原话
"**回复前默认调用工具查询那个人的好感度**"。

### 26.4 "关系是动态的"——用户当场纠正了我的前提，核实后他对

我一度根据"单轮变化小"判断"查了也没什么新信息"，用户当场纠正"这个数据是动态变化的"。
生产库只读核对（`yunxi_relations`，只有当前值 + `updated_at`，无历史表）：

| 维度 | 云深 | 其他人的形态 |
|---|---|---|
| 熟悉 | **0.07（00:22）→ 0.166（09:20）**，9 小时 ×2.4 | 0.307 / 0.072 / 0.040… |
| 好感 / 信任 | 0.000 | 多数 0.000，少数 **-0.002 ~ -0.006** |
| 自在 | 0.020 | 0.001 ~ 0.018 |
| 张力 | 0.000 | 0.011 ~ 0.036 |

而定性的那档只在**跨阈值**时换词（张力≥0.35、好感≥0.6/0.25、好感≤-0.25、自在≥0.5 且熟悉≥0.5、
熟悉<0.25），中间地带**一句都不说**——她当前就落在"和对方还不熟，保持礼貌"那一档，熟悉一旦
过 0.25 就会换词。所以数值确实每一轮都在动，只给分档词是不够的。

### 26.5 验证

- **变异验证**（每条钉子都做了）：删掉两处新触发句子 → 两条 `covers_a_direct_question` 同时红；
  私聊判据改回排除 → `relation_tool_is_offered_whenever_someone_is_talking_to_her` 红；
  从 `reply_context_messages` 里删掉 `relation_values_messages` 那一行 →
  `relation_values_ride_along_every_turn_without_a_lookup` 红。三处都从 HEAD 恢复
  （**先提交正确实现、再做变异**——08:24 那次并发会话把我在途的变异中间态卷进过 `5788c4a`，见 §24.1）。
- **本地全套**（在 `9cdea26` 这棵树上，`7c85004` 只是把台账编号 §24→§25 的注释与文档改动，
  零行为变化）：fmt、clippy `--workspace --all-targets --all-features -D warnings`、依赖边界、
  50 条门禁名、`--workspace --all-targets`、SSRF、`boundary_integration`、三条 ignored 配置门禁、
  本机 PG+Redis 上全部 46 条真库/Redis 门禁。全绿。
- **产物自检**：`没人问就不必报具体数字`、`被问到了照实说`、`你和这个人的关系（每轮更新` 都在
  发布二进制里；测试名未泄漏。
- **线上实测**：群里 09:16:42（`tool_calls=1` → `tool=relation.lookup` → 按查到的答）；私聊
  09:20:03（改动前会落 `not_an_addressed_turn`，现在 `reason=offered` → 真调 → 按查到的答）。
  09:45:37 私聊再问一次也正常（仍调了工具，报"0 分左右…熟悉度稍微高一点"）。

**一条诚实的限制（不要当成已验证）**：注入是否真的进了模型 prompt，只有**单测钉子**（含变异
验证）＋二进制自检两条证据；线上**没有独立观测**——服务不记录出站上下文，`runtime/turngate/`
里只有 09-13/09-15 的旧标注批次。而 09:45 那次她仍然调了工具，所以那一轮区分不出注入是否生效。
可观测的判据留在将来：**某个她没调工具的回合里，她照样报得出准数**——那就是注入生效的直接证据。

### 26.6 发布记录（2026-09-17）

- `3dae656`：09:15:24 起服，上一版 `bc493ba`，启动 WARN/ERROR 0，启动内存 689 MiB
  （§24 里记的 1.03 GiB 是启动瞬间读数，撤销那条"待观察"）。
- `7c85004`：09:43:57 起服，上一版 `3dae656`，启动 WARN/ERROR 0，包 14.3 MiB
  sha256 `9d560865…`；同批带上并发会话的 `9cdea26`（"以后叫我 X"接通工具通道，台账 §25）。
- 两次都 `git push origin main`（fast-forward），CI run `35169858526`、`35171703665` 均成功。
- 顺带记一次协作事实：这一轮里并发会话在**同一个工作区**提交了 §24（它自己的"记不住改称呼"）
  与 §25，并一度留下未提交的在途改动（`utils.rs` 的新判据未接线、`-D warnings` 会红）。
  按用户裁决"等它提交再一起做"，我挂后台守望等树干净后才验证与发布，没有在脏树上发布过。
