# 分片：model-intrinsic

**覆盖**：`crates/yunxi-core/src/model/intrinsic/` 全部 11 文件 / 3599 行，逐行读过：

| 文件 | 行数 | 读法 |
|---|---|---|
| `mod.rs` | 411 | 全文逐行（1–221 生产段；223–411 测试段逐条读过） |
| `minimind.rs` | 1387 | 全文逐行（1–700 / 700–1254 生产段；1256–1387 测试段） |
| `vision.rs` | 682 | 全文逐行（1–641 生产段；643–682 测试段） |
| `runtime.rs` | 477 | 全文逐行 |
| `loader.rs` | 151 | 全文逐行 |
| `completion.rs` | 250 | 全文逐行 |
| `generation.rs` | 117 | 全文逐行 |
| `config.rs` | 54 | 全文逐行 |
| `cache.rs` | 39 | 全文逐行 |
| `tokenizer.rs` | 23 | 全文逐行 |
| `text.rs` | 8 | 全文逐行 |

**片外但为定级/可达性而读的**（只用于判定触发条件，findings 不落在这些文件上）：
`model/manifest.rs`（校验与 sha256）、`model/media.rs:30-104`、`model/health.rs:27-29`、
`plugins/model/src/yunxi/intrinsic_runtime.rs:1-267`、`plugins/model/src/yunxi/core_model.rs:4340-4400/4480-4560`、
`models/yunxi-intrinsic/minimind-3o/{manifest.toml,config.json,vision/config.json,vision/preprocessor_config.json,vision/README.md,model_omni.py}`、
`candle-core-0.11.0`（`src/op.rs:595-700` 的 GELU 核）、`bot.conf.toml:216-227`。

**基线**：d130798（工作区干净；只读，未改动 `crates/` 任何文件）

**一句话**：1 条 high（重报：分类器 prompt 注入面）+ 1 条 medium（重报：视觉重采样核与随包配置不符）
+ 1 条 medium（新：视觉推理的取消通道根本不存在）+ 2 条 low（新：确定性引擎把字符当 token、
一整层零生产调用者的 pub API）。**最重点的"输入越长内存越大且无上限"没有找到**——注意力/KV/掩码
全部被 `context_limit` 夹住，但两个夹子（manifest、config）各自允许到 32768 而没有任何内存预算校验，
这是本片第 3 条 medium 的来源。片内**零 RNG、零 sampling 参数**，core 的确定性要求在这片是满足的。

---

## 1. findings

### [high] core 自己的分类器 prompt 手搓 ChatML 且不中和不可信文本：外部消息原文直接落成真特殊 token —— （重报，已验证）
- **位置**：`crates/yunxi-core/src/model/intrinsic/completion.rs:94-99`（格式串 `:96`，插值 `:97`）
- **证据**（原文引用）：
  ```rust
  pub fn completion_prompt(text: &str) -> String {
      format!(
          "<|im_start|>system\n你是消息完成度分类器。判断用户这条输入是否已经说完。\n示例：\n用户：你好\n分类：完\n用户：我想问你一件事\n分类：未\n用户：你今天过得怎么样\n分类：完\n请只在心里判断，最后一个字应该是‘完’或‘未’。<|im_end|>\n<|im_start|>user\n用户：{}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n分类：",
          text.trim()
      )
  }
  ```
- **触发条件**：任何落到本地分类器的"灰色"输入（`lexical_completion` 返回 `None` 的那些，见
  `completion.rs:18-89`）。宿主链路已复核对上：`plugins/model/src/yunxi/intrinsic_runtime.rs:193-198`
  `truncate_to_tokens(text, budget)` → `completion_prompt(&bounded)` → `runtime.classify_completion`，
  调用方 `model/private.rs:642`、`model/group.rs:932`、`lib.rs:414`，`text` 就是发送者原文。
