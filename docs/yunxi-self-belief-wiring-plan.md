# SelfBelief 接入方案：把"她觉得自己是什么样"这条断掉的路接上

> **状态：** 在办方案 · 2026-09-18 · SelfBelief 三处断口的接线方案

**背景**：`yunxi-core` 里"自我"有三层，两层在跑，一层断了。断了的那层恰好是最像"人格在变"的一层。

| 层 | 状态 | 证据 |
|---|---|---|
| `SelfIdentity`（她是谁） | ✅ 在跑 | 每轮进提示词；三个装配路径都只 `clone`，证据改不动 |
| `SelfLimitation`（她做不好什么） | ✅ 在跑 | 从 `SelfEfficacyEvidence` 学；版本冻结那条已修（`6c8fa27`） |
| **`SelfBelief`（她觉得自己是什么样）** | ❌ **建好没接** | `with_self_belief` / `revise_self_belief` **全仓零调用者**；`SelfModel::new` 传空 beliefs；`ReflectionProposal` 六个通道里**没有自我看法** |

**目标**：让"每一次经历都能改变未来的行为"这句话，在**自我认知**这一层也成立——而目前只发生在情绪、关系、记忆这些外部状态上。

---

## 1. 缺口的确切形状（三处断口，不在同一层）

```
① 证据层：算得出来，但没人折成"自我看法"
   CalibrationLedger（哪个域她最不准）  ┐
   SelfEfficacyEvidence（没做完/卡住）  ├─→ ✗ 没有折叠函数
   PredictionError 账（她原以为会怎样）  ┘

② 决策层：类型通，但入口缺"新建或修订"
   SelfBelief::new / revise / with_self_belief / revise_self_belief  ── ✗ 零调用者
   注意 revise_self_belief 对未知陈述返回 Ok(None)：**首次必须走 new**，
   所以调用方需要"upsert"语义，而这个语义 core 里没有

③ 通道层：ReflectionProposal 与巩固计划都没有自我看法这一路
   现有六个通道：episodes / belief / preference / interest / open_question / agenda
   ── ✗ 没有 self_belief
```

**读侧是通的**：`SelfModelSnapshot::from_model` 已经把 beliefs 以 `(陈述, 值, 置信度)` 元组送出去了。
所以接完写侧，**验收立刻可见**——不用再造观测面。

---

## 2. 三条证据源：都是"已经算好、只是没接过去"

按"离模型越远越优先"排序，**三条全都不依赖模型**（符合 core 的推导原则）：

| # | 证据源 | 折成哪个维度 | 为什么是它 |
|---|---|---|---|
| 1 | **`CalibrationLedger`**：按作用域的命中率、`weakest()`、`is_unusable()` | `Capability` | 这是**最硬**的一条：它不是"感觉"，是实测命中率。而且账本已经在持久化、已经在更新，零新增采集 |
| 2 | **`SelfEfficacyEvidence`**：`unfinished_tasks` / `stuck_tasks` | `Capability` · **`Tendency`** | 已经在采（只喂 `SelfLimitation`）。同一份证据折成 SelfBelief 的好处是：局限是**一次性写死的句子**，而信念带 `confidence`，**能被后来的反证据压回去**。折成 `Tendency` 要额外过一道更严的阻尼（见 §4.5） |
| 3 | **`PredictionError` 账**（按域聚合） | `Capability` · `Tendency` | `SelfBeliefSource::PredictionError` 这个来源**就是为它留的**；误差账已经在记，只是从没往这边看 |

**明确不产出的**：`SelfBeliefDimension::SocialBelief`（"别人眼里我什么样"）。
它需要的是**外部反馈**（`SelfBeliefSource::SocialFeedback`），而上面三条都是**内部读数**。
用内部读数推"别人怎么看我"，等于把猜测当事实写进她的人格——**这一维在本次接入中保持空**，
等有真正的社交反馈通道再说。

---

## 3. 接口改动（全部是新增，不改现有签名）

### 3.1 core：一个"新建或修订"的入口（把版本算术留在 core）

```rust
// crates/yunxi-core/src/mind/self_model.rs
/// 用一条证据更新一条自我看法：**没有就新建，有就修订**。
///
/// 存在的理由：`revise_self_belief` 对未知陈述返回 `Ok(None)`——首次必须走
/// `with_self_belief`。调用方各写一次这个分叉，就会各写一次版本自增，
/// 而"一次修订只抬一版"是存储的乐观并发契约（见 `6c8fa27`）。
pub fn observe_self_belief(
    &self,
    dimension: SelfBeliefDimension,
    statement: &str,
    evidence: &SelfBeliefEvidence,
    tuning: ConfidenceTuning,
    now: DateTime<Utc>,
) -> Result<SelfModel, MindValidationError>;
```

### 3.2 core：一个**纯函数**证据折叠器（可单测、不调模型）

```rust
// crates/yunxi-core/src/mind/self_evidence.rs（新文件）
pub struct SelfEvidenceTuning { /* 门槛、阻尼、每维上限 */ }

/// 把三份读数折成"该更新哪几条自我看法"。
/// 纯函数：给定同样的读数，永远给同样的结论。
pub fn self_belief_observations(
    calibration: &CalibrationLedger,
    efficacy: SelfEfficacyEvidence,
    prediction_errors: &ExpectationLedger,
    tuning: SelfEvidenceTuning,
) -> Vec<SelfBeliefObservation>;
```

