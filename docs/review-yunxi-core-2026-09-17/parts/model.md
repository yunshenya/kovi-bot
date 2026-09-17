# 分片：model

**覆盖**（逐行读完；`crates/` 未改一个字节）
- `crates/yunxi-core/src/model/turn_gate.rs` 1–1829（全文，含测试段）
- `crates/yunxi-core/src/model/mod.rs` 1–417（全文）
- `crates/yunxi-core/src/model/fallback.rs` 1–270（全文）
- `crates/yunxi-core/src/model/manifest.rs` 1–285（全文）
- `crates/yunxi-core/src/model/media.rs` 1–239（全文）
- `crates/yunxi-core/src/model/capability.rs` 1–81、`health.rs` 1–30、`tier.rs` 1–59（全文）
- 只读对照：`tools/turngate/features.py`、`train.py`、`check_parity.py`、`collector.py`（摘 §timeline/context）、
  `plugins/model/src/model/coalesce.rs:150-262,420-479`、`plugins/model/src/yunxi/turn_gate_runtime.rs`（全文）、
  `plugins/model/src/admin/annotation_api.rs:43-51`、`docs/yunxi-turngate-design.md` §4/§5/§6

**基线**：d130798（`git status --porcelain crates/yunxi-core/src/model/ tools/turngate/` 为空，行号即当前 HEAD）

**本片亲自跑过的验证**（都在仓库外落文件，未改动仓库）
1. `python3 tools/turngate/check_parity.py` → `PARITY OK`。
2. `python3 tools/turngate/train.py --data tools/turngate/dataset/sample.jsonl --out /tmp/tg-bundle` 产出的 bundle，
   被 `TURNGATE_FIXTURE_DIR=/tmp/tg-bundle cargo test -p yunxi-core --lib loads_trainer_produced_bundle` **加载成功**
   → 清单/二进制布局/feature_version/阈值这条跨语言握手是通的。
3. 自写差分脚本（`/tmp/emu.py`，逐行复刻 `turn_gate.rs:64-440`）与 `features.py` 对拍，跑出下面 F1/F3。
4. 全码点扫描（`/tmp/wscmp.rs` + Python `str.isspace()`）确定空白判定的分歧集合恰好 4 个码点。

---

## 1. findings

### [medium] 训练器把 pending/最近轮截到 160 字，Rust 抽取层不截：长片段时特征向量静默错配 —— （新发现）
- **位置**：`crates/yunxi-core/src/model/turn_gate.rs:332-350`（截断缺失处）、`:188-189`（声称截断的注释）、`:27`、`:1009`/`:1019`（把 160 钉进协议的地方）
- **证据**（原文引用）：
  ```rust
  for fragment in input
      .pending_user_fragments
      .iter()
      .take(TURN_GATE_MAX_PENDING_FRAGMENTS)
  {
      for feature in extract_text_features(fragment, FieldMarker::Pending) {
  ```
  ```rust
  /// 共享输入 (doc §4)。字段全部有界:构造时不强制,特征抽取阶段防御性
  /// 截断;调用方不应放入 QQ 号、URL、Token 或完整聊天记录。
  ```
  对照 `tools/turngate/features.py:158,169`：`extract_text_features(fragment[:MAX_FRAGMENT_CHARS], …)`、
  `extract_text_features(turn.get("text", "")[:MAX_FRAGMENT_CHARS], marker)`；`docs/yunxi-turngate-design.md:265-266`
  规定 pending/recent 每条 ≤160 字。Rust 侧 `TURN_GATE_MAX_FRAGMENT_CHARS` 的全部用处只有
  `:180`（`RecentTurn::new` 构造时）与 `:1009/:1019`（manifest 校验），**抽取路径一次都没用**；
  `extract_features` 送进 `normalize_text`，后者的上限是 512 字/2048 字节（`:64-98`）。
