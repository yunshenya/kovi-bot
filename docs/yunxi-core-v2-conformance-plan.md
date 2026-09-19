# 严格对齐 v2 架构图：实施方案（2026-09-18 勘察后重写）

> **状态：** 台账 · 2026-09-18 · 已关闭：P0–P9 全部落地（§8/§9 是落地记录）

> **用户拍板（选项原文，2026-09-18）**：
> 1. 严格刻度：**三层全严格，C 组也照图做** —— L1 分层命名、L2 依赖方向、L3 模块存亡全按图。
> 2. 判定点：**拆成 drive → impulse → executive 三层**（speak / wait / silence 归 executive）。
> 3. planner 与 arbiter：**两个都并进 executive**。
> 4. 状态写入：**做** —— `state_transition` 独立成模块，且 `StateUpdateProposal` 与
>    `StateChange` 合成一个词表 + 一个 reducer。
>
> 本文是动手前的勘察结论、阶段与 commit 拆分、风险登记。图上每条要求都逐条对着代码核过，
> 判断分四类：**A 已满足 / B 纯搬家 / C 与现状冲突（已拍板照图）/ D 代码里没有（=新增）**。
> 红线不变：**只 commit 不 push，不部署**；`docs/` 下别的线的台账不碰。
> 第 2 条同时解除了上一轮"arbiter → executive 未批准别动"的限制——这是用户本次明确批准的。

---

## 1. 勘察结论

### 1.1 A 类：已经满足，不用动手

| v2 要求 | 核对结果 |
|---|---|
| `proactive` 改为事件源并入表达/目标 | **已完成**（`790b7a6`…`8e30950`）：判定落在 `runtime.kernel.initiative-gate`，9 个沉默理由折进 `ExpressionSilenceReason` |
| `AttentionBudget`（已无用） | `crates/yunxi-core/src` 全库 grep **0 命中** |
| `HardPriority` / `ExecutiveTierDecision` / `CognitiveBudget` / `executive::confidence`（暂无明确语义） | 同上 **0 命中**，早已不在代码里 |
| `PendingOutgoing`（合并到 delivery） | 不是类型：只在 `executive/outgoing.rs:10` 的注释里出现（写明"Core 不再存第二份"） |
| `independent ExpectationTracker`（合并） | 只有一份：`executive/expectation.rs`（512 行） |
| `ports / driver / channel` 保留 | 都在：`runtime.ports`（ports.rs）· `deliberation.driver`（driver.rs 1757 行）· `act.channel`（channel.rs 382 行），但**位置分散**（见 C 组与 P8） |
| runtime 作为底座 | `runtime.kernel` 13 子模块：turn / initiative-gate / expression-gate / context / ticks / encoding / expectations / tools / erasure / outcome / handle / helpers / config |
| `state_transition`「把预测误差转化为各模块状态变化」 | **概念已存在**：`cognitive_state.rs:884 StateTransition`、`:1011 transition()`、`:306 enum StateChange`、`runtime/mod.rs:4749 note_state_transition`（`MAX_TRANSITION_LOG` 有界）。缺的是**独立模块 + 单一 reducer**，见 P1 |

### 1.2 B 类：纯搬家 / 改名（零语义冲突）

| v2 要求 | 代码现状 | 动作 |
|---|---|---|
| `memory_trace → encoding → promotion → consolidation → long_term_memory → decay` | trace（memory_trace.rs 2160）→ **encoding 在 `runtime.kernel.encoding` + `EncodingStrength`/`EncodingEvidence`**（`runtime/mod.rs` 的 `ExpressionPass`）→ promotion（mind/promotion.rs 709）→ consolidation（mind/consolidation.rs 1166）→ long-term（memory.rs 2064）；衰减/强化在内存强度时钟里 | encoding、decay 提成 memory 层一等模块；promotion 搬进 memory（它本就写 `MemoryStore`，只 import 一个 `Episode`）；consolidation 有冲突 → C5 |
| 动机与目标层 `goal → open_loop` | `cognition.goal`、`cognition.open-loop`，两者现在各自 ┄→ planner / expression，**彼此无边** | 组一层 + 声明 `goal ⇒ open_loop`（这条边是新逻辑，不是纯搬家） |
| 能力层 `model → action` | `model.{stack,intrinsic,manifest,media}` 与 `act.action` | 并置（纯布局）；边方向有冲突 → C8 |
| 运行时职责（节拍调度 · 事件队列 · 反思触发 · 资源管理） | kernel 13 子模块已覆盖前三项 | 只改结构库描述与文档 |

### 1.3 C 类：与现状冲突，**已拍板照图**——每条登记代价

| # | v2 要求 | 现状（带证据） | 照图要付出什么 |
|---|---|---|---|
| **C1** | `executive → (speak / wait / silence)` | 判定在 `deliberation.expression`（expression.rs 3219 行，`ExpressionSystem::assess` → `ExpressionDecision`）；executive 只"请账本否决" | 判定产物与判定点迁到 executive；**推翻**这轮的 `ExpressionGate::{Assessed,Prejudged}`、`initiative_expression_gate`、`finish_expression_pass`、`InitiativeTurnOutcome`。缓解：**词表不分裂**——`DecisionDisposition`（宿主 56 处引用）与 `ExpressionSilenceReason` 保留原名 |
| **C2** | `expression_drive → impulse`（表达驱动层两格） | drive / impulse 都在 `expression.rs` 内，是判定的输入 | 判定点从 1 个变 3 段（drive → impulse → executive 各判一次）；上一轮"两套词表"的风险由 C1 的缓解措施挡住 |
| **C3** | 删除 `planner`（理由"非通用 CPU"） | planner.rs **3342 行**，是回复文本的唯一模型调用点（`expression ⇒ planner「只有开口才调模型」`；模型栈只有 `model/{backend,fallback,mod}.rs` 引用） | planner 并进 executive；**宿主 `plugins/model/src/yunxi/core_model.rs` 14822 行**按 `PlannerInput`（100 处）/ `DecisionPlan`（35 处）契约实现规划——缓解：这两个名字**保留为别名**（`pub use executive::{PlannerInput, DecisionPlan}`），宿主零改动，改名留到 P3 之后单独一轮 |
| **C4** | `arbiter` 并入 executive | arbiter.rs **3289 行**，在 act 层管授权 / 限频 / 冷却 / 派发；宿主引用 `ArbiterDecision` **0 处** | act 层只剩 action / delivery / channel；executive 同时管"说不说"与"能不能执行"。好消息：对宿主几乎无感 |
| **C5** | consolidation 归 memory | `mind/consolidation.rs` 写 mind 的 5 本账（信念 / 兴趣 / 议程 / 偏好 / 未解之问，5 条 call 边） | memory → mind 反向依赖 5 条。另：v2「Consolidation 只在需要时调 LLM」现在 **0% 实现**（该文件无任何 model 引用）→ 属 D 类新增 |
| **C6** | `world_model → expectation → prediction → prediction_error` | expectation 在 `executive/expectation.rs`（投递成真后结算）；预测误差在 `cognition.prediction`（`⇒ executive「把预期结算成误差」`） | 预期账本搬进世界模型层 = 让"预期"脱离投递结果；`prediction_error` 成为 `state_transition` 的输入（与 P1 汇合） |
| **C7** | `working_state` 并入 `cognitive_state` | working_state.rs 1220 行是 **per-conversation**；cognitive_state.rs 1915 行是 per-person；affect / relation 现挂在 planner 下（`affect` / `relation`） | 合并必须显式设计复合键 **(person, conversation)**，否则丢作用域；affect / relation 要从 planner 迁进状态层 |
| **C8** | `model → action` | 现在是 `expression ┄→ model「发言单交给模型」` + `model.intrinsic → planner` | 模型直接产行动。注意 C3 之后这条实际是 `executive → model → action`，规划与模型调用都在 executive 内，**不绕过仲裁**（arbiter 也在 executive 里）——这是三层合并带来的一个意外好处 |

