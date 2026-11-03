# docs/ 文档地图

> **状态：** 现状 · 2026-09-20 重构 · 本文件只做指路与状态声明，不复制内容；契约以代码为准（2026-09-23 复核并更正 §7 的 v5 一行）

**契约是代码**：`crates/yunxi-core/src`（109 文件 / 96,038 行）与 `plugins/model/src`（150 文件 /
157,061 行）。这里的文档是某一时刻的快照、某一轮的设计意图，或某个专题的记录。

> **2026-09-20 目标升级（同日按用户口径改为"重新构思"）：** 用户给出新的总目标——**她不是一个 agent，而是一个"人"**：
> 自己学、学到了真的用得上、能持续做事，**运行时没有提示词（行为全部训进权重）**，
> 而且**越自由越好**。落地架构、选型与分阶段路线见
> [`yunxi-mindnet-v2-lifelong-plan.md`](yunxi-mindnet-v2-lifelong-plan.md)；
> Cortex v3 的器官层与硬边界继续有效，本目录的 v3 方案仍是器官层与边界层的现行文档。

**这个目录里的多数文档不描述今天的系统。** 原有 102 份 markdown 里，53 份是评审记录、15 份是设计快照，
两者占 79% 的字节；描述"现在是什么 / 接下来做什么"的只有 25 份（17%）。本轮新增 7 份研究依据
（[`docs/research/`](research/)），合计 109 份。所以：

- **读任何一份之前，先看它开头那一行 `> **状态：** …`**——它给出类别、日期与"现在该看谁"。
- 想找"今天的行为"：先看 §2；想找"下一步"：看 §3；想找"为什么这么设计"：看 §4 与 §7。
- 文件名里的版本号（v1…v10、v2、v3.1）是**那一轮设计的编号，不是当前版本号**。

---

## 0. 先读这三份

| 想知道 | 读 | 为什么是它 |
|---|---|---|
| 她现在是什么样 | [`yunxi-core-boundary.md`](yunxi-core-boundary.md) | 认知循环的归属、每条边界的理由与否决过的替代方案；模块位置 2026-09-20 复核过 |
| 她要变成什么样 | [`yunxi-cortex-v3-landing-plan.md`](yunxi-cortex-v3-landing-plan.md) | 已拍板方向：人格进权重、混合神经系统（反射头 / 皮层 / 脊髓）、硬边界留 Rust；P0–P6 分阶段 |
| 提示词还剩哪些、为什么删不掉 | [`model-instruction-inventory.md`](model-instruction-inventory.md) | 21 个常驻承载点（19 条 `CORE_*_INSTRUCTION` + `INTRINSIC_SEMANTIC_CONTENT_INSTRUCTION` + `CORE_REPLY_REPAIR_PROMPT`）逐条过同一道判据："删掉它，模型还能不能做对？" |

方案背后的证据在 [`docs/research/`](research/)：文献逐条核验、结论分级，"这条设计靠什么支撑、
哪一条其实没有证据"分开写。

---

## 1. 状态词表（`> **状态：** <类别> · <日期> · <一句话>`）

| 类别 | 含义 | 能不能当契约读 |
|---|---|---|
| **现状** | 描述今天已落地的行为 | 能，且正文应能被代码验证；与代码不符时改文档 |
| **已拍板方案** | 已定、尚未落地 | 不能；它是目标，落地进度看对应台账 |
| **在办方案** | 正在实施 | 不能；正文随时可能被下一轮的提交改写 |
| **研究依据** | 文献与公开资料的复核结论 | 不能当实现声明读；它只回答"证据支持什么" |
| **台账** | 按时间追加的迁移/收口记录 | 不是待办清单；看它的**最新一节**，不是开头 |
| **运维** | 部署、配置、排障 | 操作步骤能照做；行为描述以代码为准 |
| **评审记录** | 某一时刻的评审结论 | 不能；按日期读，先看最后一轮 |
| **实验记录** | 某一时刻的实验或线上观测 | 不能；它是取证，不是规格 |
| **设计快照** | 过去某一轮的设计意图 | 不能；可能已实施、部分实施或从未实施（见 §7） |
| **历史归档** | 已被取代 | 不能；保留作为取证 |

三条禁令：**别把设计快照当规格读**；**别把评审记录当待办读**；**别拿文件名里的版本号当现状**。

