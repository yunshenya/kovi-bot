# 芸汐神经认知基底 (yunxi-neuro)

**共享编码器 + 可插拔任务头：覆盖认知管线全流程的轻量级纯 Rust 神经网络基底。**

## 设计目标

1. **极小推理开销**: 目标 <1ms/head (CPU)，总模型 <5MB，零重型运行时依赖
   - ✅ **实测**: 5.6 KB 模型文件，~21 ns 推理 overhead (fallback path)
2. **共享编码器**: 一次前向得到紧凑向量（16-32维），多个任务头复用
3. **可插拔头**: 每个头独立训练、部署、配置（off/shadow/active），无需重构
4. **版本安全**: 编码器与每个头各自版本化，schema 变化拒绝加载
5. **确定性训练**: 固定随机种子，可复现评估

## 历史测量结果（replay-v3，不能代表当前 v4）

**训练**: less-separable synthetic (400 train + 120 val, seed 42 / val seed 99, 80 epochs)
- Labels mix salience / attention / priority / event_type / state with ~12% flips (`generate_noisy_turn_rows`)
- **Baselines**: Laplace lookup table on `(attention, event_type, priority, scope)` cells, plus an additive logistic regression on `attention` + `event_type`. Production `propensity` is constant 1.0 and is not a baseline.
- The gate compares the model to the **strongest** of those baselines. Lookup/model decision thresholds are tuned on a held-out slice of **train** (default last 20%), never on val/test.
- Training CLI refuses to write a model that does not strictly beat the strongest baseline F1, or that has lower PR-AUC than the strongest baseline, or when the val split has fewer than 50 speak positives, unless `--force`
- Encoder: default trains the MLP encoder end-to-end with the speak head. `--no-encoder` feeds raw 22-d features to the head. On the noisy synthetic fixture only (`generate_noisy_turn_rows`, 400 train / 120 val, 80 epochs, seed 42/99, replay-v3): end-to-end MLP Speak F1 **0.564**, `--no-encoder` raw features **0.559**. They are effectively tied; the end-to-end MLP is the slightly stronger of the two on this fixture. Reproduce: `cargo test -p yunxi-neuro --lib encoder_vs_no_encoder_on_noisy_synthetic -- --nocapture`
- Reproduce: `cargo test -p yunxi-neuro --lib synthetic::tests -- --nocapture`
- **模型文件大小**: 5,748 bytes (~5.6 KB)
- **推理延迟 (loaded model)**:
  - Median: **677 ns (0.677 µs)**
  - Mean: 692 ns
  - P95: 775 ns
  - Throughput: **1.44M predictions/sec** (单线程)

```bash
# 复现测量
cargo bench --bench loaded_latency --manifest-path crates/yunxi-neuro/Cargo.toml -- model.neuro.bin
```

## 架构：共享基底 + 任务头

```
回合信号 (perception/attention/state/memory/relationship)
    ↓
[共享编码器] → 紧凑特征向量 (dim 16-32)
    ↓ ↓ ↓ ↓
    ↓ ↓ ↓ └─→ [记忆召回重排头] (future)
    ↓ ↓ └───→ [情绪动态头] (future)
    ↓ └─────→ [注意力/显著度头] (future)
    └───────→ [回合决策头] ✅ Phase 1 (speak/silent + proactive + tone + length)
```

### 为什么是共享编码器？

- **信号重叠**：认知管线各阶段看的是同一回合的不同投影，底层信号高度重叠
- **推理效率**：编码一次、多头复用，总成本 < 各头独立时的和
- **多任务学习**：辅助信号互补，改善泛化（未来多头联合训练时）

### 与 TurnGate 的关系

**技术决策：保持独立**

- **TurnGate**: 字符 n-gram + 结构化特征、线性模型、双 head (completion/response)
- **Neuro**: 数值认知特征、小型 MLP、共享编码 + 多任务头

