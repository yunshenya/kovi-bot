# yunxi-core v2 设计图 × 当前实现：逐项对照（2026-09-18）

> **状态：** 设计快照 · 2026-09-19 · ⚠ 实现列引用 09-18 重构前的扁平文件（planner.rs / arbiter.rs / …），行号已失效；模块布局以 yunxi-core-v2-alignment.md 为准

**对照对象**

- **设计侧**：用户提供的《yunxi-core v2 认知架构图》（落款 `yunxi-core v2 | 认知架构设计方案 | 2025-09`）。
  图不在仓库里，本文按它的三块内容逐项对照：左侧分层框图、右侧「模块依赖图（单向依赖）」、
  右下「删除 / 合并建议」。
- **实现侧**：`crates/yunxi-core` 当前 HEAD（**88 文件 / 83 668 行**，其中 `runtime.rs` 16 156 行
  含约 10 334 行测试；**32 个顶层模块**、438 个 crate 根显式导出项）。

**一句话结论**：图的骨架没走样，但模块的"户口"与"名字的含义"搬了很多处，实现的层数比图多出一倍。
本仓库里已经落了 v4 世界模型、v5 模型织物、v6 运行时地基、v7 知觉-行动环、v8 认知 IO、
v9 自治治理、v10 学习适应这几份后续设计，**实现是它们叠加后的产物**，v2 图是其中早期的一个子集。

> 说明：本文只做对照，**不改任何代码**。行号与文件大小以对照当次的工作区为准。

---

## 1. 图上画的、实现里仍然成立的（骨架对齐）

| 图上的框 | 实现 | 证据 |
|---|---|---|
| 感知层 `event` / `attention` | `event.rs`(2 693) · `attention.rs`(492) | 层与顺序都在 |
| 记忆系统 6 段：`memory_trace → encoding → promotion → consolidation → long_term_memory → decay & reinforcement` | 六件事全都在 | `memory_trace.rs`(2 160) 痕迹/衰减/强化/巩固 · `memory.rs`(2 064) 编码/长期记忆/查询/档案 |
| **反思节拍 Reflection Tick**（结算激活 · 判断升级 · 归纳重构 · 更新记忆） | `TickKind::{Fast, Normal, Reflection, Maintenance}` | `cognitive_tick.rs` |
| **Expression：Drive → Impulse → Executive → Decision** | 一字不差 | `expression.rs::assess()`：冲动 → Executive 裁决 → 决定 |
| Memory Consolidation 只在需要时调 LLM | `ConsolidationSource` + `fallback_consolidation_content` 兜底 | `memory_trace.rs` |
| 不新增 Sleep 模块 | 全仓 `Sleep` **0 处命中** | — |
| `goal` / `open_loop` / `runtime` / `ports` / `channel` 保留 | 都在 | `goal.rs`(502) · `open_loop.rs`(1 734) · `runtime.rs` · `ports.rs`(1 121) · `channel.rs`(382) |
| 图右侧那条"记忆层单向链" | 方向一致 | `deps` 实测：`memory_trace → long_term` |

---

## 2. 同名不同义（最容易误判的一类，4 处）

| 图上的含义 | 实现里的含义 | 证据 |
|---|---|---|
| **`driver`** = 平台适配驱动（与 `ports` / `channel` 并列的"适配器"） | **回合驱动循环**：`run` / `drain` / `TurnHook` / `CognitiveTurnObserver`——"每个宿主自己写一遍这个循环"才抽出来的 | `driver.rs:1-8` 模块文档 |
| **`intent`** = 感知层的"意图识别"（读懂用户想干什么） | **模型输出的动作意图词汇**：`reply` / `proactive` / `use_tool`，在**决策侧** | `intent.rs`；`DecisionPlan.intents`；`perception/` 下 0 个构造点 |
| **`cognitive_state`** = 统一认知状态容器（情绪/关系/注意力/工作记忆都装在它里面） | **认知负载与状态机**；情绪与关系搬到 `planner.rs`，工作记忆独立成模块 | `AffectState` 在 `planner.rs:46`、`RelationState` 在 `planner.rs:86`、`PlannerWorkingMemory` 在 `working_memory.rs:267`、`CognitiveState` 在 `cognitive_state.rs:389` |
| **`mind`** = 顶层编排 / 门面 | **一整个子系统**：20 文件 11 210 行 | `mind/`：self_model · belief · preference · interest · curiosity · open_question · agenda · episode · consolidation · promotion · snapshot · relevance · reflection · decision · ports · in_memory |

