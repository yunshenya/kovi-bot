# 研究依据：学习闭环与治理（P0/P6 的文献复核）

> **状态：** 研究依据 · 2026-09-20 · 文献逐条核验；只回答"证据支持什么"，不含实现声明

**这份文档回答什么：** Cortex v3 的 P0（回放协议 + 指标基线）与 P6（三速学习闭环 + 治理）建立在
一组承诺上：自生成数据可以替代人工标签、固定回归集能防遗忘、shadow/canary 足以守住质量、
用户删除能被诚实兑现、模型永不自我部署就足够安全。本文逐条核验这些承诺，**其中四条需要改口径**。

**一句话结论：** 自我改进在**可验证域**（代码、数学）里是真的，而**人格与表达决策不在可验证域**——
本项目要训的两个 head 恰好没有外部验证器。同时：回放协议今天缺 **propensity**（于是 IPS/DR 根本无定义）、
固定回归集若同时用于选型会退化成训练目标、以及**匿名化在文献里被反复证明不成立**——
隐私只能靠架构（私密文本不进权重、可删除的存储、语料不出机器），不能靠字段过滤。

---

## 1. 结论速览

| # | 计划依赖的论断 | 证据 | 置信度 | 工程后果 |
|---|---|---|---|---|
| L1 | 自我生成数据可以替代人工标签 | 在**可验证域**成立：纯自生成数据在代码/数学上达到 SOTA；Qwen3-4B-Base +6.49 数学 / +7.54 通用；AIME24 +211% pass@1 | 中 | **只在有可执行验证器的域成立**；闲聊人格不是这种域 |
| L2 | 自我改进需要**外部**验证器或真值环境 | 需要：多个系统的自评依赖代码执行器或自动评审；综述指出"LLMs struggle to self-correct reasoning errors without external feedback"；RLVR 模型 pass@1 更高但 **pass@k 在大 k 时低于基座**——是重加权，不是新能力 | **高** | **本项目的表达头与 persona 没有验证器**，唯一外部信号是一个人的判断 + 行为指标——三者里最弱的一种 |
| L3 | 没有外部验证器也能靠"训练"变好 | 反证：随机奖励在 MATH-500 上给 Qwen2.5-Math-7B **+21.4 分**，几乎追平真值奖励的 +29.1；机制是 GRPO 的裁剪偏差在放大预训练先验，且**换模型家族就失效** | **高** | **离线评测涨分不能证明训练信号有意义**。64M 上用弱代理做 DPO/RL 尤其危险 |
| L4 | 不锚定真实数据的自我训练是安全的 | 反证：1% 的合成数据即可导致模型崩塌；"tails of the original content distribution disappear"；**更大的模型会放大崩塌** | **高** | 任何自我再生语料的循环都要有**硬性真数据下限**，不能只写一句政策 |
| L5 | 累积真数据 + 验证器过滤可以防崩塌 | 成立：合成数据与原真数据**累积**可避免崩塌且有与迭代次数无关的上界；"verifiers, even imperfect ones, can indeed be harnessed to prevent model collapse" | **高** | 正确的护栏是**累积 + 验证**，两者都便宜、都可测 |
| L6 | 去重是真的护栏 | 成立：去重后记忆化文本出现频率降**十倍**；而标准数据集的验证集有 **>4%** 的训练–测试重叠 | **高** | 去重也要作用在**评测集**上（今天没有） |
| L7 | DPO 是人格风格的首选工具 | 部分：DPO 在控制情感倾向上优于 PPO 系 RLHF，摘要与单轮对话持平或更好；但有工作报告 PPO 在所有测试台上都更强 | 中 | 对**风格/情感**可用；不能把它当成普适最优 |
| L8 | "更自然 vs 更提示词化"的偏好对是安全的 | 反证：DPO 的似然位移——"training a model to prefer `No` over `Never` can sharply increase the probability of `Yes`"；Llama-3-8B-Instruct 的拒答率从 **74.4% 掉到 33.4%**；位移由**嵌入相近的偏好对**驱动 | **高（风险真实）** | "更自然 vs 更提示词化"**正是**嵌入相近的一对。需要 CHES 式过滤 + 拒答率回归 + margin/正则 |
| L9 | 一个人标的偏好数据可用 | 成立但要注意噪声：AI 反馈可比人类反馈，但同一检查点自评即自偏好；n=1 对本项目是**正确的目标**，问题是**标签噪声**不是代表性 | 中 | 聚合重复标注、允许平局、控制长度、**永远不让候选模型当自己的裁判** |
| L10 | 生产回放足以支撑日常速度的阈值调优 | **不成立（按现方案）**：回放协议里没有 propensity、没有候选集、没有探索标记；而 IPS/DR 需要 propensity，"may even be unbounded"方差在无限时域下更糟 | **低** | 没有 propensity，off-policy 估计**不是噪声大，而是没有定义**。要么补采，要么这条速度层不做 OPE |
| L11 | 固定回归集能防灾难性遗忘 | 部分：固定集若**同时用于选型**就会退化成训练目标；有工作显示去污染后的公开基准仍有 **up to 8%** 的准确率下降、13B 模型在改写变体上"达到 GPT-4 水平" | 中 | 需要**隐藏/轮换留出集** + 污染检查，固定集只当回归、不当选型依据 |
| L12 | shadow + canary + A/B 是充分的门禁 | 不充分：canary 本质是一次 A/B，它只说"能测出坏候选"，**不说测什么统计量、也不说功效** | 中 | 门禁要写清统计量、样本量、CI，并明确"canary 通过"不等于"质量达标" |
| L13 | 门禁产出的分数可信 | **风险真实**：即使最好的裁判也"仍远落后于人际一致，且可能与人评相差 5 分"；仅交换顺序就能让 Vicuna-13B 在 80 个查询里赢 ChatGPT 66 次；自偏好与自识别能力线性相关；长度偏差可测可纠 | **高** | 裁判类门禁必须：换位、控长、钉版本、有人类锚点、报置信区间 |
| L14 | 回归集没有被污染 | **风险真实**：n-gram 去污染"insufficient"；RedPajama 与 StarCoder 上查出 8–18% 的 HumanEval 重叠 | **高** | 加污染门禁 **+ 一套从不参与训练的隐藏考试集** |
| L15 | 删除承诺可以兑现 | 只有**窄承诺**站得住：对可获取事实做微调可**恢复 88%** 的遗忘前准确率；"current approximate unlearning methods simply suppress the model outputs"；"none of the baselines we consider show effective unlearning" | **高** | 本项目"只删记忆与未来训练集、不承诺逐字 unlearn 权重"的写法**是唯一可辩护的**，要按此措辞对外 |
| L16 | 去掉 QQ 号/昵称/URL 就能安全训练 | **不成立**：常见缓解（文本匿名化 + 对齐）"are currently ineffective"；属性推断 top-1 可达 **85%**；四个时空点即可唯一识别 95% 的人；风格计量可做互联网规模作者识别 | **高（风险真实）** | 字段过滤只是卫生措施。真正的控制是**架构性**的：私密文本不进权重、放在可删除的存储、语料不出机器 |
| L17 | LoRA 快照 + 原子切换就是回滚 | 不够：未演练的回滚不是回滚；且 `CortexState.hidden` 会**跨 bundle 存活**——缺一个状态版本兼容门 | 中 | 补状态版本门 + 定期回滚演练 |
| L18 | "模型永不自我部署"就足够安全 | 不够：前沿框架把部署条件绑在能力阈值的**早期预警评估**与预登记的停止条件上；人工审批只是若干控制之一 | 中 | 需要**预登记停止条件** + 自动触发的 kill switch + 回滚演练 |