判据由 [`scripts/check-docs.py`](../scripts/check-docs.py) 机械检查（横幅存在且用词合法、
文档内相对链接可解析、代码引用的 docs 文件存在）。改动文档后跑一次即可。

---

## 2. 现状：描述今天这套系统的文档

| 文档 | 覆盖什么 | 复核情况 |
|---|---|---|
| [`yunxi-core-boundary.md`](yunxi-core-boundary.md) | 循环归属、工作记忆、预期、预算、效果等级与信任 | 2026-09-20 复核模块位置（`planner→runtime` 那处已过期） |
| [`model-instruction-inventory.md`](model-instruction-inventory.md) | 21 个常驻承载点的承载位置、可否删除、缺什么替身 | 2026-09-20（补入漏记的一条）；Cortex v3 §6 的底账 |
| [`yunxi-world-model-v4.md`](yunxi-world-model-v4.md) §0.1 | 世界模型的实现状态表（域层 / 插件侧 / 阶段计划） | 2026-09-20 复核并更正三处（Hypothesis 域已删除、`memory.rs` 已并入 `memory/`、表清单含 `causal`） |
| [`yunxi-core-v2-alignment.md`](yunxi-core-v2-alignment.md) | v2 设计图 × 实现的逐格判定；**模块布局以它为准** | 2026-09-19，写于 09-18 重构之后 |
| [`yunxi-conversation-concurrency-v1-optimization-spec.md`](yunxi-conversation-concurrency-v1-optimization-spec.md) | 并发入站、可见投递与工具副作用的因果约束（契约原文） | 机制（`ReplyTicket` / `scope_epoch` / `OutgoingState`）已在 `plugins/model/src/model/` 落地；正文无日期 |
| [`yunxi-core-architecture-current.svg`](yunxi-core-architecture-current.svg) · [`.png`](yunxi-core-architecture-current.png) · [`-by-code.html`](yunxi-core-architecture-by-code.html) | 现状架构图（生成器 `scripts/gen-core-architecture-svg.py`，图上数字为渲染时实测） | 2026-09-19 |
| [`keyword-audit.md`](keyword-audit.md) | 词面/关键词检测全库站点：命令保留、其余改模型判断 | 2026-10-07；PR1=#39 已合入，quiet-commitment=#38 已合入，PR2 为本分支 |
| [`memory-retrieval-quality.md`](memory-retrieval-quality.md) | 记忆召回质量：词面子串换成语义相关 + 地板 + 预算 | 2026-10-08；phase 4 |

> **不要看** [`yunxi-core-v2-design-vs-current.md`](yunxi-core-v2-design-vs-current.md) 的实现列——
> 它引用的是 09-18 重构前的扁平文件（`planner.rs` / `arbiter.rs` / …），行号已全部失效；
> 只有"同名不同义"那几张表还有价值。

---

## 3. 方向：从 MindNet 到 Cortex v3

```text
研究结论（文献）            docs/research/            ← 证据层，逐条核验
   ↓
上游设计（资产布局与训练治理） docs/yunxi-mindnet-v1-design.md
   ↓ 实施策略被取代
已拍板落地方案               docs/yunxi-cortex-v3-landing-plan.md   ← P0–P6
   ↓ 每阶段落地时另建
阶段台账                     docs/cortex-*-ledger.md（尚无）
```

| 阶段 | 内容 | 状态 |
|---|---|---|
| P0 | 资产冻结（persona-corpus）、回放协议、指标基线 | 未开始 |
| P1 | 人格内核 v2+（LoRA/DPO，无 system 提示词盲评达标） | 未开始；证据与风险见 [`research/persona-in-weights.md`](research/persona-in-weights.md) |
| P2 | 决策皮层接线（`说/等/沉默` 走受约束通道）、TurnGate 反射头 | 未开始；依据见 [`research/decision-layer.md`](research/decision-layer.md) |
| P3 | 海马体：主动回忆 + 回忆即强化 | 未开始；依据见 [`research/memory.md`](research/memory.md) |
| P4 | `CortexState`：隐状态 + 预测误差回路 | 未开始；依据见 [`research/affect-and-motivation.md`](research/affect-and-motivation.md) |
| P5 | 自发接触内核化（替换宿主随机抽签） | 未开始 |
| P6 | 持续闭环 + 治理（三速学习、评测门禁） | 未开始；依据见 [`research/learning-loop.md`](research/learning-loop.md) |

