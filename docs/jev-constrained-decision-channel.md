# TypeSafe Jev 接入评估：把"枚举字段"交给托管受约束决策模型

> **状态：** 设计快照 · 2026-09-23 · 可行性评估与接入设计；**未拍板、未实施、未真机调用过一次**；全部行号按 `a95b470`

这份文档回答一个问题：**要不要、以及怎么把 TypeSafe 的 Jev 接进 kovi-bot**。
它不是承诺，也没有跑过任何一次真实调用——第 8 节把"哪些结论是读代码得出的、
哪些是官方自陈、哪些完全没验证"分开写清楚了。

---

## 0. 结论

**技术上高度契合，因为仓库自己的教义就是 Jev 的形状；真正的变量只有两个——
中文判定准不准、以及愿不愿意把聊天正文多发给一家美国公司。**

三条支撑：

1. [`yunxi-cortex-v3-landing-plan.md`](yunxi-cortex-v3-landing-plan.md) 已经写死了判据：
   "模型产出的决策必须由服务端强制的合法性约束（受约束解码 / 函数调用参数 / 枚举答案空间）。
   **禁止"模型自由写 JSON、Core 事后猜"。**"Jev 的三种原语就是这条教义的托管实现。
2. 同文档记录本地实现卡在"**未训练权重 + 未接线生产**"（`DecisionGrammar` 三件套就绪、没权重）。
   Jev 是**免训练**走通同一个缺口的另一条供给路径。
3. [`model-instruction-inventory.md`](model-instruction-inventory.md) §5 自己点名："反思的 JSON schema
   ……这是协议规则明确禁止的形态……**这是这份清单里最该优先做的一项**。"那一格正是 Jev 的靶心（§6）。

**但它不是替换，是分工**：Jev 不吃图像、不生成文本、不做计数与日期；仓库里凡是要写正文、
要算数、要落验证器的地方，它一律不适用（§3.3）。

---

## 1. 为什么"匹配"这件事不需要猜

评估一个外部模型能不能替掉某个格子，通常要先定义指标。这次不用：仓库已经有一份
逐条过判据的底账，判据是同一句话——**"删掉它，模型还能不能做对？"**
（[`model-instruction-inventory.md`](model-instruction-inventory.md) 开篇）。

把这句话换个问法就是 Jev 的适用性判据：

> **这个格子的答案，能不能在提问之前就写全？**

- 能写全（三选一、是/否、0~1 分）→ Jev 直接吃，且**结构上不可能答出集合外的值**。
- 写不全（要写一句话、要列若干项、要算）→ 留给生成模型。

下面第 3 节就是按这条判据把仓库里的格子分完类的。

---

## 2. Jev 是什么（外部事实）

来源：官方文档 <https://docs.typesafe.ai/>（`/introduction`、`/introduction/quickstart`、
`/primitives/choice`、`/models`、`/confidence`、`/concepts/state`、`/model-jaggedness/jev-1.13`），
以及 <https://en.wikipedia.org/wiki/Jev_(AI_model)>。以下均为**官方口径**，不是本仓库实测。

### 2.1 请求形状与三种原语

```text
POST https://api.typesafe.ai/v1/systemone
{ "state": <字符串 | JSON 对象 | 文本数组>,
  "model": "jev-1.13.0",
  "questions": { "<你自己起的 id>": { "type": ..., "instructions": ..., ... } } }
```

| 原语 | 问什么 | 回什么 |
|---|---|---|
| `choice` | 从给定选项里选一个（选项写在 `criteria`：键=选项名，值=该项的判据） | `choice` + `probabilities` + `confidence` |
| `score` | 对有序档位打分 | `score` + `probabilities` + `confidence` |
| `noul` | 一句命题是真是假 | `noul`（0~1，**没有** `confidence`） |

四条对设计有直接影响的机制：

1. **一次请求里所有问题并行、彼此隔离**地看同一份 `state`，"加问题几乎不增加响应时间"。
   这与本仓库"一次问一件事、别让模型写复合 JSON"的写法天然同构。