- **后果**：正文里的 `<|im_start|>` / `<|im_end|>` 不是普通文本而是**真特殊 token**（本轮重新用随包
  `tokenizer.json` 核对：`added_tokens` 里 `<|im_start|>`=id 1、`<|im_end|>`=id 2、`<|think>`/`</think>`=id 25/26；
  `minimind.rs:565-569` 用 `encode(prompt, false)`，而 `add_special_tokens=false` 不影响 added-token 切分）。
  于是一条 QQ 消息正文即可伪造 system 轮，让模型输出的那一个字（完/未）由攻击者指定 →
  半句话被当整轮提前回复，或完整消息被扣在 pending 批次不回。输入侧全仓无任何中和（`replace("<|` 零命中），
  只有输出侧 `clean_generated_text`（`minimind.rs:1237-1254`）在清洗。
- **本轮的增量证据（说明修法有现成材料）**：随包**已经带了官方 chat template**，并且是 manifest 里
  sha256 校验过的资产 —— `models/yunxi-intrinsic/minimind-3o/manifest.toml` 的 `chat_template.jinja`
  （3895 字节），但全仓 Rust 代码零读取（`grep -rn chat_template --include=*.rs` 只命中
  `core_model.rs:12498` 的一个测试函数名）。也就是说"手搓模板"不是因为没有模板可用。
- **片内还有几处手搓模板**（回答"现在还有几处"）：`completion.rs:96`（**本条的注入面，可达**）、
  `minimind.rs:493`（selftest 的固定字面量，无外部输入，不可达）、`mod.rs:110`
  `format!("当前消息：{}", text)`（**连模板都没有**，但整条路零构造点，见本片 low 第 2 条，不可达）。
- **建议修法**：在 core 内收敛到唯一入口（`completion_prompt` 与 `mod.rs::prompt` 共用），插值前按
  tokenizer 的 added-token 表破坏 `<|…|>`（或至少 `replace("<|", "< |")`）；回归测试：正文含
  `<|im_start|>` 时生成的 prompt 不得再含该字面量。**若决定改用随包 `chat_template.jinja`，需要产品拍板**
  （那是模板引擎依赖 vs 手搓的取舍）。
- **确定性**：`已复核`（prompt 构造、宿主调用链、tokenizer special-token 表、输出侧清洗、模板资产零读取均逐条核过）

### [medium] 视觉预处理用 CatmullRom（双三次），随包 processor 要的是 BILINEAR —— （重报，已验证）
- **位置**：`crates/yunxi-core/src/model/intrinsic/vision.rs:297-303`（核字面量在 `:301`）
- **证据**（原文引用）：
  ```rust
  let resized = decoded
      .resize_exact(
          self.image_size as u32,
          self.image_size as u32,
          FilterType::CatmullRom,
      )
      .to_rgb8();
  ```
- **触发条件**：每一次本地视觉推理（`minimind.rs:657-687` → `vision.encode`），即任何带图且走本地档的回合。
- **后果**：送进 SigLIP 的像素与参考预处理不同核 → 图像特征落在分布外，视觉回答质量静默下降（无报错、无日志）。
- **本轮的增量证据**：随包参考实现就是用同一份配置的 —— `models/yunxi-intrinsic/minimind-3o/model_omni.py:193`
  `processor = SiglipImageProcessor.from_pretrained(path)`，path 指向 `vision/`，其
  `preprocessor_config.json` 写死 `"resample": 2`；transformers 的 `PILImageResampling` 里
  2 = BILINEAR（0=NEAREST,1=LANCZOS,2=BILINEAR,3=BICUBIC），而 CatmullRom 是双三次。
  `image` crate 的 `FilterType` 明确按 PIL 语义实现，`Triangle` 才是 BILINEAR 的对应物。
- **建议修法**：读入 `preprocessor_config.json` 的 `resample` 并按值选核（2→`FilterType::Triangle`），
  或直接改成 `FilterType::Triangle` 并把"与 resample 对齐"写成注释/测试。
- **确定性**：`已复核`（配置、参考实现、两侧枚举、image crate 语义均核对）

