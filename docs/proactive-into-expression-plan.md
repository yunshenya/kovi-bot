# proactive 并入表达：实施方案（2026-09-18 勘察后重写）

> 用户拍板：**完整并入——判定只在回合内做一次。**
> 本文是动手前的勘察结论与 commit 拆分。**勘察推翻了 v2 那句一行建议给我的最初理解**，
> 所以先把形状写清楚再改。

---

## 1. 勘察结论：真正重复的不是"模块"，是**宿主里的两条机制**

v2 图右下写着"`proactive`（改为事件源并入表达/目标）"，读起来像是"拆掉 Core 里一个
独立判定模块"。**实际不是。** Core 那边早就改好了——`runtime/mod.rs` 的文档原话：

> 现在判定发生在 Runtime 里：表达系统、校准读数、预期账本、未结之事、目标、关系、
> 念头都是**这一份真实状态**，宿主只负责把候选端过来。

真正的问题在**宿主**：`plugins/model/src/proactive_chat/mod.rs` 里有**两条互不相干的
主动开口机制**。

| | 私聊主动接触 | 自主会话回合 |
|---|---|---|
| 入口 | `plan_private_reach_out(user_id)`（:492，调用者 :608 / :1149） | `start_autonomous_conversation_loop()`（:231）→ `run_autonomous_conversation_tick`（:248） |
| 判定 | 调 Core 的**专用 API** `bridge.decide_initiative(request)`（:554） | 不用专用 API |
| 落地 | **宿主自己造动作**：选话题（还调一次模型）→ 选媒介 → `SpeakAction::from_opportunity(...)`（:628） | `submit_autonomous_conversation_tick(...)`（:289）→ **事件**进 Core，走正常队列/注意/规划/仲裁/投递 |

**这就是重复**：私聊那条**整条绕开了 Core 的回合**——判定用专用 API，措辞用宿主的模型
调用，动作由宿主构造；而自主回合那条老老实实走事件。同一件事两套实现，于是：

- **两套沉默词汇**：`ProactiveSilenceReason`（9 个变体，`proactive.rs`）与
  `ExpressionSilenceReason`（8 个变体，`expression.rs`）——"她为什么没开口"有两个答案；
- **同一件事判两次**：专用 API 判一次"该不该"，若它去走事件，Core 的回合里的表达判定
  还会再判一次；
- **措辞绕过了那条单向边界**：私聊主动那条的 `SpeakAction` 是宿主构造的，而全仓
  "core 决定是否表达、模型只决定如何表达"那条边界，在它身上没有生效过。

**另外一条硬事实**：`AutonomousConversationTickEvent`（`event.rs:937`）只带路由信息
（`conversation_kind` / `person_id` / `claim_token`），**不带任何宿主侧读数**。所以
Core 在回合里根本不知道"这一轮为什么存在"——判定要并进回合，读数就得跟着事件走。

---

## 2. 目标形状

```
宿主                                        Core
────                                        ────
挑出"谁最近有动静" ──┐
关系等级 / 记忆锚点 ─┤ 打包成读数
社会电量 / 系统负载 ─┘
                        ──tick 事件（带读数）──▶  回合：
                                                 注意 → 情境 → 表达判定（唯一判定点）
                                                 → 规划（唯一调模型处）→ 仲裁 → 投递
```

- **一个判定点**：回合内一次。`decide_initiative` 整条删掉。
- **一套沉默词汇**：`ProactiveSilenceReason` 并进 `ExpressionSilenceReason`
  （或反过来——见 §4 待定项）。
- **措辞回到 Core**：私聊主动那条不再自己造 `SpeakAction`，由 planner 走同一条路。
- 宿主保留的只有它**独有的事实**：谁最近有动静、关系等级、记忆锚点、社会电量、
  系统负载、全局闸门。这些本来就只有宿主知道，不进 Core 的持久状态。

---

## 3. 四个可回滚的 commit

### commit 1：事件带上宿主读数（**纯新增，零行为变化**）
- `AutonomousConversationTickEvent` 加 `context` / `candidate` / `tuning` 三个字段，
  全部 `#[serde(default, skip_serializing_if = "Option::is_none")]`。
  类型已具备条件：`ProactiveContext` / `ProactiveCandidate` 都 derive 了 `Copy` +
  `PartialEq, Eq` + `Serialize`，并有**手写 `Deserialize`**（`proactive.rs:154 / :335`）；
  `ProactiveTuning` 是纯数据。
- 宿主在提交 tick 时挂上读数。
- 测试：serde 往返 + **旧载荷 `{}` 仍可读**（向后兼容）。
- **本 commit 之后没有读者**——这一点要在提交信息里写明白，它是四步里的中间态。

> **前置（勘察新发现）**：tick 提交处（`proactive_chat/mod.rs:289`）**手上只有 `claim`**，
> 候选与读数是在另一条路（`plan_private_reach_out`）里算的。所以 commit 1 之前要先
> **把候选构造抽成宿主侧一个可复用函数**，让两条路都能拿到它。这是勘察推翻原计划的地方。

### commit 2：回合内用这些读数做判定
- Core 在 `AutonomousConversationTick` 回合里，用事件上的读数跑 `proactive` 评分，
  结果进**表达判定**（而不是另开一个返回 `ProactiveDecision` 的出口）。
- 宿主私聊那条改为：不再调 `decide_initiative`，改为**提交带读数的 tick**。
- **产品行为会变**：`call_motives` 白名单、冷却、配额这些现有口径要重新走一遍，
  确认在新的单一判定点下语义不变。

### commit 3：合并两套沉默词汇
- 把 `ProactiveSilenceReason` 的 9 个变体并进 `ExpressionSilenceReason`。
- 判据：**同一个"没开口"只允许有一个答案**。合并方向见 §4。

### commit 4：删掉整条专用 API
- 删 `CognitiveRuntime::decide_initiative`（`runtime/mod.rs:1100`）、
  `CoreBridge::decide_initiative`（`bridge.rs:1304`）、`InitiativeRequest`、
  `ProactiveDecision`、`ProactiveOpportunity` 里只服务于它的部分。
- `proactive_chat` 删除话题选择与 `SpeakAction::from_opportunity` 那条宿主构造路径。
- **验证**：未接线基线（`scripts/ci-check-wired.sh`）里与这条相关的条目应消失。

---

## 4. 动手前要定的一件事

**两套沉默词汇往哪边合并？**

- **并入 `ExpressionSilenceReason`**（推荐）：表达判定是那个"唯一的决策点"，
  主动开口只是它的一种输入。代价是 `expression.rs` 多 9 个变体。
- **并入 `ProactiveSilenceReason`**：保主动那套更细的理由。代价是"沉默"这个通用概念
  会挂在 proactive 这个名字下，语义反了。

---

## 5. 这次勘察纠正的三处判断

1. **"proactive 是个要拆掉的独立判定模块"** —— 错。判定早就在 Core 里了。
2. **"事件源那一半没做"** —— 错。自主会话回合那条**已经**是事件源。
3. **"主要是 Core 内部的合并"** —— 错。**重复在宿主**：私聊主动那条整条绕开了 Core
   的回合，连措辞都是宿主自己造的。这条才是"core 决定是否表达、模型只决定如何表达"
   那条边界上真正的漏洞。

---

*配套：`yunxi-core-v2-conformance-impact.md` §11（删了会断哪根线）、
`yunxi-core-v2-design-vs-current.md` §8（箭头层对照）。*
