# docs/ 索引

**契约以 `crates/yunxi-core/src` 为准。** 这里的任何一份文档都不是权威——它们要么是
**某一个时刻的快照**，要么是**某一轮的设计意图**。两者都会漂。判断一份文档还算不算数，
先看它开头的横幅与日期。

> 本索引只对**我读过或亲手写的**那些加了说明；没有说明的按文件名归类，不代表我核过内容。

---

## 想找什么，看哪份

| 你想知道 | 看这个 |
|---|---|
| 现在架构长什么样 | `yunxi-core-architecture-current.svg` / `.png`（**2026-09-18 实测**，105 文件 / 87,070 行 · 11 层） |
| 能下钻、逐模块看的架构图 | `yunxi-core-architecture.html`（normify 生成，201 模块 / 160 叶 / 462 API / 45 条依赖箭头） |
| 2025-09 的 v2 设计图 vs 今天的实现 | `yunxi-core-v2-design-vs-current.md`（§8 是箭头级对照） |
| 严格照 v2 图改造要动多少 | `yunxi-core-v2-conformance-impact.md`（§11 是"删了会断哪根线"） |
| 最近一次全量代码评审 | `code-review-2026-09-18-yunxi-core-full.md`（含上一轮 11 条 high 的复核） |
| SelfBelief 怎么接线 | `yunxi-self-belief-wiring-plan.md` |
| proactive 怎么并入表达 | `proactive-into-expression-plan.md`（含"重复其实在宿主"的勘察结论） |
| 设计是怎么一路演进过来的 | `yunxi-core-v1.md` → `yunxi-world-model-v4.md` → … → `yunxi-learning-adaptation-v10.md` |

---

## 1. 现行状态的快照（2026-09）

- `yunxi-core-architecture-current.svg` / `.png` — 现状架构图（10 层 + 两轴 + 单向边界）。
  生成器 `scripts/gen-core-architecture-svg.py`，图上每个数字都是实测。
- `yunxi-core-architecture.html` — normify 产出的可下钻架构图（结构数据在仓库外的
  `~/normify-yunxi-core`）。
- `yunxi-core-v2-design-redraw.svg` / `.png` — v2 设计图的**照抄重绘**（供逐字核对，
  不是现状图）。生成器 `scripts/gen-v2-architecture-svg.py`。
- `yunxi-core-v2-design-redraw.md` — 同一张图的 **Markdown 版**：等宽 ASCII 主图（只用 ASCII 边框，
  刻意避开 East Asian Ambiguous 字符；46 行边框等宽 144 列）+ Mermaid 版 + 右栏的依赖链 /
  删除合并建议 / 图例 + 「怎么读这张图」。**读图先读这一份。**

## 2. v2 设计 vs 现状（2026-09-18）

- `yunxi-core-v2-design-vs-current.md` — 四类差异：骨架对齐 / 同名不同义 4 处 /
  建议被反向执行 5 条 / 实现新增。§8 是**箭头层对照**（19 条连线逐条判定）。
- `yunxi-core-v2-conformance-impact.md` — 严格按 v2 图改造的影响面：要碰 ≈12,000 行、
  净删 ≈2,738（其中 2,568 是删功能）、搬家 ≈9,300。§11 是断线清单。

## 3. 设计文档（按版本，全部是**设计意图**，非现状）

| 版本 | 文件 | 主题 |
|---|---|---|
| v1 | `yunxi-core-v1.md` | 最初的整体设计 |
| v2 | `yunxi-core-architecture.md` | **已挂历史归档横幅**：需求文档 v2.0 快照，类型清单已漂移 |
| v3.1 | `yunxi-executive-v3.1-intrinsic-model-implementation-ready-clean.md` | 执行层与内置模型 |
| v4 | `yunxi-world-model-v4.md` · `yunxi-world-model-v4-rollout.md` | 世界模型 |
| v5 | `yunxi-model-fabric-v5.md` | 模型织物（选路/降级） |
| v6 | `yunxi-runtime-foundation-v6.md` | 运行时地基 |
| v7 | `yunxi-perception-action-loop-v7.md` | 知觉-行动环 |
| v8 | `yunxi-affordance-cognitive-io-v8.md` | 可供性与认知 IO |
| v9 | `yunxi-evaluation-autonomy-governance-v9.md` | 评估与自治治理 |
| v10 | `yunxi-learning-adaptation-v10.md` | 学习与适应 |
| — | `yunxi-mind-v2-final-implementation-ready.md` | 心智子系统 |
| — | `yunxi-memory-v2-writeback.md` | 记忆回写 |
| — | `yunxi-turngate-design.md` | 轮次闸门 |
| — | `yunxi-conversation-concurrency-v1-optimization-spec.md` | 会话并发 |
| — | `yunxi-core-boundary.md` | 边界约定 |

## 4. 评审报告（每份都是**当时**的结论，不代表今天）

- `code-review-2026-09-17-yunxi-core-full.md` — 最近一次全量（19 分片 / 126 条）。
  §10 是修复进度与**两条结论更正**（#11 误报、#2 一半是既定政策）。
- 更早：`code-review-2026-09-17-core-purity.md` · `code-review-2026-09-16-full-tree.md` ·
  `code-review-2026-09-15-favorability.md` · `code-review-2026-09-14-unattended.md`
- `review-2026-09-17/` · `review-yunxi-core-2026-09-17/` — 分片原始报告

## 5. 台账与 runbook（任务来源，**不是**待办清单）

- `core-abstractions-ledger.md` · `relation-gate-removal-ledger.md`
- `legacy-memory-retirement.md` · `legacy-memory-retirement-runbook.md`
- `known-issues-log-review-2026-09-12.md` · `known-issues-log-review-2026-09-15.md`
- `jarvis-roadmap.md`

## 6. 专题

- 隐私与数据：`privacy.md`
- 提醒：`reminders.md`
- QQ 相关：`qq-call.md` · `qq-singing.md` · `upstream-issue-qq-call-avsdk-20050.md`
- 后台：`admin-dashboard.md` · `admin-dashboard-ui-reference.md`
- 对话质量实验：`chat-aphorism-2026-09-14.md` · `chat-shape-ab-2026-09-13.md` ·
  `chat-turn-refusal-leak-2026-09-13.md` · `group-addressing-silence-2026-09-14.md` ·
  `memory-driven-silence-2026-09-14.md`
- `agent-runs.md` · `build-cache.md`
- **本机跑真库用例**：`local-database-tests.md`（含实测步骤与踩过的坑）

---

## 维护约定

- **新增文档时**：在开头写清**日期**与**它是快照还是意图**；被后续工作推翻时，在开头加
  一行指路（像 `yunxi-core-architecture.md` 那样），**不要直接改正文**——留痕比"看起来
  是最新的"重要。
- **本索引只做分类与指路**，不复制内容。文档改名/移走时，顺手改这里一行。