### [medium] 视觉推理的"取消按钮"根本不存在：engine 内部 new 出来的 control 无人持有，宿主注释与实现相反 —— （新发现）
- **位置**：`crates/yunxi-core/src/model/intrinsic/minimind.rs:422-426`；契约 `runtime.rs:176-186` 与 `:400-412`
- **证据**（原文引用）：
  ```rust
  // minimind.rs:422-426 —— control 在闭包内 new，句柄不逃逸，永远为 false
  Box::pin(async move {
      let result = tokio::task::spawn_blocking(move || {
          let control = IntrinsicGenerationControl::new();
          inner.generate_vision(&request, &control, None)
      })
  ```
  ```rust
  // runtime.rs:176-186 —— 与 infer_text_with_control 不同，infer_vision 没有 control 参数
  fn infer_vision<'a>(
      &'a self,
      request: &'a VisionInferenceRequest,
  ) -> IntrinsicInferenceFuture<'a, IntrinsicInferenceOutput> {
  ```
  ```rust
  // runtime.rs:22-27 —— control 自己的文档写着它存在的理由
  /// Cooperative cancellation for a single generation. Engines check this
  /// between decoding steps so a newer turn can reclaim the CPU promptly.
  ```
- **触发条件**：任一被顶替（同一会话来了新消息，宿主 `is_current(ticket)` 转 false）或被外层超时放弃的
  视觉回合。宿主侧的对应注释是错的：`plugins/model/src/yunxi/core_model.rs:4498-4500`
  写 *"Vision inference currently owns its cancellation token inside the engine. Do not repeat it for an
  explicitly split message batch."* —— 引擎里确实造了一个 control（`minimind.rs:424`），但没有任何人持有它，
  也没有任何代码能把它置位；`IntrinsicInferenceEngine` 的 `infer_vision` 签名里根本没有它。
- **后果**：被顶替的视觉回合没人能停，会一直跑到 `generation_limit`（默认 `max_new_tokens=256`）为止；
  期间它占着 `max_parallel=1`（`bot.conf.toml:220`）的那个信号量（`runtime.rs:408-413`），
  后续回合只能在 `queue_timeout_ms=15000` 里排队，超时后按 `QueueTimeout` → `ModelBackendError::Unavailable`
  被丢弃（`mod.rs:188-189`）→ 那些回合既不回复也没有可见日志。**不是**自持耗尽：单次工作量有上限、
  张量与信号量最终都会释放，所以定 medium 而不是 high。
- **建议修法**：给 `infer_vision` 加 `control` 参数（或让 `IntrinsicTokenCallback` 那类钩子把 control
  带出来），让宿主复用已有的 watcher/deadline 机制；同时修掉 `core_model.rs:4498-4500` 的注释。
- **确定性**：`已复核`（core 侧三处 + 宿主注释 + 信号量/队列超时链均逐行核过；未实测时延）

### [low] `DeterministicIntrinsicEngine` 把字符数当 token 数上报：`max_new_tokens ≤ 10` 的无资产部署上，每次文本推理都判失败 —— （新发现）
- **位置**：`crates/yunxi-core/src/model/intrinsic/generation.rs:96-104`；校验点 `runtime.rs:128-132`
- **证据**（原文引用）：
  ```rust
  // generation.rs:96-104
  let text = if prompt.contains("?") || prompt.contains('？') || prompt.contains('吗') {
      "我先认真想想这个问题。"
  } else {
      "我收到啦。"
  };
  Ok(IntrinsicInferenceOutput {
      text: text.to_owned(),
      generated_tokens: text.chars().count(),   // ← 11 / 5，是字符不是 token
  })
  ```
  ```rust
  // runtime.rs:128-132
  if self.generated_tokens > max_new_tokens {
      return Err(IntrinsicInferenceError::InvalidOutput {
          reason: "engine reported more tokens than requested".to_owned(),
      });
  ```
- **触发条件**：`manifest.toml` 不存在时的内建档（`loader.rs:60-73` 造 `IntrinsicModelRuntime::builtin`，
  `report.supports_text=true`、health=Degraded 仍 `can_serve()`）**且**配置里
  `[model.intrinsic] max_new_tokens ≤ 10`（`config.rs:40-42` 允许 1..=4096）。
  路径：`core_model.rs:4389-4391` 的自主意向回合请求 `config.max_new_tokens.clamp(1,16)`
  （`INTRINSIC_AUTONOMOUS_INTENT_MAX_NEW_TOKENS=16`），正文回合请求 `config.max_new_tokens`
  （`core_model.rs:4473-4478`）。分类路（`intrinsic_runtime.rs:197` 的 `max_new_tokens: 1`）不会踩到：
  内建引擎没实现 `classify_completion`，走 `runtime.rs:165-174` 的默认实现返回 `Unsupported`。
