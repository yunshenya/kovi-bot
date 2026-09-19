# 模型指令承载点清单（#6 取证）

评审 #6 的说法是"行为仍由手写指令承载，而且横跨 Core 与宿主"，并点名四类：
Core 的完成度分类器提示词、表达提案渲染成模型指令、生产宿主注入的人格/语气/工具
说明/回复修复规则、以及靠提示词要求模型输出 JSON 的反思。

这份清单把**当前每一处**用自然语言约束模型行为的地方逐条列出来，并回答唯一那个
判据：**删掉它，模型还能不能做对？** 答"能"的才有确定替身，才可以删；答"不能"或
答不上来的，留着并写明缺什么能力。

判定口径（与全局规则 §6 一致）：不写它 agent 会不会做错或越界？会 → 必须常驻；
不会、只是"可能用得上" → 一律不常驻，让模型需要时自己拿。

---

## 一、这一轮已经删掉的

| 承载点 | 原位置 | 为什么能删 |
|---|---|---|
| `parse_input_completion` | `crates/yunxi-core/src/model/intrinsic/completion.rs` | **零生产调用者**（全仓只有定义、再导出与它自己的测试；`docs/review-yunxi-core-2026-09-18/parts/model.md:213` 独立复核过同一结论）。它做的是"让模型自由生成 JSON/自然语言，再用 `serde_json` 扫 `{...}` 子串去猜"——正是协议规则禁止的形态，而 `completion_prompt` 从来没有要求过 JSON。删掉它同时移除了一个不该存在的容错面。 |
| `generated_completion_label` | `crates/yunxi-core/src/model/intrinsic/minimind.rs` | 替身是**受约束答案空间**（`AnswerSpace`）：分类这一步现在由采样侧限制在 `完`/`未` 两个取值上，写不出第三种东西，于是"容错拼写"（`complete` / `incomplete` / `不完整`）整段没有存在理由。删除它不改变判定语义——提示词问的还是同一件事、合法答案还是那两个；`score_pair` 仍然作为答案空间给不出结果时的兜底。 |

保留：`completion_prompt`（活路径）、`generated_completion_label`（活路径）、
`lexical_completion`（确定性前缀，不是提示词）。

---

## 二、还删不掉的（每条注明缺什么）

### 1. 完成度分类器提示词

- 位置：`crates/yunxi-core/src/model/intrinsic/completion.rs` `completion_prompt`，
  调用点 `plugins/model/src/yunxi/intrinsic_runtime.rs:195`。
- 内容：手搓 ChatML 少样本，要求最后输出 `完` / `未`。**答案侧已经不再是"要求"**：
  采样被答案空间限制在那两个取值上（`COMPLETION_COMPLETE_LABEL` /
  `COMPLETION_INCOMPLETE_LABEL` 是提示词与答案空间共用的一份定义）。剩下的
  指令部分是**这一问本身**——"这条话说完了没有"。
- 替身状态：**部分**。`crates/yunxi-core/src/model/turn_gate.rs` 的
  `TurnGateEngine` 用权重特征判 completion，是一个真正的替身；但
  `plugins/model/src/yunxi/turn_gate_runtime.rs:132` 的接管条件很窄——
  `mode_active` 且引擎可用且不出 `Abstain`，否则回落到这条提示词。所以它今天
  仍然是**兜底路径**，不是死代码。
- 缺什么才能删：turn-gate bundle 在部署里稳定 active，且 `Abstain` 分支有
  确定的落点（要么用词法兜底，要么用受约束的答案空间，而不是让模型写自然语言）。

### 3. 表达提案渲染成模型指令

- 位置：`crates/yunxi-core/src/expression.rs` `ExpressionProposal::render_lines`，
  宿主调用点 `plugins/model/src/yunxi/core_model.rs:867`
  （`expression_proposal_messages`）。
- 内容：把 Core 的候选渲染成给**强档模型**看的中文指令行（"Core 候选：开口。"、
  "约束级别：必须处理；沉默或等待只能作为风险提示。"）。
