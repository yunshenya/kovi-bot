// SPDX-License-Identifier: GPL-3.0-only
//! 芸汐全栈多模态感知与表达子系统（WP-R）：
//! 1. **纯 Rust 视觉感知编码（Vision Cortex）**：
//!    真解码 JPEG/PNG/WebP/GIF（`image` crate），提取亮度、对比度、饱和度、边缘密度、主色调、
//!    8×8 空间指纹（用于实时摄像头毫秒级运动检测 `motion_score`），并缩放压缩标准 JPEG 供 VLM 与前端回显；
//! 2. **可扩展双路多模态配置（Vision / STT / TTS）**：
//!    - Vision：支持 `JARVIS_VISION_*` 环境变量或 `bot.conf.toml` 中任意 `supports_vision = true` 的 profile；
//!    - STT：支持 OpenAI Whisper / Groq / SenseVoice 兼容接口（`JARVIS_STT_*`），无外部 Key 时无缝协同浏览器 Web Speech API；
//!    - TTS：支持 OpenAI Audio Speech / CosyVoice / Fish-Speech 兼容接口（`JARVIS_TTS_*`），无外部 Key 时自动协同浏览器原生女声按神经韵律播报；
//! 3. **安全媒体存储（MediaStore）**：
//!    限制单文件体积、严格校验文件名防路径穿越、自动轮转仅保留最新 60 张，防止长期运行占满磁盘。

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;
use yunxi_contracts::embodiment::{ActorSignal, ModalityKind};

pub const MAX_IMAGE_BYTES: usize = 6 * 1024 * 1024; // 6 MiB
pub const MAX_AUDIO_BYTES: usize = 8 * 1024 * 1024; // 8 MiB
pub const MAX_STORED_MEDIA_FILES: usize = 60;

// ============================================================================
// 1. 多模态外部端点配置（支持独立 Vision / STT / TTS + 自动优雅降级）
// ============================================================================

#[derive(Clone, Debug)]
pub struct VisionEndpointConfig {
    pub chat_url: String,
    pub model_name: String,
    pub api_key: String,
    pub source: String,
    pub timeout_secs: u64,
}

#[derive(Clone, Debug)]
pub struct SttEndpointConfig {
    pub url: String,
    pub model_name: String,
    pub api_key: String,
    pub source: String,
}

#[derive(Clone, Debug)]
pub struct TtsEndpointConfig {
    pub url: String,
    pub model_name: String,
    pub voice: String,
    pub api_key: String,
    pub source: String,
}

#[derive(Clone, Debug, Default)]
pub struct MultimodalConfig {
    pub vision: Option<VisionEndpointConfig>,
    pub stt: Option<SttEndpointConfig>,
    pub tts: Option<TtsEndpointConfig>,
}

/// 脱敏后的多模态能力状态（暴露给 `/api/jarvis/status` 与控制台 UI，绝不包含密钥）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MultimodalCapabilities {
    pub vision_vlm_enabled: bool,
    pub vision_model: String,
    pub vision_source: String,
    pub stt_api_enabled: bool,
    pub stt_mode: String,
    pub tts_api_enabled: bool,
    pub tts_mode: String,
    pub tts_voice: String,
    pub camera_live_supported: bool,
}

impl MultimodalConfig {
    pub fn from_env_or_bot_conf(config_dir: Option<&Path>) -> Self {
        let vision = load_vision_config(config_dir);
        let stt = load_stt_config();
        let tts = load_tts_config();
        Self { vision, stt, tts }
    }

    pub fn capabilities(&self) -> MultimodalCapabilities {
        MultimodalCapabilities {
            vision_vlm_enabled: self.vision.is_some(),
            vision_model: self
                .vision
                .as_ref()
                .map(|v| v.model_name.clone())
                .unwrap_or_else(|| "rust-vision-cortex (配置 JARVIS_VISION_* 解锁 VLM 识图)".into()),
            vision_source: self
                .vision
                .as_ref()
                .map(|v| v.source.clone())
                .unwrap_or_else(|| "local_rust_encoder".into()),
            stt_api_enabled: self.stt.is_some(),
            stt_mode: self
                .stt
                .as_ref()
                .map(|s| format!("api:{} ({})", s.model_name, s.source))
                .unwrap_or_else(|| "browser_web_speech_api".into()),
            tts_api_enabled: self.tts.is_some(),
            tts_mode: self
                .tts
                .as_ref()
                .map(|t| format!("api:{} ({})", t.model_name, t.source))
                .unwrap_or_else(|| "browser_speech_synthesis".into()),
            tts_voice: self
                .tts
                .as_ref()
                .map(|t| t.voice.clone())
                .unwrap_or_else(|| "zh-CN-female".into()),
            camera_live_supported: true,
        }
    }
}