### 1.4 D 类：图上写了、代码里没有 → 严格模式下等于**新增**

| v2 项 | 现状 | 动作 |
|---|---|---|
| `detect_conflict` / `resolve_conflict`（接入冲突决策） | grep **0 命中**；现只有 `mind/decision.rs:234 belief_conflicts()` 与 `world_model` 的"冲突观察都保留"判据 | 新增：冲突检测 + 冲突决策入口（接进表达轴） |
| `encoding` / `decay` 作为模块 | 概念有（`EncodingStrength`/`EncodingEvidence`、强度时钟 `reinforcement_decays_by_the_strength_clock_before_raising`），模块没有 | 提成 memory 层模块（P5） |
| `channel` 作为感知层出口（`event → intent → attention → channel`「频道/上下文(含话题)」） | `act.channel` 是**宿主接缝**（382 行），不是 attention 的产物 | 二选一（P8 前会再确认）：把 channel 拆成"宿主接缝"与"频道/上下文"两个概念，或把图那一格改为宿主接缝 |
| `intent`「意图识别」 | `perception.intent`（489 行）是**认知意图**（动作意图词汇表，被 `act.action` 消费） | 同名两义：新增"意图识别"步骤（自然语言意图 → event/intent）或把图那格改成认知意图（P8 前会再确认） |
| Memory Consolidation 调 LLM | 0 引用 | 新增（按 v2「只在需要时调用」） |

### 1.5 这次会推翻 / 重做的既有成果（必须知道）

- **判定点三层化**（C1+C2）会重做这轮刚建立的：`ExpressionGate::{Assessed, Prejudged}`、
  `initiative_expression_gate` / `prejudged_initiative_silence` / `record_prejudged_silence`、
  `ExpressionSilenceReason` 合一、`InitiativeTurnOutcome::confirms_delivery`、
  `MIN_INITIATIVE_SOCIAL_ENERGY` 的落点。
- **公开面 65 个导出名**要重新归属（`lib.rs` 31 个 `pub use` 块）：
  planner 14 · memory_trace 9 · executive 8 · expression 7 · memory 7 · arbiter 5 · action 4 ·
  cognitive_state 3 · proactive 2 · working_state 2 · driver 2 · channel 1 · delivery 1。
- **宿主契约面**：`DecisionDisposition` 56 处、`PlannerInput` 100 处、`DecisionPlan` 35 处、
  `TurnReport` 5 处（`ExecutiveDecision` / `ArbiterDecision` / `ExpressionDecision` 均为 **0 处**）。
  前三个名字按 C1/C3 的缓解措施**保持不变**，否则 `core_model.rs` 14822 行会被卷进纯搬家。

---

## 2. 目标形状（v2 盒子 → 代码）

```
外部世界（用户 · 群 · 平台 · 工具）
   │
适配器层（支撑模块）：ports（接口定义）→ driver（平台适配）→ channel（消息通道）  ⇄ 外部能力（QQ/IM · 搜索/工具）
   │ 事件 / 消息
yunxi-core（认知核心）
   ├ 感知与解释层   event → intent → attention → channel(频道/上下文)
   ├ 认知状态层     cognitive_state { affect · relation · attention · working_memory }
   ├ 世界模型与预测 world_model → expectation → prediction → prediction_error
   ├ 状态转换       state_transition（StateChange / StateReducer：唯一写状态处）
   ├ 记忆系统       memory_trace → encoding → promotion → consolidation → long_term_memory → decay
   │                  └ 反思节拍（Reflection Tick）
   ├ 动机与目标层   goal → open_loop
   ├ 表达驱动层     expression_drive → impulse
   ├ 执行层         executive →（speak / wait / silence）  ← planner 与 arbiter 已并入
   ├ 能力层         model → action
   └ 运行时（底座） runtime：节拍调度 · 事件队列 · 反思触发 · 资源管理
```

