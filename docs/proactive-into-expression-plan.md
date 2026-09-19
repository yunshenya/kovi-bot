# proactive 并入表达：实施方案（2026-09-18 勘察后重写）

> **状态：** 设计快照 · 2026-09-18 · 其引入的机制已被 v2 严格对齐轮重做（见 yunxi-core-v2-conformance-plan.md §1.5），不是当前方案

> 用户拍板：**完整并入——判定只在回合内做一次。**
> 本文是动手前的勘察结论与 commit 拆分。**勘察推翻了 v2 那句一行建议给我的最初理解**，
> 所以先把形状写清楚再改。

---

## 1. 勘察结论：真正重复的不是"模块"，是**宿主里的两条机制**

v2 图右下写着"`proactive`（改为事件源并入表达/目标）"，读起来像是"拆掉 Core 里一个
独立判定模块"。**实际不是。** Core 那边早就改好了——`runtime/mod.rs` 的文档原话：

> 现在判定发生在 Runtime 里：表达系统、校准读数、预期账本、未结之事、目标、关系、
> 念头都是**这一份真实状态**，宿主只负责把候选端过来。

真正的问题在**宿主**：`plugins/model/src/proactive_chat/mod.rs` 里有**两条互不相干的
主动开口机制**。

| | 私聊主动接触 | 自主会话回合 |
|---|---|---|
| 入口 | `plan_private_reach_out(user_id)`（:492，调用者 :608 / :1149） | `start_autonomous_conversation_loop()`（:231）→ `run_autonomous_conversation_tick`（:248） |
| 判定 | 调 Core 的**专用 API** `bridge.decide_initiative(request)`（:554） | 不用专用 API |
| 落地 | **宿主自己造动作**：选话题（还调一次模型）→ 选媒介 → `SpeakAction::from_opportunity(...)`（:628） | `submit_autonomous_conversation_tick(...)`（:289）→ **事件**进 Core，走正常队列/注意/规划/仲裁/投递 |

**这就是重复**：私聊那条**整条绕开了 Core 的回合**——判定用专用 API，措辞用宿主的模型
调用，动作由宿主构造；而自主回合那条老老实实走事件。同一件事两套实现，于是：

- **两套沉默词汇**：`ProactiveSilenceReason`（9 个变体，`proactive.rs`）与
  `ExpressionSilenceReason`（8 个变体，`expression.rs`）——"她为什么没开口"有两个答案；
- **同一件事判两次**：专用 API 判一次"该不该"，若它去走事件，Core 的回合里的表达判定
  还会再判一次；
- **措辞绕过了那条单向边界**：私聊主动那条的 `SpeakAction` 是宿主构造的，而全仓
  "core 决定是否表达、模型只决定如何表达"那条边界，在它身上没有生效过。

**另外一条硬事实**：`AutonomousConversationTickEvent`（`event.rs:937`）只带路由信息
（`conversation_kind` / `person_id` / `claim_token`），**不带任何宿主侧读数**。所以
Core 在回合里根本不知道"这一轮为什么存在"——判定要并进回合，读数就得跟着事件走。

---

## 2. 目标形状

```
宿主                                        Core
────                                        ────
挑出"谁最近有动静" ──┐
关系等级 / 记忆锚点 ─┤ 打包成读数
社会电量 / 系统负载 ─┘
                        ──tick 事件（带读数）──▶  回合：
                                                 注意 → 情境 → 表达判定（唯一判定点）
                                                 → 规划（唯一调模型处）→ 仲裁 → 投递
```

- **一个判定点**：回合内一次。`decide_initiative` 整条删掉。
- **一套沉默词汇**：`ProactiveSilenceReason` 并进 `ExpressionSilenceReason`
  （或反过来——见 §4 待定项）。
- **措辞回到 Core**：私聊主动那条不再自己造 `SpeakAction`，由 planner 走同一条路。
- 宿主保留的只有它**独有的事实**：谁最近有动静、关系等级、记忆锚点、社会电量、
  系统负载、全局闸门。这些本来就只有宿主知道，不进 Core 的持久状态。

---

## 3. 四个可回滚的 commit

### commit 1：事件带上宿主读数（**纯新增，零行为变化**）
- `AutonomousConversationTickEvent` 加 `context` / `candidate` / `tuning` 三个字段，
  全部 `#[serde(default, skip_serializing_if = "Option::is_none")]`。
  类型已具备条件：`ProactiveContext` / `ProactiveCandidate` 都 derive 了 `Copy` +
  `PartialEq, Eq` + `Serialize`，并有**手写 `Deserialize`**（`proactive.rs:154 / :335`）；
  `ProactiveTuning` 是纯数据。
