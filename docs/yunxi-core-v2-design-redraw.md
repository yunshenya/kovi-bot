# yunxi-core v2 认知架构图（Markdown 版）

> **这是什么**：`docs/yunxi-core-v2-design-redraw.svg` / `.png` 的文字版——同一张图。
> 原图是用户提供的《yunxi-core v2 认知架构图》（落款 **2025-09**），本仓库照抄重绘供核对
> （生成器 `scripts/gen-v2-architecture-svg.py`）。
>
> **它是设计意图的快照，不是现状。** 契约以 `crates/yunxi-core/src` 为准。"图 vs 今天"的逐条对照见
> [`yunxi-core-v2-design-vs-current.md`](yunxi-core-v2-design-vs-current.md)（差异清单）与
> [`yunxi-core-v2-alignment.md`](yunxi-core-v2-alignment.md)（对齐结果账：每一格 / 每一条建议的判定与 commit）。

**纲领（图上一句话）**：让每一次经历都能改变未来的行为——从「模拟人脑结构」走向「模拟一个持续变化的心智」。

---

## 1. 主图（等宽 ASCII）

```
     外部世界：用户 - 平台 - 工具 - 环境
  +- 外部世界 -------------------------+
  | 用户 - 平台 - 工具 - 环境          |
  |                                    |
  | +- 适配器 -----------------------+ |    +- 外部平台 -+
  | | ports  -  driver  -  channel   | |    -------->    | QQ / 信息  |
  | +--------------------------------+ |    | 工具 / API |
  |                                    |    +------------+
  +------------------------------------+

              |  事件 / 消息                                    ^  输出 / 行动
              v                                             |
+=== yunxi-core（认知核心） ===================================================================================================================+
|                                                                                                                                              |
|   +- [1] 感知 & 解释层（Perception） ------------------------+  +- [2] 认知状态层（Cognitive State） +  +- [3] 预测与世界模型 -------------+ |
|   | event  ->  intent  ->  attention  ->  channel            |  | cognitive_state  统一的认知状态   |   | world_model  ->  expectation     | |
|   |         (意图识别)    (注意力)     (频道/上下文，含话题) |  | +--------+--------+--------+      |   |      |                 |         | |
|   +----------------------------------------------------------+  | | 情绪   | 关系   | 注意   |      |   |      v                 v         | |
|                                                                 | | Affect | Relat. | Atten. |      |   | prediction  ->  prediction_error | |
|                                                                 | +--------+--------+--------+      |   |                  (事实化，标红)  | |
|                                                                 | | 工作记忆 Working Memory  |      |   +----------------------------------+ |
|                                                                 | +--------------------------+      |                                        |
|                                                                 | | ..........               |      |                                        |
|                                                                 | +--------------------------+      |                                        |
|                                                                 +-----------------------------------+                                        |
|                                                                                                                                              |
|   v 感知落到状态与记忆                             v 认知状态进入预测                        v 误差触发状态更新                              |
|                                                                                                                                              |
|   +- [4] 记忆系统（Memory） -------------------------------------+  +- [5] 状态转换 / 归纳器 +                                               |
|   | memory_trace  ->  encoding  ->  promotion  ->  consolidation |  | state_transition      |                                                |
|   |     | 痕迹(短期)     (编码)       (升格)         (归纳)      |  |                       |                                                |
|   |     |                                                        |  | 把预测误差转化为      |                                                |
|   |     |         long_term_memory  ->  decay & reinforcement    |  | 各模块的状态变化      |                                                |
|   |     |            (长期记忆)          (衰减 / 强化)           |  +-----------------------+                                                |
|   | +---v--------------------------------------------------+     |                                                                           |
|   | | 反思节拍（Reflection Tick）                          |     |                                                                           |
|   | | 结算痕迹 - 判断升格 - 归纳重组 - 更新记忆            |     |                                                                           |
|   | +------------------------------------------------------+     |                                                                           |
|   +--------------------------------------------------------------+                                                                           |
|     ^ 预测误差 --（触发状态更新）--> state_transition                                                                                        |
|     ^ 反思节拍驱动记忆链（图中记忆链的虚线 = 触发/时序，不是调用）                                                                           |
|                                                                                                                                              |
|     ^v 记忆层 <-> 动机 / 表达 / 执行（原图为双向箭头）                                                                                       |
|   +- [6] 动机与目标层 -----+  +- [7] 表达驱动层 ------+  +- [8] 执行层（Executive） ------------+  +- [9] 能力层 ----------+                 |
|   | goal  ->  open_loop    |  | expression_drive      |  | executive  ->  +- 决策结果 --------+ |  | model  ->  action     |                 |
|   | (目标)    (未完成事项) |  |      ->  impulse      |  | (决策)         | speak  -  wait    | |  | (大模型 LLM)   (行动) |                 |
|   +------------------------+  | (表达驱动力)   (冲动) |  |                | silence           | |  +-----------------------+                 |
|                               +-----------------------+  |                +-------------------+ |                                            |
|                                                          +--------------------------------------+                                            |
|     v 执行层 / 能力层 交给运行时调度                                                                                                         |
|                                                                                                                                              |
|   +- [10] 运行时（Runtime） ------------------+                                                                                              |
|   | 节拍调度 - 事件队列 - 反思触发 - 资源管理 |                                                                                              |
|   +-------------------------------------------+                                                                                              |
|                                                                                                                                              |
|   +- [11] 支撑模块（基础设施） ----------------------------+    <------->    +- 外部能力 ------------------------------+                     |
|   | ports(接口定义) - driver(平台适配) - channel(消息通道) |                 | QQ / IM   搜索 / 工具   数据库   ...... |                     |
|   +--------------------------------------------------------+                 +-----------------------------------------+                     |
|                                                                                                                                              |
+==============================================================================================================================================+
```

