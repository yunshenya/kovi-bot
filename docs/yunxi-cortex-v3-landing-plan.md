# Yunxi Cortex v3：神经心智框架落地方案

**状态：** 已拍板方案 · 2026-09-20 · 用户确认三个关键决策（§4）；尚未实施，落地进度另建 docs/cortex-*-ledger.md

> **2026-09-20 后续：** 本文的「分阶段迁移 + 每阶段独立回滚」框架，已被
> [`yunxi-mindnet-v2-lifelong-plan.md`](yunxi-mindnet-v2-lifelong-plan.md)（重新构思）取代——
> 那里改为**依赖顺序构建**，回滚只保留在资产层。本文的**器官层定义、硬边界清单（§7）、
> 提示词退役映射（§6）与 §11.0 的 8 条决议继续有效**，读的时候按这个分工取用。

**基线：** HEAD `e8f7024`（`docs: 修正 mind candidates 的判断`）
**上游设计：** [`yunxi-mindnet-v1-design.md`](yunxi-mindnet-v1-design.md)（研究结论）、[`yunxi-core-architecture.md`](yunxi-core-architecture.md)、[`model-instruction-inventory.md`](model-instruction-inventory.md)、V1～V10 系列文档
**调研依据：** 本轮三个只读调研（思维循环 / 记忆与心智状态 / 本体模型与决策通道），结论全部带 file:line，行号为 HEAD 实测。

---

## 0. 目标与判据

目标不是"一个调用外部 LLM 的 agent"，而是：

1. **人格在权重里，不在提示词里。** 运行时没有任何自然语言人格/行为协议提示词；她的身份、语气、边界由训练权重（persona LoRA）承载。
2. **整个框架是一个神经网络式的心智模型。** 输入是类型化投影，中间是有界隐状态，输出是可学习 head 产出的类型化决策，回路靠预测误差闭环。
3. **不说话、主动找人说话、想检索记忆，都是她自发的。** 三个决策都来自同一套皮层决策（受约束解码），不是宿主里的随机抽签或规则表。
4. **框架自循环。** 事件 tick + 空闲 tick + 低频反思 tick 三层心跳，安静时她也在想、在回忆、在决定要不要开口。
5. **所有硬边界仍由 Rust 决定，模型没有权限绕过。**

"neuro-sama 式有心智"的工程判据（来自 MindNet 研究结论）：**模块化能力 + 稳定身份 + 自发但不越界的互动 + 硬过滤器 + 共同记忆**。不追求"看起来像有意识"，追求"行为由持续内部状态自发驱动、且全部可审计可回滚"。

---

## 1. 现状快照（为什么是这个方案）

### 1.1 已有的、直接复用的底座

| 资产 | 位置 | 状态 |
|---|---|---|
| 平台无关认知核心（8 万行，认知闭环 + 四类未来/过去账 + 置信度四要素） | `crates/yunxi-core` | ✅ 生产运行 |
| 有界认知闭环：知觉→注意→状态→预测→误差→未闭合→编码→表达→措辞 | `lib.rs:12-28` | ✅ 前八步零模型调用 |
| 本地 MiniMind 引擎（Candle，Q8_0 量化，CPU 推理）+ 视觉 | `crates/yunxi-core/src/model/intrinsic/minimind.rs` | ✅ 生产承担完成度分类与视觉兜底 |
| 受约束决策通道（`说/等/沉默 + 文本/理由/工具/目标` 字符级状态机 + 掩码采样） | `model/intrinsic/grammar.rs` | ✅ 三件套就绪、有测试；**未训练权重 + 未接线生产**（`manifest.supports_decision_channel` 缺省 false） |
| 受约束答案空间（`完/未` 二分类） | `grammar.rs:81`、`minimind.rs:616` | ✅ 已接生产 |
| TurnGate 学习门（completion/response 双 head，f32 bundle，23µs 级） | `model/turn_gate.rs` + `tools/turngate/` | ⚠️ Phase 0 恒 abstain：bundle 不存在（**2026-09-20 核实**：仓库里 2000 条候选全部是伪标签 `pseudo_lexical_v0` 且 `review_status=pending`，人工标注 **0** 条；`tools/turngate/dataset/sample.jsonl` 是 31 条骨架夹具，README 注明"不是真实训练数据"） |
| 预测-误差-修正回路（预期登记→结算→误差→情绪/冲动/校准/编码五条通道） | `runtime/mod.rs:1538-1570` 等 | ✅ 完整；**修正只落手写状态，永不更新参数** |
| 自循环心跳（四档 tick + WakeRequest + 离线念头） | `runtime/mod.rs:1794-2105`、`state/tick.rs` | ✅ 存在；**每一拍不调模型**（`tick.rs:21-24`） |
| 主动找人（ProactiveCandidate → AutonomousConversationTick → initiative gate → reach_out） | `proactive.rs` + 宿主 `proactive_chat/mod.rs` | ⚠️ 接线完整；**"何时+找谁"是宿主随机抽签 + 随机目标**（`plugins/model/src/proactive_chat/mod.rs:660` 的 `random_ratio(probability, 100)`、`:1179` 的 `targets.choose(&mut rand::rng())`；2026-09-20 复核行号） |
| 记忆（单表 Scope×Kind + memory_trace 痕迹表 + SQL 三支 UNION 召回 + embedding 候选 + 手写融合排序） | `memory/` + 宿主 `memory_store.rs` | ✅；**召回不回记痕迹**（`memory_store.rs:1341-1347` 只记 metrics） |
| 心智状态（affect 4 维 / relation 5 维 / SelfModel / Belief / 议程，命名标量 + 符号） | `state/` + `mind/` | ✅；**全仓零 embedding 向量作为状态表示** |
| persona-v1 LoRA 实验（184 条合成语料，NLL 3.45→2.30，身份内化、质量不稳） | `models/yunxi-intrinsic/experiments/persona-v1-20260919/` | ✅ 管线可复跑；未部署 |
| 人格提示词注入（persona + 场景 + 20 余条 `CORE_*_INSTRUCTION` 每轮随请求发） | `bot.conf.toml:4-9`、`plugins/model/src/yunxi/core_model.rs:97-189` | ❌ 要消灭的对象；清单见 §6 |

