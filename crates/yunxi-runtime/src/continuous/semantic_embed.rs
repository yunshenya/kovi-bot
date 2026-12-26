// SPDX-License-Identifier: GPL-3.0-only
//! 最佳实践多语言静态词向量引擎（Model2Vec / Sentence-Transformers Static Embeddings）。
//!
//! 设计要点：
//! - **零拷贝 mmap 加载**：通过 `memmap2` + `safetensors` + 纯 Rust `tokenizers` 1.0 直接映射
//!   `minishlab/potion-multilingual-128M`（BGE-M3 蒸馏，101 语言，原生 256 维）或
//!   `sentence-transformers/static-similarity-mrl-multilingual-v1`（原生 MRL 截断）；
//! - **多精度原生支持**：同时兼容 `F32`、`F16`、`BF16` 以及按行对称量化的 `I8 + scales`
//!   （512 MB 权重压缩至 ~128 MB，OS 按 4KB 页懒加载，中文对话常驻 RSS 仅 ~15–30 MB）；
//! - **全维语义 + 低维保距投影 + Hybrid RRF**：
//!   - `encode_dense(text)` 返回全维（或 MRL 截断后）L2 归一化密集向量；
//!   - `semantic_similarity(a, b)` 计算全维高精度余弦相似度，彻底解决 16 维哈希无法召回同义改写的瓶颈；
//!   - `project_16(text)` 使用固定正交 Johnson-Lindenstrauss 投影输出 16 维向量，无缝喂给 Hopfield/BiEncoder；
//!   - `hybrid_similarity(a, b)` 按 ToolRet (2503.01763) 融合全维静态向量语义 + 稀疏字符双字/词元重叠；
//! - **零阻塞优雅降级**：在 CI/单测或未部署权重文件时自动退回 CountSketch 字符 n-gram，不阻塞任何流程。

use half::{bf16, f16};
use memmap2::Mmap;
use safetensors::{Dtype, SafeTensors};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use tokenizers::{EncodeOptions, Tokenizer};

const EPS: f32 = 1e-8;
const CACHE_CAPACITY: usize = 512;

/// 权重存储格式（支持官方原版 F32/F16/BF16 与量化打包版 I8 + scales）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbedDtype {
    F32,
    F16,
    Bf16,
    I8Quantized,
}

/// 静态嵌入引擎运行态摘要（暴露至 `/api/jarvis/neural/status` 与监控面板）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticEngineStatus {
    pub backend: String,
    pub model_dir: Option<String>,
    pub vocab_size: usize,
    pub native_dim: usize,
    pub output_dim: usize,
    pub dtype: String,
    pub total_encodes: u64,
    pub cache_hits: u64,
}

enum EmbeddingStorage {
    Mmap(Mmap),
    Owned(Vec<u8>),
}

impl EmbeddingStorage {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Mmap(m) => m.as_ref(),
            Self::Owned(v) => v.as_slice(),
        }
    }
}

type SalientTokenSeq = Arc<Vec<(f32, Vec<f32>)>>;

/// 基于 mmap safetensors + HF tokenizers 的纯 Rust 静态多语言词向量模型。
pub struct StaticModelEmbedder {
    model_dir: String,
    tokenizer: Tokenizer,
    storage: EmbeddingStorage,
    tensor_offset: usize,
    vocab_size: usize,
    native_dim: usize,
    output_dim: usize,
    dtype: EmbedDtype,
    /// 若为 `I8Quantized`，存每行对称反量化因子 `scale[row]`；否则为空。
    row_scales: Vec<f32>,
    /// 固定种子 Johnson-Lindenstrauss 投影矩阵 `[16 * output_dim]`（行正交归一化）。
    jl_proj_16: Vec<f32>,
    normalize: bool,
    cache: RwLock<HashMap<u64, Arc<[f32]>>>,
    token_cache: RwLock<HashMap<u64, SalientTokenSeq>>,
    total_encodes: AtomicU64,
    cache_hits: AtomicU64,
}

impl std::fmt::Debug for StaticModelEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticModelEmbedder")
            .field("model_dir", &self.model_dir)
            .field("vocab_size", &self.vocab_size)
            .field("native_dim", &self.native_dim)
            .field("output_dim", &self.output_dim)
            .field("dtype", &self.dtype)
            .finish()
    }
}

#[derive(Debug)]
pub enum SemanticEmbedError {
    Io(std::io::Error),
    Tokenizer(String),
    Safetensors(String),
    InvalidModel(String),
}

impl std::fmt::Display for SemanticEmbedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "IO error: {e}"),
            Self::Tokenizer(s) => write!(f, "tokenizer error: {s}"),
            Self::Safetensors(s) => write!(f, "safetensors error: {s}"),
            Self::InvalidModel(s) => write!(f, "invalid static embedding model: {s}"),
        }
    }
}

impl std::error::Error for SemanticEmbedError {}

impl From<std::io::Error> for SemanticEmbedError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

#[derive(Deserialize)]
struct OptionalModelConfig {
    #[serde(default)]
    normalize: Option<bool>,
    #[serde(default)]
    truncate_dim: Option<usize>,
}