**P2 的另一条供给路径（评估稿，未拍板、未实施）**：[`jev-constrained-decision-channel.md`](jev-constrained-decision-channel.md)
——TypeSafe Jev（托管受约束决策模型：`choice`/`score`/`noul` 三种原语，输出不是文本）
的接入评估。它把仓库里"答案空间可枚举"的那几格（影子提问、立场查重、相处证据）从
"提示词约定 + 事后猜解析"换成受约束通道，**且不需要训练权重**；文档同时如实记着两个未决项：
**中文准确率一次都没实测过**、数据出境待定。

**自研可增长模型 + 4c4g 云端部署**：[`yunxi-custom-model-growth-plan.md`](yunxi-custom-model-growth-plan.md)
——4 GB 的真实内存账（实测 GGUF 尺寸）、prefill 才是真瓶颈（17–30 tok/s）、
四种部署形态、自研的两种口径、增长阶梯（词表→记忆→技能→宽度/深度→适配器）与产物流水线。

**评测与验收协议（P0 交付物）**：[`yunxi-eval-protocol.md`](yunxi-eval-protocol.md)
——指标定义、成对门禁、隐藏考试集、裁判纪律、回放字段（含 propensity）、漂移探针与变异测试清单。

**目标升级后的主方案（2026-09-20，重新构思）**： [`yunxi-mindnet-v2-lifelong-plan.md`](yunxi-mindnet-v2-lifelong-plan.md)
——**按用户口径重写为"从零重新构思她应该是什么"**，不是迁移计划：七个一等对象（Self / State / Memory /
Skills / Actions / Heartbeat / Ledger）、六条设计公理、保留·重写·丢弃三张清单、依赖顺序的六步构建、
本地 3–4B + 零提示词允许清单 + 验证器优先的学习闭环 + 自由边界表。

Cortex 目录 `crates/yunxi-core/src/cortex/` **尚不存在**（2026-09-20 核实：core 下 13 个目录、
`lib.rs` 22 个模块，没有 cortex）——本方案是计划，不是现状。

**在办方案**（会改动现状，但不是 Cortex 的一部分）：

| 文档 | 在做的事 |
|---|---|
| [`yunxi-memory-v2-writeback.md`](yunxi-memory-v2-writeback.md) | 让 Core 回合重新写长期记忆（含实测证据：Core 写 0 条，可读的 1367 条里只读得到 673 条） |
| [`yunxi-self-belief-wiring-plan.md`](yunxi-self-belief-wiring-plan.md) | 接上 `SelfBelief` 的三处断口（构造了、零调用者、读侧已通） |
| [`yunxi-world-model-v4-rollout.md`](yunxi-world-model-v4-rollout.md) | 世界模型按价值密度继续接入（R0 已实现，R1 起） |

---

## 4. 研究依据 `docs/research/`

| 文档 | 回答哪个决策 | 一句话结论 |
|---|---|---|
| [`cognitive-architectures.md`](research/cognitive-architectures.md) | 为什么是这个形状：反射 / 皮层 / 脊髓、有界状态、注意力 | 26 个架构逐个核到原始来源；形状站得住，但**三处引用要修**，另有三个便宜且缺着的进口 |
| [`persona-in-weights.md`](research/persona-in-weights.md) | P1：人格能不能进权重、代价是什么 | 64M 这一档**没有任何一手证据**；漂移研究里唯一被验证有效的对策恰是 MVP 要删掉的锚点 |
| [`decision-layer.md`](research/decision-layer.md) | P2：何时说话、何时弃权、受约束解码的代价 | 指标要从"准确率"换成**校准 + 风险–覆盖率**；**弃权不是中性的**（会放大分群差异） |
| [`memory.md`](research/memory.md) | P3：主动回忆、巩固与遗忘、reranker 值不值 | **瓶颈在检索管线**（词面是 `STRPOS`、融合是字典序），不在训练；"回忆即强化"被实现过两次、测过零次 |
| [`affect-and-motivation.md`](research/affect-and-motivation.md) | P4：情绪与动机用什么表示、凭什么更新 | 缺的是**评价层**不是维度数；实测出 `social_energy` 的**双量纲**断层 |
| [`learning-loop.md`](research/learning-loop.md) | P6：三速学习、评测门禁、删除承诺 | 人格头**没有验证器**；回放协议缺 propensity（离线评估因此无定义）；匿名化不成立 |
| [`local-toolchain.md`](research/local-toolchain.md) | 部署前提：本地推理与训练的物理约束 | 方案里的延迟前提**差两个数量级**；另有 prefill、KV 拷贝、生产构建三条结构性成本 |
| [`neuro-sama.md`](research/neuro-sama.md) | 参照系：Neuro-sama 公开记录里到底有什么 | "人格在权重里、没有提示词"是**社群传说**；真正可抄的是**注册式动作接口与职责分离** |
| [`zero-prompt-and-scale.md`](research/zero-prompt-and-scale.md) | 零提示词 + 模型规模 + 放哪台机器 | "零提示词"可行、"零条件"不可行；**3–4B 是可行区间**（工具 3B 已非容量瓶颈、人格下限 ≈2B） |
| [`autonomy-and-learning.md`](research/autonomy-and-learning.md) | 自主任务从哪来、自由的边界、经验怎么写进权重 | 能力来自**环境的成功信号**；**自建技能库实测无效**；自由最大化 = 抬 C3/C4 配额、不动 C1/C2 |