---

## 2. 人格与表达头没有验证器（这份文档最重要的一条）

三速学习里，"离线（每周/每月）"这一档的合法性完全依赖外部真值。可验证域（代码、数学）有：
一个能跑的测试、一个能算的答案。**本项目的两个待训 head——表达头（说/等/沉默）与 persona——
没有任何等价物**：它们的"正确答案"是一个人的偏好判断。

这带来两个具体后果：

1. **验收不能只靠"分涨了"。** L3 的随机奖励实验说明：在弱代理上训练，评测分数会涨，
   但那可能是放大先验而不是学会新东西。
2. **外部真值比例要成为硬门槛。** 计划里写了"外部真值比例足够"却没说怎么算。
   → 建议定义成：**每条训练样本都必须能追溯到"人标的"或"可执行验证的"来源之一**，
   其余（模型自评、合成偏好）只允许作为增强，并记账。

---

## 3. 自生成数据的护栏（可直接实现）

- **累积而不是替换**：合成数据与原始真数据混合累积，崩塌可避免且上界与迭代次数无关（L5）。
- **验证器过滤**：即使不完美的验证器也能防崩塌（L5）——但注意"验证器"在本项目里多数时候是人。
- **硬性真数据下限**：1% 合成即可引发崩塌（L4），所以"合成占比"要是一个**被断言的数字**，
  而不是原则性表述。
