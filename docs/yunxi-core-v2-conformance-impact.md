# 严格按 v2 设计图改造 yunxi-core：逐条影响面清单

> **状态：** 设计快照 · 2026-09-18 · 影响面分析；其建议已由 yunxi-core-v2-conformance-plan.md 执行

**结论先行**：按 v2 图（2025-09）严格执行，要碰的代码约 **12,000 行（crate 的 14.4%）**，
但其中**真正"删掉"的只有 ~2,700 行**，其余 **~9,300 行是搬家**；而且删掉的那 2,700 行里
有 2,568 行是 **Thought / SelfModel——那是删功能，不是重构**。

**六条一键完成**（图上说要删、现在已经是 0 处命中）：`AttentionBudget` · `executive::confidence`
· `HardPriority` · `ExecutiveTierDecision` · `CognitiveBudget` · `consistency`。
**一条已经做完**：`independent ExpectationTracker`（0 处命中，账本已在 `executive/expectation.rs`）。
**两条本来就一致**：Memory Consolidation 只在需要时调 LLM；`Expression: Drive → Impulse →
Executive → Decision`。

下面逐条给"要动什么 / 会断什么 / 工作量 / 判定"。**本文只做分析，不改任何代码。**

---

## 1. `planner` → 删（图上理由："非通用 CPU"）

**它的 3,375 行实际是什么**（生产段 1..2,280）：

| 组成 | 行段 | 行数 | 删得掉吗 |
|---|---|---|---|
| 模型无关的纯函数与参数表（`AffectState` · `RelationState` · `InteractionCues` · `AffectTransition` · `RelationPull` · `RelationConfidence` · `StructuralMessageSignals` …） | 46–1150 | ≈1,100 | ❌ 无处可去，只能搬 |
| 上下文与决策契约（`PlannerInput` · `DecisionPlan` · `PlanGoal` · `PlanExpectation` · `StateUpdateProposal` · `DecisionDisposition` · `ModelBackend` · `ModelBackendError`） | 1150–2110 | ≈960 | ❌ 同上 |
| **`Planner` 本体 + `PlannerError`** | 2110–2280 | **≈170** | ✅ **这才是"非通用 CPU"那部分** |

**所以"删 planner"净删只有 ~170 行，其余 2,110 行必须整体搬家。**

- **要动**：core 16 文件 / 宿主 7 文件（`PlannerInput`·`PlannerOutput`·`ModelBackend`）
- **会断的不变量**：
  1. **「只有 `expression` 判 Speak 才调模型」**——门在 `runtime`，门后被调的是 `Planner::plan`。
     搬家后这条要重新钉死：建议把"门"与"被调点"写成同一个函数的相邻两行，别分开。
  2. `ModelBackend` 是**宿主实现的核心 trait**（两个宿主 + CLI 都实现它），改名/挪位置 = 三处同时改。
  3. `PlannerError` 是 runtime 的错误类型，`?` 穿透多轮派发路径；换类型会连带改错误语义。
- **工作量**：3–5 天（含两个宿主）；**风险中高**——动的是"模型边界"这个契约本身。
- **判定**：⚠️ 可做，但**净删 170 行、搬 2,110 行**，收益必须由"边界更清楚"来证明，不是由"少一个模块"。

---

## 2. `arbiter` → 并入 executive（图上理由："并入 executive 决策"）

- **规模**：3,289 行；并入后 `executive` ≈ **5,800 行单模块**
- **要动**：core 8 文件 / 宿主 7 文件 + 全部动作派发路径 + 相关测试
- **会断 / 要重新钉的不变量**（评审这一轮刚查过这几处）：
  1. **幂等表**（`MAX_TRACKED_ACTION_KEYS` / `MAX_TRACKED_ACTION_SCOPES`）——评审已发现"表满时淘汰最老的终态条目 ⇒ 同键重放被执行"。搬进 executive 后它要与**预期账本**共享锁与生命周期，这类"量窗口"缺陷更难看。
  2. **`DispatchReservationGuard` 的 Drop 语义**——超时/取消时把预留保守留成 `Indeterminate`。合并后它与 executive 的早退路径交织。
  3. **`ExecutionTimer` 的 fail-closed 声明**（上一轮刚做的 P-E 修复）。
  4. **`AuthorizationPolicy` 的授权判定点**——现在是单一入口，合并后要在更大的模块里维持"只有一个判定点"。
