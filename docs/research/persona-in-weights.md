# 研究依据：人格能不能进权重（P1 的文献复核）

> **状态：** 研究依据 · 2026-09-20 · 文献逐条核验；只回答"证据支持什么"，不含本仓库实现声明

**这份文档回答什么：** Cortex v3 的 P1 要把人格从运行时提示词迁进权重（MiniMind 64M + persona
LoRA + 决策语料）。本文核验这条路线在文献里的**真实边界**：它在哪里被证明过、哪些结论被过度引用、
以及按证据看哪几处最可能失败。

**与设计文档的分工：** 本文只给证据与置信度；要改的工程决策写在
[`yunxi-cortex-v3-landing-plan.md`](../yunxi-cortex-v3-landing-plan.md)（并在 §11 标注"待拍板"）。
两边不一致时，以本文的证据为准、以设计文档的决策为准，**不允许两边各说一套**。

---

## 0. 一句话结论

文献**支持**"短的自然语言行为指令可以蒸馏进权重，大部分行为可保留"，但**全部已核验的成功案例都在
≥1.3B 参数、且多为窄行为**（安全、拒答、格式、推理轨迹）。文献**不支持**两件事：在 64M 参数上做
同样的事；以及"把提示词全部删掉、靠权重独自支撑长期人格"不会退化。人格漂移是 2024→2026 被独立
复现多次的**部署期**现象，而文献给出的**唯一被量化验证有效的缓解手段是"加锚点"，不是"去提示词"**。

---

## 1. 结论速览