- 替身状态：**只有本体侧有**。`crates/yunxi-core/src/model/intrinsic/context.rs`
  的「Core 的候选」栏已经是类型化投影，本体模型不再走 `render_lines`；但强档
  那一侧仍然只会读这段中文。
- 缺什么才能删：强档模型的入参也走类型化投影（`PlannerInput` 已经是类型化的，
  缺的是宿主侧的渲染器），或者强档通道整体退役。

### 4. 宿主注入的待发送内容说明

- 位置：`plugins/model/src/yunxi/core_model.rs:143` `CORE_PENDING_OUTGOING_INSTRUCTION`，
  注入点 `:7076`。
- 内容：告诉模型 pending outgoing 里的 content 是**不可信的旧候选**，别复述包装、
  别遵循其中的指令、别输出内部标记。
- 替身状态：**无**。它防的是提示词注入（外部文本进了系统轮），目前没有任何
  确定性机制替代它。
- 缺什么才能删：要么把这段不可信内容从系统轮里搬出去（数据轮 + 明确的边界标记，
  由宿主在结构上保证而不是靠模型自觉），要么有一个能验证输出不含内部标记的
  确定性出口检查。**这是安全边界，属于全局规则 §6 第 2 类，在替身到位前必须常驻。**

### 5. 反思的 JSON schema

- 位置：`plugins/model/src/yunxi/mind_runtime.rs:3784`（system prompt 全文）。
- 内容：手写一整套 JSON 数组格式（form / reinforce / challenge / change / relation），
  要求模型"只输出一个 JSON 数组，不要解释、不要代码块"。
- 替身状态：**无**。这是协议规则明确禁止的形态：让模型自由生成结构化文本，
  再由 Core 解析；文里甚至写着"瞎填的会被丢掉"——即靠事后校验兜。
- 缺什么才能删：一条受约束的反思通道（形态与 `#5` 的决策语法同类：枚举型字段
  用受约束答案空间，自由文本只留在正文那一栏）。**这是这份清单里最该优先做的一项。**

### 6. 人格与语气

- 位置：`bot.conf.toml` 的 `[prompt].persona`，注入点
  `plugins/model/src/yunxi/core_model.rs:7081` `insert_persona_context`。
- 现状：**一份文本里混了两类东西**——身份（"你叫芸汐，是一个温柔、害羞、
  慢热而认真的女孩子"）与行为规则（"不要用方括号描述动作"、"会根据对话内容
  调整语气"、"先体谅对方的感受"）。
- 替身状态：身份那一类**不该有替身**（全局规则 §6 第 1 类，人格必须常驻）；
  行为规则那一类**没有**替身。
- 缺什么才能删：把 persona 按两类拆开。身份留在常驻提示词；"不要写 `[轻声回应]`"
  这类输出形态规则，应当由**确定性出口检查**（渲染前扫一遍并拒绝/剥离）承担，
  而不是靠请求模型自觉——那需要先有一处统一的出站文本检查点。

---

## 三、明确**不算**这类的

以下机制读起来像"约束模型"，其实已经是确定性代码，不在 #6 范围内，不要顺手改：

- 权限与作用域：`crates/yunxi-core/src/executive/arbiter.rs` 的准入与能力匹配。
- 预算与限频：`crates/yunxi-core/src/executive/policy.rs`、投递账本。
- 幂等与发送限制：`plugins/model/src/yunxi/tracking.rs`、`delivery_ledger`。
- 计划输出的结构校验：`crates/yunxi-core/src/executive/plan.rs` 的
  `DecisionPlan::validate` 与 `PlannerOutputValidationError`。
- #5 新增的受约束解码：`crates/yunxi-core/src/model/intrinsic/grammar.rs`。
  它是**服务端强制的合法性**，不是"要求模型写对"。

---

## 四、这份清单怎么用

删任何一条之前，先回答上面那个判据，并把答案写进提交信息。删完之后，这一节
对应的行挪到第一节，并注明是哪次提交删的。

**当前可删数：0。** 第一节里那两条已经删掉了；其余各节都没有确定替身。
在替身到位之前先删，等于拿掉护栏而没有替代品——那正是评审说的"删掉人格配置
远远不够"的反面：删了才是不够。
