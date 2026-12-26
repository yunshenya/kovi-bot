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
use yunxi_runtime::continuous::{AcousticProsodyFeatures, VisionAffectFeatures};

pub const MAX_IMAGE_BYTES: usize = 6 * 1024 * 1024; // 6 MiB
pub const MAX_AUDIO_BYTES: usize = 8 * 1024 * 1024; // 8 MiB
pub const MAX_STORED_MEDIA_FILES: usize = 120;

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

/// 宿主机本地/内网芸汐专用语音与清唱服务配置（Seed-Audio 语音消息 + SenseVoice ASR/ZipVoice + PSOLA 唱歌）。
#[derive(Clone, Debug)]
pub struct YunxiSpeechConfig {
    /// 主语音消息合成端点（默认 `http://127.0.0.1:6130/v1/tts`，Seed-Audio）
    pub tts_primary_url: String,
    /// 备用本地语音合成端点（默认 `http://127.0.0.1:6120/v1/tts`，ZipVoice）
    pub tts_fallback_url: String,
    /// 本地语音识别端点（默认 `http://127.0.0.1:6120/v1/asr`，SenseVoice）
    pub asr_url: String,
    /// 本地歌声合成端点（默认 `http://127.0.0.1:6121/v1/sing`，PSOLA）
    pub sing_url: String,
    pub source: String,
}

#[derive(Clone, Debug, Default)]
pub struct MultimodalConfig {
    pub vision: Option<VisionEndpointConfig>,
    pub stt: Option<SttEndpointConfig>,
    pub tts: Option<TtsEndpointConfig>,
    pub yunxi_speech: Option<YunxiSpeechConfig>,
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
    pub sing_enabled: bool,
    pub camera_live_supported: bool,
}

impl MultimodalConfig {
    pub fn from_env_or_bot_conf(config_dir: Option<&Path>) -> Self {
        let vision = load_vision_config(config_dir);
        let stt = load_stt_config();
        let tts = load_tts_config();
        let yunxi_speech = load_yunxi_speech_config(config_dir);
        Self {
            vision,
            stt,
            tts,
            yunxi_speech,
        }
    }

    pub fn has_voice_output(&self) -> bool {
        self.yunxi_speech.is_some() || self.tts.is_some()
    }