> **排版说明**：边框与箭头只用 ASCII（`+ - | > < v ^`），正文是 CJK。
> 这是刻意的——`① ─ │ ► · …` 这类 **East Asian Ambiguous** 字符在等宽字体里可能占 1 列也可能占 2 列，
> 混进 CJK 图里必然错位。本图每一行都按"ASCII = 1 列、CJK = 2 列"对齐（46 行边框等宽 144 列）。

---

## 2. 同一张图（Mermaid 版）

> 支持 Mermaid 的渲染器可以直接看图；不支持时看 §1。

```mermaid
flowchart TB
  subgraph sg_world["外部世界：用户 · 平台 · 工具 · 环境"]
    adp["适配器（Ports / Driver / Channel）<br/>ports · driver · channel"]
  end
  plat["外部平台<br/>QQ / 信息 · 工具 / API"]
  adp -->|"输出 / 行动"| plat

  subgraph sg_core["yunxi-core（认知核心）"]
    direction TB
    subgraph sg_perc["[1] 感知 & 解释层（Perception）"]
      direction LR
      ev["event"] --> it["intent<br/>意图识别"] --> att["attention<br/>注意力"] --> ch["channel<br/>频道 / 上下文（含话题）"]
    end
    subgraph sg_state["[2] 认知状态层（Cognitive State）"]
      cs["cognitive_state<br/>情绪 Affect · 关系 Relation · 注意 Attention · 工作记忆 Working Memory"]
    end
    subgraph sg_pred["[3] 预测与世界模型"]
      wm["world_model"] --> exp["expectation"]
      wm --> prd["prediction"]
      exp --> perr["prediction_error<br/>（事实化）"]
      prd --> perr
    end
    subgraph sg_mem["[4] 记忆系统（Memory）"]
      direction LR
      mt["memory_trace<br/>痕迹（短期）"] -.-> enc["encoding<br/>编码"] --> prom["promotion<br/>升格"] --> cons["consolidation<br/>归纳"] --> ltm["long_term_memory<br/>长期记忆"] --> dec["decay &amp; reinforcement<br/>衰减 / 强化"]
      refl["反思节拍（Reflection Tick）<br/>结算痕迹 · 判断升格 · 归纳重组 · 更新记忆"]
    end
    st["[5] 状态转换 / 归纳器<br/>state_transition：把预测误差转化为各模块的状态变化"]
    subgraph sg_mot["[6] 动机与目标层"]
      goal["goal<br/>目标"] --> ol["open_loop<br/>未完成事项"]
    end
    subgraph sg_drive["[7] 表达驱动层"]
      edr["expression_drive<br/>表达驱动力"] --> imp["impulse<br/>冲动"]
    end
    subgraph sg_exec["[8] 执行层（Executive）"]
      exe["executive<br/>决策"] --> dcs["决策结果<br/>speak 说话 · wait 等待 · silence 沉默"]
    end
    subgraph sg_cap["[9] 能力层"]
      mdl["model<br/>大模型（LLM）"] --> act["action<br/>行动"]
    end
    run["[10] 运行时（Runtime）<br/>节拍调度 · 事件队列 · 反思触发 · 资源管理"]
    sup["[11] 支撑模块（基础设施）<br/>ports 接口定义 · driver 平台适配 · channel 消息通道"]
  end
  ext["外部能力<br/>QQ / IM · 搜索 / 工具 · 数据库 · ……"]

  adp -->|"事件 / 消息"| sg_perc
  sg_perc --> sg_state
  sg_state --> sg_pred
  sg_perc --> sg_mem
  sg_state --> sg_mem
  sg_pred -->|"触发状态更新"| st
  sg_mem --> st
  sg_mem <--> sg_mot
  sg_mem <--> sg_drive
  sg_mem <--> sg_exec
  sg_mot --> sg_drive --> sg_exec --> sg_cap
  st <--> sg_cap
  sg_exec --> run
  sg_cap --> run
  sup <--> ext

  classDef dashed stroke-dasharray: 5 5
  class ch,refl,dcs,ext dashed
```

---