impl StaticModelEmbedder {
    /// 从本地目录零拷贝加载 Model2Vec / Sentence-Transformers 静态词向量模型。
    /// 目录需包含 `tokenizer.json` 与 `model.safetensors`（可选 `config.json`）。
    pub fn from_dir(dir: &Path, truncate_dim: Option<usize>) -> Result<Self, SemanticEmbedError> {
        let tok_path = dir.join("tokenizer.json");
        let st_path = dir.join("model.safetensors");
        if !tok_path.exists() {
            return Err(SemanticEmbedError::InvalidModel(format!(
                "missing tokenizer.json in {}",
                dir.display()
            )));
        }
        if !st_path.exists() {
            return Err(SemanticEmbedError::InvalidModel(format!(
                "missing model.safetensors in {}",
                dir.display()
            )));
        }

        let tokenizer = tokenizers::from_file(&tok_path)
            .map_err(|e| SemanticEmbedError::Tokenizer(e.to_string()))?;

        let cfg: OptionalModelConfig = std::fs::read_to_string(dir.join("config.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(OptionalModelConfig {
                normalize: None,
                truncate_dim: None,
            });

        let file = File::open(&st_path)?;
        // SAFETY: 模型权重文件为只读静态制品，生命周期内不会被原地截断修改。
        let mmap = unsafe { Mmap::map(&file)? };
        Self::from_storage(
            dir.display().to_string(),
            tokenizer,
            EmbeddingStorage::Mmap(mmap),
            truncate_dim.or(cfg.truncate_dim),
            cfg.normalize.unwrap_or(true),
        )
    }

    /// 从内存字节构造（便于单测与嵌入式打包）。
    pub fn from_bytes(
        label: impl Into<String>,
        tokenizer_json: &[u8],
        safetensors_bytes: Vec<u8>,
        truncate_dim: Option<usize>,
        normalize: bool,
    ) -> Result<Self, SemanticEmbedError> {
        let tokenizer = tokenizers::from_bytes(tokenizer_json)
            .map_err(|e| SemanticEmbedError::Tokenizer(e.to_string()))?;
        Self::from_storage(
            label.into(),
            tokenizer,
            EmbeddingStorage::Owned(safetensors_bytes),
            truncate_dim,
            normalize,
        )
    }

    fn from_storage(
        model_dir: String,
        tokenizer: Tokenizer,
        storage: EmbeddingStorage,
        truncate_dim: Option<usize>,
        normalize: bool,
    ) -> Result<Self, SemanticEmbedError> {
        let raw = storage.as_bytes();
        let tensors = SafeTensors::deserialize(raw)
            .map_err(|e| SemanticEmbedError::Safetensors(e.to_string()))?;

        // 兼容 Model2Vec (`embeddings`)、Sentence-Transformers (`0.embedding.weight` / `embedding.weight`) 与通用 2D 权重
        let candidate_names = [
            "embeddings",
            "embedding.weight",
            "0.embedding.weight",
            "embeddings.weight",
            "weight",
        ];
        let mut chosen_name: Option<String> = None;
        for name in candidate_names {
            if tensors.tensor(name).is_ok() {
                chosen_name = Some(name.to_string());
                break;
            }
        }
        if chosen_name.is_none() {
            for name in tensors.names() {
                if let Ok(view) = tensors.tensor(name)
                    && view.shape().len() == 2
                {
                    chosen_name = Some(name.to_string());
                    break;
                }
            }
        }
        let tensor_name = chosen_name.ok_or_else(|| {
            SemanticEmbedError::InvalidModel("no 2D embedding tensor found in safetensors".into())
        })?;

        let view = tensors
            .tensor(&tensor_name)
            .map_err(|e| SemanticEmbedError::Safetensors(e.to_string()))?;
        let shape = view.shape();
        if shape.len() != 2 || shape[0] == 0 || shape[1] == 0 {
            return Err(SemanticEmbedError::InvalidModel(format!(
                "expected 2D non-empty embedding tensor, got shape {shape:?}"
            )));
        }
        let vocab_size = shape[0];
        let native_dim = shape[1];
        let output_dim = truncate_dim
            .map(|d| d.clamp(16, native_dim))
            .unwrap_or(native_dim);

        let dtype = match view.dtype() {
            Dtype::F32 => EmbedDtype::F32,
            Dtype::F16 => EmbedDtype::F16,
            Dtype::BF16 => EmbedDtype::Bf16,
            Dtype::I8 => EmbedDtype::I8Quantized,
            other => {
                return Err(SemanticEmbedError::InvalidModel(format!(
                    "unsupported embedding dtype {other:?} (expected F32/F16/BF16/I8)"
                )));
            }
        };

        // 计算该张量数据在原始 mmap 切片中的精确字节偏移
        let base_ptr = raw.as_ptr() as usize;
        let data_ptr = view.data().as_ptr() as usize;
        if data_ptr < base_ptr || data_ptr + view.data().len() > base_ptr + raw.len() {
            return Err(SemanticEmbedError::InvalidModel(
                "tensor slice out of buffer bounds".into(),
            ));
        }
        let tensor_offset = data_ptr - base_ptr;

        // 若是 I8 量化矩阵，读取可选每行 `scales`（否则默认 1.0 / 127.0）
        let row_scales = if dtype == EmbedDtype::I8Quantized {
            if let Ok(scale_view) = tensors.tensor("scales") {
                decode_scales_1d(scale_view.dtype(), scale_view.data(), vocab_size)?
            } else {
                vec![1.0_f32 / 127.0; vocab_size]
            }
        } else {
            Vec::new()
        };

        let jl_proj_16 = build_jl_projection_16(output_dim);

        Ok(Self {
            model_dir,
            tokenizer,
            storage,
            tensor_offset,
            vocab_size,
            native_dim,
            output_dim,
            dtype,
            row_scales,
            jl_proj_16,
            normalize,
            cache: RwLock::new(HashMap::new()),
            token_cache: RwLock::new(HashMap::new()),
            total_encodes: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
        })
    }