两者并行，互相对比，不绑定。TurnGate 专注文本信号，Neuro 专注认知状态。

**保持独立的技术理由**:
- 信号域不同：文本 vs 认知状态
- 各自演进空间：TurnGate 可优化词表，Neuro 可扩展多头
- 避免单点复杂度：未来可在更高层融合（ensemble 或 meta-learner）

---

## Phase 1: 回合决策头 (✅ 已实现)

### 集成点（完整接线）

神经决策顾问已完整接入 Core 决策流：

1. **Trait 定义**: `crates/yunxi-core/src/neuro_advisor.rs`
   - `TurnDecisionAdvisor` trait: `advise(&self, replay: &TurnReplay) -> Option<TurnAdvice>`
   - `TurnAdvice` 结构：`speak_probability` + `should_speak` 决策

2. **实现**: `crates/yunxi-neuro/src/runtime.rs:325-364`
   - `NeuroRuntime` 实现 `TurnDecisionAdvisor`
   - 特征提取、推理、断路器全在此处理，返回 None 则回退规则

3. **注入**: `plugins/model/src/yunxi/bridge.rs:1849-1852`
   - 在构造 `CoreServices` 时，如果 `neuro_runtime` 可用，通过 `.with_neuro_advisor()` 注入

4. **决策点**: `CognitiveRuntime::apply_neuro_speak_gate`（规划之后、派发之前）
   - 规则 speak/silent 从**计划**读出，顾问只看决策前特征
   - neuro `silent` **撤掉** turn-output speak intent，回复不会发出去
   - neuro `speak` **放行**已经规划好的回复；没有规划文本时不编模板
   - 记录决策来源（`decision_source: "neuro"` 或 `"rules"`）和原因到 `TurnReplay`
   - Initiative 和 Act 不受影响（神经顾问只处理 Speak vs Silent）

**决策逻辑**：advisor 存在 AND 启用 AND 返回 Some AND 断路器未熔断 → 使用神经决策；其余任何情况 → 使用规则决策（字节级兼容）。

**保护网**：断路器（speak rate 偏离训练分布 >3x）、输出校验（NaN/Inf 拒绝）、模型加载失败自动降级。

### 功能

替代 LLM shadow 决策调用，输出 4 个维度：

1. **speak/silent**: 是否开口（二分类，概率 [0,1]）
2. **proactive**: 主动性（是否无外部触发主动开口，概率 [0,1]）
3. **tone_intensity**: 语气强度（0=平静，1=强烈，连续值）
4. **length_bucket**: 回复长度桶（0=短，1=中，2=长，分类）

### 特征（`FEATURE_SCHEMA_VERSION = replay-v4`）

从 `yunxi_turn_replays` 提取**决策前**数值特征（**无文本、无用户标识、无动作结果**）：

| 特征 | 决策前可用性 |
|---|---|
| `event_*` (message_received / idle_tick / message_interpreted / interaction_cues_observed / autonomous_conversation_tick / maintenance_tick / message_collision_detected / tool_completed / other) | 事件入站即知 |
| `salience_norm` | 注意力闸门之前 |
| `attention_*` (attend / must_handle / observe_only / ignore) | 注意力闸门之前 |
| `priority_*` (high / normal / low；生产取值，无 urgent) | 事件信封 |
| `scope_*` (conversation / global / person；生产取值，无 group) | 事件信封 |
| `hour_sin` / `hour_cos` | 事件 `occurred_at` 的小时（不是墙上时钟） |

**刻意排除**（决策后结果，与标签泄漏）：`action_results`、`delivered`、`recall_hits`，以及整轮合计的 `state_delta_lines` / `state_delta_norm`（生产里 ≥6 几乎等于 speak，服务端决策前也拿不到同一口径）。`propensity` 生产恒为 1.0，也不进特征。