- **后果**：这两个回合的文本推理 100% 返回 `InvalidOutput`，宿主只记一条
  `Yunxi Intrinsic fallback failed: {error}`（`core_model.rs:4560`）→ 本地档在这些回合彻底不出话；
  而 `generated_tokens` 这个字段本身也被写成了错误语义（字符数），任何按它做统计/裁剪的调用方都会算错。
- **建议修法**：按 `text.len()` 的口径给一个真实 token 计数（或直接返回 1，因为它是固定串），
  并给内建引擎补一条"固定回复不得超过 `max_new_tokens`"的自检。
- **确定性**：`已复核`（三处调用点的 `max_new_tokens` 取值、内建档构造路径、校验点均核过）

### [low] 一整层 pub API 在仓库内零生产调用者：planner 适配器 + 6 个再导出项 —— （新发现）
- **位置**：`mod.rs:45-215`（`IntrinsicModelBackend` 全类型）；其余见下表
- **证据**（`grep -rn <符号> --include=*.rs crates/ plugins/ apps/` 的全仓结果）：
  | 符号 | 定义 | 生产调用者 | 备注 |
  |---|---|---|---|
  | `IntrinsicModelBackend`（`plan`/`new`/`builtin`/`with_media_resolver`） | `mod.rs:45-215` | **0** | 唯一构造点是自己的测试 `mod.rs:340-343`；`ModelBackend` 适配器整层（含 `is_silent_marker` `:217-221`）生产不可达 |
  | `bounded_text_prompt` | `text.rs:6-8` | **0** | `mod.rs:38` 再导出后全仓零引用 |
  | `validate_vision_input` | `vision.rs:9-14` | **0** | `mod.rs:40` 再导出后全仓零引用（真校验走 `runtime.rs:108-110`） |
  | `estimate_tokens` | `tokenizer.rs:6-8` | **0** | 生产只用 `truncate_to_tokens`；`truncate_to_tokens` 是活的 |
  | `BoundedInferenceCache`（整个 `cache.rs`） | `cache.rs:6-38` | **0** | 与宿主那个"只写缓存"`intrinsic_cache`（上轮 H2 报过）是同一形状的第二份 |
  | `parse_input_completion` | `completion.rs:104-159` | **0** | 生产只调 `lexical_completion` 与 `completion_prompt`（`intrinsic_runtime.rs:16-17,184,195`） |
  | `IntrinsicAssetLoader::validate_directory` | `loader.rs:31-47` | **0** | 宿主只用 `load_or_builtin`（`intrinsic_runtime.rs:234,262`） |
  | `BuiltinIntrinsicEngine`（别名） | `generation.rs:113-114` | **0** | 生产用的是 `DeterministicIntrinsicEngine` |
- **触发条件**：不需要触发条件——这是"声明了但没有生产路径"的状态本身。
- **后果**：读代码的人会以为存在两条措辞/视觉入口（planner 适配器 + 宿主 backend），实际只有宿主一条；
  `cache.rs`/`text.rs` 整个文件、`completion.rs` 的 JSON 解析器（55 行）都在误导后续改动。
- **建议修法**：**需要产品决策**：`IntrinsicModelBackend` 是 `pub` 且经 `model/mod.rs:21-28` 对外再导出，
  若它是给外部宿主预留的库 API 就加文档说明并保留，否则按 core 已有的"零构造点即删"惯例删掉；
  其余 6 项（`BoundedInferenceCache`、`bounded_text_prompt`、`estimate_tokens`、`parse_input_completion`、
  `validate_directory`、`BuiltinIntrinsicEngine`）没有对外承诺，可直接删。
- **确定性**：`已复核`（每个符号都做了全仓 grep，含测试段；表里"生产调用者"列是逐条数出来的）

---

## 2. 旧 finding 复核表

