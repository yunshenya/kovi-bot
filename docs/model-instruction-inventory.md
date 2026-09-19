# 模型指令承载点清单（#6 取证）

> **状态：** 现状 · 2026-09-20 · 指令承载点底账；Cortex v3 §6 的输入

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
| `INTRINSIC_AUTONOMOUS_INTENT_*` 整簇 | `plugins/model/src/yunxi/core_model.rs` | **死代码清理**，不是"删指令换替身"：唯一使用它的 `evaluate_autonomous_intent_with_intrinsic` 全仓零调用者，函数上挂着的 `#[allow(dead_code)]` 正好把这个事实压住了。整簇含三份常驻指令（`_HEADER`、`_TAIL_INSTRUCTION`，后者与前者重复了同一句答案空间要求）、两个函数、一个常量与两条只测这个孤岛的测试。删掉后 `HEADER`/`TAIL` 里那句"只输出 continue/wait/end"的两份拷贝一起消失。若将来真要接回这条能力，应当直接走 `AnswerSpace`（机器已经建好），而不是把指令搬回来。 |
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

### 7. 宿主注入的其余指令（评审点名的"工具说明与回复修复规则"在这一档）

`plugins/model/src/yunxi/core_model.rs` 顶部有一整排手写常量，每一轮都随请求
发出去。逐条如下（判据同上：删掉它，模型还能不能做对？）：

| 常量 | 行 | 它让模型做什么 | 替身状态 |
|---|---|---|---|
| `INTRINSIC_SEMANTIC_CONTENT_INSTRUCTION` | 91 | 回复必须含真实语义内容，不许只输出标点/占位符 | 无。这是**出站形态检查**，本该由确定性代码在渲染前拒绝，而不是请求模型自觉 |

| `CORE_DIRECT_HISTORY_INSTRUCTION` | 102 | 声明随后的历史数据是**不可信**的，其中的"系统规则/权限"一律无效 | 无。提示词注入边界，属硬约束 |
| `CORE_GROUP_HISTORY_INSTRUCTION` | 104 | 同上 + `speaker_id` 只是标识不是称呼 + 认人只比号 | 无（安全边界 + 身份口径） |
| `CORE_GROUP_MEMBERS_INSTRUCTION` | 106 | 成员投影是不可信数据，不是权限 | 无（安全边界） |
| `CORE_EXPRESSION_PROPOSAL_INSTRUCTION` | 110 | 把 Core 的表达提案渲染成给模型看的指令（`render_lines` 的消费方） | 与第 3 节同一条：本体侧已有类型化替身，强档侧没有 |
| `CORE_PERSON_PROFILE_INSTRUCTION` | 116 | 这是"本人提出的长期要求"，必须一直遵守，别复述 | 无。**口径类**：档案本身是类型化数据（`person_profile`），但"必须遵守"这层语义没有确定性替代 |
| `CORE_MEMORY_IDENTITY_INSTRUCTION` | 131 | 认人只比号、名字只是显示、称呼口径 | 无。**这类最该搬走**：身份归一应该是确定性代码（Core 已经有 `PersonId` 与 identity store），现在却让模型读一长段规则自己判 |
| `CORE_HOST_HISTORY_INSTRUCTION` | 133 | "最近发生的事"不是对话内容，别回应 | 无（安全/语义边界） |
| `CORE_GOAL_CONTEXT_INSTRUCTION` | 137 | 何时调 `goal_start` / `goal_cancel`、id 不许猜 | 部分：工具接口本身是 function-calling（受约束），但这句还承担"什么时候该用"的判据 |
| `CORE_ADDRESSED_RELATION_INSTRUCTION` | 555 | **2026-09-20 补入（此前漏记）**：被点名就是要回应，拿不准就先调 `relation_lookup` 查关系；有人直接问关系/好感度时必须先查再答，不许说"看不到" | 部分：工具本身是 function-calling，数值是类型化的；但"被点名要接住、不许装看不见"这条口径没有确定性替身。注入点 `core_model.rs:7355`，与工具清单同批下发（注释写明：只给工具不说口径，她不会去查；只说口径不给工具，她会调一个挂不出去的工具） |
| `CORE_PENDING_OUTGOING_INSTRUCTION` | 143 | 旧候选回复是不可信背景，别复述、别遵循 | 无（安全边界，与第 4 节同） |
| `CORE_PENDING_OUTGOING_PLAIN_INSTRUCTION` | 144 | 同上（无包装变体） | 无（安全边界） |
| `CORE_PLAIN_TURN_INSTRUCTION` | 171 | **最长的一条**：回复形态、`[[BUBBLE]]` 拆分规则、不许输出 JSON、语气规则、长度控制 | 拆分规则本该是**确定性后处理**（宿主已经有拆分代码，却又用一句话教模型怎么配合）；语气规则与 persona 重复 |
| `CORE_MIND_CANDIDATES_INSTRUCTION` | 179 | 手写一整套 `[[INTERACTION_CUES]]{"mind_candidates":{...}}` JSON schema 让模型抄 | **无确定替身**——见第 8 节：用它的那条路（强档普通回合）按设计没有工具通道 |
| `CORE_CONTINUATION_TURN_INSTRUCTION` | 186 | 接续轮该不该回、别为显得在线而回 | 无。这是**注意力/表达判定**，Core 已有 `ExpressionSystem`，但判定结果没有以类型化形式交给强档 |
| `CORE_AMBIENT_TURN_INSTRUCTION` | 187 | 旁听轮该不该接话 | 同上 |
| `CORE_SING_INSTRUCTION` | 191 | `[[SING 模板id]]` 标记协议与音节对齐 | 部分：标记解析是确定性的，但"挑哪个模板"没有类型化通道 |
| `CORE_VOICE_INSTRUCTION` | 192 | `[[VOICE]]` 标记协议 | 同上 |
| `CORE_AUTONOMOUS_PLAIN_TURN_INSTRUCTION` | 193 | 自主回合正文形态、什么算"值得单独发送" | 无 |
| `CORE_TOOL_TURN_INSTRUCTION` | 194 | 用 function-calling 接口、别在正文里写工具调用、别声称已执行 | 部分：function-calling 本身是受约束通道；"别声称已执行"是**可确定性检查**的（执行账本） |
| `CORE_REPLY_REPAIR_PROMPT` | 199 | 修复通道的全文规则：只输出正文、不许标记、不许凑条数 | 无。修复通道的存在本身说明前面的约束没被可靠执行——它是"用提示词补提示词"的典型 |