PR #33 的 11 个可空 pre-decision 列（`mentioned_bot`、`reply_to_bot`、`is_private`、`secs_since_bot_spoke`、`secs_since_last_inbound`、`burst_len`、`group_activity_1m`、`msg_chars`、`has_question`、`pre_state_delta_lines`、`turngate_score`）仍写入账本、并作为可选字段导出。replay-v4 将它们纳入输入，每列带独立 presence 位；未知不等于零。秒数按 `log1p(min(max(v, 0), 3600))/log1p(3600)` 归一化，计数按上限（burst 32、activity 120、msg_chars 1024、pre_state_delta_lines 32）裁剪，非有限 TurnGate 分数按缺失处理。训练和服务共用提取器，并有真实顾问概率对拍测试。旧 replay-v3 权重会因版本或 hash 不匹配被拒绝，需要重新训练；不涉及数据库迁移。

**特征维度**: 44 维 → 编码器 → 16 维 → 回合决策头

### 标签

- **speak**: 规则自己的决策 `chosen_action == "speak"`（不是 `delivered`）
- **proactive**: 从训练数据中提取（需要额外标注或启发式规则）
- **tone/length**: 从正文长度和语气词统计得出（训练时）

### 训练

```bash
# 1. 导出训练数据 (只读 PostgreSQL，无文本/ID)
cargo run -p yunxi-cli --bin export-neuro-dataset -- \
  --train-start 2026-01-01 --train-end 2026-09-01 \
  --val-start 2026-09-01 --val-end 2026-10-01 \
  --output-dir data/neuro/

# 2. 训练回合决策头
cargo run -p yunxi-cli --bin train-turn-decision -- \
  --train-jsonl data/neuro/train.jsonl \
  --val-jsonl data/neuro/val.jsonl \
  --output models/yunxi-neuro/turn_decision.neuro.bin \
  --seed 42

# 3. 评估（位置参数或 --model / --test-jsonl；基线必须走 --train-jsonl）
cargo run -p yunxi-cli --bin eval-turn-decision -- \
  --model models/yunxi-neuro/turn_decision.neuro.bin \
  --test-jsonl data/neuro/val.jsonl \
  --train-jsonl data/neuro/train.jsonl
```

**训练时保证**：
- 报告 (a) 与规则标签的一致率（accuracy、speak P/R/F1、PR-AUC）和 (b) 查找表 + 逻辑回归两条基线，闸门对最强者
- 拒绝写入未超过最强基线 F1、或 PR-AUC 低于最强基线的模型（除非 `--force`）
- 验证集 speak 正例 < 50 时拒绝闸门并打印各滚动窗口正例数与 Wilson 置信区间（除非 `--force`）
- `--window-days auto`（默认）：验证跨度不足 14 天用 1 天窗，否则 7 天
- `--class-weight-positive F|auto` 控制类别权重（默认 `auto` = 1/speak_rate）
- 默认端到端训练编码器；`--no-encoder` 让头直接吃原始特征

### 评估指标

- Speak 类别: Precision, Recall, F1, accuracy，带 Wilson 95% CI；PR-AUC（average precision）
- 对比基线: 查找表（Laplace，attention×event_type×priority×scope）与 attention+event_type 逻辑回归，取最强
- 10 桶可靠性表：每桶 `n` / 平均预测概率 / 平均标签
- 滚动窗口 / 分层：按 `occurred_at` 切窗口，打印每窗正例数
- 类别不平衡处理: Focal loss + `--class-weight-positive`

### 配置

```toml
[model.neuro]
enabled = true  # 宿主启动时读取；修改后重启生效
model_dir = "models/yunxi-neuro"

[model.neuro.turn_decision]
mode = "active"  # off / shadow / active (默认 active)
model_file = "turn_decision.neuro.bin"
speak_threshold = 0.5
proactive_threshold = 0.6
```

**默认行为**: `enabled=true` + `mode="active"` + 有合法模型文件 → 立即使用，多重保护网兜底（无 shadow 观察期）。

---

## 多重保护网 (无 shadow 观察期)

