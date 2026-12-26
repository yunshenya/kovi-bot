# docs/ 文档地图

> **状态：** 现状 · 2026-12-27 · 本页保留历史索引。运行入口与部署契约以当前源码和工作流为准。

## 0. 先读这几份

| 想知道 | 读 |
|---|---|
| 目前怎样接入 QQ、暂停发送和核对回执 | [项目首页](../README.md) |
| 双进程部署与恢复 | [本地发布说明](../.github/deploy/README.md) |
| 哪些测试会运行 | [CI 工作流](../.github/workflows/ci.yml) |
| 动作状态、领取与回执 | [投递协议](../crates/yunxi-contracts/src/delivery.rs) 和 [发件箱](../apps/yunxi-agent/src/jarvis/server/outbox.rs) |
| 评估与候选 | [离线实验读者](../scripts/ci-yunxi-lab.py) 和 [运行网络清单](../apps/yunxi-agent/src/jarvis/server/inventory.rs) |

下面保留原有文档在编写时的分类。涉及已退役的 Surf、旧 Core、旧数据库后台的内容用于历史对照。旧代码链接固定到删除前的版本，不能据此操作当前服务。

## 1. 状态词表（`> **状态：** <类别> · <日期> · <一句话>`）

| 类别 | 含义 | 能不能当契约读 |
|---|---|---|
| **现状** | 描述今天已落地的行为 | 能，且正文应能被代码验证；与代码不符时改文档 |
| **运维** | 部署、配置、排障 | 操作步骤能照做；行为描述以代码为准 |
| **台账** | 按时间追加的迁移/收口记录 | 不是待办清单；看它的**最新一节** |
| **评审记录** | 某一时刻的评审结论 | 不能；按日期读 |
| **实验记录** | 某一时刻的实验或线上观测 | 不能；它是取证，不是规格 |
| **研究依据** | 文献与公开资料的复核结论 | 不能当实现声明读 |
| **设计快照** | 过去某一轮的设计意图 | 不能；可能已实施、部分实施或从未实施 |
| **历史归档** | 已被取代 | 不能；保留作为取证 |

三条禁令：**别把设计快照当规格读**；**别把评审记录当待办读**；**别拿文件名里的版本号当现状**。

判据由 [`scripts/check-docs.py`](../scripts/check-docs.py) 机械检查（横幅存在且用词合法、
文档内相对链接可解析、代码引用的 docs 文件存在）。改动文档后跑一次：
`python3 scripts/check-docs.py`。

## 2. 现状

| 文档 | 状态 | 说明 |
|---|---|---|
| [`yunxi-core-boundary.md`](yunxi-core-boundary.md) | 设计快照 | 原 QQ 适配器与 Core 的边界 |
| [`memory-retrieval-quality.md`](memory-retrieval-quality.md) | 现状 | 记忆召回的质量口径与实测 |
| [`deep-memory.md`](deep-memory.md) | 现状 | 深记忆的事实、画像、表达卡与后台蒸馏 |
| [`mc-brain.md`](mc-brain.md) | 现状 | Minecraft 里的单脑决策：sidecar 递情境卡，同一个 owner 会话决定一个动作 |
| [`douyin-spark.md`](douyin-spark.md) | 现状 | 每日续火花：机器人定时间/文案/重试，sidecar 只负责发送；掉登录发二维码，芸汐可查状态 |
| [`self-improvement-sandbox.md`](self-improvement-sandbox.md) | 设计稿 | 给她一个能改代码、但不能接管生产的沙箱（三平面、VM 规格、分阶段） |
| [`self-scheduling.md`](self-scheduling.md) | 现状 | 她自己的一份安排（`plans`）：到点叫醒、回执、可执行验证与两道闸门 |
| [`blog-authoring.md`](blog-authoring.md) | 现状 | 创作：说说/文章草稿/摘抄/图片发到博客，QQ 空间说说走 NapCat 扩展接口；只在主人私聊、默认关闭 |

## 3. 运维