- **工作量**：3–5 天，机械但面广（改的是**所有**出向动作的路径）。
- **判定**：⚠️ 可做。**这是四条"合并"里最伤的一条**：它把"动作能不能执行"与"记了哪些决策"两种状态放进一个模块，而这两者的生命周期本来就不同。

---

## 3. `proactive` → 改为事件源，并入表达/目标（1,559 行）

> **2026-09-19 已完成。** 做法与本文当初的估计不同：判定早就在 Core 里（重复在**宿主**：
> 私聊主动那条整条绕开了 Core 的回合）。实际的四个 commit 与口径决定见
> `docs/proactive-into-expression-plan.md`。下面这一节保留的是当时的判断，作为对照。

**这是四条里唯一语义顺、且我认可能有净收益的一条。**

- 实现里 **`proactive` 与 `expression` 已经共用动机词汇**（`ExpressionMotive::proactive_motive`
  把主动的几种动机折成表达词汇），而且已经有 `AutonomousConversationTick` 事件 + `driver` 的自主回合。
  也就是说，图上要的那个形态，**路上的零件已经铺好了一半**。
- **要动**：`ProactiveSystem::decide_with_state` 的判据并进 `expression`；`ProactiveCandidate`
  变成事件的载荷；宿主 2 文件改调用点。
- **会断 / 需合并**：`ProactiveSilenceReason`（现在一套）与 `ExpressionSilenceReason`（现在 8 个变体）
  要**合成一套**——否则同一个"她没开口"会有两种说法，这正是图上要消除的那种分叉。
- **工作量**：2–3 天。
- **判定**：✅ **建议做**。它是唯一一条"改完之后概念更少、而不是更多"的。

---

## 4. `working_state` → 并入 `cognitive_state`（1,218 + 1,915）

- 合并后 ≈ **3,100 行单模块**；要动 core 8 文件 / 宿主 1 文件
- **会断的不变量**：
  1. **`is_snapshot_stale` 的版本语义**——评审已发现"会话被 LRU 淘汰后重建、版本号回到 1 ⇒ 上一世的快照被判成'当前'"。合并后这个问题**更难定位**（两个版本概念在一个模块里）。
  2. `ConversationSnapshot` 的**每会话 LRU** 与 `CognitiveState` 的**负载/任务生命周期**是两件事：
     前者按会话数淘汰，后者按任务与负载收敛。塞进一个模块不产生任何共享逻辑，只产生共享文件名。
- **工作量**：3–5 天。
- **判定**：❌ **不建议做**。机械可做，但**收益为负**。

---

## 5. `PendingOutgoing` → 合并到 delivery

- 实现里就是 `executive/outgoing.rs`，**29 行**（只有一个 `OutgoingSource` 枚举）。
- **工作量**：1 小时，纯搬家，零语义变化。
- **判定**：✅ 可做，清一个薄壳。

---

## 6. `Thought` / `SelfModel` → "不新增"（图上原话："先保证证据归集"）

**这不是重构，是删功能。**

| 模块 | 行数 | 谁在消费它 | 删掉的后果 |
|---|---|---|---|
| `thought.rs` | 1,202 | `escalate_attention_from_thoughts` → 注意；念头 → 工作记忆；`expression_pressure` → 表达 | 她"到点了自己在想事"这条链断掉；注意失去一个来源 |
| `mind/self_model.rs` | 1,366 | `PersonalityFactors::from_snapshot` → 表达判定的**人格分量**；`SelfLimitation` → 她自知的能力边界 | 表达判定失去人格维度（`trait_influence` 恒 0）；"学到的局限"无处落 |

- **工作量**：删 2,568 行 + 拆掉这两条输入链，1–2 天。
- **注意**：`lib.rs` 里专门写了一节解释 **Phase 7 为什么把它们补上、以及为什么四者边界没被重新搅糊**。
  删它们等于把那一节的结论推翻。