### 1.2 三个关键现状事实（决定方案的骨架）

1. **生产聊天主力是云端强档**（deepseek-v4-flash），本地 MiniMind 只做分类/兜底/影子（`bot.conf.toml:218 shadow_routing=true`；`core_model.rs:5916-5992` 路由）。DeepSeek API 无微调通道。
2. **"说/等/沉默"今天是手写公式 + 模型一轮复核**：公式集中在 `CognitiveParameters`（`expression_drive.rs:341-459` 约 25 个参数），分布在约 10 个函数、3 个文件，判定瀑布只有一处（`executive/decision.rs:473-561`）。
3. **回忆的 query 只来自入站消息正文**（`runtime/mod.rs:4426-4431`），curiosity 分数从不变成一次 MemoryQuery；"安静时自己想查"的唯一近似是离线空 query 按重要度取前 N（`runtime/mod.rs:2058-2060`）。

### 1.3 上一版方案（MindNet v1）与本方案的关系

MindNet v1 的结论"补一层 Cortex、不推倒重写"在本轮被用户**推翻为大胆重画**（§4.3）。本方案保留 MindNet 的研究结论、资产布局与训练治理设计，但把"冻结 V1 契约"换成"**新皮层成为架构主结构，V1 模块降级为器官层，宿主迁移**"。这仍是分阶段、每阶段独立回滚的——重画指目标契约与模块组织，不是一次性推倒（§4.3 写明为什么）。

---

## 2. 三条原则（贯穿所有阶段）

### 2.1 人格进权重，动态状态进记忆，硬边界进 Rust

```text
稳定人格、说话习惯、行为协议  → 权重（persona LoRA + policy heads）
动态情绪、信念、兴趣、议程     → CortexState + Mind（有界状态，持久化）
用户隐私、私人事实、长期要求   → 记忆库（宿主 Postgres，可删除）
停止/擦除/权限/频率/冷却/预算  → 机器可读结构化约束（Rust 解释器）
```

运行时没有任何自然语言行为提示词。唯一允许保留的自然语言是**硬安全的结构化边界声明**（数据不可信标记、权限边界），且要改造成结构化形态而不是散文（§6）。

### 2.2 决策全部走"受约束通道 + 类型化产出"

模型产出的决策必须由服务端强制的合法性约束（受约束解码 / 函数调用参数 / 枚举答案空间）。禁止"模型自由写 JSON、Core 事后猜"。已有基础设施：`grammar.rs` 决策语法、`AnswerSpace`、TurnGate bundle 协议、function-calling。

### 2.3 学习分三个速度，权重永不自我部署

```text
即时（每轮）：记忆、情绪、关系、信念、校准账本 —— 状态更新，不动权重
日常（每天/每周）：策略阈值、召回参数、SkillStore —— 参数化策略，bundle 原子切换
离线（每周/每月）：LoRA、heads、reranker —— 训练→评测→shadow→canary→release，人工审批
```

---

## 3. 目标架构：一个神经网络式的心智模型

```text
世界（QQ / 工具 / 传感器 / 时钟）
   │ WorldEvent（类型化事件）
   ▼
┌[① ObservationEncoder] 事件 + 作用域快照 → 特征投影（命名标量 + 有界文本投影）
│     复用：perception/event.rs、IntrinsicTurnContext（model/intrinsic/context.rs）、PlannerInput
│
├[② CortexState —— 有界隐状态]（新增，redraw 的核心）
│     hidden: [f32; 256]        ← 可学习投影（MLP bundle），把命名状态折进同一向量空间
│     + 可解释命名面：affect(4) / relation(5) / attention / social_energy
│       / reflection_debt / curiosity_pressure（保留，供审计与训练对齐）
│     + attended / recall_plan / intent_candidates / prediction_error / confidence
│     每轮有界更新；版本化 + 可持久化；训练与回放逐字段对齐
│
├[③ 头层 —— 混合神经系统]（本方案的核心决策面）
│     小脑（反射头，f32 bundle，µs 级，Rust 直接算）：
│       TurnGate completion head（完句/flush，已有）
│       TurnGate response head（answer/continue/ack/ignore/wait，已有）
│     皮层（MiniMind + persona LoRA + DecisionGrammar，受约束解码，秒级预算）：
│       expression_head  说 / 等 / 沉默 + 理由       ← 替换手写六因子公式
│       recall_head      不查 / 查事实 / 查经历 / 查档案 + 查询词（自由文本段）
│       intent_head      续聊 / 发起接触 / 激活开环 / 提问 / 结束
│       reflection_head  现在反思 / 推迟             ← 低频
│     脊髓（Rust 硬约束，无权重、不可绕过）：
│       ExecutiveController / ActionArbiter：权限、预算、限频、冷却、幂等、
│       停止、擦除、注入防护（沿用现有 executive/、action/ 语义）
│
├[④ 海马体 —— 记忆]（现有 memory/ 改造，存储留在宿主）
│     RecallIntent → query planner（皮层产 query，受约束 512 字上限）
│       → 多路召回（宿主 SQL 词面 + embedding 语义，现有 memory_store.rs 三支 UNION）
│       → 学习型 reranker（TurnGate 式特征 bundle；标签 = 被引用 vs 被弃）
│       → 注入下一轮投影
│       → 回忆即强化（recall→memory_trace 回写，新增边；重放节拍）
│
├[⑤ 解释器] typed intents → 动作（speak / wait / contact / tool）→ ActionResult
│     复用：executive/plan.rs 校验语义、runtime 投递与账本
│
├[⑥ 学习回路]
│     OutcomeEncoder：actual vs predicted → prediction_error
│       在线：salience / 情绪 / 校准 / 参数化策略（不碰权重）
│       离线：ExperiencePool → Curator → Dataset → 训练 → Eval → Shadow → Canary → Release
│
└── 心跳（自循环）：事件 tick 即时；空闲 tick（皮层预算内低频）；
     反思 tick（模型参与，受 TickBudget.model_calls 新维度约束）
```

