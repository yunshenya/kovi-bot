# 分片：model

**覆盖**（20 个文件逐行读完；`crates/` 未改一个字节，未做任何 git 操作）

`crates/yunxi-core/src/model/`：
`mod.rs` 1–417、`backend.rs` 1–104、`capability.rs` 1–81、`fallback.rs` 1–269、`health.rs` 1–30、
`manifest.rs` 1–285、`media.rs` 1–239、`tier.rs` 1–59、`turn_gate.rs` 1–1829（含测试段 1126–1829）

`crates/yunxi-core/src/model/intrinsic/`：
`mod.rs` 1–409、`cache.rs` 1–39、`completion.rs` 1–293、`config.rs` 1–54、`generation.rs` 1–117、
`loader.rs` 1–151、`minimind.rs` 1–1387（含测试段 1256–1387）、`runtime.rs` 1–477、
`text.rs` 1–27、`tokenizer.rs` 1–23、`vision.rs` 1–682

**片外但为定级/可达性而读**（findings 不落在这些文件上，只用于走因果链）：
`crates/yunxi-core/src/executive/plan.rs:1079-1140`（`Planner::plan` 调 `complete`）、
`crates/yunxi-core/src/runtime/mod.rs:3300-3370 / 3480-3560`（core 唯二两处 `planner.plan()` 与表达闸门）、
`plugins/model/src/yunxi/intrinsic_runtime.rs`（全文）、`plugins/model/src/yunxi/turn_gate_runtime.rs:1-313`、
`plugins/model/src/model/coalesce.rs:195-260,431-460`、`plugins/model/src/yunxi/core_model.rs:4600-4690,6340-6360`、
`tools/turngate/features.py:85-180`、`tools/turngate/train.py:37-38,144-200,260-300`、
`models/yunxi-intrinsic/minimind-3o/tokenizer.json`（36 个 added token 清单）、
`plugins/model/src/image_security.rs:500-600`（SSRF 用例，仅用于回答本片的 URL 边界问题）

**基线**：536ee99349241e82de7a445534c7710df07f92b3（`git status --porcelain` 只有本目录未跟踪）

**本片亲自跑过的验证**（未改动仓库任何文件）
1. `cargo test -p yunxi-core --lib --locked model::turn_gate::tests::inference_stays_within_loose_budget -- --exact --nocapture`
   → `total=91.966166ms p50=44.406958ms p95=84.698416ms`（§1 第 4 条那条预算测试的实测依据）。
2. 全仓（`crates/`+`plugins/`+`apps/`）逐符号 grep，用于生产者/读者审计（结论见 §1/§4；每条 finding 写清 grep 了什么）。

---

## 1. findings

### [medium] manifest 的 label 顺序没有任何校验，而权重按**位置**索引：顺序一换，头静默反相（重报，已验证）
- **位置**：`crates/yunxi-core/src/model/turn_gate.rs:1036-1043`（校验只查集合）、`:674-692`（按 manifest 顺序贴标签）、
  `:761-789`（权重行按位置索引）、`:716-722`/`:740-754`（返回 `labels[top]`）
- **原文**：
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
- **因果链**：磁盘上的 `manifest.toml` 把 `completion_labels` 写成 `["hold_for_more","flush_now"]`（手改清单，或将来训练器按频率/字母重排类别）
  → `TurnGateManifest::validate`（`:1036-1043`）用 `contains` 只判集合相等 ⇒ **通过**
  → `load_from_path`（`:674-692`）按 manifest 里的顺序 push 成 `Vec<TurnCompletion>`
  → `logits`（`:761-789`）把第 i 个标签的权重放在第 i 行，而权重文件是按训练时的行序（`train.py:37-38` 的常量序）写出的
  → `classify_completion`（`:719`）返回 `self.completion_labels[top]` ⇒ `flush_now ⇄ hold_for_more` 静默互换；
  response 头同理（`:682-692` + `:740-754`）`answer⇄wait`、`continue⇄ignore` 互换，`ack` 恰好不动。
  输出全是合法枚举，没有错误、日志或指标能看出来——**没有补偿路径**。
- **我自己的证据（不是转抄）**：`tools/turngate/train.py:37-38` 定义 `COMPLETION_LABELS`/`RESPONSE_LABELS`，
  `:266-298` 用 `COMPLETION_LABELS.index(label)` 决定权重行号，`:175-176` 又把**同一个常量**写进 manifest
  ⇒ "manifest 顺序 == 权重行序"这条不变量只由 train.py 的写法保证，core 侧一个字都没校验。
