# yunxi-core 对齐 v2 架构图：对齐度与勘误表

> **状态：** 台账 · 2026-09-19 · v2 对齐这条线的最新结果账

> 本文是"严格对齐 v2"这条线的**结果账**：v2 图上的每一格、右栏每一条建议，逐条写明
> 判定与证据。判定分三类：
>
> - **✅ 照图做了**：代码/结构库里有对应物，附 commit。
> - **➖ 判定不做**：照做会让事情更糟或与已批准的口径冲突，附理由（这是**勘误**）。
> - **🔀 图未区分**：图上画成一格的东西在代码里是两件不同的事，已按代码归位并在此登记。
>
> 过程与阶段拆分见 `docs/proactive-into-expression-plan.md`（上一轮）与
> `docs/yunxi-core-v2-conformance-plan.md`（本轮正本）。结构库在 `~/normify-yunxi-core`
> （**201 模块 / 160 叶子 / 462 API / 45 依赖**），**0 error / 17 warning**，方向违规 0 条。

---

## 1. 逐条对齐表

### 1.1 v2 左栏（分层与盒子）

| v2 格子 | 判定 | 代码现状与证据 |
|---|---|---|
| **平台边界** ports / driver / channel | ✅ `f99156f` | `crates/yunxi-core/src/platform/{ports,driver,channel}.rs`。**图上那条 `ports → driver → channel` 是声明不是调用链**：三者都由 runtime 装配，谁都不调下一个（写进了 `platform/mod.rs`）；旧 `adapter` 路径及兼容别名已于 2026-09-19 删除 |
| **感知与解释层** event / intent / attention / channel | 🔀 `7b15d4f` | `perception/{event,attention,intent}.rs`。两个"intent"曾同名两义，已分开：**语义理解**在 `perception::intent`（宿主产出，`InteractionCues`），**动作意图词汇表**在 `action::intent`。图上那格 `channel（频道/上下文含话题）` 在代码里是**状态层**的会话快照（`state.cognitive.working`），不是感知产物——不改代码，按此登记 |
| **语义理解（后验观察链，不是主链上的一步）** | 🔀 `7b15d4f` `387aeba` | 图把 `intent` 画在 `event → attention` 之间，**代码里它在主链之外**：宿主那次会话理解是后台跑的（宿主不等待它），结果到账时原消息早已处理完，所以它作为 `MessageInterpretedEvent` 走**晚到通道**，运行时对它 `observed_without_planning`（不买模型轮、不回头改这一轮的回复判定）。它带来的是**后验**：`speech_act` 进注意力读数与诊断面，解释结果按因果 ID（`message_id`）与会话归属（`conversation_id`）落进**原消息所在会话**的上下文，供**后续**回合使用；本轮的"回不回、回什么"不受它影响。**这是刻意契约**（"同一份理解不重复花钱"），不是待补的缺口。宿主两条自有回复路径（`model/{private,group}.rs`）手里没有 Core 的因果 ID，只能按人归属上报——那两条路的解释只服务画像与关系 |
| **认知状态层** cognitive_state { affect · relation · attention · working_memory } | ✅ `b237d97` `2246a6a` | `state/{cognitive,working,working_memory,affect,relation}.rs`。两条边界写进 `state/mod.rs`：① 聚合是每轮的工作副本、**端口才是持久化的 owner**（所以"状态属于谁"靠注水，不需要复合键）；② 按会话与按人是两件事 |
| **预测与世界模型** world_model → expectation → prediction → prediction_error | ✅ `c69f0d7` | `world_model/expectation.rs`（自述"我预测接下来会发生什么"，P6 从执行层迁入）+ `world_model/prediction.rs` + `cognition/prediction.rs`（误差压力） |
| **状态转换 / 归纳器** state_transition | ✅ `f90cbda` `7852041` `c489101` | `state/transition.rs`：`StateWriteScope`（判据）+ `StateReducer`（提案与**预测误差**都在这里折成状态差分）+ `ApplyOutcome`（写了 vs 本来就不该写）。runtime 只剩错误映射、`note_state_transition` 与端口读写 |
| **记忆系统** trace → encoding → promotion → consolidation → long-term → decay | ✅ `361b272` `87f1e0a` | `memory/{mod,trace,encoding,promotion,consolidation,decay}.rs`。巩固/晋级由 mind 迁入（v2 的链就是这么排的） |
| **动机与目标层** goal → open_loop | ✅ `023dcd7` `61ab433` `75e309a` | `motivation/{goal,open_loop}.rs`；`open_loop_draft_for_goal` 实现那条产生关系，**1:1 接线**（目标一立派生一条跟踪条，去重键 `goal:<id>`；取消目标一并取消）。**生产侧未启用**：`StateUpdateProposal::{StartGoal, CancelGoal}` 在 Core 与两台宿主里**没有生产者**（CLI 宿主的 `/todo` 只造 `CreateOpenLoop`），所以这条链在生产里不可达——扩展点，不是断线。发布链路本身有集成测试兜着（`runtime::tests::a_plan_that_starts_a_goal_persists_the_goal_and_its_tracking_open_loop`） |
| **表达驱动层** expression_drive → impulse | ✅ `015a7db` `4117735` | `expression_drive.rs`（六项来源）+ `impulse.rs`（折成一次冲动）。风险**不是**第七个理由，是压住它的力 |
| **执行层** executive → speak / wait / silence | ✅ `141cc97` `c086168` `bed1e10` | `executive/{plan,decision,arbiter}.rs` + 控制器：**规划、判定、仲裁三者都在执行层**（9750 行 / 10 文件）。编排留在 `expression.rs`（执行层不得回头调驱动层，policy 有同名规则） |
| **能力层** model → action | ➖ 勘误 | 代码里**模型不直接产行动**：`expression_proposal → model → DecisionPlan → Core constraints / arbiter`。Expression 与 Model 之间是一轮有界双向复核，每个动作仍过执行层的校验与仲裁。这一层位置不动 |
| **运行时** 节拍调度 · 事件队列 · 反思触发 · 资源管理 | ✅ 已满足 | `runtime.kernel` 一族（结构库里 12 个子模块：回合、闸门、编码、预期、工具、擦除、结果、上下文、节拍、配置、处理、不变式） |
| **支撑模块** ports / driver / channel（与外部能力 ⇄） | ✅ `f99156f` | 同"平台边界"一行；外部能力（QQ / 工具 / 库）由宿主实现那三个 trait |