- **触发条件**：任何 >160 字的 `pending_user_fragments` 或 `recent_turns[i].text` 进入 `extract_features`。
  `TurnGateInput` 是 `pub` 且 `Deserialize`（`:190-215`），`RecentTurn` 的 serde 反序列化**绕过** `RecentTurn::new`
  的截断——也就是说这个类型的"每条 ≤160"不变量在 wire 侧根本没有守卫。
- **后果**：Rust 把 160 字之后的字符也算进桶。差分实测（220 字片段）：Rust 合并向量 294 个桶、Python 54 个，
  **Rust 多出 240 个桶**；这些权重直接乘进 logits（`:776-781`），门会在与标定分布不同的输入上决策，且不报错。
- **建议修法**：把 160 字上限下沉到抽取层（给 `extract_text_features` 加 `max_chars`，或调用点先 `chars().take(160)`），
  并给 `RecentTurn` 加 `Deserialize` 守卫；注释与 doc 二选一对齐。
- **确定性**：`已复核`（差分实验 + 逐行读）
- **现状说明（诚实标注）**：当前唯一宿主调用点 `coalesce.rs:212-217` 自己 `take(TURN_GATE_MAX_FRAGMENT_CHARS)` 截过了，
  `RecentTurn` 的两处生产构造（`coalesce.rs:236,442`）都是空表，所以**线上暂时不发作**。
  但 `coalesce.rs:432` 的注释写明 "recent_turns 留给 Phase 3 接入会话历史"——那一步一落地，这条就是活的。

### [medium] manifest 的 label 顺序没有任何校验：顺序一换，权重被贴错类，闸门静默反相 —— （新发现）
- **位置**：`crates/yunxi-core/src/model/turn_gate.rs:1034-1046`（校验只查集合）、`:674-692`（按 manifest 顺序贴标签）、`:761-789`（权重行按**位置**索引）、`:716-722`/`:740-754`（返回 `labels[top]`）
- **证据**（原文引用）：
  ```rust
  let completion_ok = self.completion_labels.len() == expected_completion.len()
      && expected_completion
          .iter()
          .all(|label| self.completion_labels.contains(&label.to_string()));
  ```
  ```rust
  let mut logits = bias.clone();
  for feature in &features.text_features {
      let row = feature.index as usize * labels;
  ```
- **触发条件**：`manifest.toml` 的 `completion_labels` / `response_labels` 顺序与训练时权重布局的顺序不同
  （手改清单、或将来训练器按频率/字母重排类别）。集合相等即通过 `validate()`。
- **后果**：`flush_now` ⇄ `hold_for_more` 静默互换；response 变成 `answer`⇄`wait`、`continue`⇄`ignore`（`ack` 恰好不动）。
  输出全是合法枚举，没有错误、日志或指标能看出来——**没有补偿路径**。
- **实测**：把 trainer 产出的 bundle 的 `completion_labels` 对调、`response_labels` 整体倒序后，
  `loads_trainer_produced_bundle` **照样 ok**（证明 `validate()` 放行、`load_from_path` 成功）。
- **建议修法**：`validate()` 里改成顺序相等（`self.completion_labels == expected_completion`），
  或在 manifest 里显式写 label→行号；顺序相等最省事，且不需要改数据集。
- **确定性**：`已复核`（跑过；类别被贴错的那半由 `:761-789` 的行主序读出）
- **为什么不是 high**：触发需要一份非 trainer 产出的 manifest；今天只有 `train.py` 写清单，它写的是规范顺序。

### [medium] 训练数据里 `recent_turns`/`bot_last_asked_question` 有位，生产两处构造点恒传空 —— （新发现，跨片）
- **位置**：契约在 `crates/yunxi-core/src/model/turn_gate.rs:404-411`（位 3/4/5/6/10 的来源）；触发点在宿主
  `plugins/model/src/model/coalesce.rs:236,442`
- **证据**（原文引用）：
  ```rust
  push(
      context_feature_index::RECENT_TURNS_NOT_EMPTY,
      !input.recent_turns.is_empty(),
  );
  ```
  ```rust
  recent_turns: Vec::new(),
  ```