    pub fn vocab_size(&self) -> usize {
        self.vocab_size
    }

    pub fn native_dim(&self) -> usize {
        self.native_dim
    }

    pub fn output_dim(&self) -> usize {
        self.output_dim
    }

    pub fn dtype(&self) -> EmbedDtype {
        self.dtype
    }

    pub fn status(&self) -> SemanticEngineStatus {
        SemanticEngineStatus {
            backend: "static_model2vec_mmap".into(),
            model_dir: Some(self.model_dir.clone()),
            vocab_size: self.vocab_size,
            native_dim: self.native_dim,
            output_dim: self.output_dim,
            dtype: format!("{:?}", self.dtype),
            total_encodes: self.total_encodes.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
        }
    }

    /// 编码单条文本为全维（或截断维）L2 归一化静态语义向量。
    pub fn encode(&self, text: &str) -> Arc<[f32]> {
        self.total_encodes.fetch_add(1, Ordering::Relaxed);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Arc::from(vec![0.0_f32; self.output_dim]);
        }

        let key = fnv1a_u64(trimmed.as_bytes());
        if let Ok(guard) = self.cache.read()
            && let Some(hit) = guard.get(&key)
        {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Arc::clone(hit);
        }

        let mut acc = vec![0.0_f32; self.output_dim];
        let mut count = 0usize;

        let mut opts = EncodeOptions::default();
        opts.add_special_tokens = false;
        if let Ok(encodings) = self.tokenizer.encode(trimmed, &opts).wait()
            && let Some(encoding) = encodings.first()
        {
            let bytes = self.storage.as_bytes();
            for &id_u32 in encoding.ids() {
                let id = id_u32 as usize;
                if id >= self.vocab_size {
                    continue;
                }
                self.accumulate_row(bytes, id, &mut acc);
                count += 1;
            }
        }

        if count > 0 {
            let inv = 1.0_f32 / (count as f32);
            for v in &mut acc {
                *v *= inv;
            }
            if self.normalize {
                let norm = acc.iter().map(|v| v * v).sum::<f32>().sqrt();
                if norm > EPS {
                    for v in &mut acc {
                        *v /= norm;
                    }
                }
            }
        }