| 旧编号 | 一句话 | 现状 | 当前行号 |
|---|---|---|---|
| 上轮 P3 §[high]（=上上轮 C2 的 core 对应物） | core 分类器 prompt 手搓 ChatML、不中和不可信文本 | **仍在**（已重报为 finding 1，并补了"随包 chat_template 资产无人读"的增量证据） | `completion.rs:94-99`（`:96`/`:97`） |
| 上轮 P3 §[medium] | 视觉预处理 CatmullRom ≠ 随包 `resample: 2`(BILINEAR) | **仍在**（已重报为 finding 2，并补了参考实现 `model_omni.py:193` 的旁证） | `vision.rs:297-303`（`:301`） |
| 上轮 P3 §[medium] | 上下文预算按 4 字节/token 折算、执行按 token 左截断 → 中文长 prompt 过预算却超限、静默丢头部 | **仍在**（未变；本轮只做复核，不重报。附带确认 `runtime.rs:82-87` 的 `max_context_tokens*4` 与 `minimind.rs:574-579` 的 `prompt_ids[start..]` 就是那条链） | `tokenizer.rs:3`、`tokenizer.rs:11-23`、`runtime.rs:82-87`、`minimind.rs:574-579` |
| 上轮 P3 §[medium] | core 硬编码宿主命令前缀 `#`（同条含 `mind/decision.rs:85` 与 `model/intrinsic/mod.rs:100`） | **intrinsic 半边已修**（`mind/decision.rs` 不在本片）。`git diff 664bcdb..HEAD -- crates/yunxi-core/src/model/intrinsic/` 只有这一处改动：删掉 `text.starts_with('#')` 并补了 4 行说明注释 | `mod.rs:100-106`（判定在 `:104`） |
| 上上轮全仓 §（`intrinsic/vision.rs:100-104`） | 唯一的 `unsafe`（`MmapedSafetensors::new`）：注释说"只映射 header"而实现映射整个 189MB，可用安全的 `safetensors::load` 取代（顺带消 TOCTOU） | **仍在**（未变；本轮不重报，只确认行号） | `vision.rs:101-104`（注释 `:101-102`，`unsafe` 在 `:103`） |
| 上轮 P3 §已确认不是问题"intrinsic 无自持资源耗尽" | `OnceLock` 单次加载、`BoundedInferenceCache` 有界、permit 随 drop 释放、每层/每 token 检查取消 | **结论维持**，但两处要补：①`BoundedInferenceCache` 是**零调用者**（finding 5）；②"每 token 检查取消"在**视觉**那条路上形同虚设（finding 3）。资源边界本身见 §3 第 1 条（我按张量尺寸重新算过） | `cache.rs:6-38`、`minimind.rs:422-426`、`runtime.rs:176-186` |

---

## 3. 已确认不是问题（有价值的否定结论）

1. **内存/资源边界：不存在"外部输入越长内存越大且无上限"的路径。** 我把三处按输入规模分配的式子逐个算了一遍：
   - **KV cache**：`minimind.rs:896-912` 用 `Tensor::cat` 逐 token 追加，但 `forward` 入口
     `minimind.rs:858-862` 先判 `position + sequence_length > self.context_limit → Err`；
     `total_length` 就是 `key.dim(1)`（`:926-928`），所以每层每请求封顶
     `2 × [4 kv_heads, context_limit, 96] f32`；`context_limit=2048` 时 **≈6 MiB/层 × 8 层 = 48 MiB**。
     cache 是 `generate_with_vision` 的局部变量（`:706`），随请求结束释放，无跨请求累积。
   - **注意力矩阵**：`q.matmul(keyᵀ)` → `[8 heads, seq, total] f32`（`minimind.rs:921-925`），
     prefill 时 `seq=total=context_limit`；`context_limit=2048` 时 **128 MiB**（单层、瞬时），
     因果掩码 `minimind.rs:1167-1182` 的 `Vec<f32>` 另 **16 MiB**，`repeat_kv` 的 GQA 展开
     （`:914-917`）各 **6 MiB**。都随输入规模二次方增长，但**输入被夹住**（下一格）。
   - **输入侧封顶**：prompt 先过 `runtime.rs:82-87`（`≤ max_context_tokens×4` 字节），再在
     `minimind.rs:574-579` 被**按真实 token 左截断到 `context_limit`**；
     `context_limit = self.context_limit.min(request.max_context_tokens.max(1))`（`:574`、`:700`），
     而 `self.context_limit = manifest.context_limit.min(config.max_position_embeddings)`（`:311-313`）。
     生产三档分别是 `bot.conf.toml:221` 2048、`manifest.toml` 2048、`config.json` 的
     `max_position_embeddings=32768` → **有效上限 2048**，外部消息无法把它顶高（它只受配置与随包 manifest 约束）。
   - **图像张量**：`ResolvedImage::validate` 在 decode **之前**判 `≤ max_bytes`(8 MiB) 与 `≤ max_pixels`(4M)
     （`runtime.rs:108-110` → `media.rs:49-71`），尺寸来自同一份 header（`media.rs:33`），
     所以 `image::load_from_memory` 最多分配 4M×4B=16 MiB；`patchify` 的 `Vec<f32>` 是
     `64×3×32×32 = 196 608` 个 f32（≈768 KiB），SigLIP 注意力 `[12 heads, 64, 64]` 可忽略。
   - 结论：**没有 critical/high 级的自持资源耗尽**；`max_parallel=1`（`config.rs:34-36` 允许 1..=8）
     下的峰值是"模型权重 + 单请求 ~200 MiB"。上限本身是否配得太宽见 §4 第 1 条。