- **触发条件**：任一时刻加载一份用现数据集（`collector.py:337-352` 会写最多 4 条 `recent_turns`）训练出的 bundle。
- **后果**：位 3/4/5/6/10 在线上**恒 0**，而训练集里它们在变化——模型在这几位上学到的权重一上线就作用在一个
  被钉死的输入上，completion/response 的决策分布与验证集不一致；没有任何断言、测试或指标能发现。
- **建议修法**：二选一并写进清单——要么 Phase 3 把 recent_turns 接上再训，要么在此之前让采集/训练侧把这几位
  强制置 0（`collector.py` 里 `recent` 仍可用于人工标注，但不进特征）。
- **确定性**：`已复核`（两侧代码都读过；`models/yunxi-turngate` 当前不存在，`bot.conf.toml:243-246` 虽是
  `mode="active"`，无 bundle 时 `load_from_path` 失败 → 走 legacy，所以现在还没发作）
- **去重提示**：若宿主分片（`coalesce.rs`）已报同一件事，保留那条，本条只作契约侧的补充。

### [low] 空白判定与 Python 参考实现分歧，恰好是 U+001C–U+001F 四个码点 —— （新发现）
- **位置**：`crates/yunxi-core/src/model/turn_gate.rs:68`
- **证据**（原文引用）：
  ```rust
  if character.is_whitespace() {
  ```
  对照 `tools/turngate/features.py:91`：`if ch.isspace():`。
- **触发条件**：消息正文（`current_text` / pending / recent）含 U+001C/U+001D/U+001E/U+001F。
- **后果**：Rust 把它们当普通字符留在 n-gram 里，Python 把它们折成空格并参与 `last_was_space` 合并 → 桶集合不同。
  全码点扫描结论：Rust 空白码点 ⊂ Python 空白码点，**差集恰好是这 4 个**（反向差集为空）；差分实测
  `current_text = "你好\x1c世界"` 时两边各差 8 个桶。宿主管线只按字符数截断（`coalesce.rs:314/348`），不过滤控制符，
  采集器也只替换 URL/数字（`collector.py:121-124`），所以这条路径上没有别的东西挡住它。
- **建议修法**：Rust 侧显式列出与 Python 一致的空白集合（或把 Python 改成 `unicodedata` 的 White_Space 判定），
  并把这类样本加进 parity 的 `SAMPLE`。
- **确定性**：`已复核`（本机 rustc + python 全码点对拍）

### [low] `TurnGateMetrics` 的 6 个 response 计数器零写入、零读取 —— （新发现）
- **位置**：`crates/yunxi-core/src/model/turn_gate.rs:1098-1108`（写入 API）、`:1070-1082`（快照字段）
- **证据**（原文引用）：
  ```rust
  pub fn record_response(&self, output: &ResponseOutput) {
      let counter = match output.decision {
  ```
  全仓 grep `record_response` **只有这一处定义**；宿主 `turn_gate_runtime.rs:121,135,157` 只调
  `record_request`/`record_completion`，`#turn-gate-status`（`turn_gate_runtime.rs:247-254`）也只打印 completion_*。
- **触发条件**：任何人把 `response_abstain`/`response_ignore` 接进看板或告警。
- **后果**：读到的永远是 0，含义是"没有发生过 abstain/ignore"——一个会骗人的 0。
- **建议修法**：在 `classify_response_shadow` 路径补一次 `record_response`，或删掉这 6 个字段。
- **确定性**：`已复核`（全仓 grep）

### [low] turn_gate 的资产 sha256 比对大小写敏感，与自家 `validate()` 和姊妹实现都不一致 —— （重报，已验证）
- **位置**：`crates/yunxi-core/src/model/turn_gate.rs:666-672` vs `:1029-1033`；姊妹实现 `model/manifest.rs:178`
- **证据**（原文引用）：
  ```rust
  let digest = hex_sha256(&bytes);
  if digest != asset.sha256 {
  ```
  ```rust
  if self.assets.iter().any(|asset| {
      asset.sha256.len() != 64 || !asset.sha256.bytes().all(|b| b.is_ascii_hexdigit())
  ```
  `manifest.rs:178` 用的是 `actual.eq_ignore_ascii_case(&asset.sha256)`。