| 文档 | 状态 | 说明 |
|---|---|---|
| [`surf-rollout.md`](surf-rollout.md) | 历史归档 | 旧 Surf 灰度阶段，当前停发见项目首页 |
| [`admin-dashboard.md`](admin-dashboard.md) | 运维 | 管理后台使用说明 |
| [`legacy-yunxi-retirement.md`](legacy-yunxi-retirement.md) | 运维 | `yunxi_*` 数据面下线证据、部署状态与恢复方式 |
| [`admin-dashboard-ui-reference.md`](admin-dashboard-ui-reference.md) | 设计快照 | 后台 UI 的外部调研取证 |
| [`build-cache.md`](build-cache.md) | 运维 | 构建缓存与 `target/` 清理 |
| [`local-brain-runbook.md`](local-brain-runbook.md) | 运维 | 把宿主接到本地模型 |
| [`local-database-tests.md`](local-database-tests.md) | 运维 | 本机跑 PostgreSQL / Redis 用例 |
| [`privacy.md`](privacy.md) | 运维 | 本地持久化数据与保留口径 |
| [`legacy-memory-retirement-runbook.md`](legacy-memory-retirement-runbook.md) | 运维 | legacy 记忆库归档/下线的 DROP 与备份证据（已执行完） |

## 4. 台账与记录

| 文档 | 状态 | 说明 |
|---|---|---|
| [`yunxi-agent-ledger.md`](yunxi-agent-ledger.md) | 台账 | 芸汐自主智能体实施台账总索引（P0–P5 历史原样拆档至 `docs/ledger/`，合成求证预算线已封存） |
| [`legacy-memory-retirement.md`](legacy-memory-retirement.md) | 台账 | legacy 记忆库退役过程（已关闭） |
| [`neobot-learnings-2026-09-26.md`](neobot-learnings-2026-09-26.md) | 在办方案 | 从 NeoBot 移植经验的交接记录 |
| [`code-review-2026-09-24-full-tree.md`](code-review-2026-09-24-full-tree.md) | 评审记录 | 全仓评审基线 f6626d1 |
| [`code-review-2026-10-03-full-tree.md`](code-review-2026-10-03-full-tree.md) | 评审记录 | 全仓评审（2026-10-03） |
| [`known-issues-log-review-2026-09-12.md`](known-issues-log-review-2026-09-12.md) | 实验记录 | 日志巡检窗口 09-06→09-12 |

## 5. 路线图

| 文档 | 状态 | 说明 |
|---|---|---|
| [芸汐独立自主智能体 · v2.1 范围收窄与人味架构定稿](yunxi-autonomous-agent-architecture-v2.1-scope.md) | 已拍板方案 | 2026-12-18 定稿：立即封存合成求证线、情绪与作息升级为全局自我状态、连续感知行动环（快瞥一眼 + 慢沉浸 + 内心便签 + 双层动作）、先修生产 Surf 全局锁并落地 WP-A/B/F/C/D/E |
| [连续感知行动环单向停机切换方案（WP-C）](cutover-runbook-wp-c.md) | 已拍板方案 | 单机单主人停机一次性切换检查清单、代次围栏（GenerationFence）口径与回退路径 |
| [芸汐独立自主智能体总体架构设计 · 第二版](yunxi-autonomous-agent-architecture-v2.md) | 设计快照 | 当前评审稿。整合自主选题、因果推断、元认知、记忆巩固、人格与学习，给出 24 项预测、五组认知实验和逐步迁移方案，尚未实施 |
| [芸汐独立自主智能体总体架构设计 · 第一版](yunxi-autonomous-agent-architecture.md) | 设计快照 | 保留最初的独立进程、目标规划、能力组合、跨端提醒与回退设计，供版本对照 |
| [`surf-neural-architecture.md`](surf-neural-architecture.md) | 设计快照 | Surf 的 20 项预测任务、训练数据、验证与接入方案。首轮聚焦续句和群聊插话，尚未实施 |
| [`jarvis-roadmap.md`](jarvis-roadmap.md) | 设计快照 | 个人贾维斯的长期设想；阶段 1 由 world model rollout 覆盖，其余未有后续落地 |

## 6. 研究依据

[`docs/research/`](research/) 是文献与公开资料的逐条复核结论（10 份），**不含实现声明**；
它回答"证据支持什么"，不回答"我们现在实现了什么"。