2. **数值稳定性：本片两处 softmax 都减了 max，且不存在全掩码行。**
   `minimind.rs:935-948` 是 `exp(scores - max_keepdim(2)) / sum`；`vision.rs:629-641` 的 `softmax` 同样是
   `max_keepdim → sub → exp → sum → div`，与 `model_omni.py` 的 `softmax(..., dim=-1)` 语义一致。
   掩码用 `-1e9` 而不是 `-inf`（`minimind.rs:1177`），
   而行内永远至少有一个未掩码位置（`key > absolute_query` 在 `key=0,query=0` 时为 0.0），
   所以不会出现 `max=-1e9` 之后整行均匀分布之外的异常；`f32::exp(-1e9-5)` 正常下溢到 0，不产生 NaN。
   除零面：`head_dim`/`hidden_size`/`vocab_size` 等零维在 `validate_config`（`minimind.rs:997-1006`、
   `vision.rs:473-482`）被拒；`rms_norm_eps`/`layer_norm_eps` 要求"正且有限"（`minimind.rs:1013-1018`、
   `vision.rs:498-500`）；RoPE 的 `rope_theta` 同样校验（`:1016-1018`）。
3. **RoPE / QK-norm / GQA 与上游逐项一致**（这是我最担心的、错了也不报错的地方，所以逐条对过）：
   `build_rope`（`minimind.rs:1073-1096`）的 `pair = index % half` 复刻了 HF 的
   `emb = cat((freqs, freqs), dim=-1)`；`apply_rope`（`:1116-1145`）是 HF 的 `rotate_half`
   （`cat([-x2, x1])`）；`rms_norm`（`:1104-1114`）对最后一维归一化且 `q_norm/k_norm` 在 RoPE **之前**
   施加（`:891-894`），与 MiniMind 的 QK-norm 顺序一致；`repeat_kv`（`:1147-1165`）按 head 复制，
   `validate_config` 保证 `num_attention_heads % num_key_value_heads == 0`（`:1007-1012`）。
4. **确定性：片内零随机源。** `grep -rn "rand|rng|temperature|top_k|top_p|sample|multinomial|seed"` 在
   `intrinsic/` 下**零命中**，`crates/yunxi-core/Cargo.toml` 也没有 `rand` 依赖；解码是
   `logits.argmax(0)`（`minimind.rs:723-726`）加一个确定性的首 token 选择
   （`highest_scoring_allowed_token`，`:1223-1233`，用 `total_cmp` 排序）。所以 brief §2.7 的
   "core 内不用随机数"在这片成立，**也不存在** `temperature=0`/`top_k=0`/`top_p=0` 的除零面——
   这三个参数在 core 里根本不存在（全片无采样温度概念）。
5. **"模型坏了"与"生成完了"分得开。** `GenerateError::{Cancelled, Failed}`（`minimind.rs:520-526`）
   与正常结束（EOS `:729-731`、`generation_limit` `:745-747`）在三处 future 包装里分别映射成
   `IntrinsicInferenceError::{Cancelled, Engine, …}`（`:381-388`、`:405-412`、`:432-439`）；
   取消是显式错误而不是空文本。logits 全非有限时 `select_semantic_start_token`（`:775-782`）返回
   `Engine` 错误（fail-closed），不会退化成"直接吐 EOS/空串"。