    pub fn capabilities(&self) -> MultimodalCapabilities {
        let stt_api_enabled = self.stt.is_some() || self.yunxi_speech.is_some();
        let stt_mode = if let Some(ref s) = self.stt {
            format!("api:{} ({})", s.model_name, s.source)
        } else if let Some(ref y) = self.yunxi_speech {
            format!("sensevoice:local ({})", y.source)
        } else {
            "browser_web_speech_api".into()
        };
        let tts_api_enabled = self.tts.is_some() || self.yunxi_speech.is_some();
        let tts_mode = if let Some(ref y) = self.yunxi_speech {
            format!("yunxi-seed-audio+zipvoice ({})", y.source)
        } else if let Some(ref t) = self.tts {
            format!("api:{} ({})", t.model_name, t.source)
        } else {
            "browser_speech_synthesis".into()
        };
        let tts_voice = if self.yunxi_speech.is_some() {
            "yunxi-voice".into()
        } else {
            self.tts
                .as_ref()
                .map(|t| t.voice.clone())
                .unwrap_or_else(|| "zh-CN-female".into())
        };
        MultimodalCapabilities {
            vision_vlm_enabled: self.vision.is_some(),
            vision_model: self
                .vision
                .as_ref()
                .map(|v| v.model_name.clone())
                .unwrap_or_else(|| {
                    "rust-vision-cortex (配置 JARVIS_VISION_* 解锁 VLM 识图)".into()
                }),
            vision_source: self
                .vision
                .as_ref()
                .map(|v| v.source.clone())
                .unwrap_or_else(|| "local_rust_encoder".into()),
            stt_api_enabled,
            stt_mode,
            tts_api_enabled,
            tts_mode,
            tts_voice,
            sing_enabled: self.yunxi_speech.is_some(),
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

fn load_yunxi_speech_config(config_dir: Option<&Path>) -> Option<YunxiSpeechConfig> {
    if std::env::var("JARVIS_LLM_OFFLINE")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        || std::env::var("JARVIS_DISABLE_LOCAL_SPEECH")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return None;
    }

    let env_seed = std::env::var("YUNXI_SPEECH_SEED_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_tts = std::env::var("YUNXI_SPEECH_TTS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_asr = std::env::var("YUNXI_SPEECH_ASR_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env_sing = std::env::var("YUNXI_SING_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if env_seed.is_some() || env_tts.is_some() || env_asr.is_some() || env_sing.is_some() {
        return Some(YunxiSpeechConfig {
            tts_primary_url: env_seed.unwrap_or_else(|| "http://127.0.0.1:6130/v1/tts".into()),
            tts_fallback_url: env_tts.unwrap_or_else(|| "http://127.0.0.1:6120/v1/tts".into()),
            asr_url: env_asr.unwrap_or_else(|| "http://127.0.0.1:6120/v1/asr".into()),
            sing_url: env_sing.unwrap_or_else(|| "http://127.0.0.1:6121/v1/sing".into()),
            source: "env:YUNXI_SPEECH_*".into(),
        });
    }

    // 若存在 bot.conf.toml，自动继承其中的本地语音/清唱端点（与 QQ 通道共用同一套芸汐真实音色）
    if let Some(dir) = config_dir {
        for filename in ["bot.conf.override.toml", "bot.conf.toml"] {
            let p = dir.join(filename);
            let Ok(raw) = std::fs::read_to_string(&p) else {
                continue;
            };
            let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
                continue;
            };
            let mut tts_primary: Option<String> = None;
            let mut asr_url: Option<String> = None;
            // 递归扫描 bot.conf.toml 任意嵌套层级（如 [plugins.qq_voice] / [voice]）中的 tts_url / asr_url
            fn scan_toml_speech(
                v: &toml::Value,
                tts_p: &mut Option<String>,
                asr: &mut Option<String>,
            ) {
                if let Some(tbl) = v.as_table() {
                    if let Some(u) = tbl.get("tts_url").and_then(toml::Value::as_str)
                        && u.contains(":6130")
                    {
                        *tts_p = Some(u.trim().to_string());
                    }
                    if let Some(u) = tbl.get("asr_url").and_then(toml::Value::as_str)
                        && !u.trim().is_empty()
                    {
                        *asr = Some(u.trim().to_string());
                    }
                    for (_, child) in tbl {
                        scan_toml_speech(child, tts_p, asr);
                    }
                } else if let Some(arr) = v.as_array() {
                    for item in arr {
                        scan_toml_speech(item, tts_p, asr);
                    }
                }
            }
            scan_toml_speech(&val, &mut tts_primary, &mut asr_url);
            if tts_primary.is_some() || asr_url.is_some() {
                return Some(YunxiSpeechConfig {
                    tts_primary_url: tts_primary
                        .unwrap_or_else(|| "http://127.0.0.1:6130/v1/tts".into()),
                    tts_fallback_url: "http://127.0.0.1:6120/v1/tts".into(),
                    asr_url: asr_url.unwrap_or_else(|| "http://127.0.0.1:6120/v1/asr".into()),
                    sing_url: "http://127.0.0.1:6121/v1/sing".into(),
                    source: format!("file:{filename}"),
                });
            }
        }
    }
    None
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
        return Err(format!("媒体体积 {} 字节超出上限 {max_bytes}", bytes.len()));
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
    let mut reader = image::ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|_| "无法识别图片格式")?;
    if !matches!(
        reader.format(),
        Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP | ImageFormat::Gif)
    ) {
        return Err("图片格式不受支持".into());
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let img = reader
        .decode()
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
        directed_at_self: if explicit_upload {
            1.0
        } else {
            (feat.motion_score * 3.0).clamp(0.0, 0.9) as f32
        },
        directed_at_other: None,
        intensity: intensity as f32,
        salience: salience as f32,
        is_self: false,
        closed_loop: false,
        summary: Some(feat.visual_summary.clone()),
        at_ms,
    }
}

/// 将 Vision Cortex 像素级特征映射为 `#23` 跨模态情绪融合网的 12 维视觉感官特征。
pub fn vision_to_affect_features(
    feat: &VisionFeatures,
    explicit_upload: bool,
) -> VisionAffectFeatures {
    let warm_tone = if feat.dominant_tone.contains("暖") {
        0.88
    } else if feat.dominant_tone.contains("冷") {
        0.18
    } else {
        0.48
    };
    let cool_tone = if feat.dominant_tone.contains("冷") || feat.dominant_tone.contains("暗") {
        0.82
    } else if feat.dominant_tone.contains("暖") {
        0.18
    } else {
        0.45
    };
    let aspect_landscape = if feat.width >= feat.height {
        0.80
    } else {
        0.25
    };
    let night_scene = (1.0 - (feat.mean_luma / 0.35)).clamp(0.0, 1.0);
    let vibrant_color = (feat.mean_saturation * 0.75 + feat.contrast * 0.35).clamp(0.0, 1.0);
    let detail_richness = (feat.edge_density * 4.0).clamp(0.0, 1.0);
    VisionAffectFeatures {
        mean_luma: feat.mean_luma.clamp(0.0, 1.0),
        contrast: (feat.contrast * 2.5).clamp(0.0, 1.0),
        saturation: feat.mean_saturation.clamp(0.0, 1.0),
        edge_density: detail_richness,
        motion_score: feat.motion_score.clamp(0.0, 1.0),
        warm_tone,
        cool_tone,
        explicit_upload: if explicit_upload { 1.0 } else { 0.0 },
        aspect_landscape,
        night_scene,
        vibrant_color,
        detail_richness,
    }
}

/// 纯 Rust WAV DSP 声学韵律提取器（微秒级无外部依赖）：
/// 解析 16-bit PCM WAV（单声道或立体声自动混单），计算响度、能量起伏、过零率、
/// 自相关基频 F0 均值与标准差（80–420Hz）、浊音率、停顿率、音节包络速率与低能量气声疲惫度。
pub fn extract_wav_acoustic_features(wav_bytes: &[u8]) -> AcousticProsodyFeatures {
    if wav_bytes.len() < 44 || &wav_bytes[0..4] != b"RIFF" || &wav_bytes[8..12] != b"WAVE" {
        return AcousticProsodyFeatures::default();
    }

    let mut pos = 12usize;
    let mut channels: u16 = 1;
    let mut sample_rate: u32 = 16_000;
    let mut bits_per_sample: u16 = 16;
    let mut pcm_slice: Option<&[u8]> = None;

    while pos + 8 <= wav_bytes.len() {
        let id = &wav_bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes([
            wav_bytes[pos + 4],
            wav_bytes[pos + 5],
            wav_bytes[pos + 6],
            wav_bytes[pos + 7],
        ]) as usize;
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(chunk_len).min(wav_bytes.len());
        if id == b"fmt " && data_end >= data_start + 16 {
            channels =
                u16::from_le_bytes([wav_bytes[data_start + 2], wav_bytes[data_start + 3]]).max(1);
            sample_rate = u32::from_le_bytes([
                wav_bytes[data_start + 4],
                wav_bytes[data_start + 5],
                wav_bytes[data_start + 6],
                wav_bytes[data_start + 7],
            ])
            .clamp(4_000, 96_000);
            bits_per_sample =
                u16::from_le_bytes([wav_bytes[data_start + 14], wav_bytes[data_start + 15]]);
        } else if id == b"data" {
            pcm_slice = Some(&wav_bytes[data_start..data_end]);
            break;
        }
        let step = 8 + chunk_len + (chunk_len & 1);
        if step == 0 || pos + step <= pos {
            break;
        }
        pos += step;
    }

    let Some(pcm) = pcm_slice else {
        return AcousticProsodyFeatures::default();
    };
    if bits_per_sample != 16 || pcm.len() < 320 {
        return AcousticProsodyFeatures::default();
    }

    let ch = channels as usize;
    let frame_stride = ch * 2;
    let total_samples = (pcm.len() / frame_stride).min(sample_rate as usize * 30);
    if total_samples < 256 {
        return AcousticProsodyFeatures::default();
    }

    let mut samples = Vec::with_capacity(total_samples);
    let mut sum_sq = 0.0_f64;
    let mut peak = 0.0_f64;
    let mut zc_total = 0usize;
    let mut diff_sq = 0.0_f64;
    let mut prev = 0.0_f64;
    for i in 0..total_samples {
        let off = i * frame_stride;
        let mut acc = 0.0_f64;
        for c in 0..ch {
            let s = i16::from_le_bytes([pcm[off + c * 2], pcm[off + c * 2 + 1]]) as f64 / 32_768.0;
            acc += s;
        }
        let x = acc / (ch as f64);
        samples.push(x);
        sum_sq += x * x;
        let ax = x.abs();
        if ax > peak {
            peak = ax;
        }
        if i > 0 {
            if (x >= 0.0) != (prev >= 0.0) {
                zc_total += 1;
            }
            let d = x - prev;
            diff_sq += d * d;
        }
        prev = x;
    }

    let global_rms = (sum_sq / (total_samples as f64)).sqrt();
    let rms_energy = (global_rms / 0.16).clamp(0.0, 1.0);
    let zcr = ((zc_total as f64 / total_samples as f64) / 0.25).clamp(0.0, 1.0);
    let spectral_brightness = ((diff_sq / (sum_sq + 1e-9)).sqrt() / 1.4).clamp(0.0, 1.0);
    let peak_crest = if global_rms > 1e-6 {
        ((peak / global_rms - 1.0) / 8.0).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let duration_sec = total_samples as f64 / (sample_rate as f64);
    let duration_norm = (duration_sec / 12.0).clamp(0.0, 1.0);

    // 25ms 窗 / 15ms 步进，计算帧能量起伏、停顿比例、音节包络峰与自相关 F0
    let win = ((sample_rate as usize * 25) / 1000).max(160);
    let hop = ((sample_rate as usize * 15) / 1000).max(80);
    let lag_min = (sample_rate as usize / 420).max(12);
    let lag_max = (sample_rate as usize / 80).min(win.saturating_sub(8));

    let mut frame_rms = Vec::new();
    let mut f0_vals = Vec::new();
    let mut pause_frames = 0usize;
    let mut voiced_frames = 0usize;
    let mut idx = 0usize;
    while idx + win <= samples.len() {
        let seg = &samples[idx..idx + win];
        let e: f64 = seg.iter().map(|v| v * v).sum::<f64>();
        let r = (e / (win as f64)).sqrt();
        frame_rms.push(r);
        if r < 0.012 {
            pause_frames += 1;
        } else if lag_max > lag_min && e > 1e-6 {
            // 自相关找基频周期（步长 2 提速 2x，仍保持 <1% 精度）
            let mut best_corr = 0.0_f64;
            let mut best_lag = 0usize;
            let mut lag = lag_min;
            while lag <= lag_max {
                let mut num = 0.0;
                let mut e1 = 0.0;
                let mut e2 = 0.0;
                let lim = win - lag;
                let mut j = 0usize;
                while j < lim {
                    let a = seg[j];
                    let b = seg[j + lag];
                    num += a * b;
                    e1 += a * a;
                    e2 += b * b;
                    j += 2;
                }
                let corr = num / ((e1 * e2).sqrt() + 1e-9);
                if corr > best_corr {
                    best_corr = corr;
                    best_lag = lag;
                }
                lag += 1;
            }
            if best_corr >= 0.42 && best_lag > 0 {
                voiced_frames += 1;
                let f0 = sample_rate as f64 / (best_lag as f64);
                f0_vals.push(f0);
            }
        }
        idx += hop;
    }

    let n_frames = frame_rms.len().max(1) as f64;
    let mean_fr = frame_rms.iter().sum::<f64>() / n_frames;
    let std_fr = (frame_rms
        .iter()
        .map(|&r| {
            let d = r - mean_fr;
            d * d
        })
        .sum::<f64>()
        / n_frames)
        .sqrt();
    let energy_std = (std_fr / 0.07).clamp(0.0, 1.0);
    let pause_ratio = (pause_frames as f64 / n_frames).clamp(0.0, 1.0);
    let voiced_ratio = (voiced_frames as f64 / n_frames).clamp(0.0, 1.0);

    // 音节速率：统计显著能量局部峰个数 / 时长
    let mut syl_peaks = 0usize;
    let peak_thresh = (mean_fr * 1.15).max(0.018);
    let mut cooldown = 0usize;
    for i in 1..frame_rms.len().saturating_sub(1) {
        if cooldown > 0 {
            cooldown -= 1;
            continue;
        }
        if frame_rms[i] >= peak_thresh
            && frame_rms[i] >= frame_rms[i - 1]
            && frame_rms[i] > frame_rms[i + 1]
        {
            syl_peaks += 1;
            cooldown = 5; // 至少间隔 ~75ms
        }
    }
    let syllable_rate = ((syl_peaks as f64 / duration_sec.max(0.25)) / 6.5).clamp(0.0, 1.0);

    let (pitch_f0_norm, pitch_f0_std) = if f0_vals.is_empty() {
        (0.35, 0.15)
    } else {
        let m = f0_vals.iter().sum::<f64>() / (f0_vals.len() as f64);
        let s = (f0_vals
            .iter()
            .map(|&v| {
                let d = v - m;
                d * d
            })
            .sum::<f64>()
            / (f0_vals.len() as f64))
            .sqrt();
        (
            ((m - 90.0) / 280.0).clamp(0.0, 1.0),
            (s / 65.0).clamp(0.0, 1.0),
        )
    };

    let breathy_low_energy =
        ((1.0 - rms_energy) * 0.45 + pause_ratio * 0.35 + (1.0 - pitch_f0_std) * 0.20)
            .clamp(0.0, 1.0);

    AcousticProsodyFeatures {
        rms_energy,
        energy_std,
        zcr,
        pitch_f0_norm,
        pitch_f0_std,
        voiced_ratio,
        pause_ratio,
        syllable_rate,
        spectral_brightness,
        peak_crest,
        duration_norm,
        breathy_low_energy,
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
        self.save_with_ext(prefix, now_ms, "jpg", bytes)
    }

    pub fn save_audio(
        &self,
        prefix: &str,
        now_ms: i64,
        ext: &str,
        bytes: &[u8],
    ) -> Result<String, String> {
        let safe_ext = match ext.to_ascii_lowercase().as_str() {
            "wav" => "wav",
            "m4a" => "m4a",
            "mp3" => "mp3",
            "ogg" => "ogg",
            _ => "wav",
        };
        self.save_with_ext(prefix, now_ms, safe_ext, bytes)
    }

    fn save_with_ext(
        &self,
        prefix: &str,
        now_ms: i64,
        ext: &str,
        bytes: &[u8],
    ) -> Result<String, String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("创建媒体目录失败: {e}"))?;
        let safe_prefix: String = prefix
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(16)
            .collect();
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let prefix = if safe_prefix.is_empty() {
            "media"
        } else {
            &safe_prefix
        };
        let filename = loop {
            let seq = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("{prefix}-{now_ms}-{seq}.{ext}");
            match std::fs::File::create_new(self.dir.join(&name)) {
                Ok(mut file) => {
                    if let Err(error) = std::io::Write::write_all(&mut file, bytes) {
                        let _ = self.remove_safe(&name);
                        return Err(format!("写入媒体失败: {error}"));
                    }
                    break name;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("创建媒体失败: {e}")),
            }
        };
        self.prune_old_files();
        Ok(filename)
    }