- **触发条件**：manifest 里写大写十六进制（手写或别的工具产出；`train.py` 写小写）。
- **后果**：`validate()` 通过、加载时 `AssetShaMismatch` → 引擎不可用 → 静默回退 legacy，
  而报错说"sha 不匹配"、字节其实是对的，排查会被误导。失败方向是安全的（不会加载错权重）。
- **建议修法**：`digest.eq_ignore_ascii_case(&asset.sha256)`。
- **确定性**：`已复核`（旧编号 `docs/review-2026-09-17/review-P3.md:226` 的未决线索，行号已在当前 HEAD 复核）

### [low] `capability.rs` 整份是没人用的死面，`permits_intrinsic` 恒 `true` 与文档相反 —— （重报，已验证）
- **位置**：`crates/yunxi-core/src/model/capability.rs:40-42`
- **证据**（原文引用）：
  ```rust
  /// The first release never grants these capabilities to an Intrinsic
  /// backend, even if an engine happens to emit a plausible-looking answer.
  #[must_use]
  pub const fn permits_intrinsic(self) -> bool {
      true
  }
  ```
- **触发条件**：任何人按注释把 `permits_intrinsic` 接成真正的许可门。
- **后果**：今天它是"恒放行且没人调"，接上去的那一刻就是"六个能力全部放行"的白名单——语义与注释正好相反。
- **补充（本轮新看到，同一根因）**：`IntrinsicCapability::model_capability`（`:27-35`）与
  `IntrinsicCapabilitySet::supports`（`:64-70`）**也是零调用者**；`IntrinsicCapabilitySet` 只出现在
  `model/mod.rs:215-224` 的测试里。也就是整个 capability 面在生产里没有任何执行点（但经 `lib.rs:231 pub use model::*` 对外暴露）。
- **建议修法**：删掉，或接上真正的许可门并给 `permits_intrinsic` 一个非平凡实现。
- **确定性**：`已复核`（全仓 grep；旧编号 `docs/review-2026-09-17/review-P3.md:198`）

### [low] `fallback.rs` 的复合后端与指标零生产调用者；`tier.rs`/`health.rs` 有三个零调用者方法 —— （新发现）
- **位置**：`crates/yunxi-core/src/model/fallback.rs:104-116,119-121,165-220`；`tier.rs:25-27,44-47`；`health.rs:21-24`
- **证据**（原文引用）：
  ```rust
  pub async fn complete_with_selection(
      &self,
      input: &PlannerInput,
  ) -> Result<PlannerOutput, ModelBackendError> {
  ```
  生产里 `CognitiveModelStack` 只被用到静态选择器：`plugins/model/src/yunxi/core_model.rs:5797`
  `CognitiveModelStack::select_from_capability(...)`，路由与失败处理在宿主自己的 `HostModelRoute`（`:5804-5838`，
  另有 `:5846-5849` 的注释"intentionally no host-authored visible fallback"）。`new()`/`complete_with_selection()`/
  `metrics()`/`CognitiveStackMetrics{,Snapshot}` 只被 `model/mod.rs:308-349` 的测试使用。
  另有 `ModelSelection::tier()`（`fallback.rs:46-53`）、`CognitiveTier::is_generative()`（`tier.rs:25-27`）、
  `CognitiveTier::at_least()`（`tier.rs:44-47`）、`ModelHealth::is_healthy()`（`health.rs:21-24`）全仓零调用者。
- **触发条件**：任何人以为 core 里有"Strong→Intrinsic 一跳降级"并去改它——改了不影响线上。
- **后果**：本片最容易被误读的一块：`complete_with_selection` 不是生产降级链，真正的一跳在
  `core_model.rs:4607-4629`（那边确实用到了 `ModelFallbackPolicy` 的两个字段）。