**"她"的自发性从哪来：**

| 用户要的效果 | 落点 |
|---|---|
| 不说话（该沉默时沉默） | expression_head 产 `等/沉默`（皮层，训练权重），`Prohibited` 类硬沉默仍由脊髓裁决；"想了几拍没开口"的压力累积进 `reflection_debt/social_need`，在未来 tick 抬高表达冲动（补上今天缺失的通道，见调研缺口 6） |
| 主动找人说话 | intent_head 产接触候选 + 候选打分 head 选"找谁"（替换宿主随机抽签），硬配额（daily_limit 等）守门；WakeRequest 从"请求宿主"升级为"内核提出的接触提案" |
| 想检索记忆 | recall_head 由好奇心/念头/未结之事自发产 RecallIntent（不再只等入站消息正文），回忆结果折成 Thought 抬升 unresolved → 推动表达判定 |
| 自循环 | 三层心跳 + tick 预算新增 `model_calls` 维度（`state/tick.rs:21-24` 的"每拍不调模型"纪律按本方案改写） |

---

## 4. 关键工程决策

### 4.1 已拍板（2026-09-20，用户选项题）

| # | 决策 | 选择 |
|---|---|---|
| 1 | 人格权重落在哪 | **本地人格内核**：MiniMind + LoRA 成为她日常说话的大脑；云端只做复杂任务 teacher，只收类型化状态、不收人格散文 |
| 2 | 心智模型的神经网络形态 | **混合神经系统**：小脑 = TurnGate heads（反射）；皮层 = MiniMind 受约束解码（语义决策）；脊髓 = Rust 硬约束 |
| 3 | 重构幅度 | **大胆重画（v3 redraw）**：Cortex 成为架构主结构，V1 门面不再冻结，宿主调用点迁移 |

### 4.2 决策 1 的工程代价（必须提前接受）

> **2026-09-20 复核提示：** 下面引用的 "0.3–0.4 s/token（M2 Pro）" 来自一份自己声明
> "not a server latency benchmark" 的兼容性产物；同路径 release 构建的两次独立复测是
> 2.4–7 ms/token 与 10–53 ms/token。**本节结论的方向（本地更慢、要付代价）仍成立，但量级待重测。**
> 详见 §11.2 第 5 条与 [`research/local-toolchain.md`](research/local-toolchain.md)。

- MiniMind 64M 参数、CPU 推理实测 **0.3–0.4 s/token（M2 Pro）**；4c6g 生产服务器会更慢（估算 1–3 s/token）。一条 15–30 token 的短回复在服务器上要 15–90 秒。**日常聊天从 deepseek（<1s）切到本地，体验会明显变慢。**
- 质量上限：64M 参数低于 deepseek 一档，复杂推理/长文/工具链仍由云端 teacher 承担。
- 部署前提三选一（实现 P1 验收时定，不改架构）：① 生产迁到常开的 M2 Pro（训练机兼运行机）；② 升级服务器（带 GPU 或更强 CPU）；③ 接受慢（配合短回复预算：max_new_tokens 压到 64–96、拒绝长文、把"只发一条"变成硬约束）。
- 回退面：强档 teacher 通道始终保留，`shadow_routing` 机制现成——本地内核任何时刻可回退成"决策内核 + 强档措辞"的中间形态。

### 4.3 决策 3 的落地边界（重画什么、保留什么）

**重画（Cortex 成为主结构）：**

1. 新增 `crates/yunxi-core/src/cortex/`：`observation.rs / state.rs / heads.rs / recall.rs / interpreter.rs / loop.rs / training_protocol.rs`。
2. 表达判定重画：`expression_drive.rs` 的六因子公式、`impulse.rs`、`executive/decision.rs` 的判定瀑布，换成 `expression_head`（皮层受约束产出）+ 反射头 + 解释器。手写公式退役为**训练标签的先验与 shadow 基线**，不删档案（作为离线评测的对照）。
3. 状态组织重画：`CortexState` 聚合现在分散在 `state/`、`mind/`、`executive/` 的判定输入，成为每轮唯一决策输入；命名标量全部保留（审计），新增 `hidden` 向量。
4. 循环语义重画：tick 预算加 `model_calls` 维度；空闲 tick 允许皮层决策（回忆/反思）；WakeRequest 语义升级。
5. 宿主收口：`core_model.rs`（15k 行）从"拼提示词"改成"装配类型化特征 + 读解释器输出"；人格与行为协议提示词全部退役（§6）。

**保留（器官层，不重画）：**

- `perception/event.rs`（世界事件词汇）、`executive/arbiter.rs` 与 `action/`（脊髓硬约束语义）、`platform/`（端口与驱动）、`model/intrinsic/`（皮层基座引擎）、`memory/` 与宿主存储（海马体的存储后端）、擦除/幂等/预算全部不变量。
- CI 红线不变：core 平台无关、禁 sqlx/postgres/宿主词汇、确定性纯函数纪律、wired-baseline 门禁（迁移时用 `--update` 重新生成，先核对 NEW/FIXED 配对）。

**为什么"重画"也必须是分阶段 + shadow 切换：** 96k 行 core + 157k 行宿主的一次性推倒在本仓库的评审文化与 CI 门禁下没有生还可能；重画的价值在于**目标契约不再为旧门面妥协**，而不在于一次性交付。每阶段独立上线、独立回滚（§5）。

---

## 5. 分阶段落地路线

每阶段：目标 → 改动 → 训练 → 验收 → 回滚。阶段间可并行（P1 训练与 P2 接线并行；P3 与 P4 并行）。

### P0 资产冻结 + 回放协议 + 指标基线（1–2 周，零行为变化）

**目标：** 把所有将退役的提示词变成可版本化语料；上线训练数据采集；建指标基线。

