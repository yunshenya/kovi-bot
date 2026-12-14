//! 本机语音服务客户端（ASR + TTS）。
//!
//! 通话和 QQ 语音条的收发共用本机语音服务。
//!
//! 识别与合成都在服务器上的一个常驻本地服务里完成，机器人只按 HTTP 调用它。
//! 这样做的原因：中文流式 ASR/TTS 的实际实现是 ONNX 运行时加模型文件，
//! 把它们链接进机器人二进制会让 CI 构建多出一整套原生依赖；而独立服务可以
//! 单独升级模型、单独限制内存，也不会在通话以外占用机器人进程的资源。
//!
//! 约定的最小协议（服务端实现见 `tools/speech-service`）：
//!
//! - `POST <asr_url>`：请求体是带采样率的单声道 S16LE WAV，返回
//!   `{"text": "..."}`；
//! - `POST <tts_url>`：请求体是 `{"text": "..."}`，响应体是单声道 S16LE
//!   裸 PCM，采样率由响应头 `X-Sample-Rate` 给出，边合成边下发。
//!
//! 两个地址都必须是回环地址（配置层已经强制），服务不对外暴露。

use crate::config::QqCallConfig;
use serde::Deserialize;
use std::time::Duration;

/// 单次识别最多接受的字数，防止异常服务把超长文本灌进对话。
const MAX_TRANSCRIPT_CHARS: usize = 2_000;

pub(crate) struct SpeechClient {
    http: reqwest::Client,
    asr_url: String,
    asr_preview_url: String,
    vad_url: String,
    tts_url: String,
    tts_sample_rate: u32,
    asr_timeout: Duration,
    tts_timeout: Duration,
    /// 语音消息的高质量参数；通话保持 None/false，用服务端默认（2 步）。
    tts_num_steps: Option<u32>,
    tts_quality: bool,
    tts_pause_ms: Option<u32>,
    tts_clause_pause_ms: Option<u32>,
}