### 1.2 v2 右栏「模块依赖图（单向依赖）」

| v2 那行 | 判定 | 说明 |
|---|---|---|
| `ports → driver → channel` | ✅ 归位 / ➖ 边 | 三个模块已在一层；**调用链不存在**（见 1.1） |
| `event → intent → attention → channel` | 🔀 | `event → attention` 成立；`intent`（宿主理解）与 `channel`（会话上下文）各归其位，见 1.1。**`intent` 那一格是后验观察链**：`MessageInterpretedEvent` 晚到、不买模型轮，按 `message_id` / `conversation_id` 落进原会话的上下文，影响的是**后续**回合，不是同一轮的回复决策 |
| `cognitive_state (affect / relation / attention / working_memory)` | ✅ `2246a6a` | 四格都在聚合里 |
| `world_model → expectation → prediction` / `prediction_error` | ✅ `c69f0d7` | 链成立；误差的出口是**账本与规划器**（`prediction → executive`） |
| `memory_trace → encoding → promotion` / `consolidation → long_term_memory → decay` | ✅ `87f1e0a` | 六格齐 |
| `state_transition` | ✅ `c489101` | 而且它**真的**消费预测误差（域内解释那条路） |
| `goal → open_loop` | ✅ `75e309a` | 1:1 派生 + 取消收尾 |
| `expression_drive → impulse` | ✅ `4117735` | 两格齐 |
| `executive → (speak / wait / silence)` | ✅ `141cc97` | 判定归执行层 |
| `expression ⇄ model` | ✅ 2026-09-19 | Core 给出开口 / 等待 / 沉默候选，模型可接受或请求一次改判；停止请求、无投递目标、冷却、配额与系统负载仍由 Core 在模型前硬拒绝，计划返回后继续过目标、预算与仲裁 |
| `model → action` | ➖ 勘误 | 见 1.1 |
| `runtime` | ✅ | kernel 一族 12 子模块 + identity + conversation |

### 1.3 v2 右栏「删除 / 合并建议」