2. **`confidence` 是从 `probabilities` 算出来的一个数**，官方明说"你要不满意可以自己按
   `probabilities` 另算"——对仓库里那些**已经按置信度阈值做门限**的格子（如
   `relation_evidence.rs` 的 `MIN_CONFIDENCE = 0.6`）是直接可用的替换。
3. 官方推荐的用法是**按风险分档**：高置信自动执行 / 中置信谨慎或复核 / 低置信不执行。
4. 官方反复强调**把复合判断拆成原子问题，再用代码合成**——权重写在代码里，不写在提示词里。
   这条与 [`yunxi-cortex-v3-landing-plan.md`](yunxi-cortex-v3-landing-plan.md) 的分工完全一致。

### 2.2 官方自陈的失效面（照抄，因为这是选择依据）

`jev-1.13` 的 jaggedness 页面列了九类，对本仓库有直接后果的是这五条：

| 失效面 | 对本仓库意味着什么 |
|---|---|
| **字面理解**：它答你写的问题，不是你心里那个问题 | 现在提示词里那些"结合语气、反讽、引用与转述判断"的边界，必须逐条落成 `criteria`。漏写的半句不会自动被常识补上 |
| **不做数学与计数**（含"数一数有几项"） | 仓库里任何计数仍留在代码里；官方给的替代写法是"逐项问 Noul 再自己加" |
| **不做日期比较** | 时间判断留在代码里（仓库本来也是这么做的） |
| **大而杂的 state 会掉准确率** | 要"先过滤再送"，不能把整段上下文甩进去 |
| **不生成文本** | 任何要写正文的格子一律不适用 |

另有：对抗性内容需要自己写严提示词并测边界；相互矛盾的 instruction/criteria 会掉分。

### 2.3 语言、价格、限流、上下文、数据政策

- **语言**：英语是主要训练语言；**其他语言（含 CJK）"handled but not equally well"**，
  官方要求"拿你自己的内容测过再依赖它"。**这是本次评估里最大的未知项**——本仓库的判定
  全是中文（"滚吧"、反讽、方言、转述）。
- **价格**：`$42 / Btok` 输入（≈ `$0.042 / Mtok`），**输出免费**。按一次判定 2000 token 估，
  单次约 `$8.4e-5`（万分之一美分量级）。
- **限流**：250,000 token/秒、1,200 请求/分钟，且官方写明**正在动态调整、可能不通知就变**；
  超限返回 429（SDK 会按 `retry-after` 退避）。
- **上下文**：单请求 64k；其中 `state` + 最长问题 ≤ 32k。
- **输入**：仅文本。图片、音频、视频不支持。
- **数据**：官方声明不用客户请求/响应做训练，企业版有零保留（ZDR）；**不为客户做微调或 LoRA**，
  同一版权重服务所有账号，领域知识靠 `state` + `criteria` 表达。

---

## 3. 匹配面：仓库里"要求模型出结构化判定"的格子

方法：全仓 grep 约束输出的提示词 + `with_purpose` 打点 + 逆向枚举"哪些文件真的会调模型"，
再逐条读回包契约。**结论：判定面全部在 `plugins/model/src/**`；`crates/` 内零命中**
（`crates/yunxi-core` 连 HTTP 客户端依赖都没有，物理上发不出模型请求）。

### 3.1 完全可枚举 —— 可 1:1 换（首选）

| 格子 | 位置（`a95b470`） | 现在的契约 | 换成 Jev |
|---|---|---|---|
| **影子提问**"这一轮她会开口吗" | 调用 `yunxi/decision_shadow_ask.rs:146`；提示词常量 `yunxi/core_model.rs:394` | 8 token，只允许 `continue / wait / end`，温度 0 | **1 个 `choice`（3 项）**。而且它天然要的是"她会怎么判"，正是校准概率的用途 |
| **立场查重**"这两句是不是同一个看法" | `yunxi/mind_runtime.rs:2554-2598` | 8 token，`same / different`；解析是 `.starts_with("same")`（` :2593-2597`） | **1 个 `noul`**。顺带修掉现在这个 fail-open 解析——任何非 `same` 的文本（含垃圾）都被当成 `different` |
| **相处证据**"这条指向她的消息是不友好/友好/中性" | `relation_evidence.rs:167-193`；契约 `:132-142`；解析 `:145-165`；阈值 `:45`；超时 `:27` | 一个 JSON 对象：`tone` 三选一 + `strength` 0~1 + `confidence` 0~1 + `push_out` 布尔 | **一个请求里放 `choice`(3) + `score` + `noul`**。这是三种原语同时用上的教科书用例 |