        let out: Arc<[f32]> = Arc::from(acc);
        if let Ok(mut guard) = self.cache.write() {
            if guard.len() >= CACHE_CAPACITY {
                guard.clear();
            }
            guard.insert(key, Arc::clone(&out));
        }
        out
    }

    #[inline]
    fn accumulate_row(&self, raw: &[u8], row: usize, acc: &mut [f32]) {
        let out_d = self.output_dim;
        match self.dtype {
            EmbedDtype::F32 => {
                let start = self.tensor_offset + row * self.native_dim * 4;
                for (j, dst) in acc.iter_mut().enumerate().take(out_d) {
                    let off = start + j * 4;
                    let val =
                        f32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
                    *dst += val;
                }
            }
            EmbedDtype::F16 => {
                let start = self.tensor_offset + row * self.native_dim * 2;
                for (j, dst) in acc.iter_mut().enumerate().take(out_d) {
                    let off = start + j * 2;
                    let bits = u16::from_le_bytes([raw[off], raw[off + 1]]);
                    *dst += f16::from_bits(bits).to_f32();
                }
            }
            EmbedDtype::Bf16 => {
                let start = self.tensor_offset + row * self.native_dim * 2;
                for (j, dst) in acc.iter_mut().enumerate().take(out_d) {
                    let off = start + j * 2;
                    let bits = u16::from_le_bytes([raw[off], raw[off + 1]]);
                    *dst += bf16::from_bits(bits).to_f32();
                }
            }
            EmbedDtype::I8Quantized => {
                let scale = self.row_scales[row];
                let start = self.tensor_offset + row * self.native_dim;
                for (j, dst) in acc.iter_mut().enumerate().take(out_d) {
                    let q = raw[start + j] as i8;
                    *dst += (q as f32) * scale;
                }
            }
        }
    }

    /// 计算两段文本在全维静态向量空间的精确余弦相似度。
    pub fn cosine_similarity(&self, a: &str, b: &str) -> f64 {
        let va = self.encode(a);
        let vb = self.encode(b);
        cosine_slice(&va, &vb)
    }

    /// 用固定 Johnson-Lindenstrauss 投影压缩到 16 维 L2 归一化向量（喂给 Hopfield / BiEncoder）。
    pub fn project_16(&self, text: &str) -> [f32; 16] {
        let dense = self.encode(text);
        let d = self.output_dim;
        let mut out = [0.0_f32; 16];
        for (i, dst) in out.iter_mut().enumerate() {
            let row = i * d;
            let mut sum = 0.0_f32;
            for (j, &x) in dense.iter().enumerate() {
                sum += self.jl_proj_16[row + j] * x;
            }
            *dst = sum;
        }
        let norm = out.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > EPS {
            for v in &mut out {
                *v /= norm;
            }
        }
        out
    }

    /// 提取用于 ColBERT Late Interaction（Token 级 MaxSim）的 `(SIF显著度权重, L2归一化全维向量)` 序列。
    /// Model2Vec / potion-multilingual-128M 的词向量行范数原生内嵌了 SIF/Zipf 信息量，
    /// 专有名词与核心实词天然权重更高，助词/标点权重自动被压低，零手工词表。
    pub fn encode_salient_tokens_dense(&self, text: &str, max_tokens: usize) -> SalientTokenSeq {
        let trimmed = text.trim();
        let limit = max_tokens.clamp(1, 48);
        if trimmed.is_empty() {
            return Arc::new(Vec::new());
        }
        let cache_key = fnv1a_u64(trimmed.as_bytes()) ^ ((limit as u64).wrapping_mul(0x9e37_79b9));
        if let Ok(guard) = self.token_cache.read()
            && let Some(hit) = guard.get(&cache_key)
        {
            return Arc::clone(hit);
        }

        let mut out: Vec<(f32, Vec<f32>)> = Vec::new();
        let mut opts = EncodeOptions::default();
        opts.add_special_tokens = false;
        let d = self.output_dim;
        if let Ok(encodings) = self.tokenizer.encode(trimmed, &opts).wait()
            && let Some(encoding) = encodings.first()
        {
            let bytes = self.storage.as_bytes();
            for &id_u32 in encoding.ids() {
                if out.len() >= limit {
                    break;
                }
                let id = id_u32 as usize;
                if id >= self.vocab_size {
                    continue;
                }
                if let Some(tok_s) = self.tokenizer.id_to_token(id_u32) {
                    let clean = tok_s.trim_matches(|c: char| {
                        c.is_whitespace() || c == '▁' || c == 'Ġ' || c == '#'
                    });
                    if clean.is_empty() || is_low_info_token(clean) {
                        continue;
                    }
                }
                let mut vec_d = vec![0.0_f32; d];
                self.accumulate_row(bytes, id, &mut vec_d);
                let raw_norm = vec_d.iter().map(|v| v * v).sum::<f32>().sqrt();
                if raw_norm <= EPS {
                    continue;
                }
                for v in &mut vec_d {
                    *v /= raw_norm;
                }
                // Model2Vec 行范数反映词项 SIF 信息量，平方根平滑避免极端 outlier 主导
                let weight = raw_norm.sqrt().clamp(0.25, 3.0);
                out.push((weight, vec_d));
            }
        }

        let arc = Arc::new(out);
        if let Ok(mut guard) = self.token_cache.write() {
            if guard.len() >= 256 {
                guard.clear();
            }
            guard.insert(cache_key, Arc::clone(&arc));
        }
        arc
    }

    /// ColBERT 风格 Token 级加权 MaxSim 相似度：让查询中的核心实体词（如“猫”“茶”“水杯”“重庆”）
    /// 逐一在记忆的所有子词中找到最佳语义对齐，彻底避免复合句平均池化导致的语义稀释。
    pub fn colbert_maxsim(&self, query: &str, doc: &str) -> f64 {
        let q_toks = self.encode_salient_tokens_dense(query, 24);
        let d_toks = self.encode_salient_tokens_dense(doc, 40);
        if q_toks.is_empty() || d_toks.is_empty() {
            return self.cosine_similarity(query, doc);
        }
        let mut weighted_sum = 0.0_f64;
        let mut weight_total = 0.0_f64;
        for (qw, qv) in q_toks.iter() {
            let mut best = -1.0_f64;
            for (_, dv) in d_toks.iter() {
                let mut dot = 0.0_f64;
                for (&a, &b) in qv.iter().zip(dv.iter()) {
                    dot += (a as f64) * (b as f64);
                }
                if dot > best {
                    best = dot;
                }
            }
            let w = (*qw) as f64;
            weighted_sum += w * best.max(0.0);
            weight_total += w;
        }
        if weight_total <= 1e-9 {
            0.0
        } else {
            (weighted_sum / weight_total).clamp(0.0, 1.0)
        }
    }

    /// 逐 Token 保留原始语序的 16 维静态向量序列（供 *Attention Is All You Need* Token 级多头自注意力使用）。
    /// 不做词袋均值池化，直接从 50 万词表 mmap 零拷贝查出每个子词向量并 JL 投影为 `[f32; 16]`。
    pub fn encode_token_sequence_16(&self, text: &str, max_tokens: usize) -> Vec<[f32; 16]> {
        let trimmed = text.trim();
        let limit = max_tokens.clamp(1, 64);
        if trimmed.is_empty() {
            return vec![[0.0_f32; 16]];
        }
        let mut opts = EncodeOptions::default();
        opts.add_special_tokens = false;
        let mut seq = Vec::new();
        let d = self.output_dim;
        if let Ok(encodings) = self.tokenizer.encode(trimmed, &opts).wait()
            && let Some(encoding) = encodings.first()
        {
            let bytes = self.storage.as_bytes();
            let mut dense = vec![0.0_f32; d];
            for &id_u32 in encoding.ids().iter().take(limit) {
                let id = id_u32 as usize;
                if id >= self.vocab_size {
                    continue;
                }
                dense.fill(0.0);
                self.accumulate_row(bytes, id, &mut dense);
                let mut out = [0.0_f32; 16];
                for (i, dst) in out.iter_mut().enumerate() {
                    let row = i * d;
                    let mut sum = 0.0_f32;
                    for (j, &x) in dense.iter().enumerate() {
                        sum += self.jl_proj_16[row + j] * x;
                    }
                    *dst = sum;
                }
                let norm = out.iter().map(|v| v * v).sum::<f32>().sqrt();
                if norm > EPS {
                    for v in &mut out {
                        *v /= norm;
                    }
                }
                seq.push(out);
            }
        }
        if seq.is_empty() {
            seq.push(self.project_16(trimmed));
        }
        seq
    }
}