| v2 建议 | 判定 | 证据 |
|---|---|---|
| `planner`（非通用 CPU）→ 删 | ✅ `c086168` | **并进执行层**（`executive/plan.rs`），宿主契约 `PlannerInput` / `DecisionPlan` 保留为别名，宿主 14822 行零改动 |
| `proactive`（改为事件源并入表达/目标） | ✅ 上一轮 | 判定并进 `runtime.kernel.initiative-gate`，9 个沉默理由折进 `ExpressionSilenceReason` |
| `arbiter`（并入 executive 决策） | ✅ `bed1e10` | 并进执行层；action 层只剩 types / intent / delivery |
| `working_state`（并入 cognitive_state） | ✅ `b237d97` | 已在聚合里（`state.cognitive.working`） |
| `independent ExpectationTracker`（合并） | ✅ 原本就满足 | 只有一份（`world_model/expectation.rs`） |
| `PendingOutgoing`（合并到 delivery） | ✅ 原本就满足 | 不是独立类型，只在 `executive/outgoing.rs` 的注释里留名 |
| `AttentionBudget`（已无用） | ✅ 原本就满足 | 全库 grep 0 命中 |
| `executive::confidence` / `HardPriority` / `ExecutiveTierDecision` / `CognitiveBudget` / `consistency`（暂无明确语义） | ✅ 原本就满足 | 全部 grep 0 命中 |
| `detect_conflict` / `resolve_conflict`（接入冲突决策） | 🔀 `2c22940` | 侦察发现**两件事本来都有**：检测 = `MindDecisionProjection::belief_conflicts()`（宿主已在消费）；裁决 = `stance_deltas`（证据质量定尺度）。本轮补了一条更窄的裁决规则：站不住的看法（强证据 + 已被挑战 + 掉完 ≤0.2）由 Core 记上有效期了结 |
| `expire_expectations`（接入预期到期） | ✅ 原本就满足 | 已有（6 处引用 + 用例） |
| `conversation`（作为领域上下文） | ✅ 原本就满足 | `runtime.conversation` |
| `mind`（作为顶层编排 / 门面） | ✅ 保持 | mind 是"她持有什么"；`state` / `memory` 都可读它（见 §3） |
| `intent`（保留在感知 / 解释边界） | ✅ `7b15d4f` | 见 1.1：感知层的 intent = 宿主那次语义理解 |
| `ports / driver / channel`（保留） | ✅ `f99156f` | 保留且归位 |

### 1.4 v2 右栏「其他注意点」

| v2 注意点 | 判定 | 说明 |
|---|---|---|
| 不新增 Thought / Self Model / Sleep 模块 | ✅ 遵守 | 一个都没新增 |
| 所有状态变化通过 StateChange / StateReducer 统一处理 | ✅ `f90cbda` `7852041` `2f76981` | `state/transition.rs` 是唯一写状态处；**提案触发的迁移也会进 `transition_log`**（P1 发现的缺口已在 P6 补上） |
| Memory Consolidation 只在需要时调用 LLM | ➖ 不做（现状） | `memory/consolidation.rs` **完全不调模型**（纯规则）。v2 这句意味着"需要时调"，今天没有这条需要——不是欠账，是口径不同，登记备查 |
| Expression 采用 Drive → Impulse → Executive → Decision | ✅ `4117735` `141cc97` | 四段都在：驱动层两格 + 执行层的判定 |

---

## 2. 结构库与判据

- 结构库（`~/normify-yunxi-core`）：**201 模块 / 160 叶子 / 462 API / 45 依赖 / 41 布局 / 0 planned**，
  `normify_validate` **0 error / 17 warning**（15 条"叶子过粗" + 1 条未锚定箭头 + 1 条汇总，都是既有基线）。
- `policy.yml` 六条规则：
  - `core-acyclic`（error）、`core-no-deprecated-target`；
  - **`v2-decision-chain`**：只严管决策脊柱（知觉 → 表达 → 执行 → 动作）单向；
  - `v2-executive-does-not-call-expression`；
  - `v2-adapter-ports-first`、`v2-adapter-channel-last`。
- **迁移期判据**：这些规则当初都以 `severity: warning` 起步（否则从 P0 到 P9 一路红、规则失去分辨力），
  判据是"违规数只许变少"。**现在方向违规 = 0 条**，P9 收尾时把 `v2-decision-chain` 与
  `v2-executive-does-not-call-expression` 提升为 `error`（见 §5 待办）。

---

## 3. 路线图执行中的三处修正（都是"图 vs 代码"的真实冲突）

1. **方向规则的前提不成立** → 改成"决策链单向 + 内容层可读"（P7）。
   侦察证据：执行层在代码里**早就在读** state / memory / mind（`crate::working_state` /
   `crate::memory` / `crate::mind` 都有引用），而 `PlannerInput` 本身就是状态/记忆/心智快照的打包
   ——结构库只登记了 47 条边、没记这类读，所以旧规则一直没报。逐层放宽等于给一个错前提打补丁，
   故一次说清：**严格的是脊柱，不是把每一层都钉成只能向下看**。