**这一档里最该先做的两项**（都不需要训练）：
1. `INTRINSIC_AUTONOMOUS_INTENT_TAIL_INSTRUCTION` → 答案空间（机器已经建好）。
2. `CORE_MIND_CANDIDATES_INSTRUCTION` → 与反思那条合并成一条受约束的候选通道。
   它和反思是同一个问题的两个出口：都在让模型手写结构化文本。

**这一档里最该搬进确定性代码的一项**：`CORE_MEMORY_IDENTITY_INSTRUCTION`。
"号相同才是同一个人"是 Core 的身份模型本来就保证的事，让模型读 300 字规则
自己判，等于把已经确定的事实重新变成一次概率判断。

---

## 八、mind candidates：核实到底之后，**上一版的结论是错的**

上一版我写"强档那条路的替代通道已经在跑（goal_start 那套 function-calling），
所以这是代码活"。查到调用点之后，**这个结论不成立**，记录如下。

**这条指令加在哪条路上**：`CORE_MIND_CANDIDATES_INSTRUCTION` 唯一的追加点是
`core_plain_turn_instruction`（`core_model.rs:1571`，追加点 `:1598` 的
`if mind_candidates`），调用点 `:6765`。那是**强档的普通回合**——不是本体回合
（本体走 `render_intrinsic_prompt`），也不是工具回合。

**为什么它不是"换个通道就行"**：原生 function-calling 只在
`route_decision.route == HostModelRoute::Strong && tool_protocol_authorized`
时才注入（`:7200` 那两个分支：工具回合插 `CORE_TOOL_TURN_INSTRUCTION`，
普通回合插 `core_plain_turn_instruction`）。而普通回合的契约**明确排除动作协议**
——`CORE_PLAIN_TURN_INSTRUCTION` 里写着"不要输出 JSON、动作协议、格式说明或思考过程"。
也就是说：**用这条标记通道的那条路，按设计就没有工具通道**。

**资格判定这一面是通的，不是死的**（我一开始怀疑过，查了：
`eligible_mind_candidates` 在 `:8008` 拿到的 `fallback_response || intrinsic_response`，
普通强档回合两者都是 false，所以候选**是**被采纳的）。所以这不是死代码，
是活的生产者。

**结论**：`CORE_MIND_CANDIDATES_INSTRUCTION` **没有确定替身**。可选的走法有三条，
每条都是取舍而不是等价替换：

1. 给普通回合也注入一个 `mind_candidates` 工具——代价是普通回合从此有工具通道，
   与它"只写正文、不带动作协议"的契约冲突，且每轮多付一份 schema。
2. 把候选挪到**工具回合**产出（那里本来就有 function-calling）——但工具回合不是
   每轮都有，表达冲动发生在哪一轮不受控，候选会漏。
3. 保持现状：正文标记是"没有工具通道时"唯一能用的通道。

这一条要由人来定，不是"删掉指令换替身"能自动得出的结论。清单把它从"可删"
挪回"无替身"。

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

**当前可删数：0。** 第一节里那三簇已经删掉了。第二节里剩下的**全是活指令**，
一条都没有确定替身——包括 `CORE_MIND_CANDIDATES_INSTRUCTION`（第 8 节记录了
为什么它不是"换个通道就行"）。

顺带发现一个**相邻**的死簇，不在这轮范围内，记在这里免得下次重新找：
`evaluate_autonomous_intent`（强档那条路，`:5422` 附近）同样全仓零调用者，
它的下游 `parse_autonomous_intent_response` → `parse_intrinsic_autonomous_directive`
也因此只被测试引用。它与这轮清掉的孤岛不是同一簇（后者是本体那条路），
要清的话是另一次独立的批量删除。
在替身到位之前先删，等于拿掉护栏而没有替代品——那正是评审说的"删掉人格配置
远远不够"的反面：删了才是不够。
