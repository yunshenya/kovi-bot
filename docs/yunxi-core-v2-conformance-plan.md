# 严格对齐 v2 架构图：实施方案（2026-09-18 勘察后重写）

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

### P0 —— 把图变成会红的判据（0 代码，1 commit）✅ 先做
- 把 v2 右栏 12 条单向依赖写成 `normify-yunxi-core/policy.yml` 规则；图上盒子建成 `state=planned` 空壳模块。
- 本文即台账正本；结构库 `change_open` 记录本次变更。
- **验收**：`normify_validate` 0 error；规则能对一条**故意写反的边**报错（变异验证：把 `expression → planner` 改成 `planner → expression` 必须红）。

### P1 —— `state_transition` 独立 + 词表合一（首个代码阶段）
- **动谁**：`runtime/mod.rs:4254 apply_state_updates`（至 `:4609`，约 355 行，含逐变体越界校验）→ 新模块 `state/transition.rs`；`planner` 输出的 `StateUpdateProposal` 与 `cognitive_state.rs:306 StateChange` 合并成一个词表；新增 `StateReducer`（`reduce(state, change, scope) -> Result<_, _>`）；runtime 只留"拿提案 → 交给 reducer → 落库（端口）→ `note_state_transition`"。
- **硬约束**：保留现有"每个变体先是带判据那条、再跟一条不需要额外判据"的**两半机制，不留 `_` 兜底**（`runtime/mod.rs` 的原注释写明了理由：兜到放行 = 没人审过的更新可以越界写别人的状态）。
- **验收**：全套 CI + 真库逐条；`apply_state_updates` 行数与 reducer 覆盖对照写进 commit；新增回归测试做**变异验证**（把某个变体的越界判据改回去必须红）。
- **行为变化**：无（只搬不改语义）；若错误类型/文案被迫统一，逐条列进 commit。

### P2 —— 表达轴拆三层（C1 + C2）
- 拆出 `expression_drive`（表达驱动力）与 `impulse`（冲动）两个模块，判定结果（speak / wait / silence）归 executive。
- **词表不分裂**：`DecisionDisposition`（宿主 56 处）与 `ExpressionSilenceReason` 保持原名与语义。
- **验收**：这轮新增的 5 组用例（含 `event::tests::autonomous_conversation_ticks_allow_only_the_two_shapes_they_come_in`）全绿或按新分层等价迁移；沉默词表条目数不增。
- **行为变化**：判定分三段后，若任一中间段的阈值语义变化，主动开口频率会变——必须用同一批读数对拍（改动前后各跑一次真库用例，记录差异）。

### P3 —— planner 并进 executive（C3）
- planner.rs 3342 行搬进 `executive/`（层内子模块化：`executive::plan`），模型调用点随之迁入；
- `PlannerInput` / `DecisionPlan` **保留为 `pub use` 别名**，宿主 `core_model.rs` 零改动。
- **依赖**：P1（`state_updates` 词表已合一）。
- **验收**：全套 CI；宿主 `cargo test -p model --lib` 与 `--features integration-tests` 边界用例；「只有开口才调模型」这条判据有专门用例（模型调用计数为 0 / 1）。

### P4 —— arbiter 并进 executive（C4）
- arbiter.rs 3289 行搬进 `executive/`（`executive::arbiter`）；act 层只剩 action / delivery / channel。
- **验收**：授权 / 限频 / 冷却 / 派发的既有用例全绿；宿主侧无引用（`ArbiterDecision` 0 处）但要跑一次宿主全量测试确认。

### P5 —— 记忆系统与动机目标（B + C5）
- encoding / decay 提成模块；promotion 搬进 memory；consolidation 搬进 memory 并处理 memory → mind 的 5 条写回（用端口/事件，避免硬反向依赖）；
- 组"动机与目标层"，新增 `goal ⇒ open_loop`。
- **验收**：巩固/晋级的既有用例（含真库的 `reinforcement_decays_by_the_strength_clock_before_raising`）逐条跑；新增 `goal ⇒ open_loop` 的用例做变异验证。

### P6 —— 世界模型与预测链（C6）
- expectation 从 executive 迁到 world；`prediction_error` 成为 `state_transition`（P1 的模块）的输入之一；
- **验收**：预期到期（`expire_expectations`）用例；"预期脱离投递结果"这一行为变化必须用真库对拍并记录。

### P7 —— 认知状态层（C7）
- working_state 并入 cognitive_state，键设计成 **(person, conversation)**；affect / relation 从 planner 迁入。
- **验收**：作用域相关用例（`ScopeMismatch` 一族）全绿；专门补一条"跨会话不串状态"的回归测试并变异验证。

### P8 —— 适配器层与感知链（B + D）
- ports / driver / channel 并成适配器层（文件位置与依赖方向按图：`ports → driver → channel`）；
- 感知链 `event → intent → attention → channel`、能力层 `model → action`；
- D 类新增：意图识别、冲突检测/决策（`detect_conflict` / `resolve_conflict`）。
- **落图前会再确认两处**：`channel` 的"宿主接缝 vs 频道上下文"、`intent` 的"意图识别 vs 认知意图"（见 1.4）。

### P9 —— 收尾
- 结构库 refresh → validate → render；按新结构重画 `docs/yunxi-core-architecture-by-code.{html,png}`；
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

| 阶段 | 状态 | commit |
|---|---|---|
| 方案正本 | 已写 | 见本文件 |
| P0 结构与判据 | 待做 | |