Owner 决定：**不要 shadow 观察期**（担心被遗忘），改用多重保护网：

### 1. 加载时校验

- 模型文件缺失 / 损坏 / schema 不匹配 → 自动降级到规则，单次告警
- 编码器与头版本绑定：版本不匹配拒绝加载

### 2. 推理时校验

- NaN / Inf / 超范围输出 → 该次请求走规则兜底
- 每次推理验证输出有效性：
  - 概率值 `[0,1]`、有限值
  - length_bucket `<= 2`

### 3. 断路器 (Circuit Breaker)

跟踪 speak rate（滑动窗口最近 200 次决策），偏离训练分布时自动回退：

- **熔断条件**:
  - Speak rate 偏离 >3x（训练集 ~4%，线上 >12% 或 <1.3%）
  - 长时间全静默（窗口内 0 次 speak，但期望 >2%）
- **熔断行为**: 自动回退规则，响亮告警 `[NEURO CIRCUIT BREAKER]`
- **恢复**: 需要重启服务（避免震荡；当前没有对外复位入口）

### 4. 训练时保证

CLI 拒绝写入 / 提升验证集不超过基线的模型：

```bash
# 训练后自动评估 vs 最强基线（查找表 / 逻辑回归）
# 若 speak_f1 <= strongest_baseline_f1 或 pr_auc < strongest_baseline_ap:
#   拒绝写入模型，返回错误
# 除非: --force 强制覆盖（仅用于实验）
```

### 5. 配置急停

`[model.neuro] enabled=false` 在下一次宿主启动时关闭所有头，回退规则。当前宿主只在启动时构造 NeuroRuntime；配置重载不会重建它，修改开关、模式、阈值或权重后需要重启服务。

---

## 未来任务头 (已设计接口，待实现)

### 接口

所有任务头实现 `NeuroHead` trait：

```rust
pub trait NeuroHead: Send + Sync {
    fn name(&self) -> &str;
    fn input_dim(&self) -> usize;
    fn schema_version(&self) -> &str;
    fn predict(&self, encoded: &[f32]) -> Box<dyn std::any::Any>;
    fn serialize_weights(&self) -> Vec<u8>;
    fn deserialize_weights(bytes: &[u8], input_dim: usize) -> Result<Self, String>
    where Self: Sized;
}
```

### 2. 注意力/显著度头

**目标**: 替代 `attention_score` / `salience_score` 规则计算。

**特征**:
- 编码器输出 (16维)
- 会话状态特征 (关系、情绪、最近交互时间)

**标签**:
- `attention`: 从 `yunxi_turn_replays.attention` 提取 (attend / must_handle / observe_only / ignore)
- `salience`: 从 `yunxi_turn_replays.salience` 提取，回归任务

**评估**:
- Attention: 4-way 分类准确率、混淆矩阵
- Salience: MAE, RMSE vs 规则基线
- 对比：规则计算的 attention/salience 分布

**训练数据**: 与回合决策头共享数据集，多任务学习（同时训练）。

### 3. 情绪动态头

**目标**: 预测情绪状态转移（valence/arousal 增量）。

**特征**:
- 编码器输出
- 当前情绪状态 (valence, arousal)
- 最近情绪轨迹 (滑动均值)

**标签**:
- 从 `yunxi_turn_replays.state_delta` 提取情绪变化
- 启发式规则：正面词 → valence++，惊叹/疑问 → arousal++

**评估**:
- 情绪变化方向准确率（+/-/0）
- 变化幅度 MAE
- 对比：规则情绪引擎的变化分布

**训练数据**: 需要标注情绪标签或从 state_delta 文本解析（不在 Phase 1）。

### 4. 记忆召回重排头

**目标**: 对召回的记忆条目重排，提高相关性。

**特征**:
- 编码器输出
- 记忆条目特征 (嵌入距离、时间衰减、关系权重)
- 交叉特征 (查询 × 记忆)