- **建议修法**：或在注释/文档里标明"仅 V3 骨架 + 测试"，或删掉复合实现只留 `select_from_capability`。
- **确定性**：`已复核`（全仓 grep + 两处宿主调用点读过）

### [low] turn_gate manifest 不校验文本字段，姊妹实现校验 —— （新发现）
- **位置**：`crates/yunxi-core/src/model/turn_gate.rs:899-925`；对照 `crates/yunxi-core/src/model/manifest.rs:251-256`
- **证据**（原文引用）：
  ```rust
  fn validate_manifest_text(field: &'static str, value: &str) -> Result<(), ManifestError> {
      if value.trim().is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
  ```
  `TurnGateManifest::validate`（`turn_gate.rs:974-1052`）逐项校验了 version/model_id/algorithm/feature_version/
  桶数/五组边界/标签集/abstain/阈值——**唯独没有校验 `model_version`、`training_data_version`、`model_id` 之外的文本**。
- **触发条件**：清单里 `model_version` 写成空串或含 `\n`/控制字符（`train.py` 写的是常量，只有手改会走到）。
- **后果**：`model_version` 会被打进启动日志（`turn_gate_runtime.rs:74-79`）与 `#turn-gate-status`（`:241-245`），
  一个换行即可在日志/状态里伪造出一行 `[TURNGATE] …`。失败方向不是致命的，但和姊妹实现的口径不一致。
- **建议修法**：抽一份共用的 `validate_manifest_text`，两边都用。
- **确定性**：`已复核`（读）

### [low] `media.rs` 的"宿主稍后给尺寸"分支是空分支 —— （新发现）
- **位置**：`crates/yunxi-core/src/model/media.rs:196-201`
- **证据**（原文引用）：
  ```rust
  if media_type.is_some_and(is_supported_image_type) {
      // A host may have a decoder that can provide dimensions later. The
      // explicit constructor still requires dimensions before inference.
      return Err(ModelMediaError::InvalidFormat);
  }
  Err(ModelMediaError::InvalidFormat)
  ```
- **触发条件**：读代码的人按注释以为这里放行"尺寸待补"的图片。
- **后果**：无功能后果（两条路径同值），但注释承诺的行为不存在；`ResolvedImage::with_dimensions` 才是补尺寸的路。
- **建议修法**：删掉分支（保留 `Err(InvalidFormat)`）或删掉误导注释。
- **确定性**：`已复核`（读）

---

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| P-D（`code-review-2026-09-17-core-purity.md` §5.1/§P-D；`review-P1.md:159-174`） | `has_sticker` 是宿主媒介词汇 | **已改形态**：Rust 侧改名 `has_host_media`、wire 键 `has_sticker` 冻结、下标 14 冻结，测试钉住三者；泛化（按媒介种类细分）仍待重训 | `turn_gate.rs:212-213`（rename）、`:270-277`（`HAS_HOST_MEDIA = 14`）、`:418`、`:1807-1828`（钉子测试） |
| `review-P3.md:198` | `IntrinsicCapability::permits_intrinsic` 恒 `true` 且零调用者 | **仍在**（本轮另发现同文件另两个零调用者 API） | `capability.rs:40-42`；`:27-35`、`:64-70` |
| `review-P3.md:226` | turn_gate 的 SHA 比较大小写敏感 vs `validate` 接受大写十六进制 | **仍在** | `turn_gate.rs:667` vs `:1029-1033`；姊妹 `manifest.rs:178` |
| `review-P3.md:220` | `model/turn_gate.rs` 不含宿主经验值；默认阈值与 `train.py::DEFAULT_THRESHOLDS` 逐项相等 | **仍成立**：逐项对过 `turn_gate.rs:488-501` = `train.py:45-54` | — |
| `review-P3.md:222` | `turn_gate.rs:189`（调用方不应放入 QQ 号/URL/Token）是全仓最干净的一处 | **仍成立** | `turn_gate.rs:188-189` |
| `review-P1.md:159-174` 提到的宿主输入点 | `coalesce.rs:245`、`:449` | 行号漂移（内容不变） | 现为 `coalesce.rs:247`、`:451` |