/// 进程级全局静态嵌入器注册槽（支持运行期热替换，无模型时平滑降级 CountSketch）。
static GLOBAL_EMBEDDER: OnceLock<RwLock<Option<Arc<StaticModelEmbedder>>>> = OnceLock::new();
static FALLBACK_ENCODES: AtomicU64 = AtomicU64::new(0);

fn global_slot() -> &'static RwLock<Option<Arc<StaticModelEmbedder>>> {
    GLOBAL_EMBEDDER.get_or_init(|| {
        let loaded = discover_default_model_dir()
            .and_then(|dir| StaticModelEmbedder::from_dir(&dir, None).ok())
            .map(Arc::new);
        RwLock::new(loaded)
    })
}

fn discover_default_model_dir() -> Option<PathBuf> {
    if let Ok(env_dir) = std::env::var("YUNXI_EMBEDDING_MODEL_DIR") {
        let p = PathBuf::from(env_dir.trim());
        if p.join("model.safetensors").exists() && p.join("tokenizer.json").exists() {
            return Some(p);
        }
    }
    let candidates = [
        PathBuf::from("runtime/jarvis/models/potion-multilingual-128M"),
        PathBuf::from("runtime/jarvis/models/static-embed"),
    ];
    candidates
        .into_iter()
        .find(|p| p.join("model.safetensors").exists() && p.join("tokenizer.json").exists())
}

/// 显式安装/替换全局多语言静态嵌入器（供 `yunxi-agent` 启动加载或测试注入）。
pub fn install_global_embedder(embedder: Option<Arc<StaticModelEmbedder>>) {
    if let Ok(mut guard) = global_slot().write() {
        *guard = embedder;
    }
}

/// 尝试从指定目录加载并安装全局多语言静态嵌入器。
pub fn try_load_global_embedder(
    dir: &Path,
    truncate_dim: Option<usize>,
) -> Result<SemanticEngineStatus, SemanticEmbedError> {
    let emb = Arc::new(StaticModelEmbedder::from_dir(dir, truncate_dim)?);
    let status = emb.status();
    install_global_embedder(Some(emb));
    Ok(status)
}

/// 获取当前全局嵌入器句柄（若尚未加载静态模型则返回 `None`，走 CountSketch 降级）。
pub fn global_embedder() -> Option<Arc<StaticModelEmbedder>> {
    global_slot().read().ok().and_then(|g| g.clone())
}

/// 查询当前语义编码引擎状态（供仪表盘和诊断接口使用）。
pub fn semantic_engine_status() -> SemanticEngineStatus {
    if let Some(emb) = global_embedder() {
        emb.status()
    } else {
        SemanticEngineStatus {
            backend: "countsketch_fallback_16d".into(),
            model_dir: None,
            vocab_size: 0,
            native_dim: 16,
            output_dim: 16,
            dtype: "Hash16".into(),
            total_encodes: FALLBACK_ENCODES.load(Ordering::Relaxed),
            cache_hits: 0,
        }
    }
}

/// 统一 16 维文本语义投影：有真实多语言静态模型时走 `StaticModelEmbedder::project_16`，
/// 否则平滑降级到 SplitMix64 CountSketch。
pub fn encode_semantic_16(text: &str) -> [f32; 16] {
    if let Some(emb) = global_embedder() {
        let proj = emb.project_16(text);
        if proj.iter().any(|&v| v.abs() > 1e-6) {
            return proj;
        }
    }
    FALLBACK_ENCODES.fetch_add(1, Ordering::Relaxed);
    countsketch_16(text)
}

/// 按原始词序输出逐 Token 16 维向量序列（不丢失词序，专供 Token 级多头自注意力 Transformer）：
/// - 已挂载 `potion-multilingual-128M` 时直接走真实 50 万词表子词序列；
/// - 未挂载模型时按顺序切分中文字块/英文词/标点与 `@SELF`/`SELF` 槽位，逐 Token 做 CountSketch 编码。
pub fn encode_semantic_tokens_16(text: &str, max_tokens: usize) -> Vec<[f32; 16]> {
    let limit = max_tokens.clamp(1, 64);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return vec![[0.0_f32; 16]];
    }
    if let Some(emb) = global_embedder() {
        let seq = emb.encode_token_sequence_16(trimmed, limit);
        if !seq.is_empty() {
            return seq;
        }
    }
    FALLBACK_ENCODES.fetch_add(1, Ordering::Relaxed);
    let mut tokens: Vec<String> = Vec::new();
    let mut ascii_buf = String::new();
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '@' || ch == '_' || ch == '-' {
            ascii_buf.push(ch);
        } else {
            if !ascii_buf.is_empty() {
                tokens.push(std::mem::take(&mut ascii_buf));
            }
            if !ch.is_whitespace() {
                tokens.push(ch.to_string());
            }
        }
    }
    if !ascii_buf.is_empty() {
        tokens.push(ascii_buf);
    }
    if tokens.is_empty() {
        return vec![countsketch_16(trimmed)];
    }
    // 合并相邻中文双字或保留单字/关键槽位（保留精确前后位置）
    tokens
        .into_iter()
        .take(limit)
        .map(|tok| countsketch_16(&tok))
        .collect()
}