这三个格子的共同点，也正是可替换性的判据：**答案空间可枚举、已有置信度门限、
失败即放弃（fail-soft）、不阻塞可见回复**（相处证据是 fire-and-forget，超时 8 秒）。

### 3.2 混合：枚举字段与生成字段在同一份回包里（必须拆）

| 格子 | 位置 | 可以交给 Jev 的 | 必须留给生成模型的 |
|---|---|---|---|
| **会话理解** | `model/semantic.rs:259-284` 契约、`:286-366` 调用 | `RawUnderstanding` 约 20 个字段里的 **17 个**：`mood`(12 选一)、`speech_act`(6 选一)、10 个布尔、两个 0~100 置信度 | `interests` / `personality_traits` / `topics` / `group_atmosphere` |
| **表情含义候选** | `sticker_memory.rs:1063-1081`；门限 `:1098-1104`；解析 `:1112-1129` | "这几份样本有没有稳定一致的含义" → `noul`；置信度 → `score` | `label`（≤48 字的中文含义）、`reason` |
| **未了结判定** | `yunxi/reflection_unresolved.rs:71-81`；解析 `:88-103` | "这段经历里有没有没了结的事" → `noul` | "那一件事本身，一句话 ≤40 字" |

⚠️ **拆开不一定省调用**：后两行拆完是"Jev 判门 + 生成模型写内容"**两次调用**，
只有门能挡掉相当比例的请求时才划算。`reflection_unresolved` 的语义是"有 → 才需要那句话"，
要不要拆，**先测"有"的比例**，别想当然。

### 3.3 不能换（含一条仓库明文的禁令）

| 类别 | 位置 / 依据 | 为什么 |
|---|---|---|
| **验证器** | `crates/yunxi-core/src/verifier.rs:19-20` | 仓库明写："**验证器不许是模型。**……让模型当裁判等于把'成功信号'换成'另一个模型的看法'。"Jev 再准也是"另一个模型的看法"，**技能/任务准入那一层不许碰**。这是最容易被"Jev 是个裁判模型"的直觉带错的一格 |
| **所有生成正文的路径** | `core_reply` / `private_reply` / `group_reply` / `phone_reply` | 官方明说不做生成 |
| **计数、日期、算术** | 官方 jaggedness | 它没有输出 token，也不可靠 |
| **已经走 function-calling schema 的枚举参数** | `model/tool_access.rs:368`（`memory_types` 直接由 `MemoryKind::ALL` 生成）、`:992`、`:1029-1042`、`:1095`；`core_model.rs:3844`、`:3876`；`model/reply.rs:74` | 这些**已经**是受约束通道（服务端 schema），本来就不是"自由写 JSON"。**换成 Jev 是倒退** |
| **确定性逻辑** | 入站定向 `model/group.rs:3015`、主动配额与打分、`executive/arbiter.rs` 准入、`world_model/expectation.rs:196` 的工具信封解析 | 不是模型判定，别去"顺手统一" |

---

## 4. 接入形态

### 4.1 现状（读代码核实，与前一份文档的说法有出入）

**咽喉点**：`plugins/model/src/model/utils.rs:3062` `async fn round_trip_model_request(...)`——
一个**私有的自由函数**（不是 trait），只有两个调用者，都在同一文件：`:2832`（带原生工具的路径）
与 `:3026`（纯文本路径）。所有 `ModelGateway::*` 最终都落到这两个之一。

**强档通道今天没有受约束输出能力**：

- 全仓 `response_format` / `json_schema` / `json_object` 零命中；
- 原生 function-calling 只在 `wire_api = "chat_completions"` 下可用，
  `utils.rs:2727-2729` 对 `responses` 协议**硬拒**；
- 于是所有内部判定都靠"提示词约定 + 事后猜解析"——正是 §0 那条禁令禁止的形态。

