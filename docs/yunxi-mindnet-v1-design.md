# Yunxi MindNet v1：终身学习型人格核心设计

**日期：** 2026-09-20

**状态：** 研究依据 · 2026-09-20 · 未实施：研究结论有效、实施策略由 yunxi-cortex-v3-landing-plan.md 取代；文献复核见 docs/research/

**目标：** 把人格、行为协议和自主决策从运行时提示词迁移到模型权重与受治理策略头，把记忆从被动检索改成主动回忆，把任务能力沉淀成可复用技能，并让系统形成一个可学习、可评测、可回滚的终身自循环。

**结论：** 当前 `yunxi-core` 不推倒重写，而是在现有感知、Mind、Executive、表达闸门、ActionArbiter 和模型 Fabric 之上补一层 `Cortex`。

> **后续拍板（2026-09-20）：** 本文的研究结论、资产布局与训练治理继续有效；但
> “冻结 V1 契约、只补一层 Cortex”的实施策略已被
> [`yunxi-cortex-v3-landing-plan.md`](yunxi-cortex-v3-landing-plan.md) 取代：
> v3 把新皮层设为架构主结构，V1 模块降级为器官层并迁移宿主。实施顺序、阶段和验收
> 一律以 v3 为准。

**与现有文档的关系：** 文档地图见 [`docs/README.md`](README.md)；当前实现边界见
[`yunxi-core-boundary.md`](yunxi-core-boundary.md)，抽象收口见
[`core-abstractions-ledger.md`](core-abstractions-ledger.md)，指令承载点清单见
[`model-instruction-inventory.md`](model-instruction-inventory.md)，TurnGate 现状见
[`yunxi-turngate-design.md`](yunxi-turngate-design.md)。本设计只提出下一阶段的架构和迁移顺序，
不会改写既有历史设计文档。

## 1. 研究知识库

### 1.1 认知与 agent 架构

- CoALA，`Cognitive Architectures for Language Agents`（TMLR 2024）：https://arxiv.org/abs/2309.02427
  给出工作记忆、情景记忆、语义记忆、程序记忆和内部/外部动作的正式分解。MindNet 的决策循环直接采用其 `propose -> evaluate -> select -> execute` 骨架。
- `Generative Agents: Interactive Simulacra of Human Behavior`（CHI 2023）：https://arxiv.org/abs/2304.03442
  记忆流、反思和计划生成是最接近 Neuro-sama“看起来有自己的生活”的基础。**引用边界（2026-09-20 复核）：**
  它自己的检索就是 `α·recency（指数衰减 0.995）+ β·importance + γ·relevance` 的手写加权——所以它能支撑的是
  “把静态截断换成按时间衰减 + 重要度 + 相关性的复合排序”，**不能**支撑“取消手写公式”；本设计的
  “学习型排序”依据另见 [`research/memory.md`](research/memory.md)。
- `A Survey on Large Language Model based Autonomous Agents`：https://arxiv.org/abs/2308.11432
  确认 profile、memory、planning、action 是 agent 心智感的主要来源，单独提高对话模型不会得到自主性。
- `A Survey on the Memory Mechanism of LLM based Agents`：https://arxiv.org/abs/2404.13501
  为记忆的时间衰减、巩固、遗忘和主动检索提供整体分类。

### 1.2 Neuro-sama 与 AI VTuber

- `My Favorite Streamer is an LLM: Discovering, Bonding, and Co-Creating in AI VTuber Fandom`（CHI '26）：https://arxiv.org/abs/2509.10427
  对 AI VTuber 粉丝社群的质性研究。吸引力来自共同创作、**不可预测但有趣**的互动、集体情感事件与拟人投射。
  **本设计此前写成“不可预测但安全”，且把它读成“固定人设不重要”——两处都要修正（2026-09-20 复核）：**
  原文用的是 "unpredictable yet **entertaining**"，其设计主张还包括**防止过度依恋（parasocial over-attachment）**；
  而它对人格的结论方向恰好相反——"consistency rather than humanness anchors authenticity"，即**一致性才是真实感的来源**。
  这条支持“人格要稳定且可持续”，但不等于“必须用权重实现”：见 [`research/persona-in-weights.md`](research/persona-in-weights.md) §3。
- `Even More Kawaii than Real-Person-Driven VTubers?`：https://arxiv.org/abs/2509.20817
  讨论 AI VTuber 的观感与 authenticity 风险；其讨论要点是“技术上的不完美也可以是吸引力”“人在环生态的优先性”
  与“中之人风险”。**本设计此前写的“即时回应”在该文中没有依据，已删。**
