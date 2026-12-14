use serde::{Deserialize, Serialize};

/// QQ 实时语音通话的配置。
///
/// 通话依赖仓库之外的 NapCat AV 桥（来电信令 + 隔离的 PulseAudio 设备）与
/// 本机语音服务（ASR + TTS），所以默认关闭：桥或语音服务没装时，打开这个开关
/// 只会让后台每 500 ms 打一次错误日志，不会让机器人变得更好用。
///
/// 两个 HTTP 地址都必须是回环地址：桥的控制接口带着控制 token，语音服务读取
/// 的是通话原声，两者都不应该出现在网络上。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct QqCallConfig {
    /// 是否启用通话链路。
    enabled: bool,
    /// 桥的 HTTP 控制接口。
    bridge_url: String,
    /// 桥的 Token 环境变量名（优先于文件）。
    bridge_token_env: String,
    /// 桥的 Token 文件。
    bridge_token_file: String,
    /// 轮询桥状态的间隔。
    poll_interval_ms: u64,
    /// 单次桥请求超时。
    request_timeout_secs: u64,
    /// 单次通话的硬上限；到点主动挂断，避免桥卡住时通话永远不结束。
    max_call_seconds: u64,
    /// 桥隔离出来的 PulseAudio 服务地址（unix socket）。
    pulse_server: String,
    /// PulseAudio cookie 文件；隔离服务要求客户端带匹配的 cookie。
    pulse_cookie: String,
    /// 采集设备：QQ 把对端声音播到这里。
    capture_device: String,
    /// 播放设备：芸汐的声音写到这里，QQ 把它当麦克风。
    playback_device: String,
    /// 采集采样率。桥的虚拟设备是 48 kHz，但 QQ 通话的语音带宽是 16 kHz。
    capture_sample_rate: u32,
    /// 一帧的长度（毫秒）。VAD 与打断的粒度都由它决定。
    frame_ms: u32,
    /// 句尾静音多少帧算一句话说完。
    end_of_speech_frames: u32,
    /// 连续多少帧有声音算「对方开口」。
    barge_in_speech_frames: u32,
    /// 连续多少帧高能量人声算「可能开口」，触发一次预览识别。
    soft_barge_speech_frames: u32,
    /// 短于这个长度的一段声音直接丢弃（咳嗽、碰麦）。
    min_utterance_ms: u64,
    /// 真正有声音的时长下限。
    min_speech_ms: u64,
    /// 一段话最长多久；超过就强制切断送识别。
    max_utterance_ms: u64,
    /// 语音服务识别地址。
    asr_url: String,
    /// 打断预览识别地址；空字符串表示不启用预览门控。
    asr_preview_url: String,
    /// 语音活动检测地址；空字符串表示不启用 VAD 预筛。
    vad_url: String,
    /// 单次识别超时。
    asr_timeout_secs: u64,
    /// 语音服务合成地址。
    tts_url: String,
    /// 合成请求的采样率提示。实际以响应头 `X-Sample-Rate` 为准。
    tts_sample_rate: u32,
    /// 单次合成超时。
    tts_timeout_secs: u64,
    /// pacat 的播放延迟（毫秒）。越小越跟手，太小会爆音。
    tts_playback_latency_ms: u32,
    /// 接起来的第一句。
    greeting: String,
    /// 不在名单里的来电，播这句然后挂断。
    refuse_message: String,
    /// 允许打进来的人。主管理员永远允许。
    allowed_callers: Vec<i64>,
    /// 一轮电话回复的字数上限；电话里长段落没人听。
    max_reply_chars: usize,
    /// 单轮（识别 → 模型 → 合成开始）的超时；超时就让这轮静默失败。
    reply_timeout_secs: u64,
    /// 播放前是否过电话音效（8 kHz 窄带 + 底噪 + 轻压缩）。
    telephony: bool,
    /// 对方沉默多久后主动出声；空字符串表示不主动出声。
    idle_prompt: String,
    /// 沉默多少秒后触发 [`Self::idle_prompt`]。
    idle_prompt_seconds: u64,
    /// 一通电话里最多主动出声几次。
    idle_prompt_max: u32,
}