6. **加载失败的分级是 fail-closed 的**：manifest 缺失 → 内建确定性引擎（`loader.rs:60-73`）；
   manifest 坏 → `UnavailableIntrinsicEngine`（`:127-139`）；权重装载失败 → `Unavailable` 且
   `supports_text=false`（`:84-96`）；manifest 声明视觉但 SigLIP 没装起来 → `Unavailable`（`:100-115`）。
   没有任何一条"部分模型继续服务"的路径。资产路径来自宿主配置（`intrinsic_runtime.rs:233`
   `PathBuf::from(intrinsic.asset_dir())`，生产值 `models/yunxi-intrinsic/minimind-3o`），
   core 只读它、不解析 URL；每个资产在装载前按 manifest 的 sha256 校验（`manifest.rs:174-186`），
   资产条数上限 `MAX_INTRINSIC_ASSETS=64`（`manifest.rs:12,103-107`）。
7. **视觉预处理除重采样核之外的每一步都与参考管线对得上**：
   - 归一化 `(v/255 - 0.5)/0.5`（`vision.rs:343`）↔ `rescale_factor=1/255` + `image_mean/std=0.5`；
   - 目标尺寸 `image_size=256`、`do_resize=true`、无中心裁剪（`vision.rs:298-302`）；
   - **GELU 变体两处都对**（很容易被误报，我追到核函数确认）：encoder 用 `.gelu()`
     （`vision.rs:408`）= candle `Gelu::f32` = `0.5v(1+tanh(√(2/π)v(1+0.044715v²)))`
     （candle-core 0.11.0 `src/op.rs:601-632`，注释自称 "Tanh based approximation"），
     正是 `vision/config.json` 的 `hidden_act: "gelu_pytorch_tanh"`；projector 用 `.gelu_erf()`
     （`vision.rs:466`）= erf 版，正是 `model_omni.py:47-52` 里 `nn.GELU()` 的默认（`approximate='none'`）。
   - marker 注入语义与上游等价：`count_vision_proj`（`model_omni.py:222-243`）按 marker 连续段替换 vision 特征，
     core `embed_with_vision`（`minimind.rs:792-846`）在计数相等时是同一行为；core 更严（计数不等直接报错），
     因为 core 自己保证追加了正好 `image_token_len=64` 个 marker（`:676-680`、`:666-672` 与
     `SiglipVisionEncoder::token_count()=(256/32)²=64` 一致）。
   - `do_convert_rgb: null` 意味着参考实现不做 RGB 转换，core 无条件 `to_rgb8()`（`vision.rs:303`）
     只在 alpha/调色板图上与参考不同，而那条路在参考侧本来就会因通道数不符而失败——不判为缺陷。
8. **生产路径无 panic 可达点**：`score_pair` 的 `first[0]/second[0]`（`minimind.rs:645`）有
   `first.len()!=1` 的长度守卫（`:623-628`）；`vision.rs:337-340` 的 `get_pixel` 索引由
   `resize_exact(image_size)` 保证在界内；`completion.rs:117` 的 `&output[start..start+end+1]`
   两端都落在 ASCII `{`/`}` 边界上；`clean_generated_text` 的 `replace_range` 偏移来自 `find`。
   全片生产段的 `unwrap/expect` 只在测试里（逐条核过 `minimind.rs:1315-1384` 等均为 `mod tests`）。
9. **`cache.rs` 本身没有缺陷**（只是没人用）：`push` 在满时 `pop_front`（`cache.rs:19-24`），
   `new` 拒绝 0 容量（`:12-17`），无锁、无跨线程共享，`clear` 语义清楚。

---

## 4. 未决线索（未升级为 finding）