另外图上 **`channel` 出现两次**（感知层"频道上下文(含话题)"、适配器层"消息通道"）——
实现里只有一个 `channel.rs`（宿主接缝：`CoreHost` / `ChannelAdapter`）；
"频道上下文(含话题)"的功能落在 `working_state` 的 `current_topic` 与 `conversation.rs` 上。

---

## 3. 图上建议删、实现**反向**执行的（4 条，差得最远的一类）

| 图上说 | 现在 | 证据 |
|---|---|---|
| `planner`（非通用 CPU）→ 删 | 仍是 core **唯一调用模型的地方**，现在承担 `expression proposal ⇄ model plan` 的一轮有界复核 | `executive/plan.rs`；`lib.rs` 顶部认知闭环表最后一行 |
| `proactive`（改为事件源并入表达/目标）→ 删 | **1 559 行独立模块** + 主动判定整条链 | `proactive.rs`、`deliberation.proactive` |
| `arbiter`（并入 executive 决策）→ 删 | **3 289 行**，出向动作的唯一仲裁者（能力声明/授权/限频/冷却/幂等） | `arbiter.rs` |
| `working_state`（并入 cognitive_state）→ 删 | **两个都在**，各 1 218 / 1 915 行 | — |
| `expectation`（仅用于测试 / 弱依赖）→ 删 | **升格成核心四要素之一**：`Goal` / `OpenLoop` / **`Expectation`** / `Memory`，四个 owner、四条不许混的界线 | `lib.rs` 顶部「四种未来 / 过去的东西，不要混」整节；`executive/expectation.rs` |

最后一条差得最远：图把它当"弱依赖的表达式"，实现把它当"**事前写下的赌注**，价值恰恰在于事后能对账"
（`Expectation` 的文档原话），并且**结算要由现实决定**，不是由人或 Core 决定。

---

## 4. 图上建议删 / 接，现状是"做了，但做法不同"

| 图上 | 现状 |
|---|---|
| `AttentionBudget`（已无用）→ 删 | ✅ 已删（机制整体移除，`fae169f`） |
| `HardPriority` / `ExecutiveTierDecision` / `CognitiveBudget` / `consistency` → 删 | ✅ 全仓 **0 处命中** |
| `executive::confidence`（暂无明确语义）→ 删 | ✅ 已不存在；**但"置信度"升格成了跨领域契约** `confidence.rs`（值+置信度+证据+时间四要素必须同时在场） |
| `expire_expectations`（接入预期到期）→ 接上 | ✅ `executive/mod.rs:519` |
| `detect_conflict` / `resolve_conflict`（接入冲突决策）→ 接上 | ⚠️ **没有这两个名字**。冲突能力以另外两种形态存在：世界快照的"有争议的观察"（`ObservationSupport::is_contested` + `observation_support`）与 `MindDecisionProjection::belief_conflicts` |
| "所有状态变化通过 `StateChange` / `StateReducer` 统一处理" | ⚠️ `StateChange` 有；**`StateReducer` 全仓 0 处命中**——统一入口是 `cognitive_state::transition()` |
| "不新增 Thought / Self Model 模块（先保证证据归集）" | ❌ **两个都加了**：`thought.rs`(1 202) · `mind/self_model.rs`(1 276)。`lib.rs` 专门写了一段解释为什么 Phase 7 补上它们而四者边界没被搅糊 |
| `conversation`（作为领域上下文）→ 保留 | ✅ `conversation.rs`(630)：阶段 + 自主政策 + 参与者 + 版本 |
| `intent`（保留在感知/解释边界）→ 保留 | ⚠️ 保留了，但**搬到了决策侧**（见 §2） |
| `ports` / `driver` / `channel` → 保留 | ✅ 都保留，但 `driver` 换了含义（见 §2） |

---

## 5. 实现里有、图上完全没有的（"多出来的层"）

图右侧依赖链一共 **11 行**；实现是 **32 个顶层模块 / 83 668 行**（按可下钻的模块粒度是 188 个）。
图上没有的：