- 公开资料：[Neuro-sama Wikipedia](https://en.wikipedia.org/wiki/Neuro-sama)、[萌娘百科](https://mzh.moegirl.org.cn/Neuro-sama)。
  **这些页面能支持什么、不能支持什么（2026-09-20 复核）：**
  - 能支持：视觉、游戏 AI、歌声合成、过滤是**各自独立**的部分（来自用户维护的萌娘百科，非一手来源）；
    公开记录里**没有技术文档或源码发布**。
  - **不能支持**：① “持续换基础模型”——公开记录里被换的是 Live2D **形象**模型（V1 桃濑日和 → V2 → V3），
    不是语言模型；② “输出过滤是硬边界”——至少有两次被记录的绕过（2023-01 Twitch 封禁；
    2025-01-09 直播中过滤未拦住并读出了未过滤文本）；③ “模型长期持续更新”没有来源。

**对 Neuro-sama 的正确借鉴（复核后）：** 模块化能力 + 共同记忆 + **多层过滤（模型内对齐 + 出站确定性检查），
不要假设一层过滤够用**；基础模型可以换，但公开记录不支持把它当作已验证的工程实践。不要复制一个黑盒提示词，
也不要幻想单一模型直接实现直播级自主。

### 1.3 长期记忆

- HippoRAG：https://arxiv.org/abs/2405.14831
  用海马索引理论组织长期记忆，适合让“回忆”成为跨消息的主动动作，而不是每轮线性取相似向量。
  **注意（2026-09-20 复核）：** 它与下面的 `From RAG to Memory` 出自同一组，后者（HippoRAG 2）取代前者，
  不能当作两条独立证据；且后者自己的消融显示图增强在**事实类记忆**上不如朴素 RAG——这正是本设计把图索引
  放到第二阶段、第一阶段保留 PostgreSQL + embedding 的理由。
- MemGPT：https://arxiv.org/abs/2310.08560
  把上下文分成主存和外部存储，按页换入换出。用于处理 2048 token 本地模型上下文有限的问题。
- A-MEM：https://arxiv.org/abs/2502.12110
  Agent 可动态组织记忆，而不是固定 schema。适合把当前记忆模型扩展为可学习、可写回、可解释的 agentic memory。
- `From RAG to Memory`：https://arxiv.org/abs/2502.14802
  说明非参数记忆才是持续学习的主要路径，权重更新只处理稳定能力和风格。

### 1.4 技能与自主任务

- Voyager：https://arxiv.org/abs/2305.16291
  自动课程、可执行技能库和反馈迭代，是“自己学会做事并复用技能”的直接范本。**边界（2026-09-20 复核）**：
  它**明确绕过参数微调**（技能是**可执行代码** + 环境反馈验证），所以它支撑的是 §6.1 的 SkillStore，
  不支撑“把技能写进权重”；后者的依据是 Toolformer（[2302.04761](https://arxiv.org/abs/2302.04761)）。
  §6.1 里那份 JSON 技能对象（`preconditions / steps / verification / …`）是**本设计自创的格式**，
  不是 Voyager 的形态，原文“借鉴 Voyager”的说法已按此修正。
- DEPS：https://arxiv.org/abs/2302.01560
  开放世界的描述、解释、计划和选择，适合复杂任务的子目标排序。
- LATS：https://arxiv.org/abs/2310.04406
  语言模型加树搜索，适合任务失败后的探索与重规划。
- PAE：https://arxiv.org/abs/2412.13194
  proposer-agent-evaluator 自主发现新技能，是技能库从人工配置走向自我扩展的依据。
- Toolformer：https://arxiv.org/abs/2302.04761
  模型自监督学习调用工具，是“工具调用写进权重”的方法基础。

### 1.5 自我进化与持续学习

- `A Comprehensive Survey of Self-Evolving AI Agents`：https://arxiv.org/abs/2508.07407
  **勘误（2026-09-20）：** 本设计此前写的“experience / state / skill / model / pipeline 五层”不是该文的分类。
  该文的框架是 System Inputs / Agent System / Environment / Optimisers，技术目标为 foundation models、prompts、
  memory、tools、workflows、communication，阶段划分为 **MOP → MOA → MAO → MASE**。§9 的闭环按后者的阶段划分重述。
- `A Survey on Self-Evolution of Large Language Models`：https://arxiv.org/abs/2404.14387
  梳理自进化范式的数据获取、过滤与质量门控。**勘误（2026-09-20）：** “自我生成数据不能自动成为真值、
  必须经验证器与外部奖励”这句**不在该文**；它的直接依据是
  [2310.01798](https://arxiv.org/abs/2310.01798)（*Large Language Models Cannot Self-Correct Reasoning Yet*，
  该综述自己也引了它）。本设计的验证器要求改引后者。
- `Continual Learning of Large Language Models: A Comprehensive Survey`：https://arxiv.org/abs/2404.16789
  说明持续预训练、指令微调和 alignment 需要分类治理，避免灾难性遗忘。
- `Towards Lifelong Learning of Large Language Models: A Survey`：https://arxiv.org/abs/2406.06391
  作为终身更新策略的总体依据。
- EWC：https://arxiv.org/abs/1612.00796；PackNet：https://arxiv.org/abs/1711.05769；Progressive Networks：https://arxiv.org/abs/1606.04671
  三类经典防遗忘机制（权重正则 / 参数打包 / 能力扩展）。**边界（2026-09-20 复核）：** 它们都在小型视觉或
  RL 网络上验证过，**没有**在 LLM 尺度上验证；§9 把它们写成“防遗忘组合”属于外推，
  按证据可用的手段是回放、低秩短训练与 on-policy 蒸馏（见 [`research/persona-in-weights.md`](research/persona-in-weights.md) §4）。

### 1.6 训练目标

- SPIN：https://arxiv.org/abs/2401.01335
  弱模型通过自我博弈变强，适合在少人工数据下提升任务轨迹。
- DPO：https://arxiv.org/abs/2305.18290
  首选偏好优化方式，适合人格风格和发言决策。**补充证据（2026-09-20）：**
  [2601.12639](https://arxiv.org/abs/2601.12639) 指出 SFT 与偏好优化会“把能力增益与人格漂移耦合在一起”，
  而 **ORPO 与 KL 正则**能同时缓解两者——P1 的目标函数选择要按这条重新权衡，见
  [`research/persona-in-weights.md`](research/persona-in-weights.md) §3.3。
- Self-Rewarding Language Models：https://arxiv.org/abs/2401.10020
  **勘误（2026-09-20）：** 该文摘要报告的是“在 AlpacaEval 2.0 上超过 GPT-4 0613”，是一篇**正面结果**；
  本设计此前把它写成“模型做裁判的风险与边界”。谨慎结论出自该文 §6 Limitations（作者自陈“preliminary、
  还需安全评估、奖励破解未研究”）。**引用时必须区分“论文结果”与“作者自陈的局限”。**
- RLHF：https://arxiv.org/abs/2203.02155
  作为有人类反馈阶段的基线。
- Reflexion：https://arxiv.org/abs/2303.11366
  不立即改权重的语言反思，适合在线快速纠错。
- Quiet-STaR：https://arxiv.org/abs/2403.09629；STaR：https://arxiv.org/abs/2203.14465
  训练“先想再说”的内在推理，但内部思考必须保持低成本且不进入用户正文。
- `Self-evolving Agents with reflective and memory-augmented abilities`：https://arxiv.org/abs/2409.00872
  反思和记忆增强的自进化闭环。

### 1.7 世界模型与神经记忆

- World Models：https://arxiv.org/abs/1803.10122；DreamerV3：https://arxiv.org/abs/2301.04104
  学习环境预测模型，在内部模拟中优化策略，再回放现实结果。
- Titans：https://arxiv.org/abs/2501.00663；Mamba：https://arxiv.org/abs/2312.00752
  把长期历史压缩为神经记忆，适合未来替换或补充纯 Transformer 的记忆结构。

### 1.8 偏门与经典认知架构的取舍

下面的结论都落在**采用、改造、不采用**三个档位上。第一版不追求生物保真，只借用能直接
映射到 Rust 边界、离线训练和现有记忆结构上的机制。

- **Psi / MicroPsi：改造。** 动机、情绪和需要不是静态人格标签，而是随需求、能力和目标变化的
  动态状态。现有 `Affect` / `Relation` / `Agenda` 已经承担了这部分职责；不引入完整 Psi
  模拟器，只把“内在动机产生候选、外部结果结算动机”作为 `IntentHead` 的训练语义。
  [Principles of Synthetic Intelligence](https://doi.org/10.1093/acprof:oso/9780195370676.001.0001)
- **Soar / ACT-R：改造。** 采纳“声明式记忆”和“程序记忆 / 技能”的分离，以及
  `propose -> evaluate -> select -> execute` 的决策阶段；不引入规则产生式引擎，因为已有
  `Planner -> Executive -> ActionArbiter`。
  [Laird, *The Soar Cognitive Architecture*, MIT Press, 2012](https://doi.org/10.7551/mitpress/7688.001.0001) ·
  [Anderson & Lebiere, *The Atomic Components of Thought*, Erlbaum 1998 / Psychology Press 2014](https://doi.org/10.4324/9781315805696)
  （**2026-09-20 修正**：该 DOI 指向的是上面这本，不是一本叫 “ACT-R” 的书；此前链接文字写错了。
  ACT-R 的 base-level activation 方程是记忆衰减/显著度的标准形式，本设计的衰减公式应与它对齐而不是另发明。）
- **LIDA：改造。** 采纳认知周期与注意力 spotlight：每个 tick 只让有限状态进入决策。
  `CortexState.attended` 就是 spotlight，不是新增一套知觉记忆模块。
  [Franklin, Strain, McCall & Baars, *Conceptual Commitments of the LIDA Model of Cognition*, JAGI 2013](https://doi.org/10.2478/jagi-2013-0002)
  （该文的认知周期时序主张属**架构设定**，不是实测结论；引用时不要说成“测出来的”。）
- **CLARION：不采用为底座，保留思路。** 显式 / 隐式双层表征适合解释“技能熟练后不再需要
  显式规划”，但当前系统已经有世界模型和记忆，不需要再建一套完整认知架构。
  [The CLARION Cognitive Architecture](https://doi.org/10.1093/oxfordhb/9780199842193.013.11)
- **Global Workspace：改造。** 借用“一次只广播少量受注意内容”，但不采用多 agent 广播群组。
  `CortexState` 的有界 attended / recall_plan / intent_candidates 就是工作空间。
  **补源（2026-09-20）：** GWT 本身的依据用 Baars, *In the Theatre of Consciousness*, JCS 4(4), 1997，
  或 Dehaene, Changeux & Naccache (2011) 的“有限容量 + spotlight + 全局广播”；
  ["Theater of Mind" for LLMs](https://arxiv.org/abs/2604.08206) 只是**一篇 3 页、单作者、无实验结果的预印本**，
  且它自己的贡献（多 agent 群组 + 熵驱动）恰好是本设计拒绝的那部分——它只能用来支持“把 GWT 映射到 LLM 编排”
  这个想法，不能当作 GWT 的权威来源。
- **Active Inference：改造。** 保留“预测误差驱动行动和反思”，但只做短程、有界预测；不把
  整个系统改成一个自由能最小化器，也不允许预测错误直接改变世界。
  [Predictive Minds](https://arxiv.org/abs/2311.10215)
  **引用方向修正（2026-09-20 复核）：** 该文的结论是 LLM 目前“lack a tight feedback loop between acting
  in the world and perceiving the impacts of their actions”——它支持的是**去建这个闭环**，
  不能用来假定“预测误差驱动行动”已经在工作。这条与本设计的关系是"待建"，不是"已有依据"。
- **OpenCog Hyperon：不采用 runtime，采纳知识组织思想。** Atomspace / 类型化元图更适合
  作为第二阶段 HippoRAG 的知识索引，不把运行时依赖引进来。
  [OpenCog Hyperon](https://arxiv.org/abs/2310.18318)
- **HDC / VSA：观察。** 高维分布式表示适合低功耗联想记忆，但第一阶段继续用 PostgreSQL
  embedding + reranker，避免同时换存储和检索语义。
  [HDC/VSA Survey II](https://arxiv.org/abs/2112.15424)
- **主动对话与人格研究：设计约束。** 主动不等于提高发言频率。
  [Human-centered PCAs](https://arxiv.org/abs/2404.12670)（SIGIR 2024 Perspectives，**无实验**）给出
  Intelligence / Adaptivity / Civility 三轴，支持“主动要受礼貌性约束”。
  **三处修正（2026-09-20 复核）：**
  ① “冷却 / 预算”**不是**该文的结论，是本设计自己的工程约束，写作时要标明来源是本仓库而不是文献；
  ② [Inner Thoughts](https://arxiv.org/abs/2501.00383)（CHI '25）主张的恰恰是“与公开交流并行的连续隐性思考流”，
  它是**反对**“隐藏状态必须有界”这一读法的证据，本设计此前引反了；有界性的依据只能是本项目的
  token 预算与延迟约束（`hidden: [f32; 256]` 的容量依据待补）；
  ③ [Personalized Alignment Survey](https://arxiv.org/abs/2503.17003) 与主动性无关，
  它支持的是 §1.9 的“偏好记忆 + 反馈”框架，已移到那一节。

### 1.9 为什么要“状态、记忆、权重”三权分离

**2026-09-20 复核：这一节此前没有任何引用，而它支撑着 §3 与 §13 的三权分离，必须补证或降级。**
个性化对齐的主流框架是“偏好记忆管理 + 个性化生成 + 基于反馈的对齐”
（[Personalized Alignment Survey](https://arxiv.org/abs/2503.17003)，2025），这条支撑“状态/记忆与权重分工”。
至于“人格研究没有给出‘把全部人格都烙进权重’的依据”——那是一个**关于整个文献的否定命题**，
本设计没有做过能支撑它的综述，因此本文把它降级为**工程判断**而不是文献结论；
“情绪研究把 affective understanding / generation 与长期状态分开”这句同样没有来源，已删
（情绪表示的取舍见 [`research/affect-and-motivation.md`](research/affect-and-motivation.md)）。因此：

- 权重只承接**稳定风格和一般能力**；
- `Mind` / `Affect` / `Relation` 承接**当前状态**；
- Memory / OpenLoop / Goal 承接**私有事实和未完成事项**；
- 删除、权限、预算和工具 schema 继续由 Rust 硬约束。

### 1.10 文献复核记录（2026-09-20）

本节记录 §1 的逐条核验结果：**41 个 arXiv 链接 + 5 个 DOI + 2 个网页全部可解析，无死链**；
其中 26 条原样成立、12 条只部分成立、3 条引错（已在正文就地更正）、1 条无法核验。
核验方式：逐条抓取 arXiv 元数据/摘要与 Crossref 记录，核对标题、作者、年份，
并核对"该文是否真的说过那句话"——**不是核对链接能不能打开**。

**已在正文更正的三处引错：** `2508.07407` 的层分类、`2501.00383` 的引用方向（原文主张连续隐性思考流，
与本设计此前写的"必须有界"相反）、`2503.17003` 的归属（它支持 §1.9 的"偏好记忆 + 反馈"，与主动性无关）。

**"引用了但证据不支持"的清单**（留在这里，避免下一次又被当成结论引用）：

| 处 | 原说法 | 复核结论 |
|---|---|---|
| §1.2 | 实现细节没有披露 | 是"公开记录里没有"，不是"官方声明没有" |
| §1.2 | 聊天 / 游戏 / 视觉 / TTS / 过滤是分离模块 | 只有用户维护的百科支持，无一手来源 |
| §1.2 | 模型长期持续更新 | 无来源；被换掉的是 Live2D 形象模型 |
| §1.2 | 输出过滤是硬边界 | 与两次有记录的绕过矛盾，改为"多层过滤" |
| §1.9 | 情绪研究把 affective understanding 与长期状态分开 | 无来源，已删 |
| §1.9 | 人格研究没有"把人格烙进权重"的依据 | 否定命题、无来源，已降级为工程判断 |
| §1.8 | 主动唤醒受 civility / 冷却 / 预算约束 | 只有 civility 有来源；冷却与预算是本仓库的工程约束 |
| §1.8 | 隐藏状态必须有界，不是无限 chain-of-thought | 引反了；有界性依据是本项目的 token 与延迟预算 |
| §6.1 | JSON 技能对象"借鉴 Voyager" | 该格式是本设计自创；Voyager 的技能是可执行代码 |
| §9 | LoRA snapshot / 参数冻结 / EWC 风格正则 | 三个机制都在小型网络上验证过，LLM 尺度无依据 |

**只核到元数据的项：** Psi / MicroPsi 与 CLARION 是付费文献，拿到完整书目信息但拿不到摘要，
其"动机是动态状态""显式/隐式双层表征"按该架构的通行描述引用，标为"元数据已核验、原文未逐字引"。

**§1 与 `docs/research/` 的分工：** §1 回答"这些文献存在吗、说了什么、我们采用哪一档"；
"这些机制在工程上值不值得做、代价是什么、与设计冲突在哪"见
[`research/`](research/)——那里是按决策领域组织的证据复核，本文只保留结论与档位。

## 2. 最终目标拆解

目标不是“一个调用外部 LLM 的 agent”，而是：

1. 她有稳定、可观察、可延续的人格。
2. 她决定说话、沉默、回忆、反思、发起任务，而不是由宿主循环里的规则表决定。
3. 她持续积累可复用的任务技能，任务结果能改变后续能力。
4. 私密经历和具体事实留在记忆，人格和一般能力进入权重。
5. 所有危险边界仍由 Rust 硬控制，模型没有权限绕过。

## 3. 一条必须接受的工程约束

**“项目里没有提示词”不等于“所有数据都烙进权重”。**

- 稳定人格、说话习惯、行为协议：迁移到权重或 LoRA。
- 动态情绪、信念、兴趣、当前议程：保留在 `Mind` 状态。
- 用户隐私、私人事实、长期要求：保留在记忆库。
- 停止、删除、权限、频率、冷却、预算、工具 schema：保留为机器可读结构化约束。

如果所有私人原文都进入共享权重，隐私、删除、污染和灾难性遗忘都会失控，也不会更“像人”。正确做法是：运行时没有任何自然语言行为提示词，但记忆和硬安全仍由可审计系统承载。

## 4. Yunxi Cortex 架构

```text
平台事件
  -> ObservationEncoder: 类型化特征向量
  -> CortexState: Mind 状态 + 有界隐藏状态 + prediction error
  -> SalienceHead: attend / observe / recall
  -> MemoryCortex: 生成 bounded query，海马式召回
  -> WorldModel: 预测 next observation / outcome / 用户反应
  -> IntentionHead: speak / wait / silent / reflect / plan / skill
  -> PersonaDecoder: 本地 MiniMind + persona LoRA 生成自然语言
  -> Executive: 已有 Planner / ConversationState / ActionArbiter
  -> SkillExecutor: 工具和可执行技能
  -> OutcomeEncoder: 实际结果与预测差回流
```

### 4.1 为什么保留现有 Rust 认知循环

现有代码已经完成：

- `run_due_ticks`、反思节拍和离线思考：[runtime/mod.rs](/Users/yunshen/RustroverProjects/kovi-bot/crates/yunxi-core/src/runtime/mod.rs:1794)
- `WakeRequest` 主动唤醒：[wake.rs](/Users/yunshen/RustroverProjects/kovi-bot/crates/yunxi-core/src/runtime/wake.rs:18)
- 类型化状态投影：[context.rs](/Users/yunshen/RustroverProjects/kovi-bot/crates/yunxi-core/src/model/intrinsic/context.rs:52)
- 长期记忆、升格、巩固和衰减
- MiniMind 本地推理和受约束决策语法

MindNet 不是重建这些模块，而是把其中“该说什么、是否说话、查什么”的手写公式替换为学习型 head。

### 4.2 运行时没有任何自然语言行为提示词

以下内容全部从运行时删除：

```text
prompt.persona
system_prompt / private_prompt
HUMAN_CHAT_STYLE
CORE_PLAIN_TURN_INSTRUCTION
CORE_CONTINUATION_TURN_INSTRUCTION
CORE_AMBIENT_TURN_INSTRUCTION
CORE_MIND_CANDIDATES_INSTRUCTION
以及其他 CORE_*_INSTRUCTION 行为协议
```

它们的去向：

```text
训练期冷启动种子和教师数据
  -> 人格 LoRA
  -> 表达策略头
  -> 工具调用策略头
  -> 离线评估集
```

运行期只保留：

```text
结构化 Observation 字段
结构化 Mind 状态
结构化 Memory 条目
工具 JSON schema
机器可读的 Action 标签
硬安全配置
```

对极少数复杂外部强模型，也只传类型化事实和工具 schema，不传人格散文或行为协议。若某个强模型没有专门微调，宁可先保留一小段机器可读路由字段，也不回退到完整提示词。

### 4.3 CortexState

建议在 Core 中新增一个有界的 `CortexState`：

```rust
struct CortexState {
    hidden: [f32; 256],          // 短期循环状态，不是无限内心独白
    affect: AffectSnapshot,
    relation: RelationSnapshot,
    attended: Vec<SalientItem>,
    recall_plan: Option<RecallIntent>,
    intent_candidates: Vec<IntentCandidate>,
    prediction_error: f32,
    confidence: f32,
    reflection_debt: f32,
    last_action: Option<ActionSummary>,
    last_outcome: Option<OutcomeSummary>,
}
```

这个状态每轮有界更新。`hidden` 可以来自一个小型 GRU 或 MiniMind 的轻量上下文编码器，不要求每个 tick 生成大段文字。状态版本化，训练和回放必须能逐字段对齐。

### 4.4 可学习 head

第一版使用独立小型 MLP head，后续可合并为共享 backbone：

```text
attention_head
  attend / low_relevance_observe

expression_head
  speak / wait / silent + reason_code

recall_head
  no_recall / recall_fact / recall_episode / recall_profile
  + bounded query features

reflection_head
  reflect_now / defer

intent_head
  continue_conversation / start_contact / activate_goal
  / activate_open_loop / ask_question / end_turn

task_head
  plan / execute_skill / verify / stop / ask_user
```

所有 head 输出都进入 Rust 解释器。解释器只接受已知标签，超范围、超预算和非法组合一律降级或失败关闭。

### 4.5 PersonaDecoder

本地 MiniMind 保留为自然语言解码器，但输入从“提示词 + 文本”改成：

```text
结构化 Observation
+ CortexState
+ 主动召回的记忆
+ 可用工具与能力掩码
+ 由 persona LoRA 控制的生成参数
```

需要改动的接口：

- manifest 增加 `persona_adapter`、`policy_head`、`recall_head`、`world_model` 资产角色。
- 加载器真正应用 LoRA delta，而不是只记录 `adapter_version`。
- `supports_decision_channel` 在训练后的 bundle 中打开，未训练基础权重继续保持 false。

对应现有代码：

- [manifest.rs](/Users/yunshen/RustroverProjects/kovi-bot/crates/yunxi-core/src/model/manifest.rs:111)
- [loader.rs](/Users/yunshen/RustroverProjects/kovi-bot/crates/yunxi-core/src/model/intrinsic/loader.rs:75)
- [minimind.rs](/Users/yunshen/RustroverProjects/kovi-bot/crates/yunxi-core/src/model/intrinsic/minimind.rs:188)

## 5. 主动记忆系统

当前回忆入口主要是把消息正文当 query，[mind_runtime.rs](/Users/yunshen/RustroverProjects/kovi-bot/plugins/model/src/yunxi/mind_runtime.rs:1145) 中可以看到这一形状。MindNet 改成：

```text
CortexState
  -> recall_head
  -> RecallIntent
  -> query_planner
  -> episode / fact / profile / open-loop / goal / skill 多路召回
  -> reranker
  -> 注入下一轮 Observation
  -> 记录 retrieval outcome
```

记忆内部至少三层：

```text
WorkingStream   最近窗口和当前任务
EpisodicStore   带时间、主体、情绪、结果的事件
SemanticStore   长期事实、关系、偏好、信念、技能
```

巩固策略沿用现有 promotion/consolidation/decay，但增加：

- 引用成功会强化记忆；
- 引用失败或预测错误会降低相关 query 策略权重；
- 被主动检索但未使用不视为失败，只进入无监督学习样本；
- 高频、高情绪、未完成事项的 salience 由世界模型和召回 head 学习，不写死线性公式。

HippoRAG 的图索引作为第二阶段引入，第一阶段保留 PostgreSQL + embedding，并加一个学习型 reranker。

## 6. 自主任务与技能库

### 6.1 技能定义

技能不是提示词，而是可验证、可复用的程序化对象：

```json
{
  "id": "notify_me_when_build_recovers",
  "version": 3,
  "preconditions": ["jenkins_tool", "owner_contact"],
  "steps": ["poll_build", "compare_status", "prepare_message", "send"],
  "verification": ["build_status_changed", "message_sent"],
  "success": 12,
  "failures": 1,
  "last_result": "ok"
}
```

借鉴 Voyager：技能来自成功任务轨迹，经过验证器后才能入库；复用优先于重新生成；失败后由 Reflexion 修正；长期不用的技能降级但保留版本。

### 6.2 自主任务循环

```text
用户请求 / 主动议程
  -> Goal
  -> task_head 生成 bounded plan
  -> SkillExecutor 逐步执行
  -> OutcomeEncoder 验证每一步
  -> 成功: 固化技能并闭合 OpenLoop
  -> 失败: Reflexion -> 重试 / 改变子目标 / 请求用户
  -> 结果回流到 expectation 和 prediction error
```

任务不是无限自主循环。硬边界包括：

```text
单任务步数、预算、工具白名单、可写范围、网络边界、
对外发送权限、危险操作、未确认动作、失败次数
```

## 7. 世界模型与学习信号

世界模型不预测宇宙，只预测她有权限观察的短程状态：

```text
输入: observation + state + planned action
输出:
  next observation distribution
  task outcome success probability
  user reply likely quality
  own future social energy
```

预测误差用于：

- 决定是否反思；
- 提升或降低主动唤醒 salience；
- 构造离线训练样本；
- 发现 she does not understand 的事件类型。

不把模型自己预测的成功当成外部真值。实际结果是唯一最终信号，人类纠正和工具返回值是强信号。

## 8. 从当前提示词到无提示词模型的迁移

### Phase 0：资产冻结与基线

1. 把当前 `prompt.persona`、`HUMAN_CHAT_STYLE`、所有 `CORE_*_INSTRUCTION` 做成可版本化的 `persona-corpus`。
2. 建立匿名回放数据协议：

```text
observation
state_snapshot
action
outcome
prediction_error
metadata
```

3. 建立以下指标：

```text
主动发言率、正确沉默率、过度沉默率、错误接话率
记忆引用率、引用相关性、open-loop 闭合率
技能复用率、任务成功率、平均失败步数
人格一致性、越界率、用户纠正后的行为改变率
灾难性遗忘回归集
```

### Phase 1：TurnGate 与表达策略头

优先训练风险最低、收益最大的表达头。已有 [yunxi-turngate-design.md](/Users/yunshen/RustroverProjects/kovi-bot/docs/yunxi-turngate-design.md) 和 `tools/turngate/`，直接扩充：

```text
answer / continue / ack / ignore / wait / abstain
```

训练数据必须来自人工复核或强外部反馈，不能拿现有规则产生的实际路由当标签。shadow 阶段先对比现有行为，不切换生产路由。

### Phase 2：主动召回与 reranker

训练 `RecallIntent` 和 reranker：

```text
正样本: 被召回且后续输出确实引用
负样本: 检索到但无关、或应召回却未召回
hard negative: 语义接近但主体/时间/目标不同
```

先替换 query 生成，保留现有 PostgreSQL 后端，不先引入图数据库。

### Phase 3：Persona LoRA

1. 用 `persona-corpus` 合成 SFT 对话数据。
2. 用当前已审好的历史回复做风格教师，脱敏后训练 LoRA。
3. 用 DPO 学习“更自然 vs 更提示词化”的偏好。
4. shadow 运行，成功后逐步关闭生产人格提示词。

这一阶段完成后，本地核心可以无提示词运行；外部强模型继续作为复杂任务 teacher，但不再承担人设。

### Phase 4：任务策略与技能库

在已有 Executive 和 ActionArbiter 上增加：

```text
SkillStore
PlanHead
Verifier
SkillReward
```

先允许三个低风险任务域，例如定时检查、整理消息、生成并审核摘要。每个域都有独立工具白名单和预算。

### Phase 5：世界模型与自循环

训练 next-state 和 outcome 预测，把当前手写反思、唤醒、预期结算中的线性分数逐步替换为学习信号。这是最后上线，因为它会改变主动说话行为，必须经过 canary 和沉默率上限。

## 9. 离线持续学习闭环

```text
Production experience
  -> ExperiencePool
  -> Curator
  -> Dataset
  -> candidate training
  -> Eval suite
  -> Shadow
  -> Canary
  -> Release
```

三个不同速度的循环：

```text
即时: 记忆、信念、关系、OpenLoop、Expectation
每日/每周: 策略阈值、召回参数、SkillStore
每周/每月: LoRA、policy head、world model 权重
```

防遗忘组合：

```text
固定回归集
历史数据 replay
LoRA snapshot / 参数冻结 / EWC 风格正则
新能力优先作为新 head 或技能，而不是反复重训全模型
```

训练触发规则：

```text
达到数据量门槛
样本通过隐私和删除过滤
候选在离线 eval 上超过当前版本
外部真值比例足够
人工审批通过
```

模型永远不能自行部署自己，也不能实时改生产权重。

## 10. 删除与隐私

- 用户删除只能移除记忆、状态和未来训练集中的相关来源；
- 已经进入权重的共享知识不能声称逐字 unlearn，只能重新训练新版本；
- 训练集不保存 QQ 号、昵称、URL 等可直接识别字段；
- 人格训练语料只包含稳定风格和公开/授权文本，私人经历只进 Memory。

## 11. 建议代码布局

```text
crates/yunxi-core/src/cortex/
  observation.rs
  state.rs
  heads.rs
  memory_query_planner.rs
  world_model.rs
  skills.rs
  training_protocol.rs

tools/mindnet/
  curate.py
  train_heads.py
  train_persona.py
  train_world_model.py
  eval.py
  release.py

model-assets/yunxi-cortex/
  base MiniMind
  persona_adapter.safetensors
  policy_head.safetensors
  recall_head.safetensors
  world_model.safetensors
  manifest.toml
```

当前插件层的 `core_model.rs` 最终只负责把结构化上下文装配成训练与推理共享的特征输入，不再拼接自然语言行为协议。

## 12. MVP 验收

MVP 完成后，必须同时满足：

```text
仓库生产路径中 grep 不到 persona 与 CORE_*_INSTRUCTION 字符串
本地 MiniMind + persona adapter 能完成日常群聊/私聊回复
表达头能产生 speak/wait/silent，且正确沉默率不低于提示词基线
她能主动发起 recall，并在输出中表现出被记忆影响
至少一个低风险任务能自主规划、执行、验证、复用技能
stop/erase/权限/频率/预算全部保留 Rust 硬边界
shadow/canary/rollback 脚本可运行
灾难性遗忘回归集不退化
```

## 13. 推荐路线

**采用“本地人格核心 + 复杂任务 teacher”的混合架构。**

- 本地 MiniMind + LoRA + 小型 head 负责人格、日常表达、沉默、主动记忆和轻任务；
- 外部强模型只处理复杂推理、长工具链和困难任务，并接收结构化状态而非人格提示词；
- 随着本地核心和技能库增长，外部模型调用比例逐步下降，但始终由预算路由决定，不用“完全替换”作为上线条件。

先做 Phase 1 的 TurnGate/表达头，再并行做召回与 persona LoRA。任务技能库和世界模型必须等前三者稳定后上线，否则会同时引入多个不可归因的行为变化。