这些文档与设计文档的**分工**：research 只写"文献与公开资料支持什么、不支持什么"，
工程结论写在设计文档里；两者冲突时，冲突本身要写进设计文档，不许两边各说一套。

---

## 5. 台账与收口

| 文档 | 状态 | 怎么读 |
|---|---|---|
| [`core-abstractions-ledger.md`](core-abstractions-ledger.md) | 活的（201 KB，追加式） | 从**文末**往前读；行号与模块位置按写入当时，动手前重验 |
| [`relation-gate-removal-ledger.md`](relation-gate-removal-ledger.md) | 半关闭 | 能力半边已做，用户可见半边待定；行号按 `639cfc5` |
| [`legacy-memory-retirement.md`](legacy-memory-retirement.md) · [`-runbook.md`](legacy-memory-retirement-runbook.md) | 已关闭 | 台账记结论，runbook 记 DROP 证据（备份路径 + sha256） |
| [`yunxi-core-v2-conformance-plan.md`](yunxi-core-v2-conformance-plan.md) | 已关闭 | P0–P9 全部落地，46 个提交；§8/§9 是落地记录 |

---

## 6. 专题运维

| 主题 | 文档 |
|---|---|
| 管理后台（配置 + 记忆 + 标注） | [`admin-dashboard.md`](admin-dashboard.md)（用法）· [`admin-dashboard-ui-reference.md`](admin-dashboard-ui-reference.md)（外部产品调研，后台已上线） |
| QQ 语音通话 / 唱歌 | [`qq-call.md`](qq-call.md) · [`qq-singing.md`](qq-singing.md) · [`upstream-issue-qq-call-avsdk-20050.md`](upstream-issue-qq-call-avsdk-20050.md) |
| 提醒 / 持续 Agent Run | [`reminders.md`](reminders.md) · [`agent-runs.md`](agent-runs.md) |
| surf 灰度与回退 | [`surf-rollout.md`](surf-rollout.md) |
| 数据与隐私 | [`privacy.md`](privacy.md) |
| 本机真库用例 | [`local-database-tests.md`](local-database-tests.md) |
| 构建缓存 | [`build-cache.md`](build-cache.md) |
| **本地大脑**（把宿主接到本地模型） | [`local-brain-runbook.md`](local-brain-runbook.md) · 探针 `scripts/probe-local-model.sh` · 一键起服务 `scripts/run-local-brain.sh` |

---

## 7. 设计演进链：12 份的落地状态

这是一份**设计意图**的时间线，不是"已实现"的清单。落地状态按 2026-09-20 的代码核实。