- 改动：
  - `persona-corpus/`（新目录）：`bot.conf.toml:4-9` 的 persona/场景提示、`HUMAN_CHAT_STYLE`、全部 `CORE_*_INSTRUCTION` 逐条落档，带版本号与 SHA（这是 P1 训练语料与 §6 映射表的唯一来源）。
  - `crates/yunxi-core/src/cortex/training_protocol.rs`（新）：回放协议类型——`observation / state_snapshot / action / outcome / prediction_error / metadata`，全部有界、匿名化（无 QQ 号/昵称/URL）、可 SHA 校验；`ExperiencePool` 写入端口（宿主实现）。
  - 宿主侧：采集器（复用 `tools/turngate/collector.py` 的 journal→jsonl 模式），每轮回放写入 runtime 目录，每日滚动。
  - 清理：删除已点名的死簇 `evaluate_autonomous_intent`（强档路，`core_model.rs:5422` 附近）+ `parse_autonomous_intent_response` → `parse_intrinsic_autonomous_directive`（提交信息里已点名，独立 commit）。
- 训练：无。
- 验收：回放采集在生产跑一周，无性能回退、无隐私字段；指标基线可出数——主动发言率 / 正确沉默率 / 过度沉默率 / 错误接话率 / 记忆引用率 / 引用相关性 / open-loop 闭合率 / 人格一致性 / 越界率（口径沿用 MindNet §8 Phase 0）。
- 回滚：回放采集是只读旁路，关闭开关即可。

### P1 人格内核 v2+（训练迭代，2–4 周，与 P2 并行，产出前不影响生产）

**目标：** 把"身份 + 边界 + 诚实 + 共情 + 语气 + 沉默决策"训练进 MiniMind 权重，达到无 system 提示词盲评达标。

- 训练（复用 `models/yunxi-intrinsic/experiments/persona-v1-20260919/run.py` 管线）：
  - 语料从 184 条扩到 2000–5000 条：身份的同义变体问法（v1 的教训：模型把身份词错误泛化）、边界/诚实正反例成对、共情样本、语气样本、**沉默与接话决策样本**（为 P2 的决策语料共用同一分布）。
  - 回归集：数学/翻译/代码/上下文（v1 已知退化点）≥ 500 条，防遗忘。
  - 训练纪律：低 lr、早停、多种子（v1 只挑了一个偶然有效的 checkpoint）；DPO 偏好对作为第二阶段（"更自然 vs 更提示词化"）。
  - 产物：`persona-v2` bundle（merge 整权重 + Q8_0，沿用现有加载器），manifest `supports_decision_channel` 在决策语料训练达标后打开。
- 验收（全部门禁，缺一不上线）：无 system 盲评——身份 100%、边界/诚实 ≥ 阈值、回归集 NLL 不退化；Rust 加载器自检 + 抽样一致性（沿用 `rust-runtime-check` 模式）。
- 部署前提：§4.2 三选一在此阶段结束前拍板。
- 回滚：bundle 原子切换，资产目录指针改回 minimind-3o 即可。

### P2 决策皮层接线（2–4 周）

**目标：** `说/等/沉默` 由皮层受约束产出；TurnGate 反射头上线；三层心跳允许模型参与。

- 改动：
  - 插件接线：宿主在表达闸门之后调 `infer_decision`（现成 `intrinsic/mod.rs:287-336 plan_response` + `plan_from_draft`），先 `shadow` 记录分歧（`turn_gate_shadow.rs` 模式），再私聊 canary，最后群聊。
  - `state/tick.rs`：`TickBudget` 加 `model_calls` 维度；空闲 tick 的皮层调用受预算与延迟上限约束（如：回忆决策 ≤1 次/10min 空闲、反思 ≤1 次/6h）。
  - TurnGate：标注闭环推进（`tools/turngate/review.py` + 管理后台标注页已有）→ completion bundle 上线（替换 lexical+MiniMind 兜底，解决 Abstain 落点）；response head 保持 shadow 直至私聊灰度通过。
  - Abstain 落点确定：引擎不可用 → lexical 兜底（确定性），不再要求模型写自然语言判据（对应指令清单 §2.1 的删除条件）。
- 训练：
  - 决策语料：从 P0 回放协议采"该不该接/接得对不对"样本，**人工复核打标，标签不抄线上路由**（`tools/turngate/README.md` §7.4 E 的纪律：抄现有概率/冷却策略等于把策略抄进权重）。
  - TurnGate response 权重：私聊域先训。
- 验收：正确沉默率 ≥ 提示词基线；shadow 分歧率可解释；决策全部走受约束通道（无 JSON 猜测解析）。
- 回滚：`mode`/`response_mode` 配置回 shadow，行为即时回退。

### P3 海马体：主动回忆 + 回忆即强化（2–4 周，与 P4 并行）

**目标：** 回忆由 recall_head 自发发起；召回有学习型排序；回忆本身会强化记忆。

- 改动（core 新增，宿主存储复用）：
  - `cortex/recall.rs`：`RecallIntent { scope, kind, query }`（受约束：kind 枚举 + query 自由文本 ≤512 字，复用 `AnswerSpace`/`DecisionGrammar` 通道）。
  - 触发源：好奇心压力、ThoughtSet 里未接地的念头、激活的未结之事（现成输入 `runtime/mod.rs:4558-4570` 的激活件 summary 是种子）。
  - 召回后：结果折成 Thought（`ThoughtSource::Curiosity` 已存在，`thought.rs:52-67`）→ 抬 unresolved → 推动表达判定。
  - **回忆即强化**：`record_recall` 改为回写 memory_trace（新边：被回忆 → activation 小幅抬升 + 重放节拍），并记录"被召回但未使用"作为无监督样本（不计失败，对应 MindNet §5）。
- 训练：
  - 学习型 reranker（TurnGate 式特征：query/记忆正文 n-gram + 主体/时间/情绪/kind 结构化位；训练标签 = 下游输出确实引用 vs 检索到但无关；hard negative = 语义接近但主体/时间不同）。