- **为什么算问题**：对照 §2 契约 1/2 的下游——闸门决定的是"这一轮要不要现在开口"，反相之后她该说话时沉默、该等待时抢答，
  且没有任何可观测信号指向清单。触发只需要一份非 trainer 产出的清单（今天只有 `train.py` 会写清单，写的是规范顺序）。
- **建议**：`validate()` 改成顺序相等（`self.completion_labels == expected_completion`），或在 manifest 里显式写 label→行号。
- **确定性**：`已复核`（`validate`/加载/取用三处逐行读 + 与训练器输出逐行对照；昨天 `docs/review-yunxi-core-2026-09-17/parts/model.md` §1 第 2 条已报，本轮行号未漂移）

### [medium] 训练器把 pending/最近轮截到 160 字，Rust 抽取层只按 512 截（重报，已验证）
- **位置**：`crates/yunxi-core/src/model/turn_gate.rs:332-350`（截断缺失处）、`:188-189`（声称"特征抽取阶段防御性截断"的注释）、
  `:27`/`:1009`/`:1019`（把 160 钉进协议的地方）
- **原文**：
  ```rust
  for fragment in input
      .pending_user_fragments
      .iter()
      .take(TURN_GATE_MAX_PENDING_FRAGMENTS)
  {
      for feature in extract_text_features(fragment, FieldMarker::Pending) {
  ```
- **因果链**：任何 >160 字的 `pending_user_fragments[i]` 或 `recent_turns[i].text` 进入 `extract_features`
  → 每个字段先过 `normalize_text`（`:64-98`），上限是 **512 字/2048 字节**，与 160 无关
  → 与训练器 `tools/turngate/features.py:158,169`（`fragment[:MAX_FRAGMENT_CHARS]`）算出的桶集合不同
  → 权重乘在分布外的特征上，闸门在与标定不同的输入上决策且不报错。
- **本轮增量**：同一个 160 的兄弟常量 `TURN_GATE_MAX_QUESTION_CHARS`（`:31`）**两侧都没执行**——
  `features.py:153` 也是 `extract_text_features(question, …)` 原样传入，`:1024-1028` 却把它当协议校验。
  也就是说这个 manifest 字段是装饰性的（今天 `bot_last_asked_question` 在生产恒 `None`，见 §2 表）。
- **线上现状（诚实标注，与昨天一致）**：宿主 `plugins/model/src/model/coalesce.rs:215` 自己 `take(TURN_GATE_MAX_FRAGMENT_CHARS)` 截过，
  `recent_turns` 的两处生产构造（`coalesce.rs:236,442`）仍是空表 ⇒ **今天不发作**；
  `coalesce.rs:432` 的注释写明 recent_turns 留给 Phase 3，那一步一落地这条就是活的。
- **建议**：把 160 下沉到抽取层（`extract_text_features` 加 `max_chars` 参数或调用点先 `chars().take(160)`），并给 `RecentTurn` 补 `Deserialize` 守卫。
- **确定性**：`已复核`（两侧抽取层逐行读 + 宿主两处构造点复核）

### [medium] 视觉推理仍然没有取消通道：engine 内部 new 出来的 control 无人持有（重报，已验证）
- **位置**：`crates/yunxi-core/src/model/intrinsic/runtime.rs:400-412`（`infer_vision` 没有 control 参数）、
  `crates/yunxi-core/src/model/intrinsic/minimind.rs:423-426`（control 在闭包内 new，句柄不逃逸）
- **原文**：
  ```rust
  let result = tokio::task::spawn_blocking(move || {
      let control = IntrinsicGenerationControl::new();
      inner.generate_vision(&request, &control, None)
  })
  ```
- **因果链**：任一被顶替（宿主 `is_current(ticket)` 转 false）或被外层超时放弃的视觉回合
  → 没有任何句柄能把这个 control 置位（`infer_vision` 的签名里根本没有它，`runtime.rs:176-186`）
  → 该回合一直跑到 `generation_limit`（`minimind.rs:702-704`，配置默认 256）
  → 期间占着 `max_parallel`（`config.rs:22` 默认 1）的信号量，后续回合只能在 `queue_timeout_ms=15000` 里排队，
  超时按 `QueueTimeout` 被丢弃（`runtime.rs:408-413`），既不回复也没有可见日志。
  单次工作量有上限、张量与信号量最终都会释放 ⇒ medium 不是 high（与昨天定级一致）。