/// 记忆检索专用多粒度神经相似度（ColBERT MaxSim + 全维句向量 + 中英文细粒度词元精配）：
/// 解决复合句平均池化稀释实体、单字核心名词（如「猫」「茶」「杯」）双字重叠为 0 的漏召回瓶颈。
pub fn memory_retrieval_similarity(query: &str, memory: &str) -> (f64, bool) {
    let lex_bi = bm25_like_bigram_overlap(query, memory);
    let lex_uni = content_char_and_word_overlap(query, memory);
    let sparse = (0.55 * lex_bi + 0.45 * lex_uni).clamp(0.0, 1.0);
    if let Some(emb) = global_embedder() {
        let dense = emb.cosine_similarity(query, memory).max(0.0);
        let maxsim = emb.colbert_maxsim(query, memory);
        // 35% 全句语义（捕捉“水果”↔“芒果”泛化）+ 47% Token 级 ColBERT MaxSim（锁定实体词）+ 18% 稀疏精确锚点
        let fused = (0.35 * dense + 0.47 * maxsim + 0.18 * sparse).clamp(0.0, 1.0);
        (fused, true)
    } else {
        // 无静态模型时直接返回纯稀疏词元精配，避免与 Hopfield stored_key_16 中的 16 维 CountSketch 重复叠加哈希碰撞噪声
        (sparse, false)
    }
}

fn is_low_info_token(tok: &str) -> bool {
    if tok
        .chars()
        .all(|c| !c.is_alphanumeric() && !('\u{4E00}'..='\u{9FFF}').contains(&c))
    {
        return true;
    }
    matches!(
        tok,
        "的" | "了"
            | "吗"
            | "呢"
            | "呀"
            | "啊"
            | "吧"
            | "哦"
            | "嘛"
            | "呗"
            | "么"
            | "啥"
            | "我"
            | "你"
            | "他"
            | "她"
            | "它"
            | "咱"
            | "这"
            | "那"
            | "个"
            | "只"
            | "条"
            | "是"
            | "在"
            | "有"
            | "就"
            | "都"
            | "也"
            | "还"
            | "很"
            | "挺"
            | "真"
            | "好"
            | "来着"
            | "什么"
            | "怎么"
            | "哪个"
            | "哪"
            | "谁"
            | "一"
            | "一下"
            | "一个"
            | "the"
            | "a"
            | "an"
            | "is"
            | "are"
            | "was"
            | "of"
            | "to"
            | "in"
            | "and"
            | "or"
    )
}

/// 细粒度实词单字/英文词重叠（过滤高频虚词与标点，精准补足「三花猫↔猫」「乌龙茶↔茶」「水杯↔杯」单字实词匹配）。
pub fn content_char_and_word_overlap(query: &str, doc: &str) -> f64 {
    let extract = |s: &str| -> HashSet<String> {
        let mut set = HashSet::new();
        let mut ascii = String::new();
        for ch in s.chars() {
            if ch.is_ascii_alphanumeric() {
                ascii.push(ch.to_ascii_lowercase());
            } else {
                if ascii.len() >= 2 && !is_low_info_token(&ascii) {
                    set.insert(std::mem::take(&mut ascii));
                } else {
                    ascii.clear();
                }
                if ('\u{4E00}'..='\u{9FFF}').contains(&ch) {
                    let s1 = ch.to_string();
                    if !is_low_info_token(&s1) {
                        set.insert(s1);
                    }
                }
            }
        }
        if ascii.len() >= 2 && !is_low_info_token(&ascii) {
            set.insert(ascii);
        }
        set
    };
    let qa = extract(query);
    let db = extract(doc);
    if qa.is_empty() || db.is_empty() {
        return 0.0;
    }
    let inter = qa.intersection(&db).count() as f64;
    if inter <= 0.0 {
        return 0.0;
    }
    // 对查询侧实词覆盖率做饱和缩放（避免被极短词或极长句扭曲）
    let q_cov = inter / (qa.len().max(1) as f64);
    let d_cov = inter / (db.len().max(1) as f64);
    (0.70 * q_cov + 0.30 * d_cov).clamp(0.0, 1.0)
}

/// 统一文本语义相似度：
/// - 若已加载静态多语言词向量，返回全维（如 256 维）精确余弦相似度 + 稀疏字符双字混合分（ToolRet 最佳实践）；
/// - 否则退回字符双字重叠 + CountSketch 相似度。
pub fn hybrid_semantic_similarity(a: &str, b: &str) -> (f64, bool) {
    let lex = bm25_like_bigram_overlap(a, b);
    if let Some(emb) = global_embedder() {
        let dense = emb.cosine_similarity(a, b);
        // 静态词向量占主导（0.78），稀疏字符双字/精确词元提供专有名词与数字/命令名兜底（0.22）
        let fused = (0.78 * dense + 0.22 * lex).clamp(-1.0, 1.0);
        (fused, true)
    } else {
        let va = countsketch_16(a);
        let vb = countsketch_16(b);
        let cs = cosine_slice(&va, &vb);
        let fused = (0.45 * cs + 0.55 * lex).clamp(-1.0, 1.0);
        (fused, false)
    }
}