    pub fn mime_for_filename(filename: &str) -> &'static str {
        let lower = filename.to_ascii_lowercase();
        if lower.ends_with(".wav") {
            "audio/wav"
        } else if lower.ends_with(".m4a") {
            "audio/mp4"
        } else if lower.ends_with(".mp3") {
            "audio/mpeg"
        } else if lower.ends_with(".ogg") {
            "audio/ogg"
        } else if lower.ends_with(".png") {
            "image/png"
        } else {
            "image/jpeg"
        }
    }

    pub fn remove_safe(&self, name: &str) -> std::io::Result<()> {
        Self::check_name(name)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        match std::fs::remove_file(self.dir.join(name)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// 严格校验文件名防路径穿越，读取受管媒体文件字节。
    pub fn read_safe(&self, filename: &str) -> Result<Vec<u8>, String> {
        Self::check_name(filename)?;
        let path = self.dir.join(filename);
        std::fs::read(&path).map_err(|e| format!("读取媒体失败: {e}"))
    }

    fn check_name(filename: &str) -> Result<(), String> {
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
        Ok(())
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
    let resp = req.send().await.map_err(|e| format!("STT 请求失败: {e}"))?;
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

/// 将 16 位单声道小端 PCM 封装为标准 44 字节 RIFF/WAVE（若输入已是 RIFF WAV 则直接解析时长并返回）。
pub fn pcm16_mono_to_wav(raw: &[u8], fallback_sample_rate: u32) -> (Vec<u8>, u32) {
    let rate = fallback_sample_rate.clamp(8_000, 48_000);
    if raw.len() >= 44 && &raw[0..4] == b"RIFF" && &raw[8..12] == b"WAVE" {
        let hdr_rate =
            u32::from_le_bytes([raw[24], raw[25], raw[26], raw[27]]).clamp(8_000, 48_000);
        let channels = u16::from_le_bytes([raw[22], raw[23]]).max(1) as u64;
        let bits = u16::from_le_bytes([raw[34], raw[35]]).max(8) as u64;
        let bytes_per_sec = (hdr_rate as u64) * channels * (bits / 8);
        let data_bytes = raw.len().saturating_sub(44) as u64;
        let dur_ms = (data_bytes * 1000)
            .checked_div(bytes_per_sec)
            .map(|ms| ms.clamp(300, 180_000) as u32)
            .unwrap_or(1500);
        return (raw.to_vec(), dur_ms);
    }

    let data_len = raw.len() as u32;
    let byte_rate = rate * 2;
    let mut wav = Vec::with_capacity(44 + raw.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32.saturating_add(data_len)).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(raw);

    let dur_ms = (((raw.len() as u64) * 1000) / (byte_rate as u64)).clamp(300, 180_000) as u32;
    (wav, dur_ms)
}

/// 调用本地芸汐 TTS（优先 Seed-Audio `6130/v1/tts`，失败自动回退本地 ZipVoice `6120/v1/tts`），
/// 返回标准 WAV 字节、精确时长（毫秒）与所用引擎标识。
pub async fn call_yunxi_tts(
    client: &reqwest::Client,
    cfg: &YunxiSpeechConfig,
    text: &str,
    speed: f64,
) -> Result<(Vec<u8>, u32, String), String> {
    let trimmed: String = text.trim().chars().take(160).collect();
    if trimmed.is_empty() {
        return Err("语音正文为空".into());
    }
    let payload = json!({
        "text": trimmed,
        "sample_rate": 24000,
        "speed": speed.clamp(0.80, 1.25),
    });
    let mut last_err = String::new();
    for (engine, url, timeout_secs) in [
        ("seed-audio", cfg.tts_primary_url.as_str(), 25u64),
        ("zipvoice", cfg.tts_fallback_url.as_str(), 45u64),
    ] {
        let resp = match client
            .post(url)
            .timeout(Duration::from_secs(timeout_secs))
            .json(&payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("{engine} 连接失败: {e}");
                eprintln!("[yunxi-jarvis][tts] warn: engine={engine} url={url} err={e}");
                continue;
            }
        };
        if !resp.status().is_success() {
            let status = resp.status();
            let err_txt = resp.text().await.unwrap_or_default();
            last_err = format!(
                "{engine} 返回 HTTP {status}: {}",
                err_txt.chars().take(120).collect::<String>()
            );
            eprintln!("[yunxi-jarvis][tts] warn: engine={engine} http={status}");
            continue;
        }
        let sample_rate = resp
            .headers()
            .get("x-sample-rate")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(24_000);
        let bytes = match resp.bytes().await {
            Ok(b) if !b.is_empty() => b,
            Ok(_) => {
                last_err = format!("{engine} 返回空音频");
                continue;
            }
            Err(e) => {
                last_err = format!("{engine} 读取音频失败: {e}");
                continue;
            }
        };
        let (wav, dur_ms) = pcm16_mono_to_wav(&bytes, sample_rate);
        return Ok((wav, dur_ms, engine.to_string()));
    }
    Err(if last_err.is_empty() {
        "所有芸汐 TTS 引擎不可用".into()
    } else {
        last_err
    })
}

/// 调用本地芸汐 SenseVoice ASR（`127.0.0.1:6120/v1/asr`，接收单声道 16 位 PCM WAV）。
pub async fn call_yunxi_asr(
    client: &reqwest::Client,
    cfg: &YunxiSpeechConfig,
    wav_bytes: &[u8],
) -> Result<String, String> {
    if wav_bytes.is_empty() {
        return Err("空音频数据".into());
    }
    let resp = client
        .post(&cfg.asr_url)
        .header(reqwest::header::CONTENT_TYPE, "audio/wav")
        .timeout(Duration::from_secs(25))
        .body(wav_bytes.to_vec())
        .send()
        .await
        .map_err(|e| format!("SenseVoice ASR 请求失败: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("SenseVoice ASR 返回 HTTP {status}: {body}"));
    }
    let val: Value = resp
        .json()
        .await
        .map_err(|e| format!("SenseVoice ASR 响应解析失败: {e}"))?;
    Ok(val
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string())
}

/// 调用本地芸汐 PSOLA 歌声合成服务（`127.0.0.1:6121/v1/sing`），返回完整 WAV 字节与时长。
pub async fn call_yunxi_sing(
    client: &reqwest::Client,
    cfg: &YunxiSpeechConfig,
    template: &str,
    lyrics: &str,
) -> Result<(Vec<u8>, u32, String), String> {
    let tpl = match template.trim() {
        "xiaoxingxing" | "liangzhilaohu" | "molihua" | "zichang-qingkuai" | "zichang-manban" => {
            template.trim()
        }
        _ => "zichang-manban",
    };
    let clean_lyrics: String = lyrics
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(40)
        .collect();
    if clean_lyrics.is_empty() {
        return Err("歌词不能为空".into());
    }
    let payload = json!({
        "template": tpl,
        "lyrics": clean_lyrics,
    });
    let resp = client
        .post(&cfg.sing_url)
        .timeout(Duration::from_secs(75))
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("芸汐歌声合成请求失败: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let err_txt = resp.text().await.unwrap_or_default();
        return Err(format!("芸汐歌声合成返回 HTTP {status}: {err_txt}"));
    }
    let sample_rate = resp
        .headers()
        .get("x-sample-rate")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(24_000);
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("读取歌声 WAV 失败: {e}"))?;
    if bytes.is_empty() {
        return Err("歌声服务返回空音频".into());
    }
    let (wav, dur_ms) = pcm16_mono_to_wav(&bytes, sample_rate);
    Ok((wav, dur_ms, tpl.to_string()))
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
    let resp = req.send().await.map_err(|e| format!("TTS 请求失败: {e}"))?;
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
    fn vision_rejects_an_oversized_png_before_resizing() {
        let image = make_solid_png(10, 20, 30, 4097, 1);
        assert!(analyze_and_normalize_image(&image, None, 1024).is_err());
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

        // 验证纯 PCM -> WAV 封装、时长计算与安全音频存取
        let raw_pcm = vec![0u8; 24_000 * 2 * 2]; // 24kHz mono 16-bit = 2 秒
        let (wav, dur_ms) = pcm16_mono_to_wav(&raw_pcm, 24_000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(dur_ms, 2_000);
        let (wav2, dur2) = pcm16_mono_to_wav(&wav, 24_000);
        assert_eq!(wav2.len(), wav.len());
        assert_eq!(dur2, 2_000);

        let audio_name = store.save_audio("voice", 12346, "wav", &wav).unwrap();
        assert!(audio_name.ends_with(".wav"));
        assert_eq!(MediaStore::mime_for_filename(&audio_name), "audio/wav");
        assert_eq!(store.read_safe(&audio_name).unwrap(), wav);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wav_dsp_separates_quiet_paused_voice_from_energetic_high_pitch_voice() {
        let sr = 16_000usize;
        // 1) 低沉疲惫语音：低振幅 135Hz、后半段静默停顿多
        let mut tired_pcm = Vec::with_capacity(sr * 2 * 2);
        for i in 0..(sr * 2) {
            let t = i as f64 / sr as f64;
            let amp = if t < 0.75 { 0.035 } else { 0.0 };
            let sample = (amp * (2.0 * std::f64::consts::PI * 135.0 * t).sin() * 32_767.0) as i16;
            tired_pcm.extend_from_slice(&sample.to_le_bytes());
        }
        let (tired_wav, _) = pcm16_mono_to_wav(&tired_pcm, sr as u32);
        let f_tired = extract_wav_acoustic_features(&tired_wav);

        // 2) 明亮活泼语音：较强振幅 280Hz+音节脉冲起伏、无长停顿
        let mut bright_pcm = Vec::with_capacity(sr * 2 * 2);
        for i in 0..(sr * 2) {
            let t = i as f64 / sr as f64;
            let env = 0.55 + 0.45 * (2.0 * std::f64::consts::PI * 4.5 * t).sin().abs();
            let f0 = 260.0 + 45.0 * (2.0 * std::f64::consts::PI * 2.0 * t).sin();
            let sample =
                (0.28 * env * (2.0 * std::f64::consts::PI * f0 * t).sin() * 32_767.0) as i16;
            bright_pcm.extend_from_slice(&sample.to_le_bytes());
        }
        let (bright_wav, _) = pcm16_mono_to_wav(&bright_pcm, sr as u32);
        let f_bright = extract_wav_acoustic_features(&bright_wav);

        assert!(
            f_tired.rms_energy < f_bright.rms_energy
                && f_tired.pause_ratio > f_bright.pause_ratio
                && f_tired.pitch_f0_norm < f_bright.pitch_f0_norm
                && f_tired.breathy_low_energy > f_bright.breathy_low_energy,
            "tired={f_tired:?}\nbright={f_bright:?}"
        );
    }
}