| 编号 | 文档 | 落地状态（2026-09-20 核实） | 现在看谁 |
|---|---|---|---|
| v1 | [`yunxi-core-v1.md`](yunxi-core-v1.md) | 历史归档：类型清单已漂移（`GoalOwner`/`OpenLoopOwner` 已并成 `Owner`，`Hypothesis` 域已删） | 代码 + §2 |
| v2 需求 | [`yunxi-core-architecture.md`](yunxi-core-architecture.md) | 历史归档：同上 | [`yunxi-core-v2-alignment.md`](yunxi-core-v2-alignment.md) |
| v3.1 | [`yunxi-executive-v3.1-…-clean.md`](yunxi-executive-v3.1-intrinsic-model-implementation-ready-clean.md) | **已实施**：`executive/`、`model/intrinsic/` 是它的落地 | 代码 |
| v4 | [`yunxi-world-model-v4.md`](yunxi-world-model-v4.md) | **部分实施**：域层已落地；行为接入默认关闭；§0.1 是状态表 | §0.1 + [`-rollout.md`](yunxi-world-model-v4-rollout.md) |
| v5 | [`yunxi-model-fabric-v5.md`](yunxi-model-fabric-v5.md) | **部分实施**：本地 intrinsic runtime 与 `Strong→Intrinsic→Reflex` 两档回退是它的落地；**按角色路由那一半零命中**（`ModelRole`/`ModelRouter`/`PrivacyClass`/`SchemaSpec`/`NoEligibleBackend` 全仓无匹配；`plugins/model/src/yunxi/core_model.rs:895` 是档位枚举 `HostModelRoute::{Strong,Intrinsic,Reflex}`） | 代码 + [`jev-constrained-decision-channel.md`](jev-constrained-decision-channel.md) §4.1 |
| v6 | [`yunxi-runtime-foundation-v6.md`](yunxi-runtime-foundation-v6.md) | **部分实施**：任务监督落在宿主 `plugins/model/src/{agent_runs.rs,agent_tasks.rs}`；`TaskSupervisor`/`TaskRecord` 在 core 里零命中 | [`agent-runs.md`](agent-runs.md) |
| v7 | [`yunxi-perception-action-loop-v7.md`](yunxi-perception-action-loop-v7.md) | **未按本文形态实施**：知觉/行动分落在 `world_model/` 与 09-18 的模块重构里 | [`yunxi-core-boundary.md`](yunxi-core-boundary.md) |
| v8 | [`yunxi-affordance-cognitive-io-v8.md`](yunxi-affordance-cognitive-io-v8.md) | **未实施**（自评）：29 条 DoD 已体现 4 / 部分 9 / 缺失 16，类型与模块零命中 | 无 |
| v9 | [`yunxi-evaluation-autonomy-governance-v9.md`](yunxi-evaluation-autonomy-governance-v9.md) | **未实施**：`AutonomyLevel` 全仓零命中 | 思想由 v10 → MindNet 承接 |
| v10 | [`yunxi-learning-adaptation-v10.md`](yunxi-learning-adaptation-v10.md) | **未实施**：没有训练闭环代码；三速学习的设计由 MindNet/Cortex v3 承接 | [`research/learning-loop.md`](research/learning-loop.md) |
| Mind v2 | [`yunxi-mind-v2-final-implementation-ready.md`](yunxi-mind-v2-final-implementation-ready.md) | **已实施**：`mind/`、`state/` 是它的落地 | 代码 |
| TurnGate | [`yunxi-turngate-design.md`](yunxi-turngate-design.md) | **部分实施**：引擎在（`model/turn_gate.rs`），bundle 未产出，Phase 0 恒 abstain | [`tools/turngate/README.md`](../tools/turngate/README.md) |

v2 设计图与对齐过程另有三份：[`yunxi-core-v2-design-redraw.md`](yunxi-core-v2-design-redraw.md)（图）·
[`yunxi-core-v2-conformance-impact.md`](yunxi-core-v2-conformance-impact.md)（影响面，已执行）·
[`yunxi-core-v2-conformance-plan.md`](yunxi-core-v2-conformance-plan.md)（已关闭的计划）。

---

## 8. 评审记录

评审是**当时的结论**，不是待办。当前基线是 [`code-review-2026-09-18-yunxi-core-full.md`](code-review-2026-09-18-yunxi-core-full.md)
（基线 `536ee99`；7 条 high + 上一轮 11 条 high 的逐条复核）。