## 3. 右栏：模块依赖图（单向依赖）

原图右栏那 11 行，是这张图**真正的硬主张**——它等价于一份"合法依赖表"：

| # | 依赖链 |
|---|---|
| 1 | `ports → driver → channel` |
| 2 | `event → intent → attention → channel` |
| 3 | `cognitive_state`（内含 affect / relation / attention / working_memory） |
| 4 | `world_model → expectation → prediction` / `prediction_error` |
| 5 | `memory_trace → encoding → promotion` / `consolidation → long_term_memory → decay` |
| 6 | `state_transition` |
| 7 | `goal → open_loop` |
| 8 | `expression_drive → impulse` |
| 9 | `executive →（speak / wait / silence）` |
| 10 | `model → action` |
| 11 | `runtime` |

## 4. 右栏：删除 / 合并建议

### 4.1 建议删除（12 条）

| 模块 | 图上给的理由 |
|---|---|
| `planner` | 非通用 CPU |
| `proactive` | 改为事件源并入表达 / 目标 |
| `arbiter` | 并入 executive 决策 |
| `working_state` | 并入 cognitive_state |
| `independent ExpectationTracker` | 合并 |
| `PendingOutgoing` | 合并到 delivery |
| `AttentionBudget` | 已无用 |
| `executive::confidence` | 暂无明确语义 |
| `HardPriority` | 暂无明确语义 |
| `ExecutiveTierDecision` | 暂无明确语义 |
| `CognitiveBudget` | 暂无明确语义 |
| `consistency` | 暂无明确语义 |

### 4.2 建议保留 / 接上（7 条）

| 模块 | 图上给的动作 |
|---|---|
| `detect_conflict` | 接入冲突决策 |
| `resolve_conflict` | 接入冲突决策 |
| `expire_expectations` | 接入预期到期 |
| `conversation` | 作为领域上下文 |
| `mind` | 作为顶层编排 / 门面 |
| `intent` | 保留在感知 / 解释边界 |
| `ports` / `driver` / `channel` | 保留 |

### 4.3 其他注意点（4 条）

1. **不新增** `Thought` / `Self Model` / `Sleep` 模块（先保证证据归集）。
2. 所有状态变化通过 `StateChange` / `StateReducer` 统一处理。
3. Memory Consolidation 只在需要时调用 LLM。
4. Expression 采用：`Drive → Impulse → Executive → Decision`。

## 5. 图例（原图给的口径）

- **线型**：信息 / 关系（单向）· 触发 / 时序 · 可造 / 可计算 · 核心处理 · 认知状态 · 记忆系统 · 执行 / 表达 · 基础支撑。
- **虚线框** = 原图里的虚线：`channel`（频道 / 上下文）· 反思节拍 · 决策结果 · 外部能力。
- **红色** = `prediction_error`，旁边注「（事实化）」，它有一根箭头写「触发状态更新」指向 `state_transition`。

## 6. 怎么读这张图（四条）

1. **当分层契约读，不要当模块清单读。** 它的分层直觉（六段记忆链、反思节拍、表达三态、
   状态写入单一通道、Drive → Impulse → Executive → Decision）全部原样活到了今天；
   而它的"删除建议"是按"像不像人脑的一个器官"裁的，事后证明 `planner`（唯一调模型处）、
   `arbiter`（出向动作唯一仲裁者）、`proactive`（主动开口唯一入口）都必须存在。
2. **先读结果账，再读差异清单。** 两份对照写于同一天的不同阶段：
   [`yunxi-core-v2-design-vs-current.md`](yunxi-core-v2-design-vs-current.md)（**00:50–01:34**）说那几条建议
   被"反向执行"；[`yunxi-core-v2-alignment.md`](yunxi-core-v2-alignment.md)（改到 **17:06**，即当前 HEAD）记录的是
   它们**以"并"的方式落地**——`planner → executive/plan.rs`、`arbiter → executive/arbiter.rs`、
   `proactive → runtime 的 initiative-gate + ExpressionSilenceReason`、`working_state → state 聚合里的一格`。
   先读到 00:50 那份会得出过时的结论。
3. **三处勘误（图错、代码对，判定不照造）**：① `model → action`——代码里模型不产行动；
   ② `ports → driver → channel` 不是调用链（三者都由 runtime 装配）；③ 巩固不调模型。
4. **图自己有一处矛盾**：它一边画 `prediction_error ─（触发状态更新）→ state_transition`，
   一边建议删掉 `expectation`——可误差正是从预期结算出来的。今天的实现选择留预期，
   并把它升格成四类「未来 / 过去」之一（`Goal` / `OpenLoop` / `Expectation` / `Memory`）。

---

*配套文件*：`docs/yunxi-core-v2-design-redraw.svg` / `.png`（同一张图）·
`docs/yunxi-core-architecture-current.svg` / `.png`（**现状**架构图）·
`docs/yunxi-core-architecture.html`（可下钻的逐模块图）。
