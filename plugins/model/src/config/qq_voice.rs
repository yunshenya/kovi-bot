use serde::{Deserialize, Serialize};

/// QQ 语音条的收发配置。
///
/// 复用车机上的本机 TTS（只监听回环），把模型决定用语音说出来的话合成成音频，
/// 再交给 NapCat 以 QQ 语音消息发出。默认关闭。
///
/// 机器人写文件、NapCat 读文件——两者常常不在同一个文件系统命名空间里（我们的
/// 部署里 NapCat 跑在容器内），所以 `staging_dir` 与 `napcat_staging_dir` 是同一
/// 个目录在两个视角下的路径。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct QqVoiceConfig {
    /// 是否允许芸汐发语音消息。
    enabled: bool,
    /// 转写允许会话里的新语音。旧配置跟随语音条开关，也可独立启用。
    transcribe_incoming: Option<bool>,
    /// 本机语音服务的合成接口；必须是回环地址。
    tts_url: String,
    /// 单次合成超时秒数。
    tts_timeout_secs: u64,
    /// 请求的合成采样率；实际以响应头 `X-Sample-Rate` 为准。
    sample_rate: u32,
    /// 单条语音的最大字数，超过会被截断，避免合成出几十秒的音频。
    max_chars: usize,
    /// ZipVoice 的生成步数。语音消息不赶时间，默认 4 步（通话用 2 步）。
    num_steps: u32,
    /// 句末停顿（毫秒）。语音消息可以比通话更从容。
    pause_ms: u32,
    /// 逗号后的停顿（毫秒）。
    clause_pause_ms: u32,
    /// 机器人写入音频文件的目录（宿主机路径）。
    staging_dir: String,
    /// 同一个目录在 NapCat 侧看到的路径。非容器部署时两个路径填成一样即可。
    napcat_staging_dir: String,
    /// 音频文件保留数量上限；超出后按时间清理最旧的。
    keep_files: usize,
}

impl QqVoiceConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn transcribe_incoming(&self) -> bool {
        self.transcribe_incoming.unwrap_or(self.enabled)
    }

    pub fn tts_url(&self) -> &str {
        &self.tts_url
    }

    pub fn tts_timeout_secs(&self) -> u64 {
        self.tts_timeout_secs
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn max_chars(&self) -> usize {
        self.max_chars
    }

    pub fn num_steps(&self) -> u32 {
        self.num_steps
    }

    pub fn pause_ms(&self) -> u32 {
        self.pause_ms
    }

    pub fn clause_pause_ms(&self) -> u32 {
        self.clause_pause_ms
    }

    pub fn staging_dir(&self) -> &str {
        &self.staging_dir
    }

    pub fn napcat_staging_dir(&self) -> &str {
        &self.napcat_staging_dir
    }

    pub fn keep_files(&self) -> usize {
        self.keep_files
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let url = url::Url::parse(self.tts_url.trim())
            .map_err(|error| anyhow::anyhow!("qq_voice.tts_url 不是合法 URL: {error}"))?;
        let loopback = matches!(
            url.host_str(),
            Some("127.0.0.1") | Some("localhost") | Some("::1") | Some("[::1]")
        );
        if url.scheme() != "http" || !loopback {
            return Err(anyhow::anyhow!(
                "qq_voice.tts_url 必须是回环地址的 http 地址（127.0.0.1、localhost 或 [::1]）"
            ));
        }
        if self.staging_dir.trim().is_empty() || self.napcat_staging_dir.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "qq_voice 启用时必须同时配置 staging_dir 与 napcat_staging_dir"
            ));
        }
        if self.tts_timeout_secs == 0 || self.tts_timeout_secs > 120 {
            return Err(anyhow::anyhow!(
                "qq_voice.tts_timeout_secs 必须在 1 到 120 秒之间"
            ));
        }
        if !(8_000..=48_000).contains(&self.sample_rate) {
            return Err(anyhow::anyhow!(
                "qq_voice.sample_rate 必须在 8000 到 48000 之间"
            ));
        }
        if self.max_chars == 0 || self.max_chars > 300 {
            return Err(anyhow::anyhow!("qq_voice.max_chars 必须在 1 到 300 之间"));
        }
        if !(1..=16).contains(&self.num_steps) {
            return Err(anyhow::anyhow!("qq_voice.num_steps 必须在 1 到 16 之间"));
        }
        if self.pause_ms > 1_000 || self.clause_pause_ms > 1_000 {
            return Err(anyhow::anyhow!(
                "qq_voice.pause_ms / clause_pause_ms 必须在 0 到 1000 之间"
            ));
        }
        if self.keep_files == 0 || self.keep_files > 1_000 {
            return Err(anyhow::anyhow!("qq_voice.keep_files 必须在 1 到 1000 之间"));
        }
        Ok(())
    }
}

impl Default for QqVoiceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            transcribe_incoming: None,
            tts_url: "http://127.0.0.1:6120/v1/tts".to_string(),
            tts_timeout_secs: 20,
            sample_rate: 24_000,
            max_chars: 150,
            num_steps: 4,
            pause_ms: 250,
            clause_pause_ms: 120,
            staging_dir: String::new(),
            napcat_staging_dir: String::new(),
            keep_files: 32,
        }
    }
}

#[cfg(test)]
impl QqVoiceConfig {
    /// 测试里只关心两个路径；其余字段用默认值。
    pub(crate) fn with_staging_dirs(staging: &str, napcat: &str) -> Self {
        Self {
            staging_dir: staging.to_string(),
            napcat_staging_dir: napcat.to_string(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::QqVoiceConfig;

    #[test]
    fn defaults_are_disabled_and_valid() {
        let config = QqVoiceConfig::default();
        assert!(!config.enabled());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn enabled_requires_loopback_and_staging_paths() {
        let missing_paths = QqVoiceConfig {
            enabled: true,
            ..QqVoiceConfig::default()
        };
        assert!(missing_paths.validate().is_err());

        let ready = QqVoiceConfig {
            enabled: true,
            staging_dir: "/tmp/voice-stage".to_string(),
            napcat_staging_dir: "/app/qq-call/voice-stage".to_string(),
            ..QqVoiceConfig::default()
        };
        assert!(ready.validate().is_ok());

        let remote = QqVoiceConfig {
            tts_url: "http://10.0.0.5:6120/v1/tts".to_string(),
            ..ready.clone()
        };
        assert!(remote.validate().is_err(), "TTS 不能出网");
    }
}