### 3.3 host：在**同一次反思**里应用，且只抬一版

现在宿主的 `advance_self_model` 已经走 `with_consolidated_and_limitations`（一次修订一版）。
把信念更新也并进同一次：

```rust
// plugins/model/src/yunxi/mind_runtime.rs
fn advance_self_model(current, evidence, self_observations, now, weight) -> Result<SelfModel, _> {
    let mut model = current.with_consolidated_and_limitations(now, weight, learned_limitations(evidence))?;
    for observation in self_observations {
        model = model.observe_self_belief(observation.dimension, &observation.statement,
                                          &observation.evidence, ConfidenceTuning::default(), now)?;
    }
    Ok(model)      // ← 全程只 +1 版，正好是 put(Some(current.version())) 要的
}
```

### 3.4 不需要改的

- **`MindUpsert` / `ConsolidationPlan` 不用加自我看法字段**：写路径已经有 `SelfModelStore::put`，
  宿主本来就在用它（`consolidate_self_model`）。加一条计划通道只会多一条并行路径。
- **快照不用改**：读侧已通。
- **`ReflectionProposal` 不用加通道**：三份证据都在宿主手里，不必绕模型回来一趟。

> 这一条是本方案比"给反思提案加通道"更省的地方：**自我看法的证据不该经过模型**。

---

## 4. 四条必须守住的边界（这是方案里最容易做错的部分）

1. **一次事件不能改人格。** 证据要过阻尼：`reliability`（这条多可信）× `magnitude`（多重的）× 次数，
   低于门槛**不产出观察**。一次工具失败绝不写一条"我不行"。
2. **反证据必须能压回去。** `SelfBeliefEvidence.supports: bool` 就是给这个用的：
   做成一次 → 反向证据；同一个域的失败 → 正向证据。**测试要专门钉"压得回去"**。
3. **有上限。** 每维最多几条（`MAX_SELF_BELIEFS` 之类要显式定），否则清单会无限长。
4. **`SocialBelief` 不产出**（见 §2）。
5. **倾向性的阻尼要比能力性更严一个量级**（2026-09-18 拍板"允许倾向性"之后新增的要求）。
   理由是两者的**误判代价不对称**：能力性判错（"我在 web.search 上不太准"）只影响她挑不挑那个工具，
   下一次成功就能压回去；倾向性判错（"我一急就容易抢话"）改的是**她怎么看待自己的行为方式**，
   而它会反过来影响表达判定（`PersonalityFactors` → 表达的人格分量），**容易自我实现**。
   所以 `SelfEvidenceTuning` 里两组门槛要分开命名、分开标定，不允许共用一个常数。

---

## 5. 落地步骤（四步，每步独立可验证）

| 步 | 改哪 | 做什么 | 怎么验 |
|---|---|---|---|
| **1** | core `self_model.rs` | 加 `observe_self_belief`（新建或修订，只 +1 版） | 单测：首次建、二次修、**版本次次 +1**；变异验证：把它改成 +2，测立刻红 |
| **2** | core `mind/self_evidence.rs`（新） | 加纯函数折叠器 + `SelfEvidenceTuning` + `validate()` | 单测：单调、有界、**反证据压得回**、单次事件不产出（阻尼）；变异验证：把 `supports` 判反 |
| **3** | host `mind_runtime.rs` | 接进 `advance_self_model`，与巩固合进**同一次 put** | 宿主单测：给定读数 → beliefs 真的变了；版本正好 +1 |
| **4** | 观测 | 用已有的 `SelfModelSnapshot.beliefs()` 做验收面 | 真库用例：跑两轮反思 → 第一轮从空变成一条，第二轮**值不同**（才叫"在变"） |

**工作量**：core 1–1.5 天 + 宿主 0.5–1 天 ≈ **2 天**。
**风险**：低。全是新增通路，不动现有行为；唯一要小心的是"一次修订只抬一版"那条契约（已在步骤 1 的变异验证里钉住）。
**真库用例**：本机没有 `DATABASE_URL`，第 4 步要靠 CI 的 service 容器——这一步要如实标注"未本地跑过"。

---

## 6. 产品口径（2026-09-18 已拍板）

**决定：允许倾向性（不止能力）。**

她可以形成两类自我看法：

| 允许 | 例子 | 证据源 |
|---|---|---|
| `Capability` | "我在 `web.search` 上判断不太准" | 标定账本（实测命中率，最硬） |
| `Tendency` | "我在多步任务上容易用尽步数" | 自我效能、预测误差账 |

**仍然不产出**：`SocialBelief`（"别人眼里我什么样"——需要外部反馈，内部读数推不出来）、
以及 `SelfBelief` / `Preference` 两个维度（前者需要一步概括，后者已经有
`preference_updates` 那条专用通道，不从这里重复写）。

**这条口径带来的两项硬要求**（已并入 §4）：

1. 两组门槛必须**分开命名、分开标定**，不允许共用一个常数——能力性判错的代价只是"挑错工具"，
   倾向性判错的代价是自我设限；
2. 倾向性产出的观察必须能**被后续反证据压回**，且压回的速率要 >= 形成的速率（测试里要专门钉这一条）。