- **建议**：给 `infer_vision` 加 `control` 参数（或让 `IntrinsicTokenCallback` 把 control 带出来），让宿主复用已有的 deadline 机制。
- **确定性**：`已复核`（core 侧两处 + 宿主 `core_model.rs:4498-4500` 的错误注释在昨天已确认；本轮只复核 core 侧行号未变）

### [low] 闸门的"性能预算"测试测的不是它声称的东西：p50/p95 是**累计**耗时，输入还只有 7 个字（新发现）
- **位置**：`crates/yunxi-core/src/model/turn_gate.rs:1706-1725`（关键行 `:1711`、`:1720-1721`、`:1725`）
- **原文**：
  ```rust
  let started = Instant::now();
  for _ in 0..2_000 {
      let _ = engine.classify_completion(&input);
      let _ = engine.classify_response(&input);
      samples.push(started.elapsed());          // ← 累计值，不是这一轮的耗时
  }
  let total = started.elapsed();
  ```
  ```rust
  let p50 = sorted[1_000];
  let p95 = sorted[1_900];
  assert!(p95 < Duration::from_secs(1));
  ```
- **因果链（实测）**：2000 轮 ×2 次分类 = 4000 次调用，`total=91.966ms`（debug）⇒ 单次约 **23 µs**；
  而测试打印的 `p50=44.407ms`、`p95=84.698ms` 恰好是 total 的 0.48 / 0.92 倍——因为 `sorted[i]` 排的是**累计**时间，
  它只可能随 `i` 单调增长。于是：
  ① 注释 `:1722-1723` 写"phase 1 验收目标是 2 核 P95 < 5ms"，这条测试对那个目标**没有任何证明力**；
  ② 打印出来的 `p50=44ms` 会让人以为单次推理要 44 毫秒，去优化一条 23 µs 的路径；
  ③ 断言的因果含义是"前 1900 轮 < 1s"，相对实测有 **~11.8 倍**余量（`total < 5s` 更是 ~54 倍），
  把 `logits()` 改慢 5 倍照样绿；输入是 7 个字的 `"我想问你一件事"`，而协议上界是 512 字 + 4×160 pending + 4×160 recent。
- **为什么算问题**：brief §1.2 的判据"把对应的实现改错之后会不会红"——这条答不上来；且它的失败方向是**误导人**（打印出来的数不像它自己声明的量）。
- **建议**：每次迭代单独计时（`let t = Instant::now(); …; samples.push(t.elapsed())`），输入换成抽取层上界，并把 p95 断言收到与 5ms 同量级的宽松倍数。
- **确定性**：`已复核`（实跑 + 逐行读）

### [low] `ModelHealth::Loading` 全仓零生产者：状态机的"加载中"这一格没人能填（新发现）
- **位置**：`crates/yunxi-core/src/model/health.rs:8`（变体）、`:17-19`（`is_available` 不含它）、`:27-29`（`can_serve` = `is_available`）
- **原文**：
  ```rust
  pub enum ModelHealth {
      Loading,
      Healthy,
      Degraded,
      #[default]
      Unavailable,
  }
  ```
- **因果链（全仓 grep `ModelHealth::Loading`，`crates/`+`plugins/`+`apps/` 共 4 处）**：4 处**全部**在宿主的一个 i64↔枚举编解码器里
  （`plugins/model/src/yunxi/intrinsic_runtime.rs:276,288,295,296`），而那个 i64 的初值来自 `bundle.report.health`
  （`intrinsic_runtime.rs:37`）——loader 只会给出 Degraded（`intrinsic/loader.rs:40`、`:63` 的 builtin 报告）、
  Unavailable（`:88,104,131`）或 MiniMind 运行时透传的常量 Healthy（`:118` + `minimind.rs:446`）；
  `runtime.health()`（`runtime.rs:290-296`）在 `enabled=false` 时给 Unavailable，否则原样透传引擎健康度。
  三个引擎的健康度是常量 Degraded / Unavailable / Healthy（`generation.rs:66,83`、`minimind.rs:446`）⇒ **`Loading` 永远取不到值**，
  `combine_health`（`intrinsic_runtime.rs:295-296`）的 Loading 分支与 `health_code`/`decode_health` 的 0 号码都不可达。
  （外露路径一并核过：`lib.rs:270` 的 `pub use model::*`。）