- **去重，且覆盖评测集**（L6）。

---

## 4. 偏好优化：位移风险与 n=1 数据的处理

DPO 在"情感/风格"这一格有正面测量（L7），但**似然位移**是被量化过的真风险（L8）：
"更自然 vs 更提示词化"这一对在嵌入空间里很近，正是位移的触发条件；同族实验里拒答率掉了一半以上。
→ 建议：**偏好对要跨语义族构造**（例如"自然 vs 提示词腔"之外，补"该拒答 vs 不该拒答"这类成对样本），
并**把拒答率作为回归指标**；若做 DPO，优先 ORPO / KL 正则（与 `persona-in-weights.md` §3.3 同一结论）。

n=1 的偏好数据（L9）：**目标是对的，处理要防噪**——同一问题重复标注取多数、允许"平局"、
控制长度差异、候选模型不得自评。

---

## 5. 评测门禁：三件事今天没做

1. **裁判偏差**（L13）：换位、控长、钉版本、人类锚点、置信区间。**只要门禁里有模型裁判，
   这五条缺一条，结论就不可信。**
2. **污染**（L14）：n-gram 去污染不够；需要一个**从不参与训练、也不进选型**的隐藏考试集。
3. **统计量**（L12）：canary 要写清测什么、看多少样本、判定阈值与功效。今天只说"canary 期
   沉默率与发言率双向上限"——上限有了，**判据与样本量没有**。

---

## 6. 日常速度这一层：今天做不了 OPE

计划的回放协议是 `observation / state_snapshot / action / outcome / prediction_error / metadata`。
要评估"如果换一套阈值会怎样"，off-policy 估计必须有 **propensity**（当时选择该动作的概率）
与**候选集**；没有它们，IPS/DR 无定义（L10）。
→ 二选一：① 在 P0 的采集器里就记下候选集与采样概率（推荐，成本低）；② 明确这一层只用**在线**
小步 A/B，不做离线 OPE。

---

## 7. 删除与隐私：把承诺写对

**可承诺的（也是当前文档的写法）：** 删除会移除记忆、状态与**未来**训练集中的相关来源；
**不承诺**逐字 unlearn 已进权重的共享知识。文献支持这个窄承诺：微调即可恢复 88% 的"已遗忘"知识（L15）。

**要改的写法：** "训练集不保存 QQ 号、昵称、URL 等可直接识别字段"这句**不能读成隐私保证**——
匿名化被反复证明不成立（L16）。真正起作用的是架构选择：

- **私密文本不进权重**（进可删除的存储）；
- **回放语料留在机器上**、不出机器（沿用 turngate 采集器的既有约束）；
- **删除屏障**：删除请求同时过滤未来数据集（已是计划的一部分，要落到脚本里）。

**另有一条与人格训练直接相关的风险**（L16 的推论）：最高信号的人格语料是**重复出现的口癖与惯用语**，
而"重复次数"正是记忆化最强的杠杆。→ 语料里对同一句式的高频重复要有上限。

---

## 8. 版本、回滚与停止条件

- **状态版本门缺失**：`CortexState.hidden` 会跨 bundle 切换存活；换 bundle 时若不校验状态版本，
  旧状态喂给新权重是静默的错误来源（L17）。
- **回滚要演练**（L17）：未演练的回滚不是回滚。
- **"模型永不自我部署"不够**（L18）：补预登记停止条件 + 自动触发的 kill switch（V10 里定义了开关，
  没定义触发）+ 回滚演练记录。

---

## 9. 关键来源（标题均已按 arXiv abs 页 / DOI 核对）