impl QqCallConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn bridge_url(&self) -> &str {
        &self.bridge_url
    }

    pub fn bridge_token_env(&self) -> &str {
        &self.bridge_token_env
    }

    pub fn bridge_token_file(&self) -> &str {
        &self.bridge_token_file
    }

    pub fn poll_interval_ms(&self) -> u64 {
        self.poll_interval_ms
    }

    pub fn request_timeout_secs(&self) -> u64 {
        self.request_timeout_secs
    }

    pub fn max_call_seconds(&self) -> u64 {
        self.max_call_seconds
    }

    pub fn pulse_server(&self) -> &str {
        &self.pulse_server
    }

    pub fn pulse_cookie(&self) -> &str {
        &self.pulse_cookie
    }

    pub fn capture_device(&self) -> &str {
        &self.capture_device
    }

    pub fn playback_device(&self) -> &str {
        &self.playback_device
    }

    pub fn capture_sample_rate(&self) -> u32 {
        self.capture_sample_rate
    }

    pub fn frame_ms(&self) -> u32 {
        self.frame_ms
    }

    /// 一帧 PCM 的字节数（单声道 S16LE）。
    pub fn frame_bytes(&self) -> usize {
        (self.capture_sample_rate as usize) * (self.frame_ms as usize) / 1000 * 2
    }

    pub fn end_of_speech_frames(&self) -> u32 {
        self.end_of_speech_frames
    }

    pub fn barge_in_speech_frames(&self) -> u32 {
        self.barge_in_speech_frames
    }

    pub fn soft_barge_speech_frames(&self) -> u32 {
        self.soft_barge_speech_frames
    }

    pub fn min_utterance_ms(&self) -> u64 {
        self.min_utterance_ms
    }

    pub fn min_speech_ms(&self) -> u64 {
        self.min_speech_ms
    }

    pub fn max_utterance_ms(&self) -> u64 {
        self.max_utterance_ms
    }

    pub fn asr_url(&self) -> &str {
        &self.asr_url
    }

    pub fn asr_preview_url(&self) -> &str {
        &self.asr_preview_url
    }

    pub fn vad_url(&self) -> &str {
        &self.vad_url
    }

    pub fn asr_timeout_secs(&self) -> u64 {
        self.asr_timeout_secs
    }

    pub fn tts_url(&self) -> &str {
        &self.tts_url
    }

    pub fn tts_sample_rate(&self) -> u32 {
        self.tts_sample_rate
    }

    pub fn tts_timeout_secs(&self) -> u64 {
        self.tts_timeout_secs
    }

    pub fn tts_playback_latency_ms(&self) -> u32 {
        self.tts_playback_latency_ms
    }

    pub fn greeting(&self) -> &str {
        &self.greeting
    }

    pub fn refuse_message(&self) -> &str {
        &self.refuse_message
    }

    pub fn allowed_callers(&self) -> &[i64] {
        &self.allowed_callers
    }

    pub fn max_reply_chars(&self) -> usize {
        self.max_reply_chars
    }

    pub fn reply_timeout_secs(&self) -> u64 {
        self.reply_timeout_secs
    }

    pub fn telephony(&self) -> bool {
        self.telephony
    }

    pub fn idle_prompt(&self) -> &str {
        &self.idle_prompt
    }

    pub fn idle_prompt_seconds(&self) -> u64 {
        self.idle_prompt_seconds
    }

    pub fn idle_prompt_max(&self) -> u32 {
        self.idle_prompt_max
    }

    /// 这个 QQ 号能不能打进来。主管理员永远可以。
    pub fn caller_allowed(&self, caller: i64, main_admin: Option<i64>) -> bool {
        if main_admin == Some(caller) {
            return true;
        }
        self.allowed_callers.contains(&caller)
    }

    pub(crate) fn validate_asr(&self) -> anyhow::Result<()> {
        require_loopback("qq_call.asr_url", &self.asr_url)?;
        anyhow::ensure!(
            self.asr_timeout_secs > 0,
            "qq_call.asr_timeout_secs 必须大于零"
        );
        Ok(())
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        require_loopback("qq_call.bridge_url", &self.bridge_url)?;
        self.validate_asr()?;
        if !self.asr_preview_url.trim().is_empty() {
            require_loopback("qq_call.asr_preview_url", &self.asr_preview_url)?;
        }
        if !self.vad_url.trim().is_empty() {
            require_loopback("qq_call.vad_url", &self.vad_url)?;
        }
        require_loopback("qq_call.tts_url", &self.tts_url)?;
        let env_name = self.bridge_token_env.trim();
        let env_set = !env_name.is_empty()
            && std::env::var(env_name)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false);
        if !env_set && self.bridge_token_file.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "qq_call 启用时必须让 {} 有值，或配置 bridge_token_file",
                env_name
            ));
        }
        if self.capture_device.trim().is_empty() || self.playback_device.trim().is_empty() {
            return Err(anyhow::anyhow!("qq_call 的采集/播放设备不能为空"));
        }
        if !(8_000..=48_000).contains(&self.capture_sample_rate) {
            return Err(anyhow::anyhow!(
                "qq_call.capture_sample_rate 必须在 8000 到 48000 之间"
            ));
        }
        if !(10..=100).contains(&self.frame_ms) {
            return Err(anyhow::anyhow!("qq_call.frame_ms 必须在 10 到 100 之间"));
        }
        if self.end_of_speech_frames == 0 || self.barge_in_speech_frames == 0 {
            return Err(anyhow::anyhow!(
                "qq_call 的句尾静音帧数与打断帧数必须大于 0"
            ));
        }
        if self.soft_barge_speech_frames == 0
            || self.soft_barge_speech_frames > self.barge_in_speech_frames
        {
            return Err(anyhow::anyhow!(
                "qq_call.soft_barge_speech_frames 必须在 1 到 barge_in_speech_frames 之间"
            ));
        }
        if self.max_utterance_ms < self.min_utterance_ms {
            return Err(anyhow::anyhow!(
                "qq_call.max_utterance_ms 不能小于 min_utterance_ms"
            ));
        }
        if !(1..=600).contains(&self.max_reply_chars) {
            return Err(anyhow::anyhow!(
                "qq_call.max_reply_chars 必须在 1 到 600 之间"
            ));
        }
        if !self.idle_prompt.trim().is_empty() {
            if !(3..=120).contains(&self.idle_prompt_seconds) {
                return Err(anyhow::anyhow!(
                    "qq_call.idle_prompt_seconds 必须在 3 到 120 之间"
                ));
            }
            if self.idle_prompt_max > 10 {
                return Err(anyhow::anyhow!("qq_call.idle_prompt_max 不能超过 10"));
            }
        }
        Ok(())
    }
}