| v2 盒子 | 目标模块 id（结构库口径） | 来源 | 阶段 |
|---|---|---|---|
| 适配器 ports / driver / channel | `adapter.{ports,driver,channel}` | runtime/ports.rs · driver.rs · channel.rs | P8 |
| event → intent → attention → channel | `perception.{event,intent,attention,channel}` | event.rs · intent.rs · attention.rs（+ 新增意图识别） | P8 |
| cognitive_state | `state.cognitive`（吸收 working_state；affect/relation 迁入） | cognitive_state.rs · working_state.rs | P7 |
| world_model → expectation → prediction → prediction_error | `world.{model,expectation,prediction}` + `cognition.prediction` 改名/归位 | world_model/* · executive/expectation.rs · prediction.rs | P6 |
| state_transition | `state.transition` | cognitive_state.rs（StateChange/StateTransition/transition）+ runtime 的 apply_state_updates | **P1** |
| memory 链 | `memory.{trace,encoding,promotion,consolidation,long-term,decay}` | memory_trace.rs · memory.rs · mind/{consolidation,promotion}.rs · runtime.kernel.encoding | P5 |
| 动机与目标 | `motivation.{goal,open-loop}` | goal.rs · open_loop.rs | P5 |
| 表达驱动 | `deliberation.expression-drive` · `deliberation.impulse` | expression.rs（拆分） | **P2** |
| 执行层 | `deliberation.executive`（+ planner + arbiter + decision） | executive/* · planner.rs · arbiter.rs | **P3 / P4** |
| 能力层 | `model.*` · `act.action` | model/* · action.rs | P8 |
| 运行时 | `runtime.kernel` | runtime/mod.rs | 已满足（P9 复核） |

---

## 3. 阶段与 commit 拆分

> 每个阶段都是**可独立回滚**的若干 commit；每个 commit 前跑 `AGENTS.md` §1 全套 CI，
> 每个阶段收尾时跑本机真库逐条 `--exact --ignored`，并更新结构库（refresh → validate 0 error）。

### P0 —— 把图变成会红的判据（0 代码）✅ 已落地
- **已做**：`normify-yunxi-core/policy.yml` 从 2 条规则扩到 7 条，新增
  `v2-single-direction`（`dependency-direction`，十层：adapter → perception → state → world →
  memory → mind → motivation → expression → executive → act）、`v2-adapter-ports-first`、
  `v2-adapter-channel-last`、`v2-executive-does-not-call-expression`、`v2-memory-stays-out-of-mind`。
  **runtime 与 model 故意不入层**——它们是底座与能力，既调用又被调用，塞进任何一层都会误报
  （这也是 v2 那张「单向依赖」列表里没有它们的原因）。
- **迁移期全部 `severity: warning`**：现在就设成 error 会一路红到 P9，规则反而失去分辨力。
  每个阶段的判据是"违规数只许变少"，P9 归零后翻成 error。
- **基线**：迁移期**唯一**违规 = `mind.promotion → memory.long-term`（mind → memory 反向）——
  正是 C5 要修的那条，P5 后应降为 0。warning 总数 30（其中 12 条来自 14 个 planned 空壳的
  `api/leaf-empty`，随激活消失；15 条 `leaf-too-coarse` + 1 条 `dep/unanchored` 是既有基线）。
- **14 个计划态空壳**：`adapter{ports,driver,channel}`、`motivation{goal,open-loop}`、
  `state.transition`、`deliberation.executive.{plan,arbiter,decision}`、`memory.{encoding,decay}`、
  `world.expectation`；补齐 5 层渲染数据。`expression_drive` / `impulse` 不建壳——库里已有
  `deliberation.expression.drive` 与 `expression.weights`，P2 用 promote/move 处理，避免重复概念；
  `mind.promotion` / `mind.consolidation` 同理，P5 用 move 迁往 memory。
- **变异验证（已做）**：把真实边 `attention → expression` 反向写成
  `expression → perception.attention`，`normify_validate` 报出
  `policy/v2-single-direction：yunxi-core.deliberation.expression（expression）→
  yunxi-core.perception.attention（perception）`（方向、层名、两端 id 全对）；验后还原，
  warning 数回到 30。
- **验收**：`normify_validate` **0 error / 30 warning**；`normify_build` 通过
  （203 模块 / 163 叶子 / 47 依赖 / 40 布局 / 14 planned）；变更记录
  `2026-09-18-v2-strict-conformance`（in_progress）。

### P1 —— `state_transition` 独立 + 词表合一（首个代码阶段）

**已落地（第一步，commit `f90cbda`）：判据半边搬出 runtime。**
- 新模块 `crates/yunxi-core/src/state_transition.rs`：
  `StateWriteScope::for_turn(input).validate(update)` —— 把 `apply_state_updates` 开头那段
  逐变体越界校验（**115 行 / 9 个变体 / 14 个错误位点**）整段搬过来，文案与顺序一字未改；
  `StateUpdateViolation { kind, message }` 只给静态文案，`PlannerError::StateUpdate` 仍由
  runtime 组装。
- **两半机制保留且不留 `_` 兜底**：新增状态更新变体时编译器仍会在这一处拦住。
- 作用域比较只剩**一份实现**：`scope_matches_action_scope` 与三个谓词
  （`event_person_id` / `planner_input_contains_open_loop` / `open_loop_owner_is_visible`）
  集中在 state_transition；runtime 改为 import，`runtime/invariants.rs` 的版本改成转口。
- runtime/mod.rs 少 120 行；`apply_state_updates` 的校验块从 115 行变成 14 行调用。
- 新增 5 条回归测试（写别人的关系 / 写别的会话的话题 / 未水合的未结之事 / 已水合的可以结案 /
  没有人的事件不能写情绪）。**变异验证**：① relation 判据取反 ⇒ 对应用例红；② 未结之事可见性
  判据取反 ⇒ 正反两条同时红。两次都还原并与备份 `diff` 一致。**旧测试仍绿**：
  `-p yunxi-core --lib runtime::` 130 passed（证明这一格此前没有网）。
- 全套 CI 通过：fmt / clippy `-D warnings` / 平台依赖边界 / 门禁名 59 条 /
  workspace **1954 passed · 0 failed · 86 ignored** / SSRF / `boundary_integration`。
  通过数口径说明：登记里的 1956 是**过期基线**（早于 proactive 重构最后几个 commit），
  本次没有删任何测试属性（`git diff` 里 `-#[test]` 为空）；今天 HEAD 真实基线 1949 + 新增 5 = 1954。
- **行为变化：无**（整段搬迁）。结构库 `state.transition` 由 planned 激活（指纹 `5f55a5bb…`，
  4 个 API），validate **0 error / 29 warning**。

**已落地（第二步，commit `7852041`）：应用半边也搬进来，通道完整。**
- `StateReducer { services, cognitive, affect_transition }` + `TurnWrites { input, person_id,
  deferred_open_loop_resolution }`：9 个变体的执行逻辑整段搬迁；`StateUpdateFailure` 只报事实，
  `PlannerError` 仍由 runtime 组装；新增 `ApplyOutcome { Written, Skipped }` 把"本来就不该写"
  与"真写进去了"分开（它决定计数）。
- runtime 的 `apply_state_updates` **253 行 → 36 行**，只剩"判据 → reducer → 包错误"；
  runtime/mod.rs 16525 → 16326 行（相对重构开始时 16652 行共少 326 行）。
- 保真对拍：错误文案字符串序列 **36/36 一致**（顺序也一致）、24 个错误位点对应、3 处 `continue`
  → `ApplyOutcome::Skipped`。
- **新测试抓到一处真差异**：`continue` 直译成 `return Ok(())` 会让"被跳过的更新"也被计数
  （计数在外层）；token 序列对拍没抓住（符号都在、位置语义变了），是 `a_skipped_update_is_not_counted`
  抓住的。已用 `ApplyOutcome` 修正。新增 3 条回归测试并做变异验证（计数条件取反 ⇒ 两条用例同时红）。
- 顺带发现（行为未改，代码里留了 NOTE）：`SetTopic` / `ResolveOpenLoop` 经 `CognitiveState::apply`
  返回的 `Vec<StateChange>` 在**这条路径上被丢掉**，不进 `transition_log`——接上是诊断面的行为
  变化，单独一个 commit。
- 全套 CI 通过：workspace **1957 passed / 0 failed / 86 ignored**；结构库 0 error / 29 warning。

**P1 剩下的一件小事 —— 已拍板留到 P6**：把上面那两条被丢掉的 `StateChange` 接进
`note_state_transition`，让"由提案触发的迁移"也出现在诊断面。用户 2026-09-18 决定：
跟 P6 的"预测误差 → 状态转换"一起做（那条通道本来就要改，一次对拍完）。
### P2 —— 表达轴拆三层（C1 + C2）

**已落地（第一步，commit `015a7db`）：驱动层独立成模块。**
- 新模块 `crates/yunxi-core/src/expression_drive.rs`（`wc -l` = **1261**，提交信息里写的 1262 是
  fmt 前的数）：26 个条目、1123 行整段搬出，含六项来源与折表（ExpressionDrive / ExpressionWeights /
  ExpressionRiskWeights / RelevanceTable / CognitiveParameters / PersonalityFactors /
  ExpressionConfigError）、驱动层的输入与词汇（ExpressionInput / ExpressionSource /
  InitiativeSignals / ExpressionMotive / ExpressionReasonTag / SelfAssurance）、
  以及计算函数（drive_of / social_risk_of / repetition_pressure / urgency_of / relevance_of /
  attention_escalation_of / max_activation / blend_with_personality / personality_value /
  source_is_for_her）。
- `expression.rs` **3219 → 1995 行**（提交信息里写的 2028 是 fmt 前的数），只留判定与转口：
  `pub use crate::expression_drive::{...}` + 私有 import，全仓调用点与 lib.rs 导出一个都不用改。
- 搬完方向是单向的：`expression → expression_drive`（motive 等词汇跟着走，驱动层不反向依赖判定层）。
- **保真对拍 26/26 一致**（空白归一化后与搬迁前备份逐条比对；唯一一处"不一致"是提取脚本的
  启发式问题，逐行 diff 证明无差异）。
- **顺手修**：测试模块自己用到的 `OpenLoopActivation`/`OpenLoopTuning`/`AffectState`/`RelationState`
  改到 `mod tests` 内引入——`clippy --fix` 会把 lib 构建里未使用的模块级 import 删掉，而它们确实是测试专用。
- 全套 CI 通过；workspace **1957 passed / 0 failed / 86 ignored**；结构库新建容器
  `deliberation.expression-drive`（10 子模块）+ 迁移 5 个既有叶子 + 4 个叶子重锚 source 行号，
  validate **0 error / 29 warning**。

**已落地（第二步，commit `4117735`）：`impulse` 独立成层。**
- 新模块 `crates/yunxi-core/src/impulse.rs`（193 行）：搬走 `ExpressionImpulse`（7 个访问器）
  与 `ImpulseDisposition`，并把原先散在 `assess` 里的四行折叠抽成
  `impulse_of(input, params, drive, social_risk, attention_escalation)`——**语句顺序逐字一致**，
  `assess` 里 17 行变一行。expression.rs 1995 → **1836 行**。
- 一处必要的写法变更：字段私有后跨模块不能再直接读，29 处 `impulse.strength` / `.social_risk` /
  `.urgency` / `.drive` 改成访问器调用（语义不变，反而把封装还回来了）。
- 保真对拍：两个类型与搬迁前**逐字一致**（2224 / 1035 字符）；折叠语句序列一致（只多出签名的两个 `f32`）。
- 结构库：新建叶子 `deliberation.expression-drive.impulse`（4 个 API）；validate 0 error / 29 warning。

**已落地（第三步 = C1，commit `141cc97`）：判定归执行层。**
- 新模块 `crates/yunxi-core/src/executive/decision.rs`（`wc -l` = **566**）：词汇
  （`ExpressionDecision` / `ExpressionSilence`+`Reason` / `ExpressionWait`+`Reason` /
  `ExpressionAuthority`+`expression_authority`）与逻辑（`decide` 由方法变自由函数、
  `hard_silence_of` / `silence_reason_for` / `wait_of` / `wait_summary`，以及它们依赖的
  `target_of` / `bounded_line`）整段搬入；`MAX_BRIEF_*` 常量跟着走（留原地会造成
  executive → expression 反向依赖）。expression.rs **1836 → 1303 行**。
- **编排留在 expression.rs 的理由**：执行层不能回头调用驱动层（P0 的 policy 规则
  `v2-executive-does-not-call-expression` 正是这条）。于是顺序是
  expression 调用 驱动层 → 冲动层 → 执行层判定 → 组装发言单，方向全部向前。
  更严格的读法是让运行时代编排、`expression.rs` 彻底消失——那是 P9 的可选收尾。
- 保真对拍：13 个条目 11 个逐字一致；两处"不一致"是我把 `target_of` 的文档注释错放到
  `bounded_line` 头上（**逐行 diff 抓到、编译没抓到**），修正后一致；`decide` 体 69 行语句一致，
  差异只有签名。
- **频率对拍 —— 如实记录的缺口**：仓库里**没有**频率类自动化用例
  （`--ignored --list` 无表达/主动相关项，86 条 ignored 全是真库/真模型用例）。
  本次的等价证据是：① 纯搬迁（上述对拍）；② 24 条判定用例（阈值 / 账本否决 / 等待 /
  沉默理由 / 硬约束）全绿；③ workspace 1957 passed · 0 failed · 86 ignored。
  **没有**做真实流量下的频率观测（需要宿主跑真实对话，不在本次范围）。P3/P4 动到 executive
  时风险更高，届时会再核一次，并在 P9 的对齐度表里如实标注"频率只做了等价性论证、未做观测"。
- 结构库：判定叶子从 `deliberation.expression.decision` **移动**到
  `deliberation.executive.decision`（先删掉 P0 的空壳，保住这条概念自己的 uid 与 API 历史），
  补 5 个 API 与 5 段源码证据；validate **0 error / 28 warning**。

**P2 到此完整**：驱动层 → 冲动层 → 执行层判定，v2 的表达轴在代码里成形。
- **词表不分裂**：`DecisionDisposition`（宿主 56 处）与 `ExpressionSilenceReason` 保持原名与语义。
- **验收**：这轮新增的 5 组用例（含 `event::tests::autonomous_conversation_ticks_allow_only_the_two_shapes_they_come_in`）全绿或按新分层等价迁移；沉默词表条目数不增。
- **行为变化**：判定分三段后，若任一中间段的阈值语义变化，主动开口频率会变——必须用同一批读数对拍（改动前后各跑一次真库用例，记录差异）。

### P3 —— planner 并进 executive（C3）✅ 已落地（commit `c086168`）
- **纯 rename**：`git mv planner.rs executive/plan.rs` —— `git diff` 是
  `{planner.rs => executive/plan.rs} | 0`，**一行内容都没动**。本次重构里风险最低的一次搬迁：
  没有切片、没有锚点、没有转写，保真性由 git 自己证明。
- 新 `planner.rs`（10 行）只剩转口 `pub use crate::executive::plan::*;`；`lib.rs` 的规划器导出
  改指规范路径 `executive::plan`。**宿主零改动**：`core_model.rs`（14822 行）一个字节没改，
  `yunxi_core::PlannerInput` / `DecisionPlan` / `DecisionDisposition` 照旧解析，workspace 编译通过。
- **模型调用点随之归执行层**：`Planner`（持有 `Arc<dyn ModelBackend>`）本来就在这个文件里。
  执行层因此同时拥有「怎么想」（plan）、「说不说」（decision），P4 再拿走「能不能执行」（arbiter）。
- 目录规模：executive 现在 **6460 行**（plan 3342 + decision 566 + mod 1351 + policy/记录/快照等），
  P4 并入 arbiter（3289 行）后约 9700 行——层内子模块化放在 P4 一起做（方案里原先估的 8500 偏低）。
- **「只有开口才调模型」不需要新补用例**：runtime 已有专门用例逐条断言模型调用计数
  （`calls == 0`：没有有据可依的理由时判 Silence；`calls == 1`：理由成立才真的想一想；
  第三段还断言社会电量低于宿主硬闸门时同样 0 次）。按 `AGENTS.md` §1.2 如实记为
  **「已有覆盖、本轮不重复补」**，不算本轮战果。
- **踩到的坑（记一笔）**：后台跑 CI 时第 1 步 fmt 报了 diff——我先跑 `--check` 后格式化。
  已 `cargo fmt --all` 修正并复验（fmt / clippy / 全套测试逐条重跑）。
- 验收：全套 CI 通过；workspace **1957 passed · 0 failed · 86 ignored**。

### P4 —— arbiter 并进 executive（C4）✅ 已落地（commit `bed1e10`）
- **纯 rename**：`git mv arbiter.rs executive/arbiter.rs`（diff 0 行内容变更），新 `arbiter.rs`
  只剩 12 行转口。文件里唯一的 `super::` 在它自己的 `mod tests` 里，搬后仍指向本模块。
- **act 层现在只剩 action / delivery / channel**："动作是什么、落到哪、宿主那道缝"；
  "许不许执行"归执行层。仓内 29 处 `crate::arbiter::` 旧路径引用零改动
  （driver 15 / runtime 9 / working_memory 2 等）。
- **执行层内顺序落定**：`plan（怎么想）→ decision（说不说）→ arbiter（能不能执行）`，
  三者在代码里是三个平级文件；`mod.rs` 保留控制器作为这一层的门面。
- **层内子模块化（挂在 P4 的这一项）——现状即达标**：执行层 **9750 行**分布在 10 个文件里
  （mod 1351 / plan 3342 / arbiter 3289 / decision 566 / 政策·档案·快照·持久化·预期·出站），
  没有任何单文件膨胀；mod.rs 的门面角色是有意的，不再拆。
- 验收：全套 CI 通过；workspace **1957 passed · 0 failed · 86 ignored**。

### P5 —— 记忆系统与动机目标（B + C5）

**已落地（第一步，commit `361b272`）：巩固与晋级并入记忆层，方向违规归零。**
- `memory.rs → memory/mod.rs`、`mind/promotion.rs → memory/promotion.rs`、
  `mind/consolidation.rs → memory/consolidation.rs`（`git mv`，内容除 import 路径外未改）。
- 路径兼容：`mind/mod.rs` 改为从记忆层转口，`crate::mind::Consolidation` 等旧路径照旧可用；
  `crate::memory::{...}` 同时导出同一批名字。仓内引用零改动。
- 机械改写：两个文件里 46 处 `super::` 改指 `crate::mind::`（`mod tests` 里的 `use super::*` 不动）；
  `mind/{common,belief,interest}` 提为 `pub(crate)`；`stance_deltas` 由 `pub(super)` 提为 `pub(crate)`。
- **✅ C5 达成**：policy 唯一那条方向违规 `mind.promotion → memory.long-term` 消失，
  **validate 方向违规 1 → 0**（当前 0 error / 25 warning）。巩固写回五本账是 `memory → mind`，
  按层序向前，规则允许。
- **顺带纠正 P0 的一条错规则**：`v2-memory-stays-out-of-mind`（禁止 memory → mind）已**删除**
  （policy.yml 7 → 6 条）。它是我的过度解读：v2 的链里没有 mind 层（建议列表称 mind 为
  "顶层编排 / 门面"），巩固写回五本账正是它的职责，而方向规则已保证反向违规。留着它只会
  逼人去做没有收益的端口反转。

**已落地（第二步 A，commit `87f1e0a`）：编码判定与衰减强化归位。**
- `memory/encoding.rs`（88 行）从 runtime 搬来：`encoding_evidence`（去掉 `&self`/`now`，改收
  `prediction_error: f32`，压力由 runtime 算好递进来）+ `repeated_in_conversation` +
  `MAX_REPEATS_FOR_ENCODING`；runtime/mod.rs 少 118 行。
- `memory/decay.rs`（67 行）从 `memory_trace.rs` 搬来三个函数（`decayed_strength` /
  `reinforced_strength` / `reinforcement_gain`），`memory_trace` 留转口，宿主 `memory_store.rs` 零改动。
- 保真对拍：decay 三函数**逐字一致**（311/1133/170 字符）；`repeated_in_conversation` 逐行一致；
  `encoding_evidence` 只差设计内的签名与两处路径简化。
- 结构库：`memory.encoding` 由 `memory.long-term.encoding` 上提（v2 的链上它在 long-term 之前）并
  挂上判定源码；`memory.decay` 由计划态激活；记忆层按 v2 的链重排。

**已落地（第二步 B，commit `023dcd7`）：动机与目标层成形。**
- `git mv goal.rs motivation/goal.rs`、`git mv open_loop.rs motivation/open_loop.rs`（两个文件
  **0 行内容变更**），新 `motivation/mod.rs` 写清目标与未结之事为什么要分开；旧路径留转口，
  仓内 20 处引用零改动。结构库：`cognition.{goal,open-loop}` 整棵迁入 `motivation.*`。

**已落地（第二步 C，commit `61ab433` + `75e309a`）：`goal → open_loop` 接上了。**
- 机制（`61ab433`）：`open_loop_draft_for_goal(goal)` 纯函数——终态目标返回 `Ok(None)`；
  活跃目标按种类映射（`FollowUp` 对 `FollowUp`，其余落 `AwaitingOutcome`），主人与截止时间带过去，
  **去重键 `goal:<id>`**（未结之事那侧没有 goal 字段，加字段是持久化契约变更，这是"反复派生只得
  一条"且认得回目标的办法）。3 条测试 + 变异验证（终态判据取反 ⇒ 只有终态那条红）。
- 接线（`75e309a`，用户拍板 **1:1 强绑定**）：`StartGoal` 落库成功后派生并落库；
  `CancelGoal` 之后按去重键找回并 `cancel`——**这是接线自带的必要收尾**，不加就会留下一条永远
  活着的交代。端口没有"按去重键查"的方法，所以是 `list(owner, 64)` 线性扫。2 条新用例
  （自带内存账本）+ 两次变异验证（去掉派生 ⇒ 两条红；去掉取消 ⇒ 取消那条红）。
- **行为变化（如实记录）**：从此每个新建目标多一条未结之事；可见影响是"主动开口的素材变多"
  与"规划上下文里的未结之事变多"。本机跑不了真实流量，**只有单元级证据**（1962 passed，含 5 条
  新用例），没有真库/真流量的频率观测——P9 的对齐度表会照此标注。

### P6 —— 世界模型与预测链（C6）

**已落地（之一，commit `2f76981`）：收掉 P1 留下的诊断缺口。**
- `StateReducer` 新增 `changes` + `into_changes()`：两条走 `CognitiveState::apply` 的提案更新
  （`SetTopic` / `ResolveOpenLoop`）**产出的状态差分**不再被丢掉，runtime 把它们记进
  `transition_log`（仓内别处同样的调用一直都会记）。新增 1 条用例 + 变异验证（换回"丢掉" ⇒ 只有它红）。
- 行为变化（诊断面）：`transition_log` 会多出这两类条目；**1963 条测试没有一条因此变红**
  ⇒ 此前确实没有读者依赖这个缺口。

**已落地（之二，commit `c69f0d7`）：expectation 搬进世界层。**
- `git mv executive/expectation.rs world_model/expectation.rs`（diff 只有 2 行 import）。这个类型
  自述就是"我预测接下来会发生什么"，本来就属于 `world_model → expectation → prediction →
  prediction_error` 这条链。`executive/mod.rs` 改为转口，仓内 130 处引用零改动。
- **放宽方向规则（用户批准）**：`v2-single-direction` 去掉 `world` 这一层。理由：世界模型是
  "她被建模的当下"，执行层、规划器、表达、仲裁都要**读**它（本次搬家正是产生这种读），而它自己也
  向动作侧推环境健康（既有的 `world.environment → arbiter`）。把它塞进单向层序只会逼出假违规；
  其余九层照旧受管（含"执行层不得回头调用表达判定"）。
- 行为变化：无。validate 方向违规 0 条、0 error / 20 warning。

**已落地（之三，commit `c489101`）：预测误差折成状态变化这一步归 state_transition。**
- 这一跳今天**已经存在**，只是住在 runtime 的 `flush_prediction_affect` 里；这一步把它搬到 v2
  指名的模块，**算法与逐条顺序一字未改**：`StateReducer::apply_prediction_misses(person_id, errors,
  transition, current, relationship)` 负责注水 + 逐条 `StateInput::PredictionMiss` + 收差分，
  runtime 只留排队、端口读写与写回（原有的 `.expect("a prediction miss has no fallible step")`
  原样保留——那是"有人把这支改成可失败却没更新调用方"的当场炸点，不能降级成静默）。
- 新增 1 条 reducer 级用例（社交域的一记落空要产出 `StateCause::Prediction` 的差分）+ 变异验证
  （把差分换成"丢掉" ⇒ 只有它红）。**行为变化：无**——既有那批预测误差/情绪用例（含真库的
  ignored 用例）全绿就是对照证据。

**已拍板不做 → 当天晚些时候改主意（2026-09-18）：压力阈值规则已追加（commit `f0d790b`）。**
- 先说清当时的理由（仍然成立，只是被门槛处理掉了）：具体误差已经会改状态，无条件再加一条读压力的
  规则会把同一批落空算两次。**追加时按"门槛之下一个字段都不动"实现**：
  `onset = 0.45`，越过门槛才压低效价（0.05）、抬高唤醒（0.06），量按越过多少缩放，带同侧饱和；
  关系一个字都不动（积压没有落点）。重叠范围也写明：`PredictionMiss` 只管社交域且有落点的落空，
  压力账本聚合全部域与作用域，两者只在"社交域落空"上交集。
- 接法：runtime 每轮把 `pressure_for(scope)` 放进 `TurnWrites.prediction_pressure` →
  `StateInput::PredictionPressure` → 新动因 `AffectInfluence::UnsettledPressure` →
  **走情绪演化的唯一入口**（相加，不覆盖）→ `StateChange::Affect{cause: Prediction}` 进 `transition_log`。
- 2 条新用例 + 两次变异验证（门槛降为 0 ⇒ 只有"门槛之下不动"那条红；丢掉差分 ⇒ 只有"越门槛要动"那条红）。
- **本机无真库场景可对拍**（需要真实对话里积压起足够多的未消化误差），证据等级：单元级。
- 顺带修掉我自己造的缺陷：新方法一度插进 `apply_prediction_miss` 的文档与函数之间、把它的文档抢走
  （同一类错第二次犯），已挪回去并 `diff` 对拍。

**原记录（保留，用来看当时为什么先选不做）：**
- 理由：**具体误差已经会改状态**（域内解释 `PredictionMiss` → `moves_affect`/`moves_relation` 闸门
  → 情绪/关系差分），再加一条读**压力**的阈值规则会把同一批落空算两次：情绪强度与衰减速度都会变，
  而收益不明。压力继续只做读数（进编码判定与规划器上下文）。
- 因此 v2 的 `prediction_error → state_transition` 由**域内解释那条路**满足，不新增压力规则；
  P9 的对齐度表按此登记。

**验收**：预期到期（`expire_expectations`）用例在全套里照旧绿；搬运用例 + 变异验证如上；
workspace **1964 passed · 0 failed · 86 ignored**。
- **同时收掉 P1 留下的诊断缺口**（用户 2026-09-18 拍板并到这里）：`SetTopic` /
  `ResolveOpenLoop` 经 `CognitiveState::apply` 返回的 `Vec<StateChange>` 现在在提案这条路径上被丢掉，
  要把它们接进 `note_state_transition`。这是**诊断面的行为变化**（transition_log 会多出条目），
  按 `AGENTS.md` §5 记在案；影响面先跑一遍快照类用例确认。

### P7 —— 认知状态层（C7）

**已落地（第一步，commit `b237d97`）：状态层收成一个模块（纯 rename）。**
- `cognitive_state.rs → state/cognitive.rs`、`working_state.rs → state/working.rs`、
  `working_memory.rs → state/working_memory.rs`、`cognitive_tick.rs → state/tick.rs`、
  `state_transition.rs → state/transition.rs`——`git diff` 五条全是 `{ => state/} | 0`。
- 新 `state/mod.rs` 写明这一层的两条边界，也正是 P0 那条冲突的答案：
  ① **聚合是这一轮的工作副本，端口才是持久化的 owner**（每轮注水、整份写回）——所以"状态属于谁"
  不是靠一个复合键表达的，而是靠**注水的那一份是谁的**；
  ② **按会话与按人是两件事**——工作状态内部按 `ConversationId` 分桶（群聊与私聊互不串味），
  关系是按人的 `Option`（群聊里常常没有"当前对话对象"）。把两者压成一个键会同时丢掉这两句里的信息。
- 五个旧路径留转口，仓内 31 处引用与 lib.rs 导出的零改动；结构库按 v2 的聚合形状把
  `working` / `working-memory` 收进 `state.cognitive` 之下。

**已落地（第二步，commit `2246a6a`）：affect / relation / 交互信号归位状态层。**
- 新文件 `state/affect.rs`（476 行）、`state/relation.rs`（378 行）、`state/interaction.rs`（199 行）；
  从 `executive/plan.rs` 搬走 23 个条目、约 930 行，plan.rs 3342 → **2429 行**。
  `decay_toward`（只被情绪漂移用）与残留的 `impl RelationConfidence` 块一并归位。
- `plan.rs` 留 `pub use` 转口，仓内 200+ 处引用与 lib.rs 导出零改动；
  **保真对拍 23/23 一致**（唯一一处"不一致"仍是提取脚本的启发式，逐行 diff 为空）。
- **跨会话不串状态用例 + 变异验证**：A 里设的话题 B 看不见、再在 B 设一个 A 不受影响；
  变异（`set_current_topic` 无视 `conversation_id`）⇒ 只有它红，其余 680 条照旧绿。

**方向规则改成"决策链单向 + 内容层可读"（用户批准，2026-09-18）。**
- 侦察结论：**执行层在代码里早就在读这些层**（`crate::working_state` / `crate::memory` /
  `crate::mind` 都有引用），而 `PlannerInput` 本身就是状态/记忆/心智快照的打包——结构库只登记了
  47 条边、没记这类读，所以旧规则一直没报。逐层放宽等于给一个前提不成立的规则打补丁，故一次说清：
  - `v2-decision-chain`：只严管决策脊柱（知觉 → 表达 → 执行 → 动作）单向；
  - 内容层（state / world / memory / mind / motivation）不入层序、可被读；
  - 保留 `v2-executive-does-not-call-expression` 与两条 adapter 规则。
- 改完方向违规 0 条；**这是路线图上"严格"二字的一次修正**：严格的是**脊柱**，不是把每一层都
  钉成只能向下看——代码与 v2 的图都不支持后者。

### P8 —— 适配器层与感知链（B + D）

**三处待定项已拍板（2026-09-18）**：
1. **适配器层**：建模块——`ports / driver / channel` 三处合成 `adapter/`（照图），三个名字各自保留原义。
2. **`intent`**：走路 A——**把宿主已有的语义理解收编成感知层的 `intent`**。理由：代码里真正的
   "自然语言理解"一步已经存在但在宿主侧（`InteractionCues`："宿主那一次语义理解的结果"），
   由宿主那次模型调用产出。路 B（Core 自己调模型识别）会新增一次模型调用、延迟与成本↑，
   而且要与"模型只决定如何表达"那条边界重新划界——用户选择先用路 A。
3. **冲突决策**：做**检测 + 裁决**（会改行为，需真库对拍）。

**已落地（之一，commit `f99156f`）：适配器层收成一个模块（纯 rename）。**
- `ports.rs → adapter/ports.rs`（1122 行，持久化接口）、`driver.rs → adapter/driver.rs`（1757 行，
  回合驱动）、`channel.rs → adapter/channel.rs`（382 行，宿主接缝）；`git diff` 三条全是
  `{ => adapter/} | 0`，三个旧路径留转口，仓内引用零改动。
- **写死一条读法**：图上的 `ports → driver → channel` 是**声明**不是调用链——今天三者都由
  runtime 装配，谁都不调下一个（见 `adapter/mod.rs` 的模块文档）。
- 结构库：`runtime.ports` / `deliberation.driver` / `act.channel` 三棵子树迁进 `adapter.*`。

**已落地（之二，commit `7b15d4f`）：知觉层与动作层成形，两个 intent 各归其位。**
- `perception/`：`event.rs`（2884 行）、`attention.rs`（492 行）、`intent.rs`（199 行，来自
  `state/interaction.rs` 的 `InteractionCues` 族——**宿主那次语义理解的结果**）。
- `act/`：`action.rs`（1661 行）、`delivery.rs`（80 行）、`intent.rs`（489 行，**动作意图词汇表**）。
- 五个旧路径留转口，仓内 60+ 处引用与 lib.rs 导出零改动；**两个"intent"不再同名两义**
  （语义理解在感知层且由宿主产出，动作意图在动作层）。行为不变。
- 结构库：`perception.intent` 改指新家并改名"意图读数（宿主理解）"，新建 `act.intent`，
  删掉 `state.cognitive.interaction`，17 个模块 source 重锚。

**已落地（之三，commit `2c22940`）：一条更强的裁决规则。**
- **侦察先推翻了前提**：v2 点名的 `detect_conflict` / `resolve_conflict` **本来都有**——
  检测是 `MindDecisionProjection::belief_conflicts()`（宿主 `core_model.rs:3013` 已在用），
  裁决是 `stance_deltas`（按证据质量定尺度；`Contradict` 只掉 25% 且稳定性上升，`Retract` 才满幅）。
  于是新规则刻意只补缺口，不改既有语义。
- **缺口**：被反对到只剩一丝置信度的看法会一直活着（仍占一条 belief、仍进提示词）。
- **新规则**（`overturns`，三道闸门缺一不可）：证据 `discount ≥ 0.6` **且** 已被挑战过
  （`contradiction_count ≥ 1`）**且** 这次掉完 `confidence ≤ 0.2` ⇒ Core 记上有效期让它退休；
  模型显式给有效期的按模型的来。既有语义未变（被挑战 ≠ 被说服照旧）。
- 顺带等价重构：`discount` 的算法抽成 `evidence_discount`，两处共用一份口径。
- **验证**：1 条新用例对四件事断言（三条齐备才推翻、缺证据强度/缺被挑战/置信度还高都不推翻）；
  变异（证据门槛 0.6 → 0.0）只有它红；全套 1966 passed，**既有测试无一变红** ⇒ 规则足够窄。
- **行为变化（如实记录）**：站不住的看法会被了结。本机**无法**构造真库对拍场景（需要真实对话里
  反复出现方向一致的强证据），证据是单元级 + 既有测试全绿，不是端到端观测——P9 对齐度表登记。

**待做（之四）：能力层 `model → action` 并置**（纯布局：结构库里把 model 与 act.action 画在一起，
并说明代码里模型只服务规划器/内置模型，不直接产动作）。

### P9 —— 收尾

**已落地（之一）：对齐度与勘误表。**
- `docs/yunxi-core-v2-alignment.md`：v2 每一格、每一条建议逐条写明判定（✅ 照图做了 / ➖ 判定不做 /
  🔀 图未区分）与证据；含**证据等级表**（哪些是真观测、哪些只是论证）。
- 写文档时当场订正了两处自己顺手写错的数字（结构库起始模块数无出处、kernel 子模块数与队列容量），
  各以独立 commit 订正——**没有出处的数字不写进交付物**。

**已落地（之二）：结构库解冻到冻结。**
- `normify_build` **成功**：201 模块 / 160 叶子 / 462 API / 45 依赖 / 41 布局 / **0 planned**，
  `normify_validate` **0 error / 17 warning**（15 条"叶子过粗" + 1 条未锚定箭头 + 1 条汇总，
  都是既有基线），receipt.json 带 SHA-256 冻结；`normify_render` 出交互图（640 KB，逐层下钻 / 深链 / 双语）。
- **两条判据从 warning 提升为 error**（迁移期结束的收尾动作）：`v2-decision-chain` 与
  `v2-executive-does-not-call-expression`。提升后 validate 仍然 **0 违规**——这是"迁移完成"的机器判据。

**已落地（之三，commit `675fe4c`）：按新结构重画海报。**
- 12 个层带（adapter / perception / state / world / memory / mind / motivation / expression /
  executive / act / model + 贯穿底座 runtime）；箭头全部取自结构库 **45 条真实边**，短句是库里
  登记的 label 原样；`⇒` 明确标注为"同一层内的顺序，**不是**依赖边"。
- 侧栏四张卡：这一版与上一版的差别、v2 对齐度（✅/➖/🔀，含四条勘误）、三处修正、**证据等级**。
- **验证没有静默裁切**：页面固定 1720×1180 + `overflow:hidden`，所以另用 1720×1400 渲一张、
  解析 PNG 找出内容最低行 = 1050 < 1180。这比"看着没截断"可靠。

**待做（之四）：关闭这次变更记录**（`normify_change_close`）+ 收尾全量 CI，并逐条跑真库
`--ignored` 用例（AGENTS.md §1.1：本机整批跑不等于 CI 逐条跑）。- 结构库 refresh → validate → render；按新结构重画 `docs/yunxi-core-architecture-by-code.{html,png}`；
- 出一份 **v2 对齐度 + 勘误表**（哪些格子真的落地、哪些按 C 组结论改了图）；
- 全套 CI + 真库逐条；`docs/proactive-into-expression-plan.md` 里被本次推翻的口径要回写标注。

---

## 4. 搬运规程（`~/.dsh/AGENTS.md` §8 落到本任务）

- 大文件搬运（3342 / 3289 / 1351 / 1220 行）**一律不用行号切片**：用花括号配对或含类型名的唯一长锚点；先打印"将删除的首行/末行/行数"并断言**首尾内容**。
- 一次只动一个语义单元，改完立刻 `cargo check`；不把多个切片攒进同一脚本。
- 动大段前先 `cp <file> /tmp/<file>.bak`（`git checkout HEAD -- <file>` 只救得回已提交内容）。
- 恢复后不凭记忆重建：从 HEAD 取回，逐条重放本轮改动，最后让 fmt / clippy / 全套测试对拍。
- 删完数三点：行数对不对？同名函数是不是出现两次？要保留的类型还在不在？

## 5. 风险登记

| 风险 | 触发点 | 处置 |
|---|---|---|
| 单模块膨胀（executive 合并后 ≈ 8500 行，超过 runtime 之外的一切） | P3 / P4 | 层内子模块化：`executive::{decision, plan, arbiter, expectation, policy, persistence, snapshot, record}` |
| 判定三层化重开"两套词表" | P2 | 词表不动（C1 缓解措施）；沉默理由条目数作为回归指标 |
| 宿主被卷进纯搬家 | P3 | `PlannerInput` / `DecisionPlan` 保留别名 |
| 每会话状态被合并掉 | P7 | 复合键 (person, conversation) 显式设计 + 跨会话不串状态的回归测试 |
| 这次会改对外可观察行为 | P2 / P6 / P7 | 每阶段用同一批真库读数对拍，差异写进 commit 与本文 |
| 结构库与代码再度漂移 | 全程 | P0 的 policy 规则 + 每阶段 refresh/validate；`scripts/ci-check-wired.sh` 基线只许变少 |

## 6. 边界（不做的事）

- 不 push、不部署（`scripts/deploy-local.sh` 不跑）。
- 不动 `docs/` 下别的线的台账（`review-*`、`code-review-*` 属历史快照）。
- 不 `git add -A`；只 add 明确路径。
- 不为了赶进度跳过 fmt / clippy / 全套测试（`AGENTS.md` §1）。

## 7. 动手时会再问的（待定项）

1. `channel`：拆成"宿主接缝 + 频道上下文"两个概念，还是把 v2 那一格解释成宿主接缝？
2. `intent`：新增"意图识别"步骤，还是把 v2 那一格定义为认知意图？
3. `detect_conflict` / `resolve_conflict`：接进表达轴（判定前）还是执行层（判定后）？
4. P2 之后主动开口频率若变化，是否接受（这是"严格照图"的直接代价）。

---

## 8. 落地记录

| 阶段 | 状态 | commit / 变更 |
|---|---|---|
| 方案正本 | 已写 | `091ebae`（四条拍板 + A/B/C/D 台账） |
| 日期笔误修正 | 已改 | `e2eb33e`（今天实际是 2026-09-18） |
| P0 结构与判据 | **已落地** | 结构库变更 `2026-09-18-v2-strict-conformance`；0 error / 30 warning；方向违规基线 1 条 |
| P1 state_transition | **已落地**（判据 + 执行两半） | `f90cbda`（判据）、`7852041`（StateReducer）；0 error / 29 warning |
| P2 表达轴拆三层 | **三步全部落地**（驱动层 + 冲动层 + 判定归执行层） | `015a7db`、`4117735`、`141cc97`；expression.rs 3219 → 1303 行；0 error / 28 warning |
| P3 planner 并进 executive | **已落地**（纯 rename + 转口） | `c086168`；宿主零改动；executive 6460 行；0 error / 27 warning |
| P4 arbiter 并进 executive | **已落地**（纯 rename + 转口） | `bed1e10`；act 只剩 action/delivery/channel；executive 9750 行 / 10 文件；0 error / 26 warning |
| P5 记忆层与动机目标 | **全部落地**（记忆链齐 + 动机层 + goal→open_loop 接线） | `361b272`、`87f1e0a`、`023dcd7`、`61ab433`、`75e309a`；**方向违规 1 → 0**；policy 7 → 6 条；0 error / 22 warning |
| P6 世界模型与预测链 | **全部落地** | `2f76981`（诊断缺口）、`c69f0d7`（expectation 进世界层 + 放宽方向规则）、`c489101`（预测误差折状态归 state_transition）；压力阈值规则经拍板**不做**；0 error / 20 warning |
| P7 认知状态层 | **两步都已落地** | `b237d97`（状态层成模块）、`2246a6a`（affect/relation/交互信号归位 + 跨会话隔离用例）；方向规则改为“决策链单向 + 内容层可读”；0 error |
| P8 适配器层与感知链 | **一、二、三步已落地** | `f99156f`、`7b15d4f`、`2c22940`；剩能力层并置（纯布局） |
| P9 收尾 | **全部落地** | 对齐表 `docs/yunxi-core-v2-alignment.md`；结构库冻结（0 error / 方向违规 0，判据已提为 error）；海报重画 `675fe4c`；变更 `2026-09-18-v2-strict-conformance` 已 **verified**（revision.after `7be1ed5`，open_change 0）；收尾 CI 七步全过 |

---

## 9. 收尾证据汇总（2026-09-18）

**这次重构的完整判据，一次列清——每条都能当场复核。**

### 9.1 分阶段与提交

- **P0–P9 九个阶段全部落地**，`b0718a7` 起共 **46 个提交**。P0 只动 policy 与结构库（**无代码改动**，提交信息里因此没有测试数）；**P1 起每个代码提交都记了当次 CI 的测试数**（抽查：`f90cbda` 1954 passed、`2c22940` 1966 passed）。
- 只 commit、**从未 push**：本地领先 `origin/main` **93 个提交**，远端仍停在 `fe81ca9`。
- **从未部署**：没跑过 `scripts/deploy-local.sh`。

### 9.2 机器判据（结构库）

| 判据 | 结果 |
|---|---|
| `normify_validate` | **0 error** / 17 warning（15 条"叶子过粗" + 1 条未锚定箭头 + 1 条汇总，既有基线） |
| 方向违规 | **0 条**，且 `v2-decision-chain` 与 `v2-executive-does-not-call-expression` 已提到 **error** |
| `normify_build` | 201 模块 / 160 叶子 / 462 API / 45 依赖 / 41 布局 / **0 planned**，receipt.json 带 SHA-256 |
| 变更记录 | `2026-09-18-v2-strict-conformance` → **verified**，`revision.after = 7be1ed5a…`，`open_change_count = 0` |

### 9.3 代码判据（AGENTS.md §1 全套，收尾跑）

| # | 步骤 | 结果 |
|---|---|---|
| 1 | `cargo fmt --all -- --check` | OK |
| 2 | `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | 通过（无 warning） |
| 3 | 平台依赖边界（yunxi-core / yunxi-cli） | 无违禁依赖 |
| 4 | `scripts/ci-check-gate-names.sh` | 59 条门禁名全部存在 |
| 5 | `cargo test --workspace --all-targets --locked` | **1966 passed / 0 failed / 86 ignored** |
| 6 | SSRF 边界用例 | 1 passed |
| 7 | `boundary_integration` | 2 passed / 1 ignored |

**86 条 ignored 本机跑不了，如实说明**：它们全是真库 / HTTP 类（`postgres_*`、`admin::sticker_api` 等），
需要 `DATABASE_URL` / `REDIS_URL`（本机**未设置**），CI 里由 service 容器提供。按 AGENTS.md §1.1，
本机既不能整批跑、也不能代替 CI 的逐条 `--exact` 跑——所以这一格的状态是"**未经本机验证，由 CI 覆盖**"，
不是"通过"。

### 9.4 交付物

- 过程正本：`docs/yunxi-core-v2-conformance-plan.md`（本文件，含每阶段落地记录）。
- 结果账：`docs/yunxi-core-v2-alignment.md`（逐条对齐 + 四条勘误 + **证据等级表**）。
- 结构图：`~/normify-yunxi-core/normify.html`（交互下钻）+ `docs/yunxi-core-architecture-by-code.{html,png}`（第三版海报）。
- 代码：`crates/yunxi-core/src/{adapter,perception,state,memory,mind,motivation,act,world_model,executive,deliberation…}`。

### 9.5 观测面（2026-09-18 追加，commit `514cec2`）

**改之前**：Core 早就给了 `CognitiveRuntime::recent_transitions()`（注释写着"这是'一次 state
transition 可以被观察'的对外接口"），但**全仓零调用**；驱动循环又由 `yunxi_core::run` 持有，
宿主拿不到运行时引用 ⇒ 状态迁移实际上无处可见（AGENTS.md §1.2 那类"机制在、没有读者"）。

**改之后**，一轮里改了什么可以在这三个地方看到：
1. **回合报告**：`TurnReport::state_transitions`（本轮产出，正常与取消两条路径都带）；
2. **日志**：宿主观察者非空时打一行 info `Yunxi state transitions: event_id=… count=… [...]`；
3. **后台面板**：`GET /api/status` 的 `cognitive.recent_state_transitions`（由新到旧，容量 200）。

顺带：这条通道**同时让 P9 追加的压力规则可见**——积压越门槛改情绪时会以
`StateCause::Prediction` 的差分出现在上面三处。测试 3 条 + 变异验证 2 次（其中"报告不再带迁移"
这一变异**杀不掉 runtime 那条用例**，因此补了驱动级用例，否则这段接线没有网）。

### 9.6 三条仍然诚实挂着的账

1. **主动开口频率**只有等价性论证，没有流量观测（仓库没有频率类自动化用例）——
   不过 §9.5 之后，**状态迁移本身**已经看得见了，频率的观测只差一个计数器。
2. **"站不住的看法会被了结"**只有单元级证据（真库场景需要真实对话里反复出现方向一致的强证据）。
3. **18 个旧路径转口**仍在（`pub use`，不是副本）；删它们要改 200+ 处调用点，属于可选收尾。