**自我改进与验证器**
[Absolute Zero](https://arxiv.org/abs/2505.03335)（"a code executor" 作验证器）·
[AlphaEvolve](https://deepmind.google/discover/blog/alphaevolve-a-gemini-powered-coding-agent-for-designing-advanced-algorithms/)（仅适用于"可自动验证"的问题，**博客不是论文**）·
[SEAL](https://arxiv.org/abs/2506.10943)（以下游性能为奖励）·
[Spurious Rewards](https://arxiv.org/abs/2506.10947)（随机奖励 +21.4 vs 真值 +29.1）·
[Does RL Really Incentivize Reasoning Capacity…](https://arxiv.org/abs/2504.13837)（pass@1 升、pass@k 大 k 时降）

**模型崩塌与护栏**
[The Curse of Recursion](https://arxiv.org/abs/2305.17493) ·
[Is Model Collapse Inevitable?](https://arxiv.org/abs/2404.01413)（累积真数据可避免）·
[Self-Consuming Generative Models Go MAD](https://arxiv.org/abs/2307.01850) ·
[How Bad is Training on Synthetic Data?](https://arxiv.org/abs/2404.05090) ·
[Strong Model Collapse](https://arxiv.org/abs/2410.04840)（1% 合成即可崩塌）·
[Beyond Model Collapse](https://arxiv.org/abs/2406.07515)（验证器可防崩塌）·
[Deduplicating Training Data Makes LMs Better](https://arxiv.org/abs/2107.06499)

**偏好优化**
[Unintentional Unalignment: Likelihood Displacement in DPO](https://arxiv.org/abs/2410.08847)（拒答率 74.4%→33.4%）·
[Disentangling Length from Quality in DPO](https://arxiv.org/abs/2403.19159) ·
[KTO](https://arxiv.org/abs/2402.01306)（适合单人稀疏二值反馈）

**评测门禁与污染**
[Judging the Judges](https://arxiv.org/abs/2406.12624) ·
[LLM Evaluators Recognize and Favor Their Own Generations](https://arxiv.org/abs/2404.13076) ·
[Large Language Models are not Fair Evaluators](https://arxiv.org/abs/2305.17926)（换顺序即翻盘）·
[Length-Controlled AlpacaEval](https://arxiv.org/abs/2404.04475) ·
[GSM1k](https://arxiv.org/abs/2405.00332)（去污染后仍降 up to 8%）·
[Rethinking Benchmark and Contamination](https://arxiv.org/abs/2311.04850)

**Off-policy 估计**
[Doubly Robust Policy Evaluation and Learning](https://arxiv.org/abs/1103.4601) ·
[Breaking the Curse of Horizon](https://arxiv.org/abs/1810.12429)

**删除与隐私**
[Do Unlearning Methods Remove Information…?](https://arxiv.org/abs/2410.08827)（88% 可恢复）·
[TOFU](https://arxiv.org/abs/2401.06121) ·
[Eight Methods to Evaluate Robust Unlearning](https://arxiv.org/abs/2402.16835) ·
[Unlearning or Obfuscating?](https://arxiv.org/abs/2406.13356) ·
[Extracting Training Data from LLMs](https://arxiv.org/abs/2012.07805) ·
[Analyzing Leakage of PII in LMs](https://arxiv.org/abs/2302.00539) ·
[Beyond Memorization: Violating Privacy Via Inference with LLMs](https://arxiv.org/abs/2310.07298)（top-1 属性推断 85%）·
[Unique in the Crowd](https://doi.org/10.1038/srep01376)（四点唯一识别 95%）

## 10. 未核验 / 谨慎引用

- 前沿实验室的部署政策文件（RSP / Frontier Safety Framework）是**政策文本不是实验证据**，
  本文只用于说明"实践里还有什么控制"，不作为科学结论。
- 部分 2026 年论文只核到摘要级（元数据与主张一致），未逐条复算其数值表。
- "随机奖励 +21.4 分"这一结果的机制解释（GRPO 裁剪偏差）来自该文作者，**换模型家族会失效**——
  引用时要带上这句限定。
- 未核验：本项目回放采集器将来要不要采 propensity 的工程代价（未做实测）。

---

## 11. 对设计文档的接口（需要拍板）

1. **P0 的回放协议补两个字段**：候选集与**采样概率（propensity）**；否则第 6 条的 OPE 路线直接作废。
2. **每个 head 上线前先回答"它的验证器是什么"**；答不出来的（表达头、persona）只能走人评 + 行为门禁，
   并且**明说这是三者里最弱的信号**。
3. **门禁成对且逐样本**：风格分上升 + 拒答率/越界率/能力下限不降；裁判类指标必须换位、控长、钉版本、报 CI。
4. **隐藏考试集**：一套从不参与训练与选型的评测集 + 污染门禁。
5. **删除承诺按窄口径写**（不承诺权重层 unlearn），并把"匿名化不是隐私保证"写进 `privacy.md` 的口径。
6. **补状态版本门 + 回滚演练 + 预登记停止条件**（"模型不自我部署"之外的三个控制）。