**标签**:
- 点击数据：召回后实际使用的记忆条目
- 隐式反馈：使用该记忆后的回合质量（delivered + 对话延续）

**评估**:
- NDCG@5, MRR
- 对比：嵌入距离排序基线

**训练数据**: 需要记忆召回日志（`memory_injected=true` 的回合 + 使用的条目）。

### 5. 主动开口时机头

**目标**: 预测何时主动开口（无外部消息触发）。

**特征**:
- 编码器输出
- 时间特征 (距上次交互时长、时段、星期)
- 关系特征 (亲密度、最近互动频率)

**标签**:
- 从 `proactive` 动作日志提取
- 正样本：主动开口后对方回应
- 负样本：主动开口后无回应 或 保持沉默时对方主动联系

**评估**:
- Precision@K (前 K 个预测时机的准确率)
- 避免打扰率 (主动开口后无回应的比例)
- 对比：固定时间间隔基线

**训练数据**: 需要 proactive 动作日志（`event_type='proactive_wake'`）。

---

## 数据导出 (只读、无文本、无 ID)

### 导出器保证

1. **只读事务**: `SET TRANSACTION READ ONLY`
2. **无文本内容**: `state_delta` 只取条数，不读正文
3. **无用户标识**: 不读 `conversation_id` / `person_id`
4. **数值特征 + 元数据**: 只导出数值特征、标签、时间戳（用于分割）

### JSONL 格式

对齐 PR #30 (`apps/yunxi-cli/src/bin/export-eval-dataset.rs`):

```json
{
  "occurred_at": "2026-10-01T12:00:00Z",
  "salience": 60,
  "state_delta_lines": 2,
  "attention": "attend",
  "priority": "normal",
  "scope_kind": "conversation",
  "event_type": "message_received",
  "hour_of_day": 12,
  "label_speak": true
}
```

### 时间分割（避免泄漏）

- **训练集**: `occurred_at < 2026-09-01`
- **验证集**: `2026-09-01 <= occurred_at < 2026-10-01`
- **测试集**: `occurred_at >= 2026-10-01`

**不用随机分割**：回合间有时间依赖（对话延续），随机分割会导致信息泄漏。

---

## 使用示例

### 1. 导出数据集

```bash
cd /workspace
cargo run -p yunxi-cli --release --bin export-neuro-dataset -- \
  --database-url "$DATABASE_URL" \
  --train-start 2026-01-01 --train-end 2026-09-01 \
  --val-start 2026-09-01 --val-end 2026-10-01 \
  --output-dir data/neuro/ \
  --policy-prefix "heuristic-expression@2026-09"
```

### 2. 训练回合决策头

```bash
cargo run -p yunxi-cli --release --bin train-turn-decision -- \
  --train-jsonl data/neuro/train.jsonl \
  --val-jsonl data/neuro/val.jsonl \
  --output models/yunxi-neuro/turn_decision.neuro.bin \
  --epochs 100 \
  --learning-rate 0.01 \
  --hidden-size 16 \
  --seed 42
# 可选: --no-encoder  （头直接吃 44 维原始特征）
```

训练器自动评估 vs 最强基线（查找表 / 逻辑回归），并报告 PR-AUC 与 10 桶可靠性表。F1 未超过最强基线或 PR-AUC 更低则拒绝写入。

### 3. 评估

```bash
cargo run -p yunxi-cli --release --bin eval-turn-decision -- \
  models/yunxi-neuro/turn_decision.neuro.bin \
  data/neuro/val.jsonl \
  --train-jsonl data/neuro/train.jsonl
```

同样接受 `--model` / `--test-jsonl` / `--train-jsonl`。`--train-jsonl` 必填：基线只在训练行上拟合。

输出：
- Speak: Precision, Recall, F1, PR-AUC，以及 TP/FP/TN/FN
- 10 桶可靠性表（每桶计数、平均预测、平均标签）
- vs 最强基线（查找表 / 逻辑回归）
- 滚动窗口及每窗正例数