- **后果**：任何状态面都显示不出"加载中"；这个 `pub` 变体只是让人以为存在一个加载态状态机。
  失败方向是安全的（`is_available()` 不认 Loading，将来真有人填了它，所有消费者按"不可用"处理）。
- **建议**：删掉 `Loading` 并让 `decode_health` 的兜底显式记日志/panic，或让 loader 在装载期间真的发布一次 `Loading`。
- **确定性**：`已复核`（全仓 grep + 三个引擎的健康度常量 + loader 五条返回路径逐条读）

### [low] 媒体/闸门面还剩四个零调用者的公开入口，其中 `validate_resolved_image` 是 core 唯一的"附件确实是图 + 媒体上限"校验入口（新发现）
- **位置**：`crates/yunxi-core/src/model/media.rs:147-157`（`validate_resolved_image`，`pub` 且经 `model/mod.rs:39` 再导出）、
  `media.rs:42-47`（`ResolvedImage::with_dimensions`）、`crates/yunxi-core/src/model/manifest.rs:205-208`（`IntrinsicModelManifest::asset_path`）、
  `crates/yunxi-core/src/model/turn_gate.rs:562-564`（`TurnGateEngine::thresholds`）
- **原文**：
  ```rust
  pub fn validate_resolved_image(
      attachment: &Attachment,
      image: &ResolvedImage,
      limits: ModelMediaLimits,
  ) -> Result<(), ModelMediaError> {
      if attachment.kind() != AttachmentKind::Image {
  ```
- **因果链（grep 结论）**：`validate_resolved_image` 全仓命中 2 处 = 定义 + `model/mod.rs:39` 的再导出，**零调用者**（连测试都没有）；
  `with_dimensions` 全仓 1 处（只有定义）；`asset_path` 除定义外零命中（`turn_gate.rs:644` 那个是局部变量同名，不是这个方法）；
  `.thresholds()` 除定义外零命中。真正的媒体边界在别处：字节/像素上限由 `VisionInferenceRequest::validate`（`runtime.rs:108-110`）跑，
  "每轮几张图"由宿主自己查（`plugins/model/src/yunxi/core_model.rs:4509`）。
  于是 `media.rs:196-199` 那句"显式构造器需要尺寸，`with_dimensions` 才是补尺寸的路"所指的路没人走。
- **为什么算问题**：这是 brief §3 点名的类型——读代码的人会以为"附件类型 + 每轮图片数"由 core 把关，实际那条门在宿主，且 core 这份是死面。
- **建议**：删掉这四个（或把宿主 `core_model.rs:4509` 的重复检查收回 `validate_resolved_image` 并让它真的进调用链）。
- **确定性**：`已复核`（每个符号都做了全仓 grep；`asset_path` 的同名局部变量已排除）

---

## 2. 旧 finding 复核表

昨天两个相关分片（`parts/model.md`、`parts/model-intrinsic.md`）的逐条结论。**`git diff d130798..HEAD -- crates/yunxi-core/src/model/` 的内容只是
"路径收敛（`crate::planner::*` → `crate::model::*`）+ ModelBackend 拆到 `model/backend.rs` + ChatML 中和"，`turn_gate.rs`/`fallback.rs`/`minimind.rs`/`vision.rs`
的逻辑一行未动**，所以旧账绝大多数原样成立。

