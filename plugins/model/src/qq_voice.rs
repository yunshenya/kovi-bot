//! 把一段话变成 QQ 语音消息。
//!
//! 语音是表达方式，不是新内容：合成或落盘任何一步失败都返回错误，让模型改用它
//! 已经在写的文字回复，而不是把回复弄丢。
//!
//! NapCat 常常与机器人不在同一个文件系统命名空间里（部署里 NapCat 跑在容器内），
//! 所以音频写进一个双方共享的暂存目录，发送时给它 NapCat 视角下的路径。

use crate::config::QqVoiceConfig;
use crate::speech::{SpeechClient, pcm_to_wav};
use kovi::Message;
use kovi::bot::message::Segment;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};
use tracing::{info, warn};

/// 单条语音的时长上限（秒）。超长文本截断，避免发出几十秒的语音。
const MAX_VOICE_SECONDS: usize = 60;

/// 合成一句话并做成可以直接交给 OneBot 的语音消息。
///
/// 失败时返回人类可读的原因；调用方应当回退成文字发送。
pub(crate) async fn build_message(text: &str) -> Result<Message, String> {
    let config = crate::config::get().qq_voice().clone();
    if !config.enabled() {
        return Err("语音消息未启用（qq_voice.enabled = false）".to_string());
    }
    let spoken = truncate_chars(text.trim(), config.max_chars());
    if spoken.is_empty() {
        return Err("没有可合成的内容".to_string());
    }
    let started = Instant::now();

    let client = SpeechClient::for_tts_only(
        config.tts_url(),
        config.tts_timeout_secs(),
        config.sample_rate(),
        config.num_steps(),
        config.pause_ms(),
        config.clause_pause_ms(),
    )
    .map_err(|error| format!("语音客户端创建失败: {error}"))?;
    let mut stream = client
        .synthesize(&spoken)
        .await
        .map_err(|error| format!("语音合成失败: {error}"))?;
    let sample_rate = stream.sample_rate().max(8_000);
    let max_bytes = sample_rate as usize * 2 * MAX_VOICE_SECONDS;
    let mut pcm = Vec::new();
    loop {
        match stream.next_chunk().await {
            Ok(Some(chunk)) => {
                pcm.extend_from_slice(&chunk);
                if pcm.len() >= max_bytes {
                    pcm.truncate(max_bytes);
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => return Err(format!("读取合成音频失败: {error}")),
        }
    }
    if pcm.is_empty() {
        return Err("语音合成为空".to_string());
    }

    let path = write_staged_wav(&config, &pcm, sample_rate)?;
    let napcat_path = napcat_path(&config, &path)?;
    info!(
        "语音消息已生成: {} 字, {:.1} 秒, {} Hz, {} 步, 耗时 {} ms",
        spoken.chars().count(),
        pcm.len() as f32 / 2.0 / sample_rate as f32,
        sample_rate,
        config.num_steps(),
        started.elapsed().as_millis()
    );
    Ok(Message::from(vec![Segment::new(
        "record",
        json!({ "file": format!("file://{napcat_path}") }),
    )]))
}

/// 把 PCM 写成 WAV 落到暂存目录，并清理超出保留数量的旧文件。
fn write_staged_wav(
    config: &QqVoiceConfig,
    pcm: &[u8],
    sample_rate: u32,
) -> Result<PathBuf, String> {
    let dir = PathBuf::from(config.staging_dir());
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("无法创建语音暂存目录 {}: {error}", dir.display()))?;
    let path = dir.join(format!("voice-{}.wav", uuid::Uuid::new_v4()));
    std::fs::write(&path, pcm_to_wav(pcm, sample_rate))
        .map_err(|error| format!("写入语音文件失败 {}: {error}", path.display()))?;
    prune_staged_files(&dir, config.keep_files());
    Ok(path)
}

/// 只保留最新的 `keep` 个 WAV；清理失败只告警，不影响本条发送。
fn prune_staged_files(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("wav") {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by_key(|(modified, _)| *modified);
    let remove = files.len() - keep;
    for (_, path) in files.into_iter().take(remove) {
        if let Err(error) = std::fs::remove_file(&path) {
            warn!("清理旧语音文件失败 {}: {error}", path.display());
        }
    }
}

fn napcat_path(config: &QqVoiceConfig, host_path: &Path) -> Result<String, String> {
    let name = host_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "语音文件名非法".to_string())?;
    let base = config.napcat_staging_dir().trim_end_matches('/');
    if base.is_empty() {
        return Err("qq_voice.napcat_staging_dir 为空".to_string());
    }
    Ok(format!("{base}/{name}"))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::{napcat_path, truncate_chars};
    use crate::config::QqVoiceConfig;
    use std::path::Path;

    #[test]
    fn truncate_keeps_utf8_whole() {
        assert_eq!(truncate_chars("你好呀", 2), "你好");
        assert_eq!(truncate_chars("你好呀", 9), "你好呀");
    }

    #[test]
    fn napcat_path_joins_without_double_slash() {
        let config = QqVoiceConfig::with_staging_dirs("/tmp/stage", "/app/qq-call/voice-stage/");
        let path = Path::new("/tmp/stage/voice-1.wav");
        assert_eq!(
            napcat_path(&config, path).unwrap(),
            "/app/qq-call/voice-stage/voice-1.wav"
        );
    }
}