### 4. 在线集成

配置 `bot.conf.toml`:

```toml
[model.neuro]
enabled = true
model_dir = "models/yunxi-neuro"

[model.neuro.turn_decision]
mode = "active"
model_file = "turn_decision.neuro.bin"
speak_threshold = 0.5
proactive_threshold = 0.6
```

启动后自动加载模型，加载失败降级到规则。源码与发布包不包含训练权重；需要先训练并通过门禁，再将模型交付到服务器持久化的 `models/yunxi-neuro/`。仅发布程序不会生成模型。

### 5. 监控指标

下方是拟议接口示例，当前管理后台没有 `/admin/neuro/status` 路由。运行时读数可通过 Rust `NeuroRuntime::metrics_snapshot()` 获取。

```bash
# 运行时状态查询 (假设有管理接口)
curl http://localhost:8080/admin/neuro/status
```

返回：
```json
{
  "enabled": true,
  "encoder_requests": 12345,
  "turn_decision": {
    "mode": "active",
    "requests": 12345,
    "predictions": 12000,
    "fallbacks": 345,
    "circuit_breaker_tripped": false
  }
}
```

---

## 测试

```bash
# 单元测试
cargo test -p yunxi-neuro

# 训练 / 评估 CLI 测试（合成 JSONL，不含真实回放）
cargo test -p yunxi-cli --bin train-turn-decision --bin eval-turn-decision
```

测试覆盖：
- ✅ MLP 前向/反向传播
- ✅ Focal loss 正确性
- ✅ 特征提取维度和值域
- ✅ 权重序列化 round-trip
- ✅ 编码器确定性
- ✅ 回合决策头输出验证
- ✅ 断路器熔断逻辑
- ✅ 配置默认值

---

## 文件结构

```
crates/yunxi-neuro/
├── src/
│   ├── lib.rs              # 模块导出
│   ├── mlp.rs              # 手写 MLP + 训练
│   ├── features.rs         # 特征提取 + schema
│   ├── encoder.rs          # 共享编码器
│   ├── heads/
│   │   ├── mod.rs          # Head trait + 模式
│   │   └── turn_decision.rs # 回合决策头 (Phase 1)
│   ├── runtime.rs          # 多头推理运行时 + 断路器
│   └── export.rs           # PostgreSQL 导出器
├── Cargo.toml
└── README.md               # 本文件
```

---

## 生产部署清单

1. ✅ **训练数据导出**: PostgreSQL 只读事务，无文本/ID
2. ✅ **时间分割**: 避免信息泄漏
3. ✅ **类别平衡**: Focal loss + 24x speak 权重
4. ✅ **基线对比**: 训练时拒绝不达标模型
5. ✅ **推理验证**: NaN/Inf/超范围自动降级
6. ✅ **断路器**: Speak rate 偏离 >3x 自动回退
7. ✅ **配置急停**: `enabled=false` 后重启服务生效
8. ✅ **测试覆盖**: 23 个单元测试全部通过
9. ✅ **默认主动**: Active by default，有模型就用
10. ✅ **零重型依赖**: 纯 Rust，无 Python/ONNX 运行时

---

## 下一步

### Phase 2: 注意力/显著度头

- [ ] 实现注意力头 (4-way 分类)
- [ ] 实现显著度头 (回归)
- [ ] 多任务联合训练（共享编码器）
- [ ] 对比规则基线

### Phase 3: 在线学习钩子

- [ ] 记录奖励信号（对话延续、好感度增量）
- [ ] 设计安全的在线更新协议（小步长、验证窗口）
- [ ] 实现经验回放缓冲区

### Phase 4: 情绪动态头

- [ ] 从 state_delta 解析情绪标签
- [ ] 训练情绪转移预测器
- [ ] 对比规则情绪引擎

---

## FAQ