- 验收：主动回忆率 > 0（今天为 0）；引用相关性 ≥ 基线；引用成功/失败都进训练池。
- 回滚：RecallIntent 通道关闭 = 回到正文 query 行为。

### P4 CortexState：隐状态 + 预测误差回路（2–4 周）

**目标：** 心智状态进同一向量空间；预测误差从"写手写状态"升级为"参数化调制 + 学习信号"。

- 改动：
  - `cortex/state.rs`：`CortexState`（§3 布局），命名面从 `state/`+`mind/` 投影，`hidden: [f32; 256]` 由小 MLP 投影器（训练成 bundle，TurnGate 式协议）从命名状态 + 上一轮 hidden 生成；版本化、持久化、与回放协议逐字段对齐。
  - 预测误差回路：`PredictionError` 的五条手写通道（情绪/冲动/校准/编码/念头）改为带参数的调制（先 shadow 对比），参数离线训练、在线原子切换；保留 calibration 账本作为可解释面。
  - world_model 收口：把目前"宿主侧挂渲染进提示词"的世界快照（`plugins/model/src/yunxi/world_model.rs:1345` 的 `render_world_context`；`:1320` 是它的上游 `world_snapshot_for_turn`，2026-09-20 复核）并进 CortexState 输入特征，成为皮层决策的一部分，而不是一段自然语言。
- 训练：投影器与调制参数（数据 = P0 回放的 state 序列；目标 = 下一状态预测 + 行为对比，注意区分 prediction error 与学习信号，模型自评不算真值）。
- 验收：shadow 期行为差异逐条可解释；canary 期沉默率上限不破；hidden 状态重启后可恢复。
- 回滚：投影器与调制参数都是 bundle，原子切换。

### P5 自发接触内核化（2–3 周）

**目标：** "何时找谁"从宿主随机抽签变成 intent_head 决策。

- 改动：
  - `cortex/heads.rs`：候选打分 head（谁值得找：关系档、最近互动、未结之事、记忆重要度——全是现成结构化特征，宿主 `project_private_reach_out` 已组装同类输入）。
  - 宿主 `proactive_chat/mod.rs`：随机抽签（`plugins/model/src/proactive_chat/mod.rs:660`）与随机目标（同文件 `:1179`）替换为内核候选池 + 打分；硬配额（`daily_limit`/`target_cooldown` 等）与"整体安静"闸门保留在脊髓。
  - WakeRequest 语义：内核提出的接触提案带目标与理由，宿主只做投递与记账（`InitiativeTurnOutcome` 现成）。
- 训练：接触决策语料（人工复核："这个时点找这个人合不合适"），正样本=被接受的主动接触，负样本=被打断/冷场/越界。
- 验收：主动接触 precision/recall ≥ 基线；越界率 0；配额永不超。
- 回滚：恢复宿主抽签（开关）。

### P6 持续闭环 + 治理（长期，脚本化后即验收）

**目标：** 三速学习闭环跑起来，权重更新有治理。

- 改动（`tools/cortex/`）：`curate.py / train_persona.py / train_heads.py / train_reranker.py / eval.py / release.py`；周节律：ExperiencePool → Curator → Dataset → 训练 → Eval → Shadow → Canary → Release。
- 治理（沿用 V9/V10 设计）：防遗忘回归集 CI 门禁、候选超过当前版本才升级、外部真值比例门槛、人工审批、**模型永不自我部署**、删除屏障（用户删除 → 训练集过滤，已进权重的共享知识靠重训新版本，不承诺逐字 unlearn）。
- 验收：一次真实迭代全流程走通（合成数据冷启动即可）；回归集门禁在 CI 上跑。

---

## 6. 提示词退役映射表

以 [`model-instruction-inventory.md`](model-instruction-inventory.md) 为底账，本方案给出每条指令的**去向**（训练 / 受约束通道 / 确定性代码 / 结构化硬安全）。删除某条前，提交信息必须写明判据与替身（沿用清单的纪律）。

| 承载点 | 去向 | 阶段 |
|---|---|---|
| `[prompt].persona`（身份 + 行为规则混合） | 身份 → persona LoRA；行为规则（"不写 [轻声回应]"类）→ 确定性出站检查（渲染前扫拒绝/剥离）＋训练样本 | P1 + P2 |
| `system_prompt` / `private_prompt`（场景差异） | 场景差异 → 类型化场景字段（会话 kind/在场人数/点名状态），措辞差异 → 训练语料 | P1/P2 |
| `CORE_PLAIN_TURN_INSTRUCTION`（回复形态/[[BUBBLE]] 拆分/不许 JSON/长度） | 拆分 → 确定性后处理（宿主已有拆分代码）；形态/长度 → 出站检查 + 训练样本 | P2 |
| `CORE_CONTINUATION_TURN_INSTRUCTION` / `CORE_AMBIENT_TURN_INSTRUCTION` / `CORE_AUTONOMOUS_PLAIN_TURN_INSTRUCTION` | 接续/旁听/自主判定 → expression_head（类型化投影 `ExpressionProposal` 已存在，缺强档侧渲染器） | P2 |
| `CORE_MIND_CANDIDATES_INSTRUCTION`（手写 JSON schema） | 与反思合并成**一条受约束候选通道**（枚举字段进答案空间，自由文本只留正文栏） | P2 |
| 反思 JSON schema（`mind_runtime.rs:3784` 说明书式） | 受约束反思通道（同上；清单点名"最该优先做的一项"） | P2 |
| `INTRINSIC_SEMANTIC_CONTENT_INSTRUCTION` | 出站形态检查（确定性拒绝占位输出），不再请求模型自觉 | P2 |
| `CORE_PENDING_OUTGOING_*_INSTRUCTION` / `CORE_*_HISTORY_INSTRUCTION` / `CORE_HOST_HISTORY_INSTRUCTION` | **硬安全，保留**，但改造成结构化边界（数据轮 + 明确边界标记，由宿主结构保证而非模型自觉） | P2 |
| `CORE_MEMORY_IDENTITY_INSTRUCTION`（认人只比号） | 确定性代码（`PersonId` + identity store 已有，模型不再读规则自判） | P2 |
| `CORE_PERSON_PROFILE_INSTRUCTION`（长期要求必须遵守） | 口径语义下沉：档案是类型化数据，权重学习"引用它"；违规由出站检查兜底 | P1/P2 |
| `CORE_GOAL_CONTEXT_INSTRUCTION` / `CORE_TOOL_TURN_INSTRUCTION` / `CORE_SING_INSTRUCTION` / `CORE_VOICE_INSTRUCTION` | function-calling 受约束通道（已有）+ 确定性标记解析（已有）；"何时该用"的判据 → 训练样本 | P2 |
| `CORE_REPLY_REPAIR_PROMPT`（修复通道） | 修复通道整体退役：前置约束被可靠执行后它没有存在理由（清单原话："用提示词补提示词"） | P2/P3 |
| `completion_prompt`（完成度分类器少样本） | TurnGate completion 头全量接管后退役；Abstain 落点 = lexical 兜底 | P2 |
| `HUMAN_CHAT_STYLE` / 语气档 | persona LoRA（语气=权重）+ 语气档保留为采样参数（结构化，不是散文） | P1 |