| 轮次 | 聚合件 | 分片 |
|---|---|---|
| 2026-09-18 | `code-review-2026-09-18-yunxi-core-full.md` | [`review-yunxi-core-2026-09-18/`](review-yunxi-core-2026-09-18/brief.md)（11 分片） |
| 2026-09-17（core 全量） | `code-review-2026-09-17-yunxi-core-full.md` | [`review-yunxi-core-2026-09-17/`](review-yunxi-core-2026-09-17/brief.md)（19 分片，已被下一轮逐片复核） |
| 2026-09-17（全仓 + 纯度） | `code-review-2026-09-17-core-purity.md` | [`review-2026-09-17/`](review-2026-09-17/kovi-review-brief.md)（15 分片） |
| 2026-09-16 / 09-15 / 09-14 | `code-review-2026-09-16-full-tree.md` · `-09-15-favorability.md` · `-09-14-unattended.md` | — |

三个 `brief.md` 是**审查员评分标准**（严重度定义、去重纪律、不得重报清单），可复用；
其余分片是历史取证。分片标题里的 `planner.rs` / `arbiter.rs` / `state.rs` 等文件已不存在——
那是 09-18 重构前的布局。

---

## 9. 行为与事故记录

一次事故一份，都不互相取代：`chat-aphorism-2026-09-14.md` · `chat-shape-ab-2026-09-13.md` ·
`chat-turn-refusal-leak-2026-09-13.md` · `group-addressing-silence-2026-09-14.md` ·
`memory-driven-silence-2026-09-14.md` · `known-issues-log-review-2026-09-12.md`（已被 09-15 覆盖）·
`known-issues-log-review-2026-09-15.md`（最新，含可复跑验证脚本）·
`upstream-issue-qq-call-avsdk-20050.md` · `jarvis-roadmap.md`（路线，阶段 1 由 world model 覆盖）。

它们共同回答一个问题："她当时为什么那样说话"——**Cortex v3 的指标基线（正确沉默率、错误接话率）
应当从这些记录里取口径**，而不是另发明一套。

---

## 10. 文档纪律

1. **每份文档开头一行状态横幅**：`> **状态：** <类别> · <日期> · <一句话指引>`，类别取自 §1 词表。
   日期写文档自己声明的日期；没有声明的写文件写入日期。
2. **文件名稳定**。源码、脚本与配置里有 13 处按文件名引用 `docs/*.md`
   （`yunxi-memory-v2-writeback.md`(8) · `qq-call.md`(8) · `proactive-into-expression-plan.md`(5) ·
   `known-issues-log-review-2026-09-12.md`(3) · `yunxi-turngate-design.md`(2) ·
   `core-abstractions-ledger.md`(2) · 其余各 1)，其中
   `plugins/model/src/admin/config_docs.json` 的引用会显示给用户看。改名或搬文件必须同批改这些引用，
   且 `scripts/check-docs.py` 会拦。
3. **推翻一份文档时加横幅、不重写历史正文**；只有"现状"类文档与代码不符时才改正文
   （改完在横幅里写明复核日期）。
4. **新增文档**：写横幅、写进本地图、写清它取代谁/被谁取代。没有这三样的文档不进来。
5. **落款用实测**：数字（文件数、行数、条数）要写清测量时间与测法；引用论文要给可解析的链接与来源。

---

## 11. 已知缺口（有意留白，不是没注意到）

- **没有一份"记忆系统现状"总览**。今天关于记忆的五份文档各说一段（v2 写回、Mind 情节库、
  legacy 退役、相处信号、隐私保留），P3 动手前需要先补一份现状说明。
- **没有训练/数据治理的操作手册**。P0 的回放协议（含 propensity）、P6 的
  ExperiencePool→Curator→Dataset→Eval→Shadow→Canary→Release 目前只在方案里；
  下一步是把它写成可执行脚本 + 门禁（`tools/` 下）。
- ~~没有"技能/任务条目"的登记格式~~ → 已补进 v2 方案 §7.3（`TaskEntry` 字段 + 四条硬规则）；
  仍缺**审核入口的 UI 与脚本**（P4/P5 落地时补）。
- ~~没有评测口径文档~~ → 已补：[`yunxi-eval-protocol.md`](yunxi-eval-protocol.md)（2026-09-20）。
  阈值待 P0 基线出数后回填。
- **`docs/review-*/` 三个目录共 47 份分片**：其中 09-17 的 19 片已被 09-18 逐片复核，可整体降级为
  历史取证；本轮只补了横幅与指路，没有搬运（搬动会撞上纪律第 2 条）。