fn normalize_chat_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

fn load_vision_config(config_dir: Option<&Path>) -> Option<VisionEndpointConfig> {
    if std::env::var("JARVIS_LLM_OFFLINE")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return None;
    }

    // 1. 优先读取独立视觉环境变量 JARVIS_VISION_*
    let env_url = std::env::var("JARVIS_VISION_URL")
        .ok()
        .or_else(|| std::env::var("JARVIS_VISION_BASE_URL").ok())
        .filter(|s| !s.trim().is_empty());
    let env_key = std::env::var("JARVIS_VISION_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let env_model = std::env::var("JARVIS_VISION_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    if let (Some(url), Some(key)) = (env_url, env_key) {
        return Some(VisionEndpointConfig {
            chat_url: normalize_chat_url(&url),
            model_name: env_model.unwrap_or_else(|| "gpt-4o-mini".into()),
            api_key: key,
            source: "env:JARVIS_VISION_*".into(),
            timeout_secs: 45,
        });
    }

    // 2. 自动探测 bot.conf.toml 中 supports_vision = true 的主配置或 [[profiles]]
    let dir = config_dir?;
    for filename in ["bot.conf.override.toml", "bot.conf.toml"] {
        let p = dir.join(filename);
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
            continue;
        };
        if let Some(sc) = val.get("server_config")
            && sc.get("supports_vision").and_then(toml::Value::as_bool) == Some(true)
            && let Some(cfg) = parse_vision_table(sc, &format!("file:{filename}:server_config"))
        {
            return Some(cfg);
        }
        if let Some(profiles) = val.get("profiles").and_then(toml::Value::as_array) {
            for prof in profiles {
                if prof.get("supports_vision").and_then(toml::Value::as_bool) == Some(true)
                    && let Some(cfg) = parse_vision_table(prof, &format!("file:{filename}:profile"))
                {
                    return Some(cfg);
                }
            }
        }
    }
    None
}

fn parse_vision_table(tbl: &toml::Value, source: &str) -> Option<VisionEndpointConfig> {
    let url = tbl
        .get("url")
        .and_then(toml::Value::as_str)
        .filter(|s| !s.trim().is_empty())?;
    let model_name = tbl
        .get("model_name")
        .and_then(toml::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("vision-model")
        .to_string();
    let direct_key = tbl
        .get("api_key")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let env_key = tbl
        .get("api_key_env")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|k| std::env::var(k).ok())
        .filter(|s| !s.trim().is_empty());
    let api_key = direct_key.or(env_key)?;
    let timeout_secs = tbl
        .get("request_timeout_secs")
        .and_then(toml::Value::as_integer)
        .map(|v| v.clamp(10, 120) as u64)
        .unwrap_or(45);
    Some(VisionEndpointConfig {
        chat_url: normalize_chat_url(url),
        model_name,
        api_key,
        source: source.to_string(),
        timeout_secs,
    })
}