**Core 侧的抽象对不上 Jev 的形状**：

- `crates/yunxi-core/src/model/backend.rs:146` `trait ModelBackend` 是**规划器形状**
  （`plan(&PlannerInput) -> DecisionPlan`），不是"对任意 state 回答若干带类型问题"；
- `crates/yunxi-core/src/model/fallback.rs:88` `CognitiveModelStack` 是**按认知档位**
  （`Strong / Intrinsic / Reflex`）分层，**不是按角色路由**；而且它**只在测试里被构造**
  （`model/mod.rs:313` 起、`runtime/mod.rs:9524`），生产只注入一个
  `KoviModelBackend`（`yunxi/bridge.rs:1817`）。

> ⚠️ 顺带更正：[`README.md`](README.md) §7 把 v5 写成"已实施：`model/` 与按角色路由是它的落地"。
> 按角色路由这一半**在代码里零命中**（`ModelRole` / `ModelRouter` / `PrivacyClass` /
> `SchemaSpec` / `NoEligibleBackend` 全仓无匹配）。已实施的是本地 intrinsic runtime 与两档回退。

### 4.2 路线 A：自带客户端的内部判定通道（推荐）

照 `vision.rs` 的先例——它有自己的 `reqwest` 客户端，不经 `round_trip_model_request`
（`llm_trace.rs:105-107` 如实记着这个缺口）。Jev 走同一条形状：

- 一个新的内部判定模块，只服务 §3.1 那三个格子；
- 沿用现有的 fail-soft 纪律：**超时 / 非 2xx / 解析失败一律当"这次没有判定"**，
  并各自打一行日志（照 `relation_evidence.rs` 与 `reflection_unresolved.rs` 的现成写法）；
- 沿用 `llm_trace::with_purpose` 打点，并**登记进 `EXPECTED_PURPOSES`**
  （`model/llm_trace.rs:108` 的规矩：加新管线时登记在这里）；
- 配置面照 `[server_config]` 的形状新开一段（端点、模型名、key 的环境变量名、
  超时、开关与 `shadow|active` 两档）；
- **不碰 Core**：`crates/` 保持零感知，判定面本来就是宿主的事。

理由：改动面最小、可回滚、不假装自己是一个"认知档位"，也不需要先把 Core 的模型抽象改造成
角色路由。缺点是又多了一条绕过咽喉点的调用路径——所以它必须**同时**接受
限流、计量与失败降级的统一纪律，不能变成第二个"看图"那种无人监管的旁路。

### 4.3 路线 B：往 `ModelBackend` / `CognitiveModelStack` 里加一档（不推荐）

Jev 不是"更强的/更弱的模型"，它是**一种只回答带类型问题的能力**，塞进按档位分层的栈里
会让 `ModelSelection` 的语义失真；而且栈本身在生产里根本没被构造，
这条路要先做一轮"把测试里的东西接进生产"的重构，收益却只是"看起来统一"。

### 4.4 路线 C：先补 v5 的 `ModelRole` + `PrivacyClass`（长期正解，成本最高）

[`yunxi-model-fabric-v5.md`](yunxi-model-fabric-v5.md) 设计的按角色路由 + 隐私分级
（`LocalOnly` 是硬约束、禁止偷偷回落云端）正是"多供应商"该有的形状，`InferenceRequest`
里甚至预留了 `structured_output: Option<SchemaSpec>`。**但它在代码里不存在**。
如果确定要长期并行使用多个远端/本地模型，这条是该走的路；如果只是想让几个枚举格子
不再靠猜解析，那是拿架构工程换一个局部收益。

---

## 5. 首批试点与判据草案

试点顺序按"契约最干净 + 失败代价最小"排：

### 5.1 影子提问（`decision_shadow_ask`）

- **为什么第一个**：它**只记录、不投递**（模块文档的三条硬保证），而且温度已经是 0、
  输出已经只有三个词——换掉它对生产行为零影响，是纯读数。
- 问题草案：`choice`，`instructions` = "这一轮她会不会开口说话？"，
  `criteria` = `{ "continue": 有一个新的、独立的、值得紧接着说出来的想法",
  "wait": "现在不说，但这件事还没有结束", "end": "这个话题已经说完，不必再回来" }`。