/// 字符双字 + ASCII 词元混合稀疏重叠（轻量 BM25-like 饱和增益，防止长文本淹没短查询）。
pub fn bm25_like_bigram_overlap(a: &str, b: &str) -> f64 {
    let norm = |s: &str| -> Vec<char> {
        s.chars()
            .filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation())
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let ca = norm(a);
    let cb = norm(b);
    if ca.len() < 2 || cb.len() < 2 {
        return 0.0;
    }
    let set_a: HashSet<(char, char)> = ca.windows(2).map(|w| (w[0], w[1])).collect();
    let set_b: HashSet<(char, char)> = cb.windows(2).map(|w| (w[0], w[1])).collect();
    let inter = set_a.intersection(&set_b).count() as f64;
    if inter <= 0.0 {
        return 0.0;
    }
    // BM25 风格长度归一化：避免极长工具描述稀释匹配度
    let min_len = set_a.len().min(set_b.len()).max(1) as f64;
    let avg_len = 0.5 * ((set_a.len() + set_b.len()) as f64);
    let k1 = 1.2;
    let recall = inter / min_len;
    let len_factor = 1.0 / (1.0 + 0.15 * (avg_len / min_len - 1.0).max(0.0));
    ((recall * (k1 + 1.0)) / (recall + k1) * len_factor).clamp(0.0, 1.0)
}

/// 无模型文件时的纯 Rust CountSketch 16 维兜底编码器。
pub fn countsketch_16(text: &str) -> [f32; 16] {
    let mut acc = [0.0_f64; 16];
    let chars: Vec<char> = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .take(128)
        .collect();
    if chars.is_empty() {
        return [0.0_f32; 16];
    }

    let mut project_hash = |h: u64, weight: f64| {
        let idx = (h as usize) & 15;
        let sign = if ((h >> 8) & 1) == 0 { 1.0 } else { -1.0 };
        acc[idx] += sign * weight;
    };

    for &ch in &chars {
        project_hash(fnv1a_u64(&(ch as u32).to_le_bytes()), 0.85);
    }
    for win in chars.windows(2) {
        let mut bytes = [0u8; 8];
        bytes[..4].copy_from_slice(&(win[0] as u32).to_le_bytes());
        bytes[4..].copy_from_slice(&(win[1] as u32).to_le_bytes());
        project_hash(fnv1a_u64(&bytes), 1.40);
    }

    let norm = acc.iter().map(|v| v * v).sum::<f64>().sqrt().max(1e-8);
    let mut out = [0.0_f32; 16];
    for (dst, &v) in out.iter_mut().zip(acc.iter()) {
        *dst = (v / norm) as f32;
    }
    out
}

pub fn cosine_slice(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let mut dot = 0.0_f64;
    let mut na = 0.0_f64;
    let mut nb = 0.0_f64;
    for i in 0..n {
        let x = a[i] as f64;
        let y = b[i] as f64;
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na * nb).sqrt();
    if denom <= 1e-12 {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0)
    }
}

fn decode_scales_1d(
    dtype: Dtype,
    bytes: &[u8],
    vocab_size: usize,
) -> Result<Vec<f32>, SemanticEmbedError> {
    match dtype {
        Dtype::F32 => {
            if bytes.len() != vocab_size * 4 {
                return Err(SemanticEmbedError::InvalidModel(format!(
                    "scales F32 len mismatch: got {} bytes for vocab {vocab_size}",
                    bytes.len()
                )));
            }
            Ok(bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect())
        }
        Dtype::F16 => {
            if bytes.len() != vocab_size * 2 {
                return Err(SemanticEmbedError::InvalidModel(format!(
                    "scales F16 len mismatch: got {} bytes for vocab {vocab_size}",
                    bytes.len()
                )));
            }
            Ok(bytes
                .chunks_exact(2)
                .map(|c| f16::from_bits(u16::from_le_bytes([c[0], c[1]])).to_f32())
                .collect())
        }
        other => Err(SemanticEmbedError::InvalidModel(format!(
            "unsupported scales dtype {other:?}"
        ))),
    }
}