| 实现里的层 | 规模 | 图上的对应 |
|---|---|---|
| `runtime`（编排：事件准入 · 上下文水合 · 派发 · 记账 · 数据擦除 · 节拍） | 16 156 行（生产 ≈5 822） | 只有一个"运行时：节拍调度、事件队列、反思触发、资源管理"的框 |
| `world_model/` | **14 文件 9 631 行**：model · observation（含"有没有相反的说法"）· entity · situation · social_scene · environment · causal · temporal · prediction · simulation · snapshot | 只有一个 `world_model 世界模型` 框 |
| `mind/` | 20 文件 11 210 行 | 图上没有（只在"建议保留"里写了"mind 作为顶层编排/门面"） |
| `act` 层 | `action.rs`(1 675) · `arbiter.rs` · `delivery.rs`(80) · `channel.rs` | 只有一个 `action 行动` 框挂在"能力层" |
| `model/` 层 | **19 文件 6 871 行**：stack 选路降级 · manifest 清单 · media 媒体 · intrinsic 内置模型（MiniMind 前向/生成 + SigLIP 视觉塔） | 只有一个 `model 大模型(LLM)` 框 |
| 认知基本件 | `confidence.rs`(806) · `prediction.rs`(1 338) · `calibration.rs`(1 157) · `thought.rs`(1 202) | 图上有 `prediction` / `prediction_error`，没有 confidence / calibration / thought |
| 短期状态 | `working_state.rs` · `working_memory.rs` · `cognitive_state.rs` · `cognitive_tick.rs` | 只有 `cognitive_state` + "工作记忆"一个子框 |
| `identity.rs`(787) · `conversation.rs`(630) | 身份 id 与会话生命周期 | 图上没有 |
| `turn_gate`（轮次闸门，含跨语言冻结的特征向量） | `model/turn_gate.rs`(1 829) | 图上没有 |
| `driver.rs`(1 599) · `proactive.rs`(1 559) | 回合驱动循环 / 主动开口 | 图上 `driver` 是适配器；`proactive` 建议删 |
| `executive/` 7 文件 2 542 行 | controller · expectation · policy · decision_record · persistence · snapshot · outgoing | 只有一个 `executive 决策结果` 框 |
| `memory_trace` 与 `mind/consolidation` **各自都有"巩固"** | 2 160 / 2 542 行 | 图上只有一个 `consolidation 归纳` |

**最后一行的意义**：图上"一条 `promotion`、一条 `consolidation`"，实现里**各有两条独立的链**——
一条是**痕迹层**的（同类经历攒够 → 收成一条长期记忆），一条是**心智层**的（一批经历 → 改写信念/偏好/
兴趣/议程）。两者不是重复实现，是两本账（`memory_trace.rs` 的模块文档专门解释了为什么痕迹不塞进
`yunxi_memories`）。

---

## 6. 最大的三处结构性差异

1. **一条单链 → 两条轴 + 一层编排。**
   图把 core 画成"感知 → 认知状态 → 预测 → 记忆 → 表达 → 执行"的一条链。实现里这条链仍然在，
   但被拆成：**"她怎么想"**（perception → world → memory → mind → cognition → state）与
   **"她做不做、怎么做"**（deliberation → act），而 `runtime.rs` 横跨两轴做编排。
   两侧的交接点已经改成**一轮有界双向边界**：`expression` 先给出说/等/沉默候选，
   模型基于完整上下文接受候选或请求改判，Core 再执行权限、目标、限频、预算与仲裁。

2. **"记忆"从一个记忆系统，长成"世界模型 + 记忆 + 心智"三本账。**
   图上的记忆系统管的是"经历 → 记住"。实现里 `world_model/`（世界现在是什么样）、
   `memory` + `memory_trace`（发生过什么 / 最近老在发生什么）、`mind/`（她因此变成什么样）
   是三个不同的 owner、三种不同的时间尺度与生命周期。

3. **模型层从"能力层里的一个框"变成一整层，而且与表达层是一轮有界双向复核。**
   图里 `model 大模型(LLM)` 与 `action 行动` 并列在能力层。实现里 `model/` 有 19 文件 6 871 行
   （选路与降级、内置小模型、视觉塔、轮次闸门、清单校验），而**唯一的模型调用点仍是 `planner`**。
   普通的说/等/沉默候选都能到达这里；Core 的结构与政策硬拒绝仍会在模型前终止。

---

## 8. 箭头层对照：v2 画的线，实现里有几根（2026-09-18 补）

前面几节比的是**模块**；这一节比**连线**。凡是"设计里画了、实现里没有"的，都单列出来——
它们才是"改完之后要接回哪里"的清单。