| 旧 finding（一句话） | 来源 | 现在还在吗 | 当前行号 |
|---|---|---|---|
| 训练器截 160 字、Rust 抽取层只截 512 ⇒ 特征错配 | `model.md:28-58` | **仍在**（§1 重报） | `turn_gate.rs:332-350`、`:188-189`、`features.py:158,169` |
| manifest 只查 label 集合不查顺序 ⇒ 头静默反相 | `model.md:60-83` | **仍在**（§1 重报） | `turn_gate.rs:1036-1043`、`:674-692`、`:761-789` |
| 训练数据有 `recent_turns`/`bot_last_asked_question` 位，生产两处恒传空 | `model.md:85-105` | **仍在**：`coalesce.rs:236,239` 与 `:442,445` 仍是空表/None | `coalesce.rs:236,239,442,445` |
| 空白判定与 Python 分歧（U+001C–U+001F） | `model.md:107-121` | **仍在**（`is_whitespace()` vs `isspace()`） | `turn_gate.rs:68`、`features.py:91` |
| `TurnGateMetrics` 的 6 个 response 计数器零写入零读取 | `model.md:123-135` | **仍在**：`record_response` 只有定义 + 一个测试；宿主状态报告只打 completion_* | `turn_gate.rs:1098-1108`、`:1076-1081`；`turn_gate_runtime.rs:247-254` |
| turn_gate 资产 sha256 比对大小写敏感 | `model.md:137-153` | **仍在**（`digest != asset.sha256` vs `is_ascii_hexdigit`；姊妹实现用 `eq_ignore_ascii_case`） | `turn_gate.rs:666-672` vs `:1029-1033`；`manifest.rs:178` |
| `capability.rs` 整份死面、`permits_intrinsic` 恒 `true` 与文档相反 | `model.md:155-172` | **仍在**（三个 API 全仓各 1 处 = 定义） | `capability.rs:40-42`、`:27-35`、`:64-70` |
| `fallback.rs` 复合后端/指标零生产调用者；tier/health 三个零调用者方法 | `model.md:174-193` | **仍在**；本轮补：`ModelSelection::tier` 全仓 0 命中 | `fallback.rs:164-219`、`:118-120`、`:46-52`；`tier.rs:25-27,44-47`；`health.rs:21-24` |
| turn_gate manifest 不校验文本字段（姊妹实现校验） | `model.md:195-208` | **仍在**（`model_version`/`training_data_version` 无校验，而 `model_version` 会进日志与状态报告） | `turn_gate.rs:974-1052`；`manifest.rs:251-256`；`turn_gate_runtime.rs:56-61` |
| `media.rs` 的"宿主稍后给尺寸"分支是空分支 | `model.md:210-224` | **仍在**（两条路径同值 `InvalidFormat`） | `media.rs:196-201` |
| `has_sticker` 改名冻结（键 + 下标 14） | `model.md:230-232` | **仍成立**，钉子测试仍钉着 | `turn_gate.rs:203-213`、`:270-277`、`:1807-1828` |
| `TurnGateOutput` 零构造 | `model.md:299` | **仍在**（全仓 2 处 = 定义 + 再导出） | `turn_gate.rs:229-234`、`mod.rs:50` |
| 未决：`completion_margin=0.0` 的合法清单可让头永不 abstain | `model.md:282-285` | 未复核（仍是未决） | `turn_gate.rs:515-520` |
| 未决：parity golden 锁不住下标 14–18 | `model.md:286-290` | 未复核（工具侧） | — |
| 未决：`policy_override` 位 15 与位 7\|8 共线、位 16/17/18 生产恒 0 | `model.md:291-294` | **仍成立**：宿主只产 MustReply/None | `coalesce.rs:248-252,452-456` |
| 未决：`normalize_text` 先把整段物化再截断 | `model.md:295-298` | **仍在** | `turn_gate.rs:65-97` |
| **[high] core 分类器 prompt 不中和正文（ChatML 注入）** | `model-intrinsic.md:37-69` | **已修**（见 §3） | `completion.rs:94-102` |
| 视觉预处理 CatmullRom ≠ 随包 `resample: 2`(BILINEAR) | `model-intrinsic.md:71-92` | **仍在**（核字面量未动） | `vision.rs:297-303`（`:301`） |
| 视觉推理无取消通道 | `model-intrinsic.md:94-129` | **仍在**（§1 重报） | `runtime.rs:176-186,400-412`；`minimind.rs:423-426` |
| `DeterministicIntrinsicEngine` 把字符数当 token 数上报 | `model-intrinsic.md:131-165` | **仍在**（`generated_tokens = chars().count()`；`max_new_tokens ≤ 10` 时恒 `InvalidOutput`） | `generation.rs:96-104`；`runtime.rs:128-132` |
| 一整层 pub API 零生产调用者（`IntrinsicModelBackend` 等 7 项） | `model-intrinsic.md:167-187` | **仍在**，逐项复核：`IntrinsicModelBackend` 全仓 9 处全是定义/再导出/自己的测试；`bounded_text_prompt` 2、`validate_vision_input` 2、`estimate_tokens` 3、`BoundedInferenceCache` 4、`parse_input_completion` 8（含测试）、`validate_directory` 1、`BuiltinIntrinsicEngine` 3 —— 均无生产调用者。本轮新增 4 项见 §1 | `intrinsic/mod.rs:43-219`；`text.rs:6`；`vision.rs:9`；`tokenizer.rs:6`；`cache.rs:6-38`；`completion.rs:108`；`loader.rs:31-47`；`generation.rs:114` |
| 唯一的 `unsafe`（`MmapedSafetensors::new`）注释说"只映射 header"实际映射整个文件 | `model-intrinsic.md:198-199`（上上轮） | **仍在** | `vision.rs:100-104`（注释 `:101-102`） |
| 上下文预算按 4 字节/token 折算 ⇒ 中文长 prompt 过预算却超限、静默丢头部 | `model-intrinsic.md:197` | **仍在** | `tokenizer.rs:3,11-23`；`runtime.rs:82-87`；`minimind.rs:574-579` |
| core 硬编码宿主命令前缀 `#` | `model-intrinsic.md:198` | **已修**（判定只看中性字段） | `intrinsic/mod.rs:98-104` |
| `cache.rs` 无缺陷但没人用 | `model-intrinsic.md:200,280-281` | **仍在**（零调用者） | `cache.rs:6-38` |