### Q: 为什么不用预训练模型？
A: 目标是极小推理开销（<1ms CPU）和零重型依赖。预训练模型（BERT/GPT）需要数百 MB 权重和专用推理库，不符合"嵌入式部署"要求。

### Q: 为什么不用 ONNX？
A: ONNX 运行时是 C++ 库，增加部署复杂度和二进制大小。纯 Rust 实现可以静态链接到主程序，一个二进制走天下。

### Q: 为什么手写 MLP 而不用现成深度学习库？
A: 现有 Rust DL 库（burn/dfdx/tch-rs）要么功能过重，要么依赖 libtorch。手写 2 层 MLP（~300 行代码）足够简单，易于审计和优化。

### Q: 为什么 active by default 而不是 shadow？
A: Owner 担心 shadow 模式会导致模型被遗忘。Active + 多重保护网（加载校验、推理验证、断路器、训练时基线检查）可以安全部署，无需观察期。

### Q: 断路器会不会误判？
A: 断路器在 200 次决策后按固定 4% 期望开口率检查；当前没有按模型训练分布校准，不能据此断言误判概率。不同会话流量可能偏离该期望，熔断后回退规则并需要重启恢复。

### Q: 如何回滚？
A: 三种方式：
1. 配置： `[model.neuro] enabled=false` 后重启服务
2. 删除模型文件：自动降级到规则
3. 断路器：自动熔断后需要重启服务

### Q: 如何添加新任务头？
A: 实现 `NeuroHead` trait，在 `NeuroConfig` 添加头配置，在 `NeuroRuntime` 添加加载和推理逻辑。接口已设计完成，无需重构。

---

**作者**: Cursor Agent  
**版本**: Phase 1 (回合决策头)  
**日期**: 2026-10-06

## 2026-10-14 运行链路修复

- `shadow` 只记录预测与分歧，Core 继续使用规则；`off` 禁止推理。
- 非有限或维度错误的输入回退规则，不进入网络。
- 熔断覆盖过高和低于期望三分之一的开口率，触发当次立即回退。当前期望值仍固定为 4%，尚未从训练元数据校准。
- 加载限制模型文件为 16 MiB；拒绝截断、尾随数据、非法维度、非有限权重及非法阈值。NEURO002/003 格式保持兼容。
- replay-v4 保留旧 22 维的顺序和值，追加上下文与缺失标记；hash 包含输入顺序。移除逐回合名称分配、排序和 SHA256。延迟报告分别列出推理与回退计数，避免把无模型时的回退耗时当作推理性能。

- 修正 Focal Loss 的完整导数；联合编码器训练报告使用同一损失函数，避免优化目标与读数不一致。
- 训练与评估共用 `calibrated_baselines`：只在训练尾部调阈值，再全量重拟合基线。`--no-refit` 只影响神经模型，不能通过减弱基线来通过门禁。

### 本轮本机验证记录

- 特征提取同一固定夹具、各 10,000 次：旧 v3 约 4,892 ns/行，新 v4 约 200 ns/行（44 维）。这是特征提取耗时，不是神经推理耗时；运行时基准本次 `predictions=0`，其请求耗时只代表无权重回退。
- 只读数值回放共 23,009 行，不含聊天正文或用户标识。上下文列从 10 月 7 日开始出现；有上下文的时间切分为 train 2,305 行/80 正例、val 2,423 行/65 正例、test 749 行/25 正例。测试集保持未用于调参。
- 同一验证集全量训练基线 F1=0.632。修复后的候选（seed 42，100 epochs，`--no-refit`）F1=0.462，未过门禁，未写入最终权重，也未上传生产。此前部分拟合基线仅 F1=0.277，不能用那份较弱读数宣称候选达到生产要求。
- 回归测试做了 16 个最小变异，每个均在确实运行至少一条测试后变红；每次还检查两条既有测试仍绿，最终从整份基准恢复并重新编译。