- **判定**：❌ 不建议。**产品行为明确倒退**，不是结构优化。

---

## 7. 「保留 / 接上」那一栏的现状

| 图上 | 现状 | 判定 |
|---|---|---|
| `expire_expectations`（接入预期到期） | ✅ `executive/mod.rs:519` | 已做 |
| `conversation`（作为领域上下文） | ✅ `conversation.rs`(630) | 已做 |
| `ports` / `driver` / `channel` | ✅ 三个都在 | 已做 |
| `detect_conflict` / `resolve_conflict` | ⚠️ **无此名**；冲突能力以两种形态存在：世界快照的「有争议的观察」（`ObservationSupport::is_contested`）与 `MindDecisionProjection::belief_conflicts` | 功能已有；"按图接上"= **改名 + 包装**，1 天，但会造出同一件事的两个名字 |
| `mind`（作为顶层编排 / 门面） | ⚠️ **图上没定义"门面"指什么**。现在是 20 文件 11,210 行的子系统 | ❓ **语义不可执行**——降级成门面意味着把它的功能移走或删掉，图没说移到哪 |
| `intent`（保留在感知 / 解释边界） | ⚠️ **与实现语义相反**：`intent.rs` 定义的是**模型输出的动作意图**（`reply`/`proactive`/`use_tool`），不在感知层 | ❓ 搬回感知层 = 让感知层产出决策词汇，语义上是错的 |

---

## 8. 「所有状态变化通过 StateChange / StateReducer 统一处理」

- 现状：`StateChange` 存在（`cognitive_state.rs`）；**`StateReducer` 全仓 0 处命中**。
  同时并存四套状态变更：`StateUpdateProposal`（planner 输出）、`StateUpdate`（working_state）、
  `WorldUpdate`（world_model）、`MindUpsert`（mind）。
- 要真"统一"，得给这五套找共同底座——而它们的**持久化、生命周期、上限、擦除语义各不相同**
  （世界模型整表重写、工作状态按会话 LRU、心智按 `(scope_key, dedupe_key)` 唯一）。
- **工作量**：1–2 周；**风险最高**（等于重写所有状态的写路径）。
- **判定**：❌ 不建议。"统一"本身不是收益目标——图没写统一之后要解决什么问题。

---

## 9. 汇总

| v2 条目 | 判定 | 要动的代码 | 工作量 |
|---|---|---|---|
| `AttentionBudget` · `HardPriority` · `ExecutiveTierDecision` · `CognitiveBudget` · `consistency` · `executive::confidence` | ✅ 已删（0 处命中） | 0 | 0 |
| `independent ExpectationTracker` | ✅ 已合并 | 0 | 0 |
| Memory Consolidation 只在需要时调 LLM | ✅ 已一致 | 0 | 0 |
| `Expression: Drive → Impulse → Executive → Decision` | ✅ 已一致 | 0 | 0 |
| `expire_expectations` · `conversation` · `ports` · `driver` · `channel` | ✅ 已有 | 0 | 0 |
| **`proactive` → 事件源** | ✅ **建议做** | 1,559 搬 + 两套 silence reason 合一 | 2–3 天 |
| **`PendingOutgoing` → delivery** | ✅ 可做（清薄壳） | 29 行 | 1 小时 |
| `arbiter` → executive | ⚠️ 可做但伤 | 3,289 搬；core 8 + 宿主 7 文件 | 3–5 天 |
| `planner` → 删 | ⚠️ 净删仅 ~170 行，搬 2,110 行 | core 16 + 宿主 7 文件 | 3–5 天 |
| `working_state` → cognitive_state | ❌ 收益为负 | 3,133 搬 | 3–5 天 |
| `Thought` / `SelfModel` → 删 | ❌ **删功能** | −2,568 | 1–2 天 |
| `StateChange` / `StateReducer` 统一 | ❌ 代价最大、收益不明 | 五套写路径 | 1–2 周 |
| `detect_conflict` / `resolve_conflict` | ⚠️ 功能已有，只剩改名 | 包装层 | 1 天 |
| `mind` 作为门面 / `intent` 回感知层 | ❓ 语义不可执行 | — | — |