- 现成的对照物：`yunxi/eval_metrics.rs` 里那条影子一致率查询，以及
  `docs/yunxi-eval-protocol.md` 的口径。

### 5.2 相处证据（`relation_evidence`）

问题草案（一次请求三问）：

- `choice` "这条指向她的消息对她是什么" → `unfriendly` / `warm` / `neutral`，
  三项的 `criteria` 直接把现在提示词里那三行边界搬过去（"被点名提问""玩笑式互怼但明显无恶意"
  "转述别人的话""引用她自己的话来讨论"都要作为**中性**的显式判据写进 `neutral`）；
- `score` "这句话有多强烈" → 档位自己定（现在是一个被 clamp 的 0~1 浮点）；
- `noul` "这条消息是在否定她刚才那次开口" → 只在"她刚插过话没人接"的前情下有意义。

**注意**：现在的 `push_out` 是"没有前情时无意义"的条件字段，而 Jev 的问题总是被回答的——
前情不在时不要发这一问，而不是发出去再忽略。

### 5.3 立场查重（`stance_dedup`）

- `noul`："A 与 B 表达的是同一个主张吗？"判据沿用现在那句"意思相反、程度不同、对象不同、
  多了一个限定，都算不同"。
- 判据要按现在的取向保持保守：**不确定就按"不是同一个"**（宁可多留一条立场）。
  换成 `noul` 之后这条取向由阈值表达，而不是由解析失败默认表达。

---

## 6. 目标格：反思候选通道（仓库自评最该先做的一项）

[`model-instruction-inventory.md`](model-instruction-inventory.md) §5 点名的那一格：
`yunxi/mind_runtime.rs:3882-3909`——要求模型手写一个 JSON 数组，
元素是 `{kind, target, proposition, nature, confidence_milli, basis}` 的判别联合
（`StanceKind` 五选一在 `:3810`），解析靠 `find('[')` + `rfind(']')` 容错切片
（`:3931-3965`），提示词里自己写着"**瞎填的会被丢掉**"。

同一族的还有 `yunxi/core_model.rs:377` 的 `[[INTERACTION_CUES]]` 边车（解析 `:1670`，上限 4096 字节）。

**分解草案**（枚举进去、正文留下）：

| 现在写在 JSON schema 里的 | 换成 |
|---|---|
| `kind` 五选一 | `choice`(5)：新看法 / 被印证 / 有人反对 / 我自己改主意了 / 相处结论 |
| `target` 必须与已有看法**原文完全一致** | `choice`(已有看法列表 + "新增一条")——**这正是 Jev 擅长的"从给定集合里选"**，而且"原文完全一致"从"靠模型抄对"变成"索引对得上" |
| `nature` 二选一 | `choice`(2)：立场 / 可验证的事实 |
| `confidence_milli` | `score`（档位由我们自己定） |
| `basis` 是记忆编号数组 | **每条记忆问一个 `noul`**——官方给的计数替代写法就是"逐条问、自己加" |
| `proposition`（"我认为……"） | **留下**，仍由生成模型写 |

也就是说：**Jev 接管"这条怎么归类、指向哪一条、凭哪几件事"，生成模型只负责"那句话怎么说"。**
这比今天"一次调用里什么都要写对、写错了事后丢"的结构更容易验证，也更容易变异测试。

---

## 7. 验证方案（拍板之后的第一步）

仓库里已有现成的方法学，不需要新造：

1. **影子对照**：照 `yunxi/turn_gate_shadow.rs` 的形状（只记录不生效 + FIFO 配对 +
   FP/FN 计数 + `SUMMARY_EVERY` 汇总）。同一批输入同时问现有 LLM 与 Jev，落库对拍。
   `decision_shadow_ask` 本身已经是影子通道，可以直接作为第一条对照线。
2. **盲评**：用 `crates/yunxi-core/src/blind_eval.rs` 的双盲两臂三轴协议
   （结构上不给总分；[`yunxi-eval-protocol.md`](yunxi-eval-protocol.md) §4）。
   **判据先登记再跑**（登记的是哈希，代码只能证明报告里带着登记时的哈希）。