- 宿主在提交 tick 时挂上读数。
- 测试：serde 往返 + **旧载荷 `{}` 仍可读**（向后兼容）。
- **本 commit 之后没有读者**——这一点要在提交信息里写明白，它是四步里的中间态。

> **前置（勘察新发现）**：tick 提交处（`proactive_chat/mod.rs:289`）**手上只有 `claim`**，
> 候选与读数是在另一条路（`plan_private_reach_out`）里算的。所以 commit 1 之前要先
> **把候选构造抽成宿主侧一个可复用函数**，让两条路都能拿到它。这是勘察推翻原计划的地方。

### commit 2：回合内用这些读数做判定 —— 已落地（`draft`，四道闸门都跑过）
- Core 在 `AutonomousConversationTick` 回合里，用事件上的读数跑 `proactive` 评分，
  结果进**表达判定**（而不是另开一个返回 `ProactiveDecision` 的出口）。
- 宿主私聊那条改为：不再调 `decide_initiative`，改为**提交带读数的 tick**。
- **产品行为会变**：`call_motives` 白名单、冷却、配额这些现有口径要重新走一遍，
  确认在新的单一判定点下语义不变。

**动手时定下来的四处（用户拍板的选项题）**：

1. **私聊主动接触那条 tick 的作用域是 `EventScope::Person`**（不是会话）。
   理由：这样它在 Core 眼里仍然是"主动接触"——`is_turn_output = false`、带动机、
   Executive 的冷却与配额记在**这个人名下**、投递仍解析到私聊。事件校验因此放开
   一条：tick 允许"会话"或"主动接触时的那个人"两种作用域。
2. **用不用电话由宿主在投递层决定**（`delivery::QqActionAdapter`）：Core 决定
   "说给谁、说什么"，通道归宿主。判据与配置键一字未变（`call_motives` 白名单 +
   `can_dial`），但从此对 Core 发起的主动接触同样生效。落地方式是**把同一个动作
   重建成通话媒介**（Core 的 `rings_peer` / `speech_only` 判据因此仍然跑一遍），
   而不是"照消息的路由拨号"。
   代价（如实记）：措辞在 Core、通道在宿主，所以**这句话不再按电话开场写**。
3. **两条 tick 都带读数、都受同一个判定点管**（自主续聊与私聊主动接触）。
   直接后果：没有有据可依的理由时续聊不再花那一次模型调用。
4. **群聊那条仍然留在宿主**（`initiate_group_chat`）：它没有"落点是一个人"这个
   结构，也不参与动机判定。它是"主动开口"里**唯一**还没并进回合的一条，要不要
   并另说——本轮按方案只动私聊那条。

**口径重新走过的结果**（"语义不变"要一条条对）：

| 口径 | 并进之后 |
|---|---|
| 全局冷却 / 当日上限（宿主那本账） | 并进**裁决层**（与 Executive 的裁决同一层），日上限优先于冷却；理由词分别是 `AlreadyExpressed` / `DailyLimitReached` |
| 目标冷却 / 最近刚聊过 | 宿主在**提交之前**判（它那本账），拦下时照旧记 `proactive_blocked_*` |
| 好奇子配额 | 宿主在提交前用**纯投影**（`proactive::project_motive`）算动机再判——判据没变、时机没变，只是"动机"由 Core 的投影函数给出 |
| 主人那条决策间隔 | 不变（提交时写决策键） |
| 宿主那把显著度尺子（`minimum_salience`） | 随信号进表达判定（`InitiativeSignals::minimum_salience`），**不再由宿主在外面比第二次** |
| 社会电量硬闸门（< 30） | 搬进 Core 的"判定之前"那一段（`MIN_INITIATIVE_SOCIAL_ENERGY`），理由是新变体 `LowSocialEnergy` |
| 投递成真才记账 / 落记忆 | 不变：Core 把投递结局回报给宿主（`TurnReport::initiative`），宿主据此回填；**结果不明也算"试过了"**（否则会被立刻重放），但只有送达才落记忆 |
| 无桥兼容路径（宿主自己发、自己判失败） | 删除：没有桥就没有主动接触（提交不出去），失败由 Core 的动作结果表达 |
| shadow 世界模型的"发之前模拟一次" | 搬到投递点（`simulate_reach_out_delivery`） |
| 主人那条"模型生成久到状态翻面，两道门再各判一次" | 不需要了：宿主提交不再花模型调用，Core 手里的裁决读的就是那一刻的账本 |
| 私聊"该不该发起"的那套启发式（`topic_generator::should_initiate_conversation` 的**私聊**那一支：最近一小时有互动就要求好奇 > 7、按关系等级分档比好奇/能量门槛） | **不再调用**——它是宿主对"要不要开口"的**第二次判定**，与"判定只在回合内做一次"直接冲突。Core 那边的对应物是"有没有有据可依的理由"（关系等级、记忆锚点、闲了多久都进了候选，关系还进社交风险）。**代价（如实记）**：常规私聊主动接触的频率会变——低关系目标更容易被问、低好奇时不再被这道门槛挡下。要调就调 Core 的动机门槛或宿主那把 `minimum_salience` 尺子。群聊那条**没有变**（它仍然调用同一个函数，因为群聊还没并入回合） |