impl SpeechClient {
    /// 只用于合成（发语音消息）的客户端：不配置 ASR。
    pub(crate) fn for_tts_only(
        tts_url: &str,
        tts_timeout_secs: u64,
        tts_sample_rate: u32,
        num_steps: u32,
        pause_ms: u32,
        clause_pause_ms: u32,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(tts_timeout_secs.max(1)))
            .build()
            .map_err(|error| anyhow::anyhow!("无法创建语音服务 HTTP 客户端: {error}"))?;
        Ok(Self {
            http,
            asr_url: String::new(),
            asr_preview_url: String::new(),
            vad_url: String::new(),
            tts_url: tts_url.to_owned(),
            tts_sample_rate,
            asr_timeout: Duration::from_secs(tts_timeout_secs.max(1)),
            tts_timeout: Duration::from_secs(tts_timeout_secs.max(1)),
            tts_num_steps: Some(num_steps),
            tts_quality: true,
            tts_pause_ms: Some(pause_ms),
            tts_clause_pause_ms: Some(clause_pause_ms),
        })
    }

    pub(crate) fn new(config: &QqCallConfig) -> anyhow::Result<Self> {
        config.validate_asr()?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(config.tts_timeout_secs().max(1)))
            .build()
            .map_err(|error| anyhow::anyhow!("无法创建语音服务 HTTP 客户端: {error}"))?;
        Ok(Self {
            http,
            asr_url: config.asr_url().to_owned(),
            asr_preview_url: config.asr_preview_url().to_owned(),
            vad_url: config.vad_url().to_owned(),
            tts_url: config.tts_url().to_owned(),
            tts_sample_rate: config.tts_sample_rate(),
            asr_timeout: Duration::from_secs(config.asr_timeout_secs()),
            tts_timeout: Duration::from_secs(config.tts_timeout_secs()),
            tts_num_steps: None,
            tts_quality: false,
            tts_pause_ms: None,
            tts_clause_pause_ms: None,
        })
    }

    /// 服务健康检查（`GET /healthz`），只用于 `#通话状态` 这类诊断。
    ///
    /// 服务在模型没加载起来时返回 503，这里如实地把它当成失败上报。
    pub(crate) async fn health(&self) -> anyhow::Result<()> {
        let Some(url) = health_url(&self.asr_url).or_else(|| health_url(&self.tts_url)) else {
            return Err(anyhow::anyhow!("语音服务地址不是合法的 http 地址"));
        };
        let response = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("请求 {url} 失败: {error}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow::anyhow!("{url} 返回 HTTP {}", status.as_u16()));
        }
        Ok(())
    }

    /// 识别一段完整语音。`pcm` 是单声道 S16LE 裸 PCM。
    pub(crate) async fn transcribe(&self, pcm: &[u8], sample_rate: u32) -> anyhow::Result<String> {
        if pcm.is_empty() {
            return Ok(String::new());
        }
        let body = pcm_to_wav(pcm, sample_rate);
        let response = self
            .http
            .post(&self.asr_url)
            .header(reqwest::header::CONTENT_TYPE, "audio/wav")
            .timeout(self.asr_timeout)
            .body(body)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("语音识别请求失败: {error}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow::anyhow!("语音识别返回 HTTP {}", status.as_u16()));
        }
        let payload: AsrResponse = response
            .json()
            .await
            .map_err(|error| anyhow::anyhow!("语音识别返回了非法 JSON: {error}"))?;
        let text = payload.text.trim();
        if text.chars().count() > MAX_TRANSCRIPT_CHARS {
            return Err(anyhow::anyhow!("语音识别结果异常长，已丢弃"));
        }
        Ok(text.to_owned())
    }

    /// 打断门控的预览识别：只发最近一段音频，要的是「有没有说出实词」，
    /// 不是最终转写。超时比正式识别短得多——慢了就失去抢先打断的意义。
    pub(crate) async fn preview(&self, pcm: &[u8], sample_rate: u32) -> anyhow::Result<String> {
        if self.asr_preview_url.is_empty() || pcm.is_empty() {
            return Ok(String::new());
        }
        let body = pcm_to_wav(pcm, sample_rate);
        let response = self
            .http
            .post(&self.asr_preview_url)
            .header(reqwest::header::CONTENT_TYPE, "audio/wav")
            .timeout(self.asr_timeout.min(Duration::from_millis(1_200)))
            .body(body)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("预览识别请求失败: {error}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow::anyhow!("预览识别返回 HTTP {}", status.as_u16()));
        }
        let payload: AsrResponse = response
            .json()
            .await
            .map_err(|error| anyhow::anyhow!("预览识别返回了非法 JSON: {error}"))?;
        Ok(payload.text.trim().to_owned())
    }

    /// 整段语音活动检测：这段音频里到底有没有人声。
    ///
    /// 只做预筛，不参与实时判定——服务不可用时返回 `Ok(true)`（放行），
    /// 不能因为过滤器挂了就听不见人。
    pub(crate) async fn vad(&self, pcm: &[u8], sample_rate: u32) -> anyhow::Result<bool> {
        if self.vad_url.is_empty() || pcm.is_empty() {
            return Ok(true);
        }
        let body = pcm_to_wav(pcm, sample_rate);
        let response = self
            .http
            .post(&self.vad_url)
            .header(reqwest::header::CONTENT_TYPE, "audio/wav")
            .timeout(Duration::from_millis(800))
            .body(body)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("VAD 请求失败: {error}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow::anyhow!("VAD 返回 HTTP {}", status.as_u16()));
        }
        let payload: VadResponse = response
            .json()
            .await
            .map_err(|error| anyhow::anyhow!("VAD 返回了非法 JSON: {error}"))?;
        Ok(payload.speech)
    }

    /// 开始合成一句话，返回可以逐块读取的流。
    ///
    /// 回环侧车偶发占满（ASR 与 TTS 各一把锁、ONNX 线程有限）时，首包会拖过
    /// 客户端超时，表现为"error sending request"。重试两三次通常就能等到空闲；
    /// 2026-10-17 线上通话开场白整句超时后对端全程听不见，就是这一类。
    pub(crate) async fn synthesize(&self, text: &str) -> anyhow::Result<SpeechStream> {
        const ATTEMPTS: u32 = 3;
        let mut last_error = None;
        for attempt in 1..=ATTEMPTS {
            match self.synthesize_once(text).await {
                Ok(stream) => return Ok(stream),
                Err(error) => {
                    let retryable = error.to_string().contains("语音合成请求失败");
                    last_error = Some(error);
                    if !retryable || attempt == ATTEMPTS {
                        break;
                    }
                    let backoff_ms = 150 * u64::from(attempt);
                    kovi::tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                }
            }
        }
        Err(last_error.expect("至少试过一次"))
    }

    async fn synthesize_once(&self, text: &str) -> anyhow::Result<SpeechStream> {
        let mut body = serde_json::json!({
            "text": text,
            "sample_rate": self.tts_sample_rate,
        });
        if let Some(object) = body.as_object_mut() {
            if let Some(steps) = self.tts_num_steps {
                object.insert("num_steps".into(), serde_json::json!(steps));
            }
            if self.tts_quality {
                object.insert("quality".into(), serde_json::json!(true));
            }
            if let Some(pause) = self.tts_pause_ms {
                object.insert("pause_ms".into(), serde_json::json!(pause));
            }
            if let Some(pause) = self.tts_clause_pause_ms {
                object.insert("clause_pause_ms".into(), serde_json::json!(pause));
            }
        }
        let response = self
            .http
            .post(&self.tts_url)
            .json(&body)
            .timeout(self.tts_timeout)
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("语音合成请求失败: {error}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(anyhow::anyhow!("语音合成返回 HTTP {}", status.as_u16()));
        }
        // 只接受配置校验过的同一区间（8k..=48k）。这个头会被下游当作"每秒多少采样"
        // 直接用：上界失守会让 `sample_rate * 2 * MAX_VOICE_SECONDS` 的截断长度涨到
        // GB 级，60 秒上限形同虚设；再大一点 `sample_rate * 2` 还会溢出 u32。
        // 侧车是回环上的另一个进程，它的输出不能当作可信输入。
        let sample_rate = response
            .headers()
            .get("x-sample-rate")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u32>().ok())
            .filter(|rate| (8_000..=48_000).contains(rate))
            .unwrap_or(self.tts_sample_rate);
        Ok(SpeechStream {
            response,
            sample_rate,
        })
    }
}