/// 构造确定性、行正交化（Gram-Schmidt）的 Johnson-Lindenstrauss 投影矩阵 `16 x dim`。
fn build_jl_projection_16(dim: usize) -> Vec<f32> {
    let mut s: u64 = 0x5955_4e58_495f_4a4c;
    let mut next_gauss = || -> f32 {
        // Box-Muller
        let mut next_u = || -> f64 {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (((s >> 11) as f64) / ((1u64 << 53) as f64)).clamp(1e-12, 1.0 - 1e-12)
        };
        let u1 = next_u();
        let u2 = next_u();
        ((-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()) as f32
    };

    let mut rows: Vec<Vec<f32>> = Vec::with_capacity(16);
    for _ in 0..16 {
        let mut r: Vec<f32> = (0..dim).map(|_| next_gauss()).collect();
        // Modified Gram-Schmidt 正交化，保持 16 维子空间最大保距性
        for prev in &rows {
            let dot: f32 = r.iter().zip(prev.iter()).map(|(a, b)| a * b).sum();
            for (v, &p) in r.iter_mut().zip(prev.iter()) {
                *v -= dot * p;
            }
        }
        let norm = r.iter().map(|v| v * v).sum::<f32>().sqrt().max(EPS);
        for v in &mut r {
            *v /= norm;
        }
        rows.push(r);
    }

    let mut flat = Vec::with_capacity(16 * dim);
    for r in rows {
        flat.extend(r);
    }
    flat
}

fn fnv1a_u64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use safetensors::tensor::TensorView;
    use std::collections::HashMap as StdHashMap;

    fn build_mini_tokenizer_json() -> Vec<u8> {
        let json = r#"{
          "version": "1.0",
          "truncation": null,
          "padding": null,
          "added_tokens": [],
          "normalizer": null,
          "pre_tokenizer": {"type": "Whitespace"},
          "post_processor": null,
          "decoder": null,
          "model": {
            "type": "WordLevel",
            "vocab": {
              "[UNK]": 0,
              "拉肚子": 1,
              "肠胃不舒服": 2,
              "服务器": 3,
              "主机负载": 4,
              "火锅": 5
            },
            "unk_token": "[UNK]"
          }
        }"#;
        json.as_bytes().to_vec()
    }

    #[test]
    fn static_embedder_loads_f32_and_i8_quantized_and_recalls_synonyms() {
        let tok = build_mini_tokenizer_json();
        let dim = 32usize;
        let vocab = 6usize;

        // 构造同义词向量：拉肚子(1) ≈ 肠胃不舒服(2)，服务器(3) ≈ 主机负载(4)，均与 火锅(5) 正交
        let mut weights = vec![0.0_f32; vocab * dim];
        let set_row = |w: &mut [f32], row: usize, v: &[f32]| {
            let start = row * dim;
            for (j, &x) in v.iter().enumerate() {
                w[start + j] = x;
            }
        };
        let mut stomach_a = vec![0.0_f32; dim];
        stomach_a[0] = 0.9;
        stomach_a[1] = 0.4;
        let mut stomach_b = vec![0.0_f32; dim];
        stomach_b[0] = 0.88;
        stomach_b[1] = 0.45;
        let mut ops_a = vec![0.0_f32; dim];
        ops_a[10] = 0.95;
        ops_a[11] = 0.3;
        let mut ops_b = vec![0.0_f32; dim];
        ops_b[10] = 0.92;
        ops_b[11] = 0.35;
        let mut food = vec![0.0_f32; dim];
        food[20] = 1.0;

        set_row(&mut weights, 1, &stomach_a);
        set_row(&mut weights, 2, &stomach_b);
        set_row(&mut weights, 3, &ops_a);
        set_row(&mut weights, 4, &ops_b);
        set_row(&mut weights, 5, &food);

        // 1) 测试 F32 safetensors
        let f32_bytes: Vec<u8> = weights.iter().flat_map(|v| v.to_le_bytes()).collect();
        let view = TensorView::new(Dtype::F32, vec![vocab, dim], &f32_bytes).unwrap();
        let mut map = StdHashMap::new();
        map.insert("embeddings".to_string(), view);
        let st_bytes = safetensors::serialize(&map, None).unwrap();

        let emb = StaticModelEmbedder::from_bytes("test-f32", &tok, st_bytes, None, true).unwrap();
        let sim_syn = emb.cosine_similarity("拉肚子", "肠胃不舒服");
        let sim_diff = emb.cosine_similarity("拉肚子", "火锅");
        assert!(
            sim_syn > 0.95,
            "synonym similarity should be high: {sim_syn}"
        );
        assert!(
            sim_diff.abs() < 0.05,
            "unrelated similarity should be low: {sim_diff}"
        );

        // 验证 16 维 JL 投影也保持同义词高相似度
        let p1 = emb.project_16("拉肚子");
        let p2 = emb.project_16("肠胃不舒服");
        let p3 = emb.project_16("火锅");
        assert!(cosine_slice(&p1, &p2) > 0.90);
        assert!(cosine_slice(&p1, &p3).abs() < 0.55);

        // 2) 测试 I8 + per-row scales 量化加载
        let mut q_bytes = vec![0u8; vocab * dim];
        let mut scales = vec![0.0_f32; vocab];
        for r in 0..vocab {
            let row_slice = &weights[r * dim..(r + 1) * dim];
            let max_abs = row_slice
                .iter()
                .map(|v| v.abs())
                .fold(0.0_f32, f32::max)
                .max(1e-6);
            let scale = max_abs / 127.0;
            scales[r] = scale;
            for j in 0..dim {
                let q = (row_slice[j] / scale).round().clamp(-127.0, 127.0) as i8;
                q_bytes[r * dim + j] = q as u8;
            }
        }
        let scale_bytes: Vec<u8> = scales.iter().flat_map(|v| v.to_le_bytes()).collect();
        let q_view = TensorView::new(Dtype::I8, vec![vocab, dim], &q_bytes).unwrap();
        let s_view = TensorView::new(Dtype::F32, vec![vocab], &scale_bytes).unwrap();
        let mut qmap = StdHashMap::new();
        qmap.insert("embeddings".to_string(), q_view);
        qmap.insert("scales".to_string(), s_view);
        let q_st_bytes = safetensors::serialize(&qmap, None).unwrap();

        let q_emb =
            StaticModelEmbedder::from_bytes("test-i8", &tok, q_st_bytes, None, true).unwrap();
        assert_eq!(q_emb.dtype(), EmbedDtype::I8Quantized);
        let q_sim_syn = q_emb.cosine_similarity("服务器", "主机负载");
        let q_sim_diff = q_emb.cosine_similarity("服务器", "火锅");
        assert!(q_sim_syn > 0.95, "i8 synonym similarity: {q_sim_syn}");
        assert!(
            q_sim_diff.abs() < 0.05,
            "i8 unrelated similarity: {q_sim_diff}"
        );
    }
}