| v2 画的线 | 实现里 | 判定 |
|---|---|---|
| `event → intent → attention → channel`（感知层单向链） | `event`/`attention` 有；**`intent` 不在这条链上**（它是模型输出的动作意图，在决策侧） | **缺前半段** |
| 感知层 ─→ 认知状态层（横向汇聚） | 感知直接落到 `world`/`state.working`，**没有"认知状态层"这个汇聚点** | **缺** |
| 认知状态层 ─→ 预测与世界模型 | 方向相反且绕路：`world.snapshot → runtime.kernel`（水合）→ planner | **缺** |
| `cognitive_state` 容器内含 affect / relation / attention / working_memory | 四者**不在一个容器里**：affect/relation 在 `planner.rs`，attention 与 working_memory 各自独立 | **缺（容器）** |
| `world_model → expectation` | `Expectation` 住在 `executive/`（决策账本），**不在 world_model 之下** | **缺** |
| `expectation ↓ prediction_error` | **有**（预期结算成误差） | ✅ |
| `prediction_error ─（触发状态更新）→ state_transition` | **有**（`drives_affect` / `moves_affect`：误差驱动情绪、关系、校准） | ✅ |
| `memory_trace ⇢ encoding`（**虚线**） | `encoding` 不是独立模块，是 `memory.rs::EncodingStrength` | ✅（以类型形式） |
| `consolidation → long_term_memory` | **有，而且是两条**：痕迹巩固（`memory_trace`）+ 心智巩固（`mind/consolidation`） | ✅ 加倍 |
| 记忆层 ↕ 动机与目标层 | **缺**（记忆不直接改目标） | **缺** |
| 记忆层 ↕ 表达驱动层 | **有**（念头→注意、未结之事→表达压力） | ✅ |
| 记忆层 ↕ 执行层 | **缺直接线**（记忆只经 planner 的输入影响决策） | **缺** |
| 状态转换/归纳器 ↕ 能力层 | **缺**（`model`/`act` 不参与状态转移） | **缺** |
| `executive →（决策结果）speak / wait / silence` | **有，而且更强**（`ExpressionDecision` 说/等/沉默） | ✅ |
| `executive →（决策结果）→ 能力层`（决策交给能力层执行） | **有，但被拆成四段**：`expression proposal ⇄ planner/model → Core constraints → arbiter → act` | ✅ 语义在，路径更长 |
| `model → action`（模型直接驱动行动） | **没有，而且是故意没有**：`model` 与 `action` 之间隔着 `planner`、Core 最终约束与 `arbiter` | **设计这条是错的**（应当保持缺） |
| 感知层 ↓ 记忆系统、认知状态层 ↓ 记忆系统 | **有**（事件进工作状态/观察账本，痕迹从经历里攒） | ✅ |
| `decay & reinforcement ↓ 反思节拍` | **有**（`TickKind::Reflection` 结算痕迹） | ✅ |
| 执行层 ↓ 运行时、能力层 ↓ 运行时 | **有**（`driver → runtime.kernel`） | ✅ |
| 支撑模块 ⇄ 外部能力 | **有**（`channel` / `ports` 就是宿主接缝） | ✅ |

**反向（实现有、v2 没有的线，且都是承重的）**：`expression ⇄ planner/model`
（**单一模型调用点 + 一轮有界复核**）、`runtime.kernel → 其余各层`（编排）、
`turn_gate → planner`、`mind.consolidation → belief / preference / interest / agenda`、
`calibration → expression`（自评影响人格分量）、`thought → attention / working_memory`。

**一条自相矛盾**：v2 一边画着 `prediction_error ─（事实化）→ 触发状态更新 → state_transition`
这条链，一边在右下角建议**删掉 `expectation`**。可误差正是从预期结算出来的——
删了预期，这条链就断了源头。**两者不能同时成立**，今天的实现选择了留预期（并把它升格成核心四要素之一）。

---

## 7. 图上那份"建议"里，现在仍然值得做的一件事

图右下「其他注意点」写着"先保证证据归集"。这一条放到今天仍然成立，而且**当前实现里正好有一批
"声明了但没有生产者/读者的接线缺口"**（见 `code-review-2026-09-17-yunxi-core-full.md` §2）。
差别只是：图上当时是把整个模块删掉（`planner` / `arbiter` / `proactive`），而事后证明这三个都
必须存在；今天的同类问题应当按"**把它接上**"处理，而不是按"删掉它"处理。

---

*本文与《code-review-2026-09-17-yunxi-core-full.md》（评审）、《yunxi-core-architecture.html》
（可下钻架构图）配套。`docs/yunxi-core-architecture.md` 是 v2.0 需求文档快照，已挂历史归档横幅，
契约以 `crates/yunxi-core/src` 为准。*