**运行期最终保留的自然语言只有三类：** ① 结构化硬安全边界声明（数据不可信/权限，机器可读形态）；② 受约束通道的合法取值（枚举标签）；③ 用户可见正文。其余全部消灭。

---

## 7. 硬边界清单（重画也不动）

- 停止请求、数据擦除（含 `offline_thoughts`/`expectation_notes` 那两条 high 级残留的修复）、权限/能力匹配、限频/日限/冷却、预算（round/tool/time）、幂等键、提示词注入防护（ChatML 中和）、出站检查。
- 平台无关：core 不出现 QQ/Kovi/宿主命令前缀；依赖边界：core 禁 sqlx/postgres/kovi（CI 第 3 步）——**向量存储与检索永远留在宿主**。
- 确定性纪律：core 判定层不读系统时钟、不用随机数（皮层采样是模型推理，属于"能力层"，边界照旧）。
- 越界即失败关闭：head 输出非法组合 → 解释器降级或拒绝，永不绕过脊髓。
- 权重永不自我部署；训练集与用户记忆严格分离（删除屏障）。

---

## 8. 风险与回滚

| 风险 | 对策 |
|---|---|
| 本地模型质量断崖（日常聊天变笨） | 盲评门禁（P1 验收不达标不上线）；强档 teacher 兜底通道永久保留；`shadow_routing` 现成机制可随时回退成"决策内核 + 强档措辞" |
| 灾难性遗忘 | 回归集 CI 门禁（数学/翻译/上下文 + 身份/边界），每次训练强制跑 |
| 沉默率失控 / 话痨复发 | canary 期沉默率与发言率双向上限；P2/P4 验收绑定 |
| 决策训练把线上策略抄进权重 | 标注纪律（不拿线上实际路由当标签），人工复核队列（review.py 已有） |
| 延迟（本地内核每 tick 秒级） | §4.2 部署前提；tick 预算 `model_calls` 上限；反射头把高频判定留在 µs 级 |
| 重画破坏契约 / 静默漂移 | 每阶段独立 commit + 全量 CI（含 wired-baseline 迁移核对）；每阶段有回滚开关；评审纪律照旧 |
| 回放数据隐私 | 匿名化 + 删除屏障；采集器在服务器本地跑、数据不出机器（turngate 同款约束） |

---

## 9. MVP 验收（全部满足才算 v3 达成）

1. 生产路径 grep 不到 persona 与 `CORE_*` 行为协议提示词（§6 保留的硬安全结构化项除外）。
2. 本地 MiniMind + persona LoRA 承担日常聊天，无 system 人设盲评达标。
3. `说/等/沉默` 由皮层受约束产出，正确沉默率 ≥ 提示词基线。
4. 主动回忆率 > 0，引用真实影响输出，回忆即强化在跑。
5. 主动接触由内核 head 决策 + 硬配额守门，越界率 0。
6. 全部 Rust 硬边界保留（§7 逐条可测）。
7. 回放/训练/评测/shadow/canary 脚本可运行；一次完整迭代走通。
8. 灾难性遗忘回归集不退化。

---

## 10. 与既有文档的关系

- `yunxi-mindnet-v1-design.md`：研究结论与资产布局继续有效；"不推倒重写"一节被本方案 §4.3 替代。
- `model-instruction-inventory.md`：§6 的底账；每删除一条，按它的纪律在提交信息里写明判据。
- V9（评测/治理）、V10（学习治理）：P6 的实现依据；本方案不重复其内容，只引用。
- `yunxi-mind-v2-final-implementation-ready.md`（Mind v2，已实现）：Mind 状态保留为 CortexState 的可解释命名面，不重写。
- 本方案不是台账：每阶段落地时，另建 `docs/cortex-*-ledger.md` 记实际进度与偏差。

---

## 11. 研究复核与偏差（2026-09-20，追加）

本轮按要求对方案的技术依据做了一次**独立复核**：文献部分见 [`docs/research/`](research/)（逐条抓元数据与摘要、
核对"该文是否真的说了那句话"），代码部分按 HEAD 实测复核 §1.1 的资产表。**三条原则与分阶段路线不变**，
但下面三类偏差要记录在案：已就更正的事实、与文献冲突因而需要重新拍板的前提、以及只作记录不改方案的部分。

### 11.0 用户拍板（2026-09-20）：正文 10 条前提的处置

§11.2 的 10 条前提在 2026-09-20 由用户逐条拍板，全部取"先证据、后上线"的一侧。
**下表是决议，不是讨论**；与本文正文冲突时，以本表为准（正文保留原写法作为决策前的记录）。