---

## 3. 已修复确认

1. **core 手搓 ChatML 不中和正文（昨天唯一的 high）** —— 已修，提交 `6d65e32`（`git log -S neutralize_chatml_markers`，在 `d130798` **之后**）。
   `completion.rs:94-102` 先 `super::text::neutralize_chatml_markers(text.trim())` 再插值；`text.rs:25-27` 把 `<|`→`< |`、`|>`→`| >`。
   回归网是真的：`completion.rs:260-279` 断言整段提示词里 `<|im_start|>` 恰好 3 个（模板自己的）、`<|im_end|>` 恰好 2 个，
   而伪造正文本身含 2 个 `<|im_start|>` ⇒ 把 `:98` 的 `body` 换回 `text.trim()`，计数会从 3 变 5，测试**必红**（变异判据成立）。
   宿主那条主回复路径也同步中和了（`core_model.rs:889,928`）。
2. **core 硬编码 `#` 命令前缀** —— 已修：`intrinsic/mod.rs:98-104` 只按 `visible_reply_allowed`/`stop_requested`/空文本判，注释写明了"第二个宿主没有 `#`"的理由。
3. **turn gate 资产路径逃逸** —— 已有 canonicalize 包含校验 + 测试（不是本轮修的：`4c6a935`，`2026-09-15`，在 `d130798` 之前），
   当前 `turn_gate.rs:639-652` 与测试 `:1646-1667` 都在，资产逃逸会被 `AssetEscapesRoot` 拦住。

---

## 4. 已确认不是问题（有价值的否定结论）

1. **契约 1/2 在本片是成立的：沉默轮不会调模型，`model/` 内部没有任何一条自调的路径。**
   - core 唯二两处 `planner.plan(&input)`（`runtime/mod.rs:3362`、`:3543`）都在表达闸门之后：
     `ExpressionGate::Prejudged` / `Assessed` 不过 / `claim_task_round` 失败三种情况都 `return observed_without_planning(...)`（`:3334-3361`、`:3490-3510`）。
   - `Planner::plan` 调的是 **`self.model.complete(input)`**（`executive/plan.rs:1133-1137`），不是 `.plan()`——所以 `ModelBackend` 两个方法的不对称默认值
     （`backend.rs:47-53`）不会绕过 `CognitiveModelStack`（它只实现 `complete`，`fallback.rs:254-257`）的降级链。
   - `IntrinsicModelBackend::plan` 在 `prompt()` 判 None 时返回 `PlannerOutput::silent()`（`intrinsic/mod.rs:86-104,179-181`），
     即"没决定要表达就不生成"；但它本身零生产调用者（§1 low）。
   - grep `\.plan(`/`\.complete(`（`crates/`+`plugins/`+`apps/`）：宿主没有 `dyn ModelBackend` 调用点，`KoviModelBackend` 实现 `plan`、默认 `complete` 转发（`core_model.rs:6354-6356`）。
2. **平台无关（契约 5）**：`grep -rniE "qq|napcat|onebot|kovi|sticker|表情" crates/yunxi-core/src/model/` 只命中
   `turn_gate.rs:203,206,208,212,270`——四处说明性注释 + 一处**冻结的 wire 键** `#[serde(rename = "has_sticker")]`。
   没有第二处宿主词汇（`intrinsic/` 零命中）。