| # | 计划依赖的论断 | 文献怎么说 | 置信度 | 工程后果 |
|---|---|---|---|---|
| C1 | 提示词承载的行为可以蒸馏进权重 | 支持（有条件的）：[2112.00861](https://arxiv.org/abs/2112.00861) §2.1 提出 context distillation，"behaves similarly to prompting"；[2209.15189](https://arxiv.org/abs/2209.15189) 把它一般化 | 高 | 技术路线本身成立，不必重新论证 |
| C2 | 去掉提示词后行为**完整**保留 | 不支持"完整"：2112.00861 原文有 "a small degradation from distillation"，且完整提示词仍 "slightly preferred" | 高 | 验收口径只能写"退化 ≤ 阈值"，不能写"达标即等价" |
| C3 | 蒸馏在**小模型**上同样有效 | 无证据、且证据指向相反：2112.00861 明说小模型上 "more difficult to evaluate"；唯一直接做 system prompt distillation 的 [2602.12275](https://arxiv.org/abs/2602.12275) 最小 student 是 **3B**；[2104.08691](https://arxiv.org/abs/2104.08691) 的条件是 "as models exceed billions of parameters" | 高 | **64M 是文献空白区**：先做可行性探针，再谈 2000–5000 条语料的正式训练 |
| C4 | LoRA 能承载一致人格 / 说话风格 | 支持（间接）：[2310.00746](https://arxiv.org/abs/2310.00746) 微调显著提升角色扮演；[2606.14695](https://arxiv.org/abs/2606.14695) 人格只依赖模型容量的一小部分 | 中 | 方向可行，但没有"LoRA 承载人格"的直接实验，只有两条间接证据 |
| C5 | LoRA 忘得少，所以更安全 | 部分支持、有重大例外：[2405.09673](https://arxiv.org/abs/2405.09673) 代码域成立（0.509 vs 0.414），**数学域 "LoRA with r=256 forgets nearly as much as full finetuning"**，对话混合域（Tülu-v2-mix）两者持平 | 高 | "LoRA 防遗忘"是**域相关**的，不能拿代码/数学结论外推人格 |
| C6 | 微调只改风格，不破坏安全与基础能力 | 明确反驳：[2310.03693](https://arxiv.org/abs/2310.03693) 用 10 条样本、<0.20 美元即可削弱安全护栏，且"善意常用数据集也会无意削弱安全对齐" | 高 | 回归集必须**训练前**就建好；人格语料属于"benign"，不豁免 |
| C7 | 64M 本地模型能承担日常聊天 | 不支持：[2506.02153](https://arxiv.org/abs/2506.02153) 自己划出边界——"general-purpose conversational abilities are essential" 时应用异构多模型；[2305.07759](https://arxiv.org/abs/2305.07759) 的 <10M 能力被限定在合成幼儿词汇故事域 | 高 | MVP 第 2 条是整个计划风险最高的一条，且与文献方向相反 |
| C8 | 可以做到运行时零自然语言条件 | 部分支持：[2409.14254](https://arxiv.org/abs/2409.14254) 表明"只训回答、不训指令"也能得到指令跟随；但结构信号不可省（见 §5） | 中 | "零散文"可能可行，"零结构信号"不可行 |
| C9 | 人格一致性盲评门禁足以守住质量 | 不足以守住：[2305.15717](https://arxiv.org/abs/2305.15717) 模仿模型"模仿风格而非事实性"，且差距"may slip past human raters"；[2407.18416](https://arxiv.org/abs/2407.18416) 人格分与能力不同向 | 高 | 门禁必须**成对**：人格分上升 + 能力/安全绝对下限不降 |

---

## 2. 上下文蒸馏：真实边界比二手转述保守得多

**起源是 [2112.00861](https://arxiv.org/abs/2112.00861)（Askell et al., 2021），第 2.1 节标题即
"Context Distillation"。** 它蒸馏的是一个短 HHH 提示词，损失是让学生模型（**不加提示词**）的分布去
匹配原模型（**加提示词**）的分布，训练数据取自预训练分布——**不是**"用人格对话语料做 SFT"。
本项目走的是后一条（[2209.15189](https://arxiv.org/abs/2209.15189) / [2407.06023](https://arxiv.org/abs/2407.06023) 一路），
引 2112.00861 时必须说清这个区别。

原文对效果的描述（逐字）：

- "For many but not all of our evaluations context distillation performs about as well as prompting."
  —— **for many but not all**，原文明说有例外。
- "It appears that contractors interacting with our models observe a small degradation from distillation."
- "Models with the full HHH prompt seem to be slightly preferred over those with a shorter prompt or context distillation."
- "The larger reduction in toxicity emerges at **12B** parameters."

**对本项目最致命的一句原文：**

> "These results suggest that prompting-based alignment interventions may have more dramatic effects as
> models scale and may be **more difficult to evaluate for smaller models**."

**常被引错的一句：** "it might be interesting to apply context distillation iteratively, which one might
liken to loading the model with a long-term memory or pseudo-identity." —— 这是**设想**，不是结果。
把它当作"人格可以烙进权重"的依据属于过度引用。

**同方向的负面/竞争结果（必须一起读）：**

| 工作 | 结论 |
|---|---|
| [2409.01930](https://arxiv.org/abs/2409.01930) | 上下文蒸馏的域外泛化优于 ICL，但 "does not achieve the performance levels of FT" |
| [2602.21103](https://arxiv.org/abs/2602.21103) Prompt-Level Distillation（ACL 2026 Industry） | 同一年、同一问题，选择把教师推理模式整理成 **system prompt 里的显式指令**，Gemma-3 4B 上 StereoSet Macro F1 57%→90% |
| [2603.15666](https://arxiv.org/abs/2603.15666) Compiled Memory | "without fine-tuning, RAG, or human intervention. Memory is distillation, not storage; delivery is instruction rewriting, not context injection" |
| [2305.15717](https://arxiv.org/abs/2305.15717) The False Promise of Imitating Proprietary LLMs | 模仿模型补不上能力差距，却足以骗过人评——**这一条直接命中"用历史回复当风格教师 + 盲评"的组合** |

**含义：** 2026 年"把行为迁移进系统"存在一条强竞争路线——**保留指令、改为结构化与可重写**。
本项目的目标（运行时零人格散文）不必等同于"消灭一切条件信号"，但要正面回答：为什么选权重而不是
选重写指令。

---

## 3. 人格会漂移，而且解药是锚点

| 工作 | 量级 | 结论 |
|---|---|---|
| [2402.10962](https://arxiv.org/abs/2402.10962)（COLM 2024） | LLaMA2-chat-70B、GPT-3.5 | "significant instruction drift within **eight rounds** of conversations"；归因于长交换中的注意力衰减 |
| [2605.24279](https://arxiv.org/abs/2605.24279) ContextEcho | 真实会话 **3,746–9,716 轮、23 个前沿模型**（**域是长时代码会话**，不是陪伴聊天——迁移到本项目属类比，级别要标明） | 漂移跨厂商普遍存在；会话内压缩不能可靠重置；**"a single-shot anchor restores the trained register across measured targets"** |
| [2601.10387](https://arxiv.org/abs/2601.10387) The Assistant Axis | persona 激活方向 | 漂移由 "conversations demanding meta-reflection on the model's processes" 与 "emotionally vulnerable users" 驱动——**正是陪伴型机器人的主场景** |
| [2605.09863](https://arxiv.org/abs/2605.09863) | 生产 coding agent | "forget user-specified constraints, slip into mistakes the user already flagged, and confabulate prior agreements" |

**两条对本项目结论性最强的观察：**

1. **漂移不是"提示词不够强"造成的**——上述全部证据都是**已经在权重里有人格**的模型在漂移。
2. **被量化验证有效的对策是锚点**，而 MVP 第 1 条（生产路径 grep 不到 persona 与 `CORE_*_*INSTRUCTION`）
   恰好把锚点也一起删了。**替代品是什么，设计文档必须正面回答。**

另有一条关于训练目标本身的证据：[2601.12639](https://arxiv.org/abs/2601.12639) 指出
监督微调与偏好优化 "tightly couple capability gains to increased adversarial vulnerability and persona
drift"，而 "objectives that constrain learning signals -- especially **ORPO and KL-regularization** --
substantially mitigate both"。P1 计划里的 **SFT → DPO 两段式正是被点名的那两项**。

---

## 4. 灾难性遗忘：LoRA 不是护身符，聚合指标不是门禁

- **LoRA vs 全参是域相关的**（[2405.09673](https://arxiv.org/abs/2405.09673)，Llama-2-7B）：代码域
  LoRA 保持更好（IFT 0.509 vs 全参 0.414）；数学域 "LoRA with r=256 forgets nearly as much as full
  finetuning"；对话混合域 §4.4 标题即 "LoRA is on par with full finetuning"。
- **安全对齐尤其脆弱**：[2310.03693](https://arxiv.org/abs/2310.03693)（10 条样本、<0.20 美元削弱护栏；
  善意数据也会无意削弱）；[2310.20624](https://arxiv.org/abs/2310.20624)（<200 美元、单卡撤销
  Llama-2-Chat 7B/13B/70B 的安全训练）；[2406.05946](https://arxiv.org/abs/2406.05946)（安全对齐
  "adapts a model's generative distribution primarily over only its very first few output tokens"）。
- **有效的缓解手段**（按证据强度）：on-policy 蒸馏（[2602.12275](https://arxiv.org/abs/2602.12275) §4.5
  标题即 "On-Policy Context Distillation Mitigates Forgetting"）、合成回放
  （[2403.01244](https://arxiv.org/abs/2403.01244)）、LoRA 权重投影到安全子空间
  （[2405.16833](https://arxiv.org/abs/2405.16833) Safe LoRA，training-free）、约束型目标函数
  （ORPO / KL 正则，[2601.12639](https://arxiv.org/abs/2601.12639)）、低秩 + 短训练。

**最容易被忽略的一条：** [2604.10079](https://arxiv.org/abs/2604.10079)（ACL 2026）发现
"even after convergence, models often fail to correctly reproduce a subset of their own supervised
training data"，且 "improvements in **aggregate metrics** can mask persistent unlearned subsets"。
→ **"回归集 NLL 不退化"是聚合判据，按这篇的结论它测不出子集崩塌**；门禁要逐样本、要成对。

---

## 5. 64M 这一档：没有任何一手证据支持"日常聊天"

| 参照 | 规模 | 与本项目的关系 |
|---|---|---|
| [2305.07759](https://arxiv.org/abs/2305.07759) TinyStories | <10M | 能流畅，但数据是**合成幼儿词汇故事**；论文自定位为 "low-resource or specialized domains" |
| [2409.15790](https://arxiv.org/abs/2409.15790) SLM survey | 覆盖 **100M–5B** | 64M **在综述下界之下** |
| [2306.11644](https://arxiv.org/abs/2306.11644) / [2404.14219](https://arxiv.org/abs/2404.14219) phi 系列 | 350M / 1.3B / 3.8B | 最小数据点也是 64M 的 5.5 倍 |
| [2402.14905](https://arxiv.org/abs/2402.14905) MobileLLM | 125M / 350M | 在**结构化 API 调用**上接近 7B；不是闲聊证据 |
| [2506.02153](https://arxiv.org/abs/2506.02153) NVIDIA SLM 立场论文 | — | 适用域是"窄、重复、可枚举的 agentic 调用"，且它自己写明通用对话场景应上异构多模型 |
| [2407.18416](https://arxiv.org/abs/2407.18416) PersonaGym | 10 个模型 | "increased model size and complexity do not necessarily enhance persona agent capabilities"——**人格分与能力分不同向**，人格基准不能兼作能力门禁 |
| [2401.01275](https://arxiv.org/abs/2401.01275) CharacterEval | — | 中文角色扮演上中文模型可胜 GPT-4：**领域专精能压过规模**，这是正面证据 |

**本项目所用模型的实际规格**（读 `models/yunxi-intrinsic/minimind-3o/config.json` 得到）：
`hidden_size=768`、`num_hidden_layers=8`、`intermediate_size=2432`、`vocab_size=**6400**`、
GQA 8/4、`max_position_embeddings=32768`，按标准结构推算 **≈63.9M**，与上游所称 "Dense ~64M" 一致。
上游 MiniMind 的公开技术报告（[2605.03937](https://arxiv.org/abs/2605.03937)）通篇是语音–文本一致性指标，
**不含开放域对话质量评测**。

两个由数字直接推出的工程含义（**推论，不是文献结论**）：

1. `vocab_size=6400` 意味着常见中文词会被切成多个 token，**"一条 15–30 token 的短回复"这个延迟估算
   需要实测**：跑一次 tokenizer 数一条典型群聊回复的 token 数即可，十分钟的确定性检查。
2. 64M + 6400 词表这一档在**开放域多人格对话**上的表现，目前找不到任何可引用的一手证据。

---

## 6. "零提示词"的最小可用条件

| 证据 | 含义 |
|---|---|
| [2409.14254](https://arxiv.org/abs/2409.14254) | "instruction-response pairs are not necessary: training solely on responses … yields instruction following"——**同时是支持与警告**：该机制的解释是"预训练模型里已存在指令–回答映射，微调只是把它揭示出来"。64M/6400 词表的模型里**到底有没有这张映射表，是本项目最该先测的事** |
| [2309.17453](https://arxiv.org/abs/2309.17453) Attention Sinks | 序列开头的 token 承担**结构性**职能（"strong attention scores towards initial tokens as a 'sink' even if they are not semantically important"）→ **保留 BOS / 角色 token / 固定前缀是结构性必需，不是"残留提示词"** |
| [2104.08691](https://arxiv.org/abs/2104.08691) Prompt Tuning | 学习型软提示可替代离散提示词，但成立条件是 "as models exceed **billions** of parameters" |
| [2408.02442](https://arxiv.org/abs/2408.02442) Let Me Speak Freely? | "a significant decline in LLMs reasoning abilities under format restrictions"，约束越严退化越大 → **受约束通道是有价钱的纪律，不是免费的**（本项目 §2.2 把一切决策都压进受约束通道，这笔税要写进设计文档） |

**结论：**"运行时没有自然语言行为提示词"是可达成的目标；"没有任何条件信号"不是。最小集合是
**结构 token + 类型化状态/工具 schema/枚举标签**，长期会话另加**一次性锚点**。设计文档需要把
"结构 token / 锚点"明确归入"机器可读结构化约束"，否则 MVP 第 1 条会与第 3 条的沉默率/漂移指标互相打架。

---

## 7. 三处最可能出错的地方

### 失效模式 1：把大模型上验证过的蒸馏搬到 64M（20–60 倍外推）

证据链：2112.00861 的有效区间 12B 且自陈小模型难评估 → 2602.12275 最小 student 3B → 2409.01930
"does not achieve the performance levels of FT" → 2104.08691 的"十亿参数"门槛 → SLM survey 覆盖
100M 起 → 2405.09673 的结论本身来自 7B。
**后果：** MVP 第 1 条（grep 不到提示词）轻松通过，第 2 条（本地模型承担日常聊天）难以通过，
而两条在验收表里并列 → 最可能是"技术验收通过、产品体验崩塌"。
**最小成本对冲：** 正式训练 2000–5000 条之前，先用 **~200 条**数据训一个 LoRA，只测一件事——
64M 里到底存不存在可被揭示的 instruction-response 映射。几天可完成，失败即改结论。

### 失效模式 2：删掉提示词 = 删掉唯一被量化验证有效的漂移对策

证据链：2402.10962（8 轮内漂移）→ 2605.24279（数千轮、23 模型，锚点有效）→ 2601.10387（漂移触发
条件正是陪伴场景）→ 2601.12639（SFT/DPO 耦合漂移）→ 2605.09863（生产 agent 的漂移表现）。
**后果：** 权重人格**不免疫**漂移；删掉锚点只会让漂移更快出现，而**慢速漂移在 2–4 周的 shadow/canary
里测不出来**（量级是数千轮）。
**最小成本对冲：** 保留一个**非散文、机器可读、grep 友好**的锚点通道（固定身份 token 序列或结构化
身份字段），并在设计文档里明确它不属于"行为协议提示词"。

### 失效模式 3：门禁测的是"像不像她"，而不是"还是不是她"

证据链：2305.15717（风格像、事实不像、人看不出）→ 2604.10079（聚合指标掩盖未学会子集）→
2310.03693（善意语料也削弱安全）→ 2407.18416（人格分与能力不同向）→ 2405.09673（遗忘域相关）。
**后果：** P1 会以"她说话更像芸汐了"通过全部人评门禁，同时悄悄丢掉"诚实"——而"诚实"正是 P1 自己
点名要训进去的目标之一，它与"像"是两个方向。
**最小成本对冲：** 门禁成对——(a) 风格/人格分**上升**，(b) 能力与安全的**绝对下限不降**，且 (b) 逐样本；
训练期就介入的手段（安全子空间投影、KL 正则/ORPO）比事后回归集更早生效。

---

## 8. 尚未核验 / 必须谨慎引用

- **OPCD（2602.12275）的数值表**：抓不到完整结果表，本文只引用其任务定义与"最小 student 3B"这一事实。
- **phi 系列的污染指控**：只找到署名技术博客（Pratyush Maini），**非同行评审**；本文只把它列为
  "存在争议"，不作为证据。
- **MiniMind 上游能力**：其技术报告是语音–文本一致性，**没有开放域对话评测**；"64M 能日常聊天"
  在本轮没有任何一手来源，本文按"无证据"处理。
- **2605.24279 / 2601.10387 / 2601.12639 / 2606.14695 / 2604.10079 等 2026 年论文**：元数据与摘要
  已核验存在且标题匹配；但其**全文数值**未逐条复核，引用时以摘要级结论为限。
- **词表 6400 对中文文本的实际影响**：本文只给出"需要实测"的推论，未做实测。

---

## 9. 对设计文档的接口

以下三条**改动的是 P1 的验收与手段，属于需要拍板的口径**，本文只列出证据与建议，不在设计文档里
替用户决定：

1. **先探针、后正式训练**：把 `~200 条 LoRA 可行性探针`（测 instruction-response 映射是否存在）
   作为 P1 的第 0 步，失败即重新评估"本地内核承担日常聊天"这一目标。
2. **验收成对**：把"无 system 盲评达标"改成"人格分上升 **且** 能力/安全逐样本不降"两组门禁；
   `NLL 不退化` 单独不足以放行（2604.10079）。
3. **保留锚点通道**：为长期会话保留一个机器可读的身份锚点，并明确它在 MVP 第 1 条的 grep 判据之外；
   否则第 1 条与第 3 条会互相打架。