3. **样本量与判据**：主力看**误报**——把"友好"判成"不友好"会冤枉推高关系张力
   （`relation_evidence.rs:33-45` 记着折算刻度：一次高置信不友好 ≈ 0.15，
   越过静默阈值要约 31 条）。宁可漏一次，不要错一次。
4. **变异验证**：每条新判据都要有一个"把实现改错就红"的变异（本仓库 AGENTS.md §1.2）。

---

## 8. 风险与未验证项（如实）

**完全没验证的**（这份评估最大的空白）：

- **Jev 在中文上的准确率**。没有 API key，一次真实调用都没跑过。
  官方自陈 CJK 低于英文并要求自测。**这一条不解决，其余结论都只是形状上的。**
- 延迟：官方报 70–500 ms，但那是在它的自测工作流上。

**已验证但需要你拍板的**：

- **数据出境**：[`privacy.md`](privacy.md) 的口径是"部署者应确认这些服务的地区、保留与训练政策"。
  Jev 侧声明不拿客户请求训练、企业版有 ZDR——比多数供应商好写，但仍要决定，并同步进该文档。
- **第三方依赖**：属于全局规则里的红线⑤（引入新的第三方依赖），必须显式同意。
- **可用性**：官方写明限流在动态调整、可能不通知就变。判定调用是每条消息都可能触发的，
  429 要有明确的降级落点（现有纪律是 fail-soft，正好接得上）。
- **判据迁移成本**：现在写在提示词里的边界条件要重写成 `criteria`。Jev **字面理解**，
  漏写半句就会按字面答——这不是复制粘贴能完成的活。

**不构成风险但要知道的**：价格为输入计费、输出免费，成本量级可忽略；
不做微调意味着它不会"越来越像芸汐"，领域知识只能靠 `state` 与 `criteria` 表达。

---

## 9. 明确不做的事

- 不动 `crates/yunxi-core`：判定面留在宿主，Core 保持对供应商零感知。
- 不把 Jev 接到验证器/成功信号上（`verifier.rs` 的禁令）。
- 不把已有的 function-calling schema 格子改成 Jev（那是倒退）。
- 不在没有对照数据的情况下把任何一格从"现状"切到"由 Jev 决定"。
- 不因为"能省一次调用"就拆开混合契约——先测比例（§3.2）。

---

## 附：证据索引

| 结论 | 证据位置（`a95b470`） |
|---|---|
| 判定面全在宿主，Core 零提示词 | `crates/**` grep 约束输出的提示词：零命中；`crates/yunxi-core/Cargo.toml` 无 HTTP 客户端 |
| 咽喉点 | `plugins/model/src/model/utils.rs:3062`（两个调用者 `:2832` / `:3026`） |
| 强档无受约束输出 | 全仓 `response_format` 零命中；`utils.rs:2727-2729` 对 `responses` 协议硬拒工具 |
| 无按角色路由 | `ModelRole`/`ModelRouter`/`PrivacyClass`/`SchemaSpec` 全仓零命中；`plugins/model/src/yunxi/core_model.rs:895` 是 `HostModelRoute::{Strong,Intrinsic,Reflex}` |
| 栈未接生产 | `fallback.rs:88` 仅在 `model/mod.rs:313` 起、`runtime/mod.rs:9524` 的测试里构造；生产注入点 `yunxi/bridge.rs:1817` |
| 验证器不许是模型 | `crates/yunxi-core/src/verifier.rs:19-20` |
| 影子提问是生产路径 | `yunxi/decision_shadow_ask.rs:392` / `:432` 使用 `core_model.rs:394` 的常量（该常量自己的注释写着"不用于生产生成"，与实际不符） |
| 查重解析是 fail-open | `yunxi/mind_runtime.rs:2593-2597` |
| 反思 JSON schema 是禁区 | `yunxi/mind_runtime.rs:3882-3909`；[`model-instruction-inventory.md`](model-instruction-inventory.md) §5 |
| 指令台账门禁 | `scripts/ci-check-instruction-catalogue.py`（新增 `CORE_*_INSTRUCTION` 常量会被它拦） |