**仍待 commit 4 收尾**：`decide_initiative` 这条链在宿主侧已经没有调用者，它在
`scripts/wired-baseline.txt` 里记了一笔（连同 `SpeakAction::from_opportunity`），
commit 4 删掉整条时把那两行一起撤掉。

### commit 3：合并两套沉默词汇 —— 已落地
- 把 `ProactiveSilenceReason` 的 9 个变体并进 `ExpressionSilenceReason`。
- 判据：**同一个"没开口"只允许有一个答案**。合并方向见 §4（并入表达那套）。

**实际怎么合的**（映射表也写在 `ExpressionSilenceReason` 的文档里）：

| 主动那套（已删） | 并入后 |
|---|---|
| `GlobalCooldown` | `AlreadyExpressed`（账本不同不构成不同的理由） |
| `GlobalDailyLimit` | `DailyLimitReached` |
| `HighSystemLoad` | `SystemBusy` |
| `NoEligibleCandidate` | `NoDeliverableTarget` |
| `BelowSalienceThreshold` | `NoImpulse`（两把尺子量同一个量） |
| `SuppressedByRisk` | `Suppressed` |
| `LowSocialEnergy` | `LowSocialEnergy`（commit 2 已加，回合内判定在用它） |
| `NoGroundedSignal` | `NoGroundedSignal`（同上） |
| `NotTheRightMoment` | **`ExpressionDecision::Wait` 本身**——"想说但现在不说"是一个决定，不是沉默 |

`NotTheRightMoment` 这个变体仍然存在，但只服务于**还没并进回合的那条旧判定**
（`decide_with_state` 把三种决定压成两种，`Wait` 只能落成一个沉默理由）；commit 4
删掉那条判定时，它一起消失。

### commit 4：删掉整条专用 API —— 已落地
- 删 `CognitiveRuntime::decide_initiative`（`runtime/mod.rs:1100`）、
  `CoreBridge::decide_initiative`（`bridge.rs:1304`）、`InitiativeRequest`、
  `ProactiveDecision`、`ProactiveOpportunity` 里只服务于它的部分。
- `proactive_chat` 删除话题选择与 `SpeakAction::from_opportunity` 那条宿主构造路径。
- **验证**：未接线基线（`scripts/ci-check-wired.sh`）里与这条相关的条目应消失。

**实际删掉的整条链**（commit 2 之后它们已经没有生产调用者，只剩测试）：

- `CognitiveRuntime::decide_initiative` / `RuntimeHandle::decide_initiative` /
  `RuntimeCommand::Initiative`（通道那一支也一起没了）与它的三条用例；
- `ProactiveSystem` / `decide_with_state` / `ProactiveDecision` / `ProactiveOpportunity` /
  `InitiativeRequest` / `InitiativeContext` / `MAX_PROACTIVE_CANDIDATES`
  与只服务于多候选的两个校验错误；
- `SpeakAction::from_opportunity`、`MindSnapshotRequest::for_person`
  （后者的唯一调用者是 `decide_initiative`；回合那条路由
  `for_autonomous_conversation` 覆盖，私聊状态照旧带进快照）；
- 宿主 `project_private_request`（返回 `InitiativeRequest`）→
  `project_private_reach_out`（返回三样读数 `PrivateReachOutReadings`）。

**测试重新接线，而不是删掉**：判定链没了，但**理由本身**的判据还在。原来靠
`decide_with_state` 覆盖的那几条（动机优先级、好奇必须有锚点、关系本身不构成理由、
两条路共用一套权重）改挂到 `project_motive` / `project_initiative` 上；"哪种情形给
哪个沉默理由"改在**回合**上钉（`runtime::tests::initiative_silences_name_the_reason_they_blocked_on`，
逐档读决策账本里的理由标签）。两条随 DTO 一起消失的用例（多条候选里挑谁、候选集的
边界校验）如实删除——多候选选择现在是宿主的挑人，回合里只有一条候选。