---

## 3. 已确认不是问题（有价值的否定结论）

1. **特征协议三方一致（本轮最重点，逐项核过）**：我写脚本把 Rust 的 19 个 `context_feature_index::*` 常量与
   `features.py::CONTEXT_INDEX` 逐项对比，**19/19 名字与下标全等**、无多余位；
   `TURN_GATE_CONTEXT_FEATURES = 24` = Python `CONTEXT_FEATURE_SLOTS = 24`；
   `TURN_GATE_FEATURE_VERSION` 两侧同为 `char-2-5-v2/ctx-v0`；`TURN_GATE_MANIFEST_VERSION = 1` = `train.py:163` 的
   `"manifest_version": 1`；`train.py:36` 的 `FEATURE_DIM = 65536+24` 与 `turn_gate.rs:587/846` 的
   `TURN_GATE_HASH_BUCKETS + TURN_GATE_CONTEXT_FEATURES` 相等；`FLAG_NAMES`（`annotation_api.rs:43-51`）与
   `review.py:201-202` 同序。**没有发现下标/键名错位**（除了 F1/F3 两条长度与空白口径的分歧）。
2. **`has_sticker` 的冻结仍然成立**，且 core 里**没有第二处宿主媒介词汇**：`grep -rniE "sticker|表情|face|qq|napcat|onebot"`
   在 `crates/yunxi-core/src/model/` 只命中 `turn_gate.rs:189`、`:270-274`、`:1802-1814` 的**说明性注释与测试串**，
   没有第二处代码词汇（`intrinsic/` 里的 `face` 是别的语义，不在本片）。
3. **`turn_gate` 的阈值不可能让闸门恒关**（"她永远不说话"不可达）：`unavailable()`（`:526-547`）走的是
   `available() == false` 的提前返回（`:706-711`/`:730-735`），abstain 的语义是"回退到原有路径"而不是沉默——
   宿主 `coalesce.rs:202-226` 与 `turn_gate_runtime.rs:131-153` 都把 abstain 送回 legacy。
   恒开也不可达：默认 `completion_confidence = 0.60` / `completion_margin = 0.15`（`:488-501`，与 `train.py:45-54` 逐项相等），
   两分类下 margin ≥0.15 本身就要求 top-1 ≥0.575。**唯一**能构造出"永不 abstain"的合法清单是
   `completion_margin = 0.0`（阈值校验只要求 0..=1，`:515-520`）——见 §4。
4. **数值边界干净**：权重在 `parse_weights_le`（`:858-871`）与 `from_parts`（`:595-600`）两处都做了
   finite + |w| ≤ 1e6 校验，最坏 logit ≈ 512×2×1e6 ≈ 1e9 ≪ `f32::MAX`；`softmax`（`:873-878`）先减 max，
   不会溢出；两个 head 至少 2 类（`:579-586`），`logits` 非空，`top_two` 不会越界；
   本片没有 `f64`，`as` 强转都是宽度安全的（bucket < 65536、count ≤ 2）。
   公开的 `TurnGateFeatures` 也没法喂给引擎（`logits` 是私有的，`classify_*` 只吃 `TurnGateInput`），
   所以"外部构造越界 context 下标"不可达。
5. **`media.rs` 是纯解析，没有 IO/SSRF 面**：全文件没有 URL 类型、没有网络调用，只有
   `detect_dimensions`（`:166-202`）读字节头 + `jpeg_dimensions`（`:204-239`）扫段；`ResolvedImage` 只持有
   `Arc<[u8]>` 与宽高；唯一的 IO 形状是 `ModelMediaResolver` trait（`:119-121`），实现方在宿主。
   各分支的长度前提（PNG ≥24、GIF ≥10、WEBP ≥30、JPEG `index+2 ≤ len` 且 `index+segment_length ≤ len`）我逐条算过，
   切片都不会越界；GIF 的 u16 宽高乘到 `u64` 也不会溢出（`:65`）。