3. **panic 面（外部输入不可触发）**：逐个索引点核过——`media.rs:170-173`（PNG 有 `len>=24` 守卫）、
   `:176-180`（GIF `len>=10`）、`:182-191`（WEBP `len>=30`）、`:222-234`（JPEG 段长 `index+segment_length <= len` 且 `segment_length>=7`）；
   `turn_gate.rs:777`（`bucket<65536`、`position<24`、`labels ∈{2,5}` ⇒ `row+label` 恒在界内，且 `TurnGateFeatures` 无法从外部喂进 `logits`，它是私有的）；
   `:880-894`（`top_two` 在 ≥2 类上安全）；`minimind.rs:645`（`first[0]` 有 `len!=1` 守卫 `:623-628`）、
   `:1247-1249`（`replace_range` 偏移来自 `find`）、`vision.rs:337-340`（`get_pixel` 由 `resize_exact(image_size)` 保证）。
   生产段（`#[cfg(test)]` 之前）只有 3 个 `expect`：`media.rs:172-173`（被 `bytes.len() >= 24` 守卫）与
   `fallback.rs:171`（`select()` 只有两条分支返回 `Strong`，两条都要求 `self.strong.is_some()`，`:129` 与 `:155`），零 `unwrap`。
4. **确定性（契约 7）**：`grep -rn "Utc::now|SystemTime|Instant::now|rand::|thread_rng|random|uuid" crates/yunxi-core/src/model/`
   的 4 处命中**全部在 `#[cfg(test)]` 里**（`backend.rs:94`、`intrinsic/mod.rs:324`、`mod.rs:193`、`turn_gate.rs:1707`）；
   片内零 RNG、零采样参数、零内部时钟。
5. **媒体边界与 URL**：`media.rs` 零 IO、零 URL 类型（`grep "reqwest|Url|http|fs::|File::" media.rs` 零命中），
   只有字节头解析；字节/像素上限在每次视觉推理前都会跑（`runtime.rs:108-110` → `media.rs:49-80`），
   解码分配受 `max_pixels`（默认 4M）夹住。
   关于任务里点名的 `image_security::tests::rejects_non_public_or_ambiguous_image_urls`：**那是宿主侧的用例**（`plugins/model/src/image_security.rs:564`），
   覆盖 `file://`、`localhost`、`127.0.0.1`、十进制 `2130706433`、`169.254.169.254`、`10.0.0.1`、`[::1]`、非 443 端口、`user:pass@` 共 9 类拒绝，
   并正例放行 `https://example.com` 与 `http://1.1.1.1`；姊妹用例 `:592-615` 另把 `0.0.0.0`/`100.64.0.1`/`192.0.2.1`/`198.18.0.1`/`203.0.113.1`/`fc00::1`/`fe80::1`/`2001:db8::1`/`::ffff:127.0.0.1` 判为非公网。
   core 侧不参与取图，也没有把 URL 交给 core 的接口（宿主把已 materialize 的字节交进来，`intrinsic_runtime.rs:309-319`）。
6. **健康度/能力快照的不变式有真实执行点**（回答"健康度是否真有生产者/读者"）：
   `CognitiveCapabilitySnapshot::validate`（`mod.rs:165-178`）被 `executive/mod.rs:276`、`:714` 与 `executive/snapshot.rs:49` 调用；
   宿主构造的那份（`intrinsic_runtime.rs:95-120`）满足它（`vision_available ⇒ supports_text ⇒ health.can_serve()`）。
   `ModelFallbackPolicy` 的两个字段在生产里真有读者（`core_model.rs:4650-4666`），`mark_fallback` 真被调用（`:4668`），
   `metrics.fallbacks` 真被打印（`intrinsic_runtime.rs:155`）——这条链不是空转。
7. **ChatML 中和的覆盖范围与残留（值得记下，不是 finding）**：随包 `tokenizer.json` 有 36 个 added token，
   其中 26 个是 `<|…|>` 形状（含 `<|im_start|>`=1、`<|im_end|>`=2、`<|image_pad|>`=12），被 `text.rs:26` 的两次 `replace` 全部拆开；
   剩下 10 个（`<think>`=25、`</think>`=26、`<tool_call>` 等 4 个、`<tts_*>` 4 个）仍是真特殊 token，
   但它们的语法位置都在 assistant 轮，而**能伪造轮边界的只有前 26 个**——真正危险的那一类已覆盖。
   core 里唯一未中和的拼模板点（`intrinsic/mod.rs:108` 的 `format!("当前消息：{}", text)`）整条路零构造点（§1 low）。