**总量**：要碰 ≈ **12,000 行**（crate 的 14.4%）；其中净删 ≈ 2,738 行（**2,568 行是删功能**）、
搬家 ≈ 9,300 行、真正一键完成 ≈ 0 行。**我建议执行的只有 2 条，合计约 2–3 天、净删 ~0 行。**

---

## 10. 如果真要做，三件必须先拍板

1. **模型边界搬到哪？** `planner` 那 2,110 行契约要有新家，`ModelBackend` 是宿主实现的核心 trait
   （两个宿主 + CLI）。搬或改名，三处同时动。
2. **Thought / SelfModel 是不是真的要删？** 这是删功能：表达判定会失去人格分量、
   注意会失去念头的来源。删之前要知道这不是"少一个模块"，是"她少一块"。
3. **「mind 作为门面」具体指什么？** 现在它是 20 文件子系统；图没写它该变成什么。

---

*配套：`yunxi-core-v2-design-vs-current.md`（设计 vs 现状逐项对照）·
`yunxi-core-architecture-current.svg`（现状架构图）· `code-review-2026-09-17-yunxi-core-full.md`（评审）。*

---

## 11. 删掉之后会断哪根线，断在哪里，要接回哪里（2026-09-18 补）

第 1–8 节算的是"要动多少行"；这一节算的是"**删完之后图上的线还剩几根**"。
每删一个模块，都有若干连线随之消失，而**它们承载的不变量必须有人接手**——否则线断了、
行为静默改变，测试还全绿。

| 删什么 | 会断的线 | 不变量现在挂在哪 | 要接回哪里 |
|---|---|---|---|
| `planner` | `expression →（单向门）→ planner → model` 这条**唯一模型调用链** | "判沉默则模型一次都不被调用"（`runtime` 的门 + `Planner::plan` 被调点，两者相邻） | 接进 executive 时，**门与被调点必须写在同一处**，否则这条不变量会碎在两次跳转之间 |
| `planner` | `executive →（决策结果）→ 能力层`：v2 画成一步，实现里被拆成 `expression →（单向门）→ planner → arbiter → act` 三段 | 表达判定与仲裁（谁有权做、多久能做一次） | 拆成三段是**有意的**：把"要不要说"从"怎么说"里拆出来，中间那道门才是单向的。合并回去等于把门拆了 |
| `planner` | `world_model / mind / memory / cognition → planner`（~20 条水合线） | `PlannerInput` 的各个上限常量 | 契约搬家时上限要跟着走（评审已发现其中 6 个向量**零上限**，别把缺口一起搬过去） |
| `arbiter` | `planner → arbiter → action/delivery`（唯一出向链） | 幂等键去重（"不重复发可见消息"）、限频/冷却、`ExecutionTimer` fail-closed | 并入 executive 后，幂等表与**预期账本共享锁**——这条要重新设计，不是搬家 |
| `proactive` | `proactive → expression`（共用动机词汇） | `ProactiveSilenceReason` 与 `ExpressionSilenceReason` 两套 | 合并成一套，否则"她没开口"会有两种说法 |
| `working_state` | `event → state.working → runtime.kernel`（水合线） | `is_snapshot_stale` 的版本语义（评审已发现 LRU 淘汰后版本回到 1） | 合并后版本概念更易混，**建议不删** |
| `expectation` | `expectation → prediction_error →（触发状态更新）→ state_transition` | 误差的源头：**没有预期就没有误差** | **不能删**。v2 图自己画着这条链，与"删 expectation"的建议矛盾 |
| `Thought` / `SelfModel` | `thought → attention / working_memory`、`self_model → PersonalityFactors → expression` | 表达的人格分量、注意的念头来源 | **不删**（用户 2026-09-18 拍板） |

**一句话**：真正"删了就断、且没人接手"的线只有两类——**唯一模型调用链**（`expression → planner → model`）
与**误差源头链**（`expectation → prediction_error → state_transition`）。前者的门必须在搬家时
与被调点写在一起；后者**根本不该删**。