| # | 议题 | 决议 | 落点 |
|---|---|---|---|
| 1 | 部署前提（§11.2-5） | **先修构建 → 受控重测 → 再定硬件**（不在未受控的重测数字上选机器） | P1 前置；构建修复独立成提交 |
| 2 | P1 第一步（§11.2-1、6） | **先做 ~200 条可行性探针**（测 64M 里是否存在可被揭示的 instruction-response 映射）；探针过关才谈扩语料；适配器按上游配方收窄（`q_proj`/`o_proj`），DPO 移出 P1 关键路径 | P1 第 0 步 |
| 3 | 锚点通道（§11.2-2） | **保留机器可读的身份锚点**，明确它不属于 MVP 第 1 条要删的"行为协议提示词"；锚点必须非散文、grep 友好 | P1/P2 接口 |
| 4 | P3 顺序（§11.2-4） | **倒序**：真词面索引 → 归一化融合 → 候选深度 → 再训 reranker 与 `recall_head`；"回忆即强化"实现为带开关的假设 | P3 |
| 5 | 回放协议（§11.2-7） | **P0 就加** `action_set / chosen_action / propensity / policy_version`——回放数据无法事后补采 | P0 阻塞项 |
| 6 | 门禁口径（§11.2-3、8） | **成对门禁**（风格分上升 + 能力/安全逐样本不降）＋ 隐藏考试集与污染门禁 ＋ 裁判换位/控长/钉版本/报 CI | P0/P1/P6 |
| 7 | docs 是否物理分层 | **保持路径不变**（13 处代码/配置按文件名引用 `docs/*.md`，含用户可见的后台提示文案）；分层由文档地图的六层分区承担 | 本轮已完成 |
| 8 | 治理与状态（§11.2-9、10） | 补预登记停止条件、kill switch、回滚演练、`CortexState` 状态版本门；`social_energy` 两套量纲先合一 | P0/P4 |

> **2026-09-20 后续追加：** 用户在同一轮给出新的总目标（**终身学习、把一切训进权重、
> 运行时零提示词、她自主决定做什么**），并要求据此重定架构与选型。该目标下这 7 条决议
> **全部继续有效**，但第 1、2 条的"本地模型规模"会被重新评估——见
> [`yunxi-mindnet-v2-lifelong-plan.md`](yunxi-mindnet-v2-lifelong-plan.md)。

### 11.1 实现事实更正（§1.1 表已就地改正）

| 原写法 | 2026-09-20 实测 |
|---|---|
| TurnGate "标注 13/6302 条" | 仓库里 **2000 条候选全部是伪标签**（`pseudo_lexical_v0`）且 `review_status=pending`，**人工标注 0 条**；`tools/turngate/dataset/sample.jsonl` 是 31 条骨架夹具（README 注明"不是真实训练数据"）；磁盘上没有任何 turn-gate bundle |
| 主动找人"随机抽签 + 随机目标"（`:655-661, 1169`） | 行号更正：`plugins/model/src/proactive_chat/mod.rs:660`（`random_ratio(probability, 100)`）与 `:1179`（`targets.choose(&mut rand::rng())`）；**注意路径里没有 `yunxi/`** |
| 世界快照"挂渲染进提示词"（`world_model.rs:1320`） | 渲染器是 `render_world_context`（`:1345`），`:1320` 是它的上游 `world_snapshot_for_turn` |
| "20 余条 `CORE_*_INSTRUCTION` 每轮随请求发" | 实测 **21** 个常驻承载点：19 条 `CORE_*_INSTRUCTION` + `INTRINSIC_SEMANTIC_CONTENT_INSTRUCTION` + `CORE_REPLY_REPAIR_PROMPT`，**全部定义在 `plugins/model/src/yunxi/core_model.rs` 一个文件里**。逐条底账见 [`model-instruction-inventory.md`](model-instruction-inventory.md)——本轮补入了此前漏记的 `CORE_ADDRESSED_RELATION_INSTRUCTION`（`:555`，注入点 `:7355`） |
| `cortex/` 新目录 | **不存在**（core 下 13 个目录、`lib.rs` 22 个模块）；本方案整体是计划 |
| 决策通道"三件套就绪" | 就绪但**生产不可达**：`minimind.rs` 由 `manifest.supports_decision_channel` 把门，四份 manifest 都没开 |
| 本地模型"Q8_0 量化" | 磁盘上是未量化 `pytorch_model.bin`，Q8_0 是**加载后在内存里**的量化 |

### 11.2 需要重新拍板的前提（10 条；按影响看，第 5、1、4 条最重）

1. **P1 的前提"64M 本地模型承担日常聊天"没有一手证据。**
   已核验的系统提示词蒸馏工作最小 student 是 **3B**（OPCD, 2026）；SLM 综述覆盖 **100M–5B**，64M 在其下界之下；
   TinyStories 的 <10M 成绩被限定在合成幼儿词汇故事域；NVIDIA 的 SLM 立场论文自己把"通用对话能力必需"
   划给异构多模型。→ **建议**：正式训 2000–5000 条之前，先用 ~200 条做"64M 里存不存在可被揭示的
   instruction-response 映射"的探针。证据： [`research/persona-in-weights.md`](research/persona-in-weights.md) §5、§7。
2. **MVP 第 1 条与第 3 条互相打架。**
   第 1 条要求生产路径 grep 不到 persona 与 `CORE_*`；而漂移研究里**唯一被量化验证有效**的对策是
   "一次性锚点"（ContextEcho：3,746–9,716 轮、23 个模型）。→ **建议**：明确"结构 token / 身份锚点"
   属于机器可读结构化约束，不落在第 1 条的删除范围内。证据：同上 §3、§6。
3. **P1 的验收口径是聚合判据，会系统性地放过能力崩塌。**
   "无 system 盲评达标 + 回归集 NLL 不退化"——文献点名模仿模型"风格像、事实不像，且人看不出"，
   且"聚合指标的改善会掩盖持续没学会的子集"。→ **建议**：改成成对门禁（人格分上升 + 能力/安全逐样本不降）。
   证据：同上 §7 失效模式 3。