8. **闸门数值边界干净**（我自己复核了一遍，与昨天结论一致）：`softmax`（`turn_gate.rs:873-878`）先减 max；
   权重在 `parse_weights_le`（`:858-871`）与 `from_parts`（`:595-600`）两处都做 finite + |w|≤1e6 校验；
   两个 head 至少 2 类（`:579-586`）；abstain 语义是"回退到原有路径"而不是沉默（`turn_gate_runtime.rs:125-146` 把 Abstain 送回 legacy）。
9. **`AssetEscapesRoot` 的修复是真的**：`turn_gate.rs:639-652` 做了 canonicalize 包含校验，测试 `:1646-1667` 还专门在目录外放了一份内容合法的资产，
   证明拒绝原因是路径而不是"读不到"——这条测试改坏实现会红。

---

## 5. 未决线索（未升级为 finding）

1. **worst-case 延迟没有实测。** 我实测的是 7 字输入（单次 ~23 µs，debug）。抽取层的协议上界是 512 字 + 4×160 + 4×160，
   而 `extract_text_features` 的 `counts.iter_mut().find(...)`（`turn_gate.rs:301`）是**线性扫描**，
   最坏量级约 8.8k 个 n-gram × ≤512 桶——量级估算，不是实测。
   相关：宿主在 async 上下文里**同步**调 `engine.classify_completion`（`turn_gate_runtime.rs:124-127`、`:181`），没有 `spawn_blocking`，
   所以真超预算时占的是 tokio worker 线程。缺的证据：一台 2 核机上的真实 P95 分布。没实测就不升级。
2. **turn_gate bundle 装载没有大小上限，且大小校验排在整份读进内存之后。**
   `std::fs::read_to_string(manifest.toml)`（`turn_gate.rs:622`）不限长；资产先 `std::fs::read` 整份（`:653-657`）再比 `size_bytes`（`:658-665`）。
   姊妹实现是**先** metadata 比大小、再流式 64 KiB 哈希（`manifest.rs:161-186`），且有 4 KiB 清单上限（`manifest.rs:13,118-124`）。
   bundle 目录是本地运维资产、不在外部输入面上，所以我没升级（触发需要一个被换掉的 bundle 目录）。
3. **`TurnPolicyOverride::{Command,Stop,Erase}` 仍无生产者**（`coalesce.rs:248-252,452-456` 只产 `MustReply`/`None`
   ⇒ 特征位 16/17/18 在生产与训练集里都恒 0）、
   `bot_last_asked_question` 两处恒 `None`、`recent_turns` 两处恒空 ⇒ 位 3/4/5/6/10 生产恒 0。与昨天同，属产品口径问题。
4. **宿主取图链的 URL 校验我没有走完**（`plugins/model/src/vision.rs:26` 的 reqwest 客户端禁了重定向，但每个 URL 是否都过
   `image_security.rs:157` 的 `validate_remote_image_url`，需要宿主的调用图）。不属本片，建议派给宿主片。
5. **`completion_margin = 0.0` 的合法清单可让 completion 头永不 abstain**（`turn_gate.rs:515-520` 只要求 0..=1，两分类下 `p_top≥0.5` 且 margin≥0 恒真）。
   `train.py` 从不产出 0，需要手改清单；要不要把"margin 必须 > 0"写进协议是产品决定。与昨天同。
6. **`clean_generated_text` 会把正文中段 `</think>` 之前的可见文本一起删掉**（`minimind.rs:1247-1249`）。
   缺一条真实生成里出现中段 `</think>` 的样本（要跑模型）。与昨天同。
7. **`IntrinsicHostRuntime::install()` 非幂等**（`intrinsic_runtime.rs:221-225`：`load()` 在 `set` 之前无条件执行），
   而 core 的 `IntrinsicAssetLoader` 是 unit struct、无单例守卫（`loader.rs:27-28`）。缺的是宿主调用图证据。与昨天同。
8. **本片没有读不完的文件**：20 个文件全部逐行读完（`minimind.rs` 1387 行与 `turn_gate.rs` 1829 行分三段读完）。