2. **"三层全严格"在措辞上的一处收窄**（P6/P8）：`model → action`、`ports → driver → channel`
   这类**图上画了但代码里不存在**的边，判定为勘误而不是新造——照图造一条不存在的调用链，
   比图错更糟。
3. **新增语义的边界**（P6）：v2 说 `state_transition` 把预测误差转化为状态变化。侦察发现这一跳
   **本来就存在**（`runtime::flush_prediction_affect`），于是先把它搬进 `state_transition`
   （行为不变、可对拍）。当时**没有**再加一条"按压力阈值"的新规则——那会把同一批落空算两次
   （用户 2026-09-18 拍板不做）；**当天晚些时候用户改主意，这条已追加**（`f0d790b`），
   做法是把"不重复计"变成门槛：压力 `> 0.45` 才压低效价、抬高唤醒，门槛之下一个字段都不动，
   关系一个字不动（积压没有落点）；口径与重叠范围写在 `UnsettledPressureTuning` 的文档里。

---

## 4. 证据等级（哪些是真观测，哪些只是论证）

| 项 | 等级 | 说明 |
|---|---|---|
| 纯搬迁（P1–P8 的绝大多数步骤） | **强**：逐条保真对拍 + git rename diff 0 行 | 26/26、23/23、`{ => state/} | 0` 等 |
| 判定类改动（P2 判定归执行层、P5 goal→open_loop、P8 冲突规则） | **中**：单元级 + 变异验证 | 每条新用例都做了"改回去就红" |
| **主动开口频率**（P2 的直接代价） | **弱：仅等价性论证** | 仓库里**没有**频率类自动化用例（`--ignored --list` 无表达/主动相关项）⇒ 只做了"纯搬迁 + 24 条判定用例全绿"，**没有端到端观测** |
| **站不住的看法被了结**（P8 冲突规则） | **弱：仅单元级** | 需要真实对话里反复出现方向一致的强证据，本机无法构造该场景 |
| **积压压力落到状态上**（2026-09-18 追加） | **弱：仅单元级** | 需要真实对话里积压起足够多的未消化误差；本机无流量可观测。门槛与映射见 `UnsettledPressureTuning` |
| 目标派生未结之事（P5，1:1） | **中**：单元级 + 变异验证 | 影响面（未结之事变多）**未做流量观测** |
| 结构库与代码一致 | **强**：`normify_validate` 0 error + 指纹冻结 | receipt.json 带 SHA-256 |

---

## 5. 还留在代码里的东西（P9 之后的清理候选）

1. ~~**旧路径转口**~~ → **已清完（2026-09-18）**：17 个转口文件（`planner.rs`、`arbiter.rs`、
   `cognitive_state.rs`、`working_state.rs`、`working_memory.rs`、`cognitive_tick.rs`、
   `state_transition.rs`、`event.rs`、`attention.rs`、`intent.rs`、`action.rs`、`delivery.rs`、
   `ports.rs`、`driver.rs`、`channel.rs`、`goal.rs`、`open_loop.rs`）全部删除，41 个文件里的
   调用点改到新路径，**路径只剩一套**；全仓 grep 旧路径引用 = 0。
   过程中的一个坑记在这里：批量替换 `pub use <模块>::` 时**不能一律加 `crate::`**——
   `mind/mod.rs` 那句 `pub use ports::` 指的是 `mind::ports`（本地子模块），不是 crate 根的转口，
   误改会让 13 个心智存储 trait 找不到（应写成 `pub use self::ports::`）。
2. **两个判据仍是 warning**：`v2-decision-chain` 与 `v2-executive-does-not-call-expression`
   应提升为 `error`（当前违规 0 条，提升后是纯保险）。
3. **`deliberation.expression` 仍在**：编排（读输入 → 折冲动 → 交执行层判 → 组装表达提案）。
   更严格的读法是让 runtime 代编排、这个模块消失；本轮判定为可选收尾，未做。
4. **未观测项**（§4 的弱证据两行）：主动开口频率、站不住的看法被了结——要观测得上真实流量。

---

## 6. 一句话结论

**v2 图里能落地的都落地了**（14 格 / 12 条链 / 11 条删除合并建议），**能对拍的对拍了**
（保真对拍 + 变异验证 + 1966 条测试全绿），**不能照做的都写明了为什么**（三处修正 + 四条勘误），
**没观测到的也如实标了等级**（频率与冲突规则只有论证、没有流量）。