6. **`manifest.rs` 的完整性校验是够的**：`IntrinsicAsset::validate`（`:25-47`）拒 `..`/绝对路径/反斜杠/NUL，
   `verify_assets`（`:145-187`）再做 canonicalize 包含校验 + 大小 + `eq_ignore_ascii_case` 的 sha256，
   流式读 64 KiB（`:258-270`）；`from_toml_str` 有 4 KiB 上限（`:118-124`）。
7. **`ModelBackendError` 把"模型没说话"和"模型坏了"分开了**：前者是 `Ok(PlannerOutput::silent())`
   （`model/mod.rs:284` 的测试后端即以此成功返回），后者是 `Err(ModelBackendError::{Unavailable,InvalidPlan,Failed{retryable}})`；
   `planner.rs:2152-2163` 只在 `Err` 时上抛。`ModelSelection::Reflex`（明确"不调模型"）也返回 `Err(Unavailable)`，
   但调用方可以先 `select()` 区分，且这条路径当前无生产调用者（见 §1 的 fallback 那条），没有把沉默变成调模型的通道。

---

## 4. 未决线索（未升级为 finding）

1. **`completion_margin = 0.0` 的合法清单可以让 completion 头永不 abstain**：`TurnGateThresholds::validate`
   （`turn_gate.rs:515-520`）只要求 `0.0..=1.0`，两分类下 `p_top ≥ 0.5` 且 `margin ≥ 0` 恒真。
   缺的证据：`train.py` 从不校准 margin（恒为默认 0.15），所以这需要手改清单；如果要把"margin 必须 > 0"
   写进协议，需要产品上先定"允不允许运维手调阈值"。
2. **parity 的 golden 摘要锁不住下标 14–18**：`check_parity.py:19` 的 `GOLDEN_DIGEST` 取
   `features.SAMPLE`，而该样本 `has_sticker = false`、`policy_override = "none"`（`features.py:215-216`），
   所以这 5 位的**槽位顺序**在 Python 侧没有任何机器校验；Rust 侧只在
   `turn_gate.rs:1822` 钉了 `HAS_HOST_MEDIA == 14`。把 `has_sticker` 与 `policy_must_reply` 在 `CONTEXT_INDEX` 里对调，
   parity 仍然 OK。要不要为此加一条跨语言下标断言，属于"缺测试"还是"契约缺口"，我按 brief §1 没有升级。
3. **`policy_must_reply`（位 15）在生产里恒等于 `addressed_to_agent | replies_to_agent`**：
   `coalesce.rs:248-252`、`:452-456` 与 `collector.py:384` 三条路径用的是同一个表达式，所以训练与线上一致
   （不是 skew）。但这也意味着位 15 与位 7|8 完全共线，模型学不到独立信息；位 16/17/18 在生产恒 0。
   是"接受的设计"还是"该在采集侧造出 `policy_override ∈ {command,stop,erase}` 的样本"，需要产品口径。
4. **`normalize_text` 先把整段文本物化再截断**：`String::with_capacity(text.len().min(2048))` 之后仍会 push
   全部字符（`turn_gate.rs:65-97`），上限只作用在返回值上。宿主在 `coalesce.rs:314/348` 用
   `traffic.max_input_chars`（默认 6000）截断，但**闸门读的是截断前的 `part.intent_text`**（`:440` 早于 `:314`）。
   要定性需要一份真实消息长度分布——QQ 侧单条消息本身不大，我判断不值得升级。
5. **`TurnGateOutput`（`turn_gate.rs:229-234`）全仓零构造**：像是 Phase 0 的遗留组合类型。
   它对外可见（`mod.rs:48` 再导出），删不删取决于是否承诺给宿主用，我不擅自定性。
6. **`turn_gate.rs:899` 的 `TurnGateManifest` 没有 `#[serde(deny_unknown_fields)]` 之外的版本协商**：
   `manifest_version` 只接受 1（`:975-980`），未来加字段时旧二进制会怎样，取决于是否加 `deny_unknown_fields`
   —— 现在加与不加各有取舍，留给出题人。