fn load_stt_config() -> Option<SttEndpointConfig> {
    let url = std::env::var("JARVIS_STT_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let api_key = std::env::var("JARVIS_STT_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_default();
    let model_name = std::env::var("JARVIS_STT_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "whisper-1".into());
    Some(SttEndpointConfig {
        url: url.trim().to_string(),
        model_name,
        api_key,
        source: "env:JARVIS_STT_*".into(),
    })
}

fn load_tts_config() -> Option<TtsEndpointConfig> {
    let url = std::env::var("JARVIS_TTS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let api_key = std::env::var("JARVIS_TTS_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_default();
    let model_name = std::env::var("JARVIS_TTS_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "tts-1".into());
    let voice = std::env::var("JARVIS_TTS_VOICE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "nova".into());
    Some(TtsEndpointConfig {
        url: url.trim().to_string(),
        model_name,
        voice,
        api_key,
        source: "env:JARVIS_TTS_*".into(),
    })
}

// ============================================================================
// 2. 纯 Rust 视觉感知编码器（Vision Cortex：真解码 + 特征 + 8×8 运动指纹）
// ============================================================================

/// 纯 Rust 视觉皮层提取的客观视觉特征（零外部依赖，亚毫秒~几毫秒）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VisionFeatures {
    pub width: u32,
    pub height: u32,
    pub mean_luma: f64,
    pub contrast: f64,
    pub mean_saturation: f64,
    pub edge_density: f64,
    pub dominant_tone: String,
    /// 与上一帧相比的像素变化度（0.0 = 静止，> 0.12 = 显著动作/场景切换）
    pub motion_score: f64,
    /// 8×8 归一化亮度指纹（用于实时摄像头前后帧对比）
    #[serde(skip_serializing)]
    pub grid_64: Vec<f32>,
    pub visual_summary: String,
}

/// 标准化后的图片载荷（用于安全落盘、前端回显与 VLM `image_url` 传输）。
#[derive(Clone, Debug)]
pub struct NormalizedImage {
    pub jpeg_bytes: Vec<u8>,
    pub data_url: String,
    pub features: VisionFeatures,
}

/// 聊天消息附带的轻量多模态附件元信息（可随房间历史持久化）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaAttachment {
    /// `"image"` | `"audio"` | `"camera_frame"`
    pub kind: String,
    pub media_url: Option<String>,
    pub mime_type: String,
    pub summary: String,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
}

/// 解析 `data:image/...;base64,...` 或裸 base64 字符串为原始字节（带体积硬上限）。
pub fn decode_base64_media(raw: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("空的媒体 base64 数据".into());
    }
    let payload = if let Some(comma) = trimmed.find(',')
        && trimmed[..comma].starts_with("data:")
    {
        &trimmed[comma + 1..]
    } else {
        trimmed
    };
    let clean: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    if clean.len() > (max_bytes * 4 / 3 + 64) {
        return Err(format!(
            "媒体体积超出安全上限（最大 {} MiB）",
            max_bytes / (1024 * 1024)
        ));
    }
    let bytes = B64
        .decode(clean.as_bytes())
        .map_err(|e| format!("base64 解码失败: {e}"))?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "媒体体积 {} 字节超出上限 {max_bytes}",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// 用纯 Rust `image` 解码、缩放、重编码 JPEG，并提取真实客观视觉特征与运动变化量。
pub fn analyze_and_normalize_image(
    raw_bytes: &[u8],
    prev_grid_64: Option<&[f32]>,
    max_edge: u32,
) -> Result<NormalizedImage, String> {
    if raw_bytes.is_empty() || raw_bytes.len() > MAX_IMAGE_BYTES {
        return Err("图片字节为空或超过 6 MiB 上限".into());
    }
    let img = image::load_from_memory(raw_bytes)
        .map_err(|e| format!("无法解码图片（支持 JPEG/PNG/WebP/GIF）: {e}"))?;
    let (orig_w, orig_h) = img.dimensions();
    if orig_w == 0 || orig_h == 0 {
        return Err("图片尺寸无效".into());
    }

    let resized = if orig_w.max(orig_h) > max_edge {
        img.resize(max_edge, max_edge, FilterType::Triangle)
    } else {
        img
    };

    let features = extract_vision_features(&resized, orig_w, orig_h, prev_grid_64);

    // 统一重编码为标准 JPEG（去除潜在恶意 EXIF/Metadata 并稳定传输给 VLM）
    let rgb = resized.to_rgb8();
    let mut out = Vec::new();
    DynamicImage::ImageRgb8(rgb)
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
        .map_err(|e| format!("JPEG 重编码失败: {e}"))?;

    let data_url = format!("data:image/jpeg;base64,{}", B64.encode(&out));
    Ok(NormalizedImage {
        jpeg_bytes: out,
        data_url,
        features,
    })
}

fn extract_vision_features(
    img: &DynamicImage,
    orig_w: u32,
    orig_h: u32,
    prev_grid_64: Option<&[f32]>,
) -> VisionFeatures {
    // 缩放到 64×64 RGB 网格做快速稳定的统计与边缘分析
    let small = img.resize_exact(64, 64, FilterType::Triangle).to_rgb8();
    let mut lumas = [0.0_f64; 64 * 64];
    let mut sum_l = 0.0;
    let mut sum_sat = 0.0;
    let mut sum_r = 0.0;
    let mut sum_g = 0.0;
    let mut sum_b = 0.0;

    for (idx, px) in small.pixels().enumerate() {
        let r = f64::from(px[0]) / 255.0;
        let g = f64::from(px[1]) / 255.0;
        let b = f64::from(px[2]) / 255.0;
        let luma = 0.299 * r + 0.587 * g + 0.114 * b;
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        let sat = if max_c > 1e-6 {
            (max_c - min_c) / max_c
        } else {
            0.0
        };
        lumas[idx] = luma;
        sum_l += luma;
        sum_sat += sat;
        sum_r += r;
        sum_g += g;
        sum_b += b;
    }
    let n = (64 * 64) as f64;
    let mean_luma = sum_l / n;
    let mean_saturation = sum_sat / n;
    let var_l: f64 = lumas.iter().map(|l| (l - mean_luma).powi(2)).sum::<f64>() / n;
    let contrast = var_l.sqrt();

    // 计算水平+垂直梯度均幅作为边缘复杂度（区分白板/文字界面/复杂实景）
    let mut grad_sum = 0.0;
    for y in 0..63 {
        for x in 0..63 {
            let cur = lumas[y * 64 + x];
            let dx = (lumas[y * 64 + x + 1] - cur).abs();
            let dy = (lumas[(y + 1) * 64 + x] - cur).abs();
            grad_sum += dx + dy;
        }
    }
    let edge_density = (grad_sum / (63.0 * 63.0)).clamp(0.0, 1.0);

    // 8×8 网格亮度指纹用于实时摄像头帧间运动检测
    let mut grid_64 = vec![0.0_f32; 64];
    for gy in 0..8 {
        for gx in 0..8 {
            let mut acc = 0.0;
            for dy in 0..8 {
                for dx in 0..8 {
                    acc += lumas[(gy * 8 + dy) * 64 + (gx * 8 + dx)];
                }
            }
            grid_64[gy * 8 + gx] = (acc / 64.0) as f32;
        }
    }

    let motion_score = if let Some(prev) = prev_grid_64
        && prev.len() == 64
    {
        let l1: f64 = grid_64
            .iter()
            .zip(prev.iter())
            .map(|(a, b)| f64::from((a - b).abs()))
            .sum();
        (l1 / 64.0).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let mr = sum_r / n;
    let mg = sum_g / n;
    let mb = sum_b / n;
    let dominant_tone = if mean_luma < 0.22 {
        "暗光/深色画面"
    } else if mean_luma > 0.82 && contrast > 0.14 && edge_density > 0.07 {
        "浅底高对比文字/截图"
    } else if mean_luma < 0.35 && edge_density > 0.07 {
        "深色界面/代码截图"
    } else if mean_saturation < 0.14 {
        "中性灰白调"
    } else if mr > mb + 0.08 && mr >= mg {
        "暖色调画面"
    } else if mb > mr + 0.08 {
        "冷蓝调画面"
    } else if mg > mr + 0.05 && mg > mb + 0.05 {
        "偏绿自然色调"
    } else {
        "均衡彩色画面"
    }
    .to_string();

    let visual_summary = format!(
        "{orig_w}×{orig_h}，{dominant_tone}（亮度 {:.0}% / 对比度 {:.2} / 饱和度 {:.0}% / 细节度 {:.2}{}）",
        mean_luma * 100.0,
        contrast,
        mean_saturation * 100.0,
        edge_density,
        if prev_grid_64.is_some() {
            format!(" / 帧变化 {:.1}%", motion_score * 100.0)
        } else {
            String::new()
        }
    );

    VisionFeatures {
        width: orig_w,
        height: orig_h,
        mean_luma,
        contrast,
        mean_saturation,
        edge_density,
        dominant_tone,
        motion_score,
        grid_64,
        visual_summary,
    }
}

/// 将视觉特征转换为大脑通用具身 `ActorSignal`（直接喂入 Set-Attention 与 OpenWorldBrain）。
pub fn vision_to_actor_signal(
    actor_id: impl Into<String>,
    actor_label: impl Into<String>,
    feat: &VisionFeatures,
    explicit_upload: bool,
    at_ms: i64,
) -> ActorSignal {
    let intensity = if explicit_upload {
        0.85
    } else {
        (feat.motion_score * 4.5 + feat.edge_density * 0.4).clamp(0.05, 1.0)
    };
    let salience = if explicit_upload {
        0.95
    } else {
        (feat.motion_score * 5.0).clamp(0.05, 1.0)
    };
    ActorSignal {
        actor_id: actor_id.into(),
        actor_label: actor_label.into(),
        modality: ModalityKind::VisionScene,
        directed_at_self: if explicit_upload { 1.0 } else { (feat.motion_score * 3.0).clamp(0.0, 0.9) as f32 },
        directed_at_other: None,
        intensity: intensity as f32,
        salience: salience as f32,
        is_self: false,
        closed_loop: false,
        summary: Some(feat.visual_summary.clone()),
        at_ms,
    }
}

/// 将语音输入转换为大脑通用具身 `ActorSignal`（喂入 Set-Attention 与 OpenWorldBrain）。
pub fn audio_to_actor_signal(
    actor_id: impl Into<String>,
    actor_label: impl Into<String>,
    transcript: &str,
    rms_energy: f64,
    directed_at_self: bool,
    at_ms: i64,
) -> ActorSignal {
    ActorSignal {
        actor_id: actor_id.into(),
        actor_label: actor_label.into(),
        modality: ModalityKind::AudioSpeech,
        directed_at_self: if directed_at_self { 1.0 } else { 0.45 },
        directed_at_other: None,
        intensity: rms_energy.clamp(0.15, 1.0) as f32,
        salience: if directed_at_self { 0.92 } else { 0.65 },
        is_self: false,
        closed_loop: false,
        summary: Some(transcript.chars().take(80).collect()),
        at_ms,
    }
}

// ============================================================================
// 3. 安全媒体落盘与轮转管理（MediaStore）+ 实时摄像头追踪器（CameraTracker）
// ============================================================================

#[derive(Clone, Debug)]
pub struct MediaStore {
    dir: PathBuf,
}

impl MediaStore {
    pub fn new(state_dir: &Path) -> Self {
        let dir = state_dir.join("media");
        let _ = std::fs::create_dir_all(&dir);
        Self { dir }
    }

    pub fn save_jpeg(&self, prefix: &str, now_ms: i64, bytes: &[u8]) -> Result<String, String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("创建媒体目录失败: {e}"))?;
        let safe_prefix: String = prefix
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(16)
            .collect();
        let filename = format!(
            "{}-{now_ms}-{}.jpg",
            if safe_prefix.is_empty() { "img" } else { &safe_prefix },
            bytes.len()
        );
        let path = self.dir.join(&filename);
        std::fs::write(&path, bytes).map_err(|e| format!("写入图片失败: {e}"))?;
        self.prune_old_files();
        Ok(filename)
    }

    /// 严格校验文件名防路径穿越，读取受管媒体文件字节。
    pub fn read_safe(&self, filename: &str) -> Result<Vec<u8>, String> {
        if filename.is_empty()
            || filename.len() > 80
            || filename.contains("..")
            || filename.contains('/')
            || filename.contains('\\')
            || !filename
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err("非法媒体文件名".into());
        }
        let path = self.dir.join(filename);
        std::fs::read(&path).map_err(|e| format!("读取媒体失败: {e}"))
    }

    fn prune_old_files(&self) {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut entries: Vec<(std::time::SystemTime, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                let mtime = meta.modified().ok()?;
                Some((mtime, e.path()))
            })
            .collect();
        if entries.len() <= MAX_STORED_MEDIA_FILES {
            return;
        }
        entries.sort_by_key(|(t, _)| *t);
        let remove_n = entries.len().saturating_sub(MAX_STORED_MEDIA_FILES);
        for (_, path) in entries.into_iter().take(remove_n) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CameraLiveState {
    pub frames_received: u64,
    pub salient_triggers: u64,
    pub last_frame_at_ms: i64,
    pub last_trigger_at_ms: i64,
    pub last_motion_score: f64,
    pub last_visual_summary: String,
    #[serde(skip)]
    pub prev_grid_64: Option<Vec<f32>>,
}

// ============================================================================
// 4. 云端 STT（OpenAI Whisper 兼容）与 TTS（OpenAI Audio Speech 兼容）HTTP 客户端
// ============================================================================

/// 调用 OpenAI Whisper / SenseVoice 兼容语音识别端点（纯手写 multipart/form-data，零额外依赖）。
pub async fn call_stt_api(
    client: &reqwest::Client,
    cfg: &SttEndpointConfig,
    audio_bytes: &[u8],
    mime_type: &str,
) -> Result<String, String> {
    let ext = if mime_type.contains("wav") {
        "wav"
    } else if mime_type.contains("mp3") || mime_type.contains("mpeg") {
        "mp3"
    } else if mime_type.contains("ogg") {
        "ogg"
    } else {
        "webm"
    };
    let boundary = "----YunxiMultimodalBoundary7MA4YWxkTrZu0gW";
    let mut body = Vec::with_capacity(audio_bytes.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{}\r\n",
            cfg.model_name
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.{ext}\"\r\nContent-Type: {mime_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(audio_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let mut req = client
        .post(&cfg.url)
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .timeout(Duration::from_secs(30))
        .body(body);
    if !cfg.api_key.is_empty() {
        req = req.bearer_auth(&cfg.api_key);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("STT 请求失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("STT 返回 HTTP {}", resp.status()));
    }
    let val: Value = resp
        .json()
        .await
        .map_err(|e| format!("STT 响应解析失败: {e}"))?;
    val.get("text")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "STT 返回文本为空".into())
}

/// 调用 OpenAI Audio Speech 兼容 TTS 端点，返回音频字节与 Content-Type。
pub async fn call_tts_api(
    client: &reqwest::Client,
    cfg: &TtsEndpointConfig,
    text: &str,
    speed: f64,
) -> Result<(Vec<u8>, String), String> {
    let payload = json!({
        "model": cfg.model_name,
        "input": text,
        "voice": cfg.voice,
        "response_format": "mp3",
        "speed": speed.clamp(0.75, 1.35)
    });
    let mut req = client
        .post(&cfg.url)
        .timeout(Duration::from_secs(25))
        .json(&payload);
    if !cfg.api_key.is_empty() {
        req = req.bearer_auth(&cfg.api_key);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("TTS 请求失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("TTS 返回 HTTP {}", resp.status()));
    }
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("audio/mpeg")
        .to_string();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("读取 TTS 音频失败: {e}"))?;
    if bytes.is_empty() {
        return Err("TTS 返回空音频".into());
    }
    Ok((bytes.to_vec(), ct))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn make_solid_png(r: u8, g: u8, b: u8, w: u32, h: u32) -> Vec<u8> {
        let mut img = RgbImage::new(w, h);
        for px in img.pixels_mut() {
            *px = Rgb([r, g, b]);
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn vision_cortex_decodes_resizes_and_detects_camera_motion() {
        let dark_png = make_solid_png(20, 25, 30, 160, 120);
        let warm_png = make_solid_png(230, 120, 40, 160, 120);

        let f1 = analyze_and_normalize_image(&dark_png, None, 1024).unwrap();
        assert_eq!(f1.features.width, 160);
        assert_eq!(f1.features.height, 120);
        assert!(f1.features.mean_luma < 0.20);
        assert!(f1.data_url.starts_with("data:image/jpeg;base64,"));

        // 相同画面 → 运动变化接近 0
        let f_still =
            analyze_and_normalize_image(&dark_png, Some(&f1.features.grid_64), 1024).unwrap();
        assert!(f_still.features.motion_score < 0.02);

        // 画面剧变（暗室变暖亮画面）→ 运动变化显著
        let f_moved =
            analyze_and_normalize_image(&warm_png, Some(&f1.features.grid_64), 1024).unwrap();
        assert!(f_moved.features.motion_score > 0.40);
        assert_eq!(f_moved.features.dominant_tone, "暖色调画面");
    }

    #[test]
    fn media_store_blocks_path_traversal_and_roundtrips_jpeg() {
        let dir = std::env::temp_dir().join(format!("yunxi-media-test-{}", std::process::id()));
        let store = MediaStore::new(&dir);
        let jpg = make_solid_png(100, 150, 200, 32, 32);
        let name = store.save_jpeg("cam", 12345, &jpg).unwrap();
        let read_back = store.read_safe(&name).unwrap();
        assert_eq!(read_back, jpg);
        assert!(store.read_safe("../etc/passwd").is_err());
        assert!(store.read_safe("a/b.jpg").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