/// 合成结果流。逐块读取可以做到"合成一句、播出半句"。
pub(crate) struct SpeechStream {
    response: reqwest::Response,
    sample_rate: u32,
}

impl SpeechStream {
    /// 服务实际使用的输出采样率。
    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// 读取下一块 PCM；返回 `None` 表示合成结束。
    pub(crate) async fn next_chunk(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        // `chunk()` 不需要 reqwest 的 stream feature，且天然按网络到达顺序
        // 返回，正是流式播放想要的语义。
        match self.response.chunk().await {
            Ok(Some(chunk)) => Ok(Some(chunk.to_vec())),
            Ok(None) => Ok(None),
            Err(error) => Err(anyhow::anyhow!("读取合成音频失败: {error}")),
        }
    }
}

#[derive(Debug, Deserialize)]
struct VadResponse {
    #[serde(default)]
    speech: bool,
}

#[derive(Debug, Deserialize)]
struct AsrResponse {
    #[serde(default)]
    text: String,
}

/// 从语音服务的端点推导 `/healthz` 地址：只保留 scheme 与 authority。
fn health_url(endpoint: &str) -> Option<String> {
    let (scheme, rest) = endpoint.trim().split_once("://")?;
    let authority = rest.split('/').next()?;
    (!scheme.is_empty() && !authority.is_empty()).then(|| format!("{scheme}://{authority}/healthz"))
}

/// 给裸 PCM 套一个最小 WAV 头（单声道、16 位）。
pub(crate) fn pcm_to_wav(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let byte_rate = sample_rate * 2;
    let mut wav = Vec::with_capacity(pcm.len() + 44);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

#[cfg(test)]
mod tests {
    use super::{health_url, pcm_to_wav};

    #[test]
    fn health_url_keeps_only_scheme_and_authority() {
        assert_eq!(
            health_url("http://127.0.0.1:6120/v1/asr").as_deref(),
            Some("http://127.0.0.1:6120/healthz")
        );
        assert_eq!(
            health_url(" http://127.0.0.1:6120/v1/tts ").as_deref(),
            Some("http://127.0.0.1:6120/healthz")
        );
        assert_eq!(
            health_url("http://127.0.0.1:6120").as_deref(),
            Some("http://127.0.0.1:6120/healthz")
        );
        assert_eq!(health_url(""), None);
        assert_eq!(health_url("127.0.0.1:6120/v1/asr"), None);
    }

    #[test]
    fn wav_header_describes_mono_s16_pcm() {
        let pcm = vec![0_u8; 320];
        let wav = pcm_to_wav(&pcm, 16_000);
        assert_eq!(wav.len(), 44 + pcm.len());
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes([wav[4], wav[5], wav[6], wav[7]]),
            36 + 320
        );
        assert_eq!(u16::from_le_bytes([wav[20], wav[21]]), 1);
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1);
        assert_eq!(
            u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]),
            16_000
        );
        assert_eq!(
            u32::from_le_bytes([wav[28], wav[29], wav[30], wav[31]]),
            32_000
        );
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16);
        assert_eq!(
            u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]),
            320
        );
    }
}