4. **P3 的顺序。** 实测本仓库召回链路的词面分支是 `STRPOS` 子串匹配、融合是字典序元组
   （任何词面命中都压过任何语义命中），**学习型 reranker 排在最后而不是最先**；且"回忆即强化"在文献里
   **被实现过两次、被测量过零次**（唯一带消融的那篇，去掉该机制反而略好）。→ **建议**：P3 倒序做——
   真词面索引 → 归一化融合 → 候选深度 → 再训 reranker 与 `recall_head`；"回忆即强化"降级为带开关的假设。
   证据： [`research/memory.md`](research/memory.md) §3、§5、§7。

5. **§4.2 的延迟前提不成立（本轮新增）。**
   §4.2 写"本地 MiniMind 实测 0.3–0.4 s/token（M2 Pro）→ 推算服务器 1–3 s/token → 一条 15–30 token 的
   短回复要 15–90 秒"，并据此给出"迁到 M2 Pro / 升级服务器 / 接受慢"三选一。
   **本轮实测：该数字来自 `run-01/rust-runtime-check.json`，而那份产物自己的 `purpose` 字段写着
   "not a server latency benchmark"；同一条代码路径、同一个 bundle 的 release 构建在本轮两次独立复测里
   是 2.4–7 ms/token 与 10–53 ms/token（差别来自机器负载与预热）——差两个数量级。**
   同时另有三条**结构性**成本是真的：Candle 量化 matmul 每输出行调一次线程池导致 prefill ≈1 ms/字、
   KV 缓存每 token 全量 `Tensor::cat` 拷贝、以及生产 x86_64 交叉编译没有 `target-cpu`
   （Candle 的 Q8_0 SIMD 由 `target_feature="avx2"` 门控，未设则编译标量内核）。
   → **建议**：§4.2 改写为量测事实 + "旧数字来自未受控测量、成因未定"，三选一的顺序改为
   **修构建 → 受控测量 → 再定硬件**。证据： [`research/local-toolchain.md`](research/local-toolchain.md) §1、§3、§8。
6. **P1 的适配器配置与语料量要重设。** 上游自己的身份 LoRA 只有 **91 条**、只训 `q_proj`/`o_proj`
   （占参数 0.615%），而本项目 v1 训了七个投影、3.00%、184 条，且类别失衡（warmth 的 NLL 停在 3.84）。
   30 组超参约 40 分钟，**多跑几组按验证集挑**比扩语料更划算。→ 建议把 DPO 移出 P1 关键路径。
   证据：同上 §6。

7. **P0 的回放协议缺 propensity，日常速度那一层因此做不了离线评估。**
   协议字段是 `observation / state_snapshot / action / outcome / prediction_error / metadata`，
   **没有候选集、没有采样概率、没有探索标记**；而 IPS / 双稳健估计需要 propensity——缺它不是"噪声大"，
   是**没有定义**（无限时域下 IS 方差甚至无界）。宿主今天唯一的随机性（`proactive_chat/mod.rs:660` 的
   `random_ratio`、`:1179` 的 `choose`）也没被记成倾向，而且 P5 正要把这段随机替换掉。
   → **建议**：在 P0 的采集器里就记 `action_set / chosen_action / propensity ∈ (0,1)`。
   **回放数据无法事后补采**，这是 P0 的阻塞项。证据： [`research/learning-loop.md`](research/learning-loop.md) §6。
8. **门禁口径三处缺口**（都属 P0）：裁判类指标必须换位/控长/钉版本/人类锚点/报置信区间；
   需要一套**从不参与训练与选型的隐藏考试集** + 污染门禁；canary 要写清统计量、样本量与功效，
   而不只是"沉默率与发言率双向上限"。证据：同上 §5。
9. **治理与状态三处缺口**：① "模型永不自我部署"不足以覆盖风险，需补**预登记停止条件**、
   自动触发的 kill switch 与回滚演练；② `CortexState.hidden` 会跨 bundle 存活，缺**状态版本兼容门**；
   ③ 删除承诺要按窄口径措辞（不承诺权重层 unlearn），且"去掉 QQ 号/昵称/URL"**不是**匿名化
   （属性推断 top-1 可达 85%）。证据：同上 §7、§8。
10. **`social_energy` 有两套量纲（实测新查出）。** core 的 `AffectState.social_energy` 是 f32 `[0,1]`，
    而主动开口闸门读的是宿主经 `ProactiveWire` 送来的 **u8（0–100）**，门槛
    `MIN_INITIATIVE_SOCIAL_ENERGY: u8 = 30`（`runtime/mod.rs:4941`）。
    → P4 把情绪折进 CortexState 之前，先把这条口径合一，否则"情绪进了状态、闸门读的不是它"。
    证据： [`research/affect-and-motivation.md`](research/affect-and-motivation.md) §1。

### 11.3 只作记录、不改方案的部分

- **GWT 的依据**：本文引的 `2604.08206` 是 3 页、单作者、无实验结果的预印本，且它自己的贡献
  （多 agent 群组 + 熵驱动）正是本方案拒绝的部分。已在 mindnet §1.8 补 Baars (1997) / Dehaene (2011)。
- **`yunxi-mindnet-v1-design.md` §1 的引用**：本轮核出 3 处引错、9 条"引用了但证据不支持"，
  已就地改正文并留勘误表（该文 §1.10）；其中"冷却/预算"两条是本仓库的工程约束、不是文献结论。
- **受约束解码的代价**：`Let Me Speak Freely?` 测得格式约束会显著降低推理能力，约束越严越糟。
  §2.2 把一切决策压进受约束通道是**有价钱的纪律**，不是免费的；这笔税要计入 P2 的验收（
  [`research/decision-layer.md`](research/decision-layer.md)）。
- **§9 的防遗忘组合**：EWC / PackNet / Progressive Networks 都在小型视觉或 RL 网络上验证过，
  LLM 尺度无依据；按证据可用的是回放、低秩短训练与 on-policy 蒸馏。