1. **上下文上限的两个旋钮各自合规，组合起来是二次方爆炸，且没有任何内存预算校验。**
   `config.rs:37-39` 允许 `max_context_tokens ∈ 1..=32768`，`manifest.rs:93-96` 允许
   `context_limit ∈ 1..=32768`，`minimind.rs:311-313` 只是取二者（与 `max_position_embeddings=32768`）的最小值；
   注意力张量是 `8 heads × n² × 4B`：n=2048 → 128 MiB（现状，安全），n=8192 → **2 GiB**，
   n=32768 → **~32 GiB**。任一运维把 `bot.conf.toml:221` 从 2048 调到 8192、同时换一份 context_limit≥8192 的
   bundle，首次推理就会在 `minimind.rs:921` 处申请 2 GiB（CPU 张量是 `Vec` 分配，失败即 Rust 默认
   abort，或被 OOM killer 连同整个 bot 一起杀）。**不是外部可触发的自持耗尽**（两把旋钮都在运维手里），
   所以我没升成 finding；但"上限校验与内存无关"这件事值得一条 loader 侧预算断言（例如
   `heads × context_limit² × 4 ≤ 预算` 或超过阈值直接拒绝装载）。
   缺的证据：没有实测确认 2 GiB 申请在目标部署机上一定失败（本机未跑）。
2. **宿主 `install()` 非幂等 ⇒ 模型可能被完整加载两次，而 core 的 loader 没有单例/并发约束。**
   `plugins/model/src/yunxi/intrinsic_runtime.rs:221-225` 是
   `let runtime = IntrinsicHostRuntime::load(); HOST_RUNTIME.set(...).unwrap_or(());`
   —— `load()` 在 `set` **之前**无条件执行，所以第二次调用会重新读盘 + 重新 mmap 189 MB +
   重建全部 F32 权重（~415 MB 瞬时），然后把结果丢掉。调用点：`bridge.rs:1014`（无条件）、
   `bridge.rs:1136`（在 `unwrap_or_else` 里，安全）、`core_model.rs:4306`（`#[allow(dead_code)]` 的
   domain-only 构造器）。core 侧没有任何守卫：`IntrinsicAssetLoader` 是 unit struct，
   `load_or_builtin` 既无锁也无"已加载"语义。**缺的证据**：`bridge.rs:1014` 与 `bridge.rs:1136`
   所在的两个函数在同一个进程里是否都会执行（那属于 host 分片的调用图），我无法在本片判定，
   因此不升级为 finding。
3. **生成阶段没有总超时，`queue_timeout_ms` 只管排队。** `runtime.rs:350-353` 的
   `timeout(queue_timeout(), permits.acquire())` 只包住信号量获取，引擎调用（`:358-361`、
   `:392`、`:412`）不受任何超时约束；`max_parallel=1` 时一个慢请求会把后续请求全部推到
   QueueTimeout。单次工作量有上限（`max_new_tokens=256`）所以不是无界，但"最坏持锁时长"没实测
   （本机不允许跑大额计算），无法判断 15 s 够不够。
4. **`clean_generated_text` 会把正文中段的 `</think>` 之前的可见文本一起删掉。**
   `minimind.rs:1247-1249`（`if let Some(end) = text.find("</think>") { replace_range(..end+8, "") }`）
   的意图是剥掉开头残留的闭合标记，但它在整串上无条件执行：正文若是 `你好，这是回答</think>尾巴`，
   输出会变成 `尾巴`（`</think>` 是真实 token，id 26）。当前宿主模板在 prompt 里已经把 think 段闭合，
   第二次出现 `</think>` 属于异常生成，所以我不确定它是否可复现；**缺的证据**：一条真实生成里出现
   中段 `</think>` 的样本（需要跑模型，本片不做）。
5. **合作式取消与 permit 释放之间有窗口。** `spawn_blocking` 的任务不会因为 future 被 drop 而停止
   （`minimind.rs:373-380`），而 `runtime.rs:362` 的 `drop(permit)` 在 await 返回时立即执行；
   宿主超时分支靠 `core_model.rs:4542` 的 `deadline_control.cancel()` 让任务在下一个 token 边界退出
   （`minimind.rs:719` 的 `check_cancelled`），所以最长多跑"一个 token step"。
   **缺的证据**：除宿主 deadline/顶替之外的 drop 路径（任务 abort、进程关停）上是否真的没人置位——
   若存在，那段时间里 `max_parallel` 的实际并发会短暂 +1。属加固项，不是当前缺陷。