**顺带发现并修掉的一个真缺陷**：commit 2 把私聊主动接触的 tick 定成
`EventScope::Person`，但事件校验那条"tick 只能是会话作用域"**没有跟着放开**——
于是那条 tick 会被 `RuntimeHandle::submit` 判成 `ScopeMismatch` 直接退回，宿主只留下
一条 warn，**私聊主动接触整条路是静默失效的**（commit 2 的用例当时全都用会话作用域，
所以全绿）。本 commit 放开成"会话，或者主动接触时的那个人"，并且要求**作用域与事件上
的 `person_id` 是同一个人**（不一致会让判定读一个人的状态、把账记到另一个人头上）。
这一格用 `event::tests::autonomous_conversation_ticks_allow_only_the_two_shapes_they_come_in`
钉住（变异：把对拍去掉 ⇒ 红）。

---

### commit 5：群聊那条也并进回合（含场合读数）—— 已落地

用户在 commit 4 之后追加拍板：**群聊那条现在就并**，并且**接世界模型的场合读数**，
频率先观察不急着调。

**形状：会话作用域的 tick + 「落点」与「理由」分开**

| | 私聊主动接触 | 群聊起话头 |
|---|---|---|
| 事件作用域 | `Person(他)` | `Conversation(这个群)` |
| 读数里的候选 | 有落点人 | **没有落点人**（`person_id: None`）——几条读数都是这个场合的公共事实 |
| 记忆锚点 | 他名下的 | **群作用域**的（公开事实） |
| "闲了多久" | 上次私聊到现在 | 群里上一条真人消息到现在 |
| 熟悉度 / 公开场合自不自在 | 私聊不涉及公开场合 | **同一份宿主读数**：世界模型 `interruption_guard`（"打扰这个群要付多少代价"）的反面。对一段会话说，"熟不熟"与"好不好插话"本来就是同一份事实的两个名字 |
| 结算判据 | Core 回报的投递结局（送达 / 结果不明 / 沉默） | **这一轮真的说出去了吗**（`delivered_replies`）——它是本轮的产出 |
| Executive 记账 | 记在那个人名下 | 记在那段会话名下（判定作用域跟着落点走） |

**为此改的三处 Core**：候选的落点人变成 `Option<PersonId>`（群聊那条本来就没有"落点是
一个人"这回事）；`public_audience` 由落点决定（会话 ⇒ true），不再是恒 false；场合自在
程度作为宿主读数进风险模型（`InitiativeSignals.comfort`，缺读数时按 0＝"不好插话"算）。
判定的 Executive 作用域改用 `ExecutiveScope::for_event`——它本来就按事件作用域取，
与"落点"是同一个答案。

**宿主**：群聊那条从"自己挑话题（一次模型调用）+ 自己发消息"变成"提交带读数的 tick"，
与私聊那条共用登记表与结算；**`topic_generator`（828 行）整块删除**，`ProactiveChatManager`
连机器人句柄都不再需要——**宿主在主动链路上一次模型调用都不发**。群里"该不该有人聊聊"
的判据（授权、`#禁言`、窗口内有真人消息、群目标冷却、全局预算与概率）全部留在宿主。
**群聊自主续聊也带上同一份读数**（同一条判据：没理由就不开口）。

**已知代价**：群聊那条的"话题必须对整个群有公共价值"从主题生成器的提示词搬到了 Core
的规划提示词（那边本来就有这个分支）；开场频率按场合读数走，世界模型没开时读数缺席、
按"不好插话"保守处理。

> **commit 5 提交信息里的一处更正**（2026-09-19 复核）：那里写"`prepared_grace_ms`
> 配置键仍在、只是没人读了"——**不对**。删掉的只是宿主侧那个同名小工具
> （`proactive_chat::prepared_grace_duration`）；**配置项本身仍然有生产读者**：
> Core 动作投递那条路用它做"进入 Prepared 后的短竞争窗口"（`yunxi/delivery.rs`）。
> 所以配置里没有任何一个键因为这次删除而变成死键。

---

## 4. 动手前要定的一件事

**两套沉默词汇往哪边合并？**

- **并入 `ExpressionSilenceReason`**（推荐）：表达判定是那个"唯一的决策点"，
  主动开口只是它的一种输入。代价是 `expression.rs` 多 9 个变体。
- **并入 `ProactiveSilenceReason`**：保主动那套更细的理由。代价是"沉默"这个通用概念
  会挂在 proactive 这个名字下，语义反了。

---

## 5. 这次勘察纠正的三处判断

1. **"proactive 是个要拆掉的独立判定模块"** —— 错。判定早就在 Core 里了。
2. **"事件源那一半没做"** —— 错。自主会话回合那条**已经**是事件源。
3. **"主要是 Core 内部的合并"** —— 错。**重复在宿主**：私聊主动那条整条绕开了 Core
   的回合，连措辞都是宿主自己造的。这条才是"core 决定是否表达、模型只决定如何表达"
   那条边界上真正的漏洞。

---

*配套：`yunxi-core-v2-conformance-impact.md` §11（删了会断哪根线）、
`yunxi-core-v2-design-vs-current.md` §8（箭头层对照）。*