/// 只允许回环地址：桥的 token 与语音服务都不该出网。
fn require_loopback(key: &str, raw: &str) -> anyhow::Result<()> {
    let url = url::Url::parse(raw.trim())
        .map_err(|error| anyhow::anyhow!("{key} 不是合法 URL: {error}"))?;
    if url.scheme() != "http" {
        return Err(anyhow::anyhow!("{key} 只接受 http:// 回环地址"));
    }
    let loopback = matches!(
        url.host_str(),
        Some("127.0.0.1") | Some("localhost") | Some("::1") | Some("[::1]")
    );
    if !loopback {
        return Err(anyhow::anyhow!(
            "{key} 必须指向回环地址（127.0.0.1/localhost）"
        ));
    }
    Ok(())
}

impl Default for QqCallConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bridge_url: "http://127.0.0.1:6110".to_string(),
            bridge_token_env: "KOVI_QQ_CALL_TOKEN".to_string(),
            bridge_token_file: String::new(),
            poll_interval_ms: 500,
            request_timeout_secs: 5,
            max_call_seconds: 1_800,
            pulse_server: String::new(),
            pulse_cookie: String::new(),
            capture_device: "maibot_qq_speaker.monitor".to_string(),
            playback_device: "maibot_qq_mic".to_string(),
            capture_sample_rate: 16_000,
            frame_ms: 30,
            // 12 帧 = 360 ms：比以前 1.2 s 的尾静音快得多，电话里不会「反应慢半拍」。
            end_of_speech_frames: 12,
            // 40 帧 = 1.2 秒：比 maibot-qq-voice-call 的 18 帧更保守。
            // 540 ms 仍会被“嗯/哎/对”这类接话截停；再叠加 4 dB 余量，
            // 只有持续、清楚的人声才算插话。
            barge_in_speech_frames: 40,
            // 10 帧 = 300 ms：先在这里做一次预览识别，是「嗯」还是「你说」，
            // 不必等满 1.2 秒的硬打断。
            soft_barge_speech_frames: 10,
            min_utterance_ms: 300,
            min_speech_ms: 180,
            max_utterance_ms: 30_000,
            asr_url: "http://127.0.0.1:6120/v1/asr".to_string(),
            // 默认关闭：短窗口上 SenseVoice 不稳定，提前停容易误伤；
            // 需要时显式填 http://127.0.0.1:6120/v1/asr/preview。
            asr_preview_url: String::new(),
            vad_url: "http://127.0.0.1:6120/v1/vad".to_string(),
            asr_timeout_secs: 10,
            tts_url: "http://127.0.0.1:6120/v1/tts".to_string(),
            tts_sample_rate: 24_000,
            tts_timeout_secs: 20,
            tts_playback_latency_ms: 60,
            greeting: "喂，我在的，怎么啦？".to_string(),
            refuse_message: "现在不方便接电话，回头我打给你。".to_string(),
            allowed_callers: Vec::new(),
            max_reply_chars: 120,
            reply_timeout_secs: 30,
            // 默认开：24 kHz 的清晰合成音直接进麦克风，听起来像在念稿。
            telephony: true,
            idle_prompt: "喂？还在吗？".to_string(),
            idle_prompt_seconds: 8,
            idle_prompt_max: 2,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::QqCallConfig;

    #[test]
    fn defaults_are_disabled_and_valid() {
        let config = QqCallConfig::default();
        assert!(!config.enabled());
        assert!(config.validate().is_ok());
        assert_eq!(config.frame_bytes(), 960);
    }

    #[test]
    fn disabled_configuration_skips_validation() {
        let config = QqCallConfig {
            enabled: false,
            bridge_url: "http://example.com:6110".to_string(),
            ..QqCallConfig::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn enabled_requires_loopback_and_token() {
        let enabled = QqCallConfig {
            enabled: true,
            ..QqCallConfig::default()
        };
        assert!(enabled.validate().is_err(), "没配 token 就该拒绝启动");

        let with_token = QqCallConfig {
            enabled: true,
            bridge_token_file: "/tmp/qq-call.token".to_string(),
            ..QqCallConfig::default()
        };
        assert!(with_token.validate().is_ok());

        let remote = QqCallConfig {
            bridge_url: "http://10.0.0.5:6110".to_string(),
            ..with_token.clone()
        };
        assert!(remote.validate().is_err(), "桥不能出网");
    }

    #[test]
    fn caller_allowlist_always_includes_main_admin() {
        let config = QqCallConfig {
            allowed_callers: vec![42],
            ..QqCallConfig::default()
        };
        assert!(config.caller_allowed(42, Some(7)));
        assert!(config.caller_allowed(7, Some(7)));
        assert!(!config.caller_allowed(9, Some(7)));
        assert!(!config.caller_allowed(9, None));
    }

    #[test]
    fn telephony_and_idle_prompt_defaults_are_on() {
        let config = QqCallConfig::default();
        assert!(config.telephony(), "电话音效默认开");
        assert!(
            config.asr_preview_url().is_empty(),
            "预览门控默认关：短窗口识别不可靠"
        );
        assert!(!config.idle_prompt().is_empty());
        assert!(config.idle_prompt_seconds() >= 3);
        assert!(config.idle_prompt_max() >= 1);
    }

    #[test]
    fn idle_prompt_range_is_validated() {
        let base = QqCallConfig {
            enabled: true,
            bridge_token_file: "/tmp/qq-call.token".to_string(),
            ..QqCallConfig::default()
        };

        let too_soon = QqCallConfig {
            idle_prompt_seconds: 1,
            ..base.clone()
        };
        assert!(too_soon.validate().is_err(), "间隔过短应被拒绝");

        let too_many = QqCallConfig {
            idle_prompt_max: 11,
            ..base.clone()
        };
        assert!(too_many.validate().is_err(), "次数上限过大应被拒绝");

        let disabled = QqCallConfig {
            idle_prompt: String::new(),
            idle_prompt_seconds: 1,
            ..base
        };
        assert!(disabled.validate().is_ok(), "关掉冷场后不该再校验间隔");
    }
}
