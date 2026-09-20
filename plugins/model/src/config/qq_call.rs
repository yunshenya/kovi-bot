use serde::{Deserialize, Serialize};

/// QQ 实时语音通话配置。
///
/// 通话媒体链路完全由服务器上的 NapCat AV 桥负责（来电信令、自动接听、
/// PulseAudio 虚拟声卡）；本插件只做三件事：轮询桥的通话状态、对
/// PulseAudio 设备收发 PCM、调用本机语音服务做 ASR/TTS。默认关闭，
/// 未配置时不影响任何现有链路。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct QqCallConfig {
    /// 是否启用 QQ 语音通话。
    enabled: bool,
    /// NapCat AV 桥控制接口地址。只允许回环地址。
    bridge_url: String,
    /// 桥接 Bearer Token 的环境变量名；优先级高于 `bridge_token_file`。
    bridge_token_env: String,
    /// 桥接 Bearer Token 文件路径（安装器生成的 0600 文件）。
    bridge_token_file: String,
    /// 通话状态轮询间隔毫秒数。
    poll_interval_ms: u64,
    /// 单次桥接请求超时秒数。
    request_timeout_secs: u64,
    /// 单次通话最长秒数；超过后主动收尾并拒绝继续播放。
    max_call_seconds: u64,
    /// 桥接隔离 PulseAudio 服务地址，例如
    /// `unix:/home/ubuntu/maibot-qq-voice-call/runtime/pulse/native`。
    pulse_server: String,
    /// 访问隔离 PulseAudio 所需的 cookie 文件。
    ///
    /// 桥的 PulseAudio 配置里虽然写了 `auth-anonymous=1`，但实测该选项在
    /// 常见版本上并不生效：客户端必须携带与服务端一致的 cookie。容器里的
    /// QQ/AV Host 以 root 运行本就免认证，而机器人以普通用户运行时必须显式
    /// 指定 cookie，否则会被服务端以 "invalid authentication data" 拒绝。
    /// 安装脚本会把服务端 cookie 同步到共享目录，这里填它的路径即可。
    pulse_cookie: String,
    /// 对端声音的采集设备（桥的 speaker sink 的 monitor）。
    capture_device: String,
    /// 芸汐声音的播放设备（桥的虚拟麦克风 sink）。
    playback_device: String,
    /// 采集采样率，必须与桥的 ASR 输入约定一致。
    capture_sample_rate: u32,
    /// 语音活动检测帧长毫秒数。
    frame_ms: u32,
    /// 判定说完所需的静音帧数。
    end_of_speech_frames: u32,
    /// 判定对方插话所需的语音帧数。
    barge_in_speech_frames: u32,
    /// 最短语音片段毫秒数，短于该长度的片段直接丢弃。
    min_utterance_ms: u64,
    /// 片段内最短有效语音毫秒数。
    min_speech_ms: u64,
    /// 单段语音最长毫秒数，超过后强制切段。
    max_utterance_ms: u64,
    /// 本机语音服务的识别接口。
    asr_url: String,
    /// 单次识别超时秒数。
    asr_timeout_secs: u64,
    /// 本机语音服务的合成接口。
    tts_url: String,
    /// 合成输出采样率。
    tts_sample_rate: u32,
    /// 合成首包等待超时秒数。
    tts_timeout_secs: u64,
    /// PulseAudio 播放缓冲毫秒数，过低会卡顿。
    tts_playback_latency_ms: u32,
    /// 电话回复的**单段**最大字数，超过会截断后再送给 TTS。
    ///
    /// 默认 120（曾经是 40）：40 字只够一句，对方让她"一直说"时她讲两句就被截断，
    /// 怎么都连不起来。日常回话仍然由提示词压在一两句，这个值只是安全上限。
    max_reply_chars: usize,
    /// 通话内保留的历史轮数。
    history_turns: usize,
    /// 没有上下文时的固定接通问候语。
    greeting: String,
    /// 电话模式系统提示，留空时使用内置默认。
    system_prompt: String,
    /// 允许来电的 QQ 号白名单；为空时只允许主管理员来电。
    allowed_callers: Vec<i64>,
    /// 来电者不在白名单时播报的一句婉拒；留空表示直接静音不回应。
    ///
    /// 这句婉拒在来电者不在有效授权名单里时播报（默认行为：接通后婉拒）。
    refuse_message: String,
    /// 是否让桥在接听前按名单拦截（默认关闭＝保持"接通后婉拒"的原有行为）。
    ///
    /// 打开后：名单外的来电**根本不会被接通**，让铃声自然结束。这是为了绕开
    /// "客户端无法挂断、接通后通话一直留在 connected"的问题，但会改变来电者
    /// 听到的结果（从一句婉拒变成无人接听），所以默认关闭，由部署者决定。
    caller_allowlist_enabled: bool,
    /// 机器人写给桥的"有效通话授权"名单文件（宿主路径）。
    ///
    /// 内容是 `{"callers": [...], "updatedAt": "..."}`，由机器人把授权名单、
    /// 副管理员与主管理员取并集后写入；桥在接听前读它，名单外不接听。留空关闭
    /// 这个能力（回到"接通后婉拒"）。
    caller_allowlist_file: String,
    /// 通话中对方说了这些词就当作"要求挂断"：说一句道别后真的挂断电话。
    hangup_keywords: Vec<String>,
    /// 对方要求挂断（或到达通话时长上限）时说的最后一句道别。
    farewell: String,
    /// 会话结束时是否让桥真的挂断电话（AVSDK cmd 8 = `Quit`）。
    ///
    /// 上游桥的控制接口白名单原本只有 `login(1)/accept(5)/kernel-forward(55)`，
    /// 所以机器人只能"停止参与"、等对方挂断。AVSDK 插件的方法表里一直有挂断
    /// （cmd 10 = `Close`）；桥现在把它透出成 `POST /v1/calls/hangup`。打开后，
    /// 机器人结束会话时会主动挂断。具体参数是实测出来的固定值，见
    /// `docs/qq-call.md` 的「挂断参数实验」，不开放成配置。
    hangup_enabled: bool,
    /// 挂断后是否把通话记录写回来电者的私聊记忆。
    archive_to_memory: bool,
    /// 是否允许机器人主动拨打（默认开启）。
    ///
    /// 触发方式只有一种：**管理员**私聊发 `#打给我`——即"谁让我打，我就打给谁"，
    /// 不接受任意号码，避免变成骚扰工具。之所以只给管理员，是因为**命令只由管理员下达**
    /// （`#打给我` 与 `#系统信息` 同一条规则）；通话授权名单管的是"谁能打进来"。
    /// AVSDK 侧的外呼通道（cmd 4 + JSON payload）
    /// 已真机验证可用，机器人按 AVSDK 的 `20021` 回执确认"电话到底有没有响"，
    /// 几秒内没回执就如实回复。注意呼出的通话不会让桥进入 ringing/connected。
    outgoing_enabled: bool,
    /// 禁止外呼的时段，例如 `"23:00-08:00"`。留空 = 不限时段。
    ///
    /// 默认放开是**有意的决定**（用户 2026-09-16 明确选了"只留配置位、先不启用"），
    /// 但这个开关必须真的生效：打电话和发消息不是一个量级——消息可以不看，电话必须接。
    /// 判据放在宿主侧，因为 Core 不知道钟点，也不该知道。
    outgoing_quiet_hours: String,
    /// 每个人每天最多被主动拨几次。0 = 不限。
    outgoing_daily_limit: u32,
    /// 两次外呼同一个人之间的最短间隔（秒）。0 = 不限。
    outgoing_min_interval_secs: u64,
    /// 漏接来电时是否私聊告诉主管理员（默认开启）。
    ///
    /// "漏接"= 桥看到过邀请、但整通从未进房（对方一直响到放弃）。2026-09-12 实测的
    /// 成因是来电被路由到主 QQ 那台设备、AV Host 的 AVSDK 没拿到邀请，接听参数无从
    /// 产生。这种失败以前完全静默——只能从"她没接"察觉，所以补一条主动通知。
    notify_missed_calls: bool,
    /// 通话中是否允许她使用工具（默认开启）。
    ///
    /// 打开后，电话模型会拿到与私聊同一套受控工具（按来电者身份做管理员门控：
    /// 主管理员才有跨群发消息、持续任务这些），所以电话里让她"帮我给群里说一声"
    /// 或者"提醒我明天开会"会真的执行。关掉即回到旧行为：她只能说话、动不了手，
    /// 并且会如实说自己在打电话做不了。
    phone_tools_enabled: bool,
    /// 她为了等工具结果而要挂起几秒时，先说的那句填充语。
    ///
    /// 电话里几秒没声音像掉线，所以第一次要跑工具前先说这一句。空字符串＝不说。
    tool_filler: String,
    /// 一次回复里最多允许几轮工具调用。
    ///
    /// 模型可能来回调用把电话拖住（电话是实时对话，不是异步任务），所以到上限后
    /// 强制它用一句人话收尾。默认 3 轮足够覆盖"先查时间再算日期再建提醒"这类串联。
    tool_max_rounds: usize,
    /// 她嘴上答应了一件要动手的事却没调用任何工具时，最多补跑几轮让她真的去做。
    ///
    /// 2026-09-13 线上：她说"那我先看看有哪些群，等我一下"，然后整通电话再没有下文。
    /// 那一轮 `tool_calls=0`——**根本没有东西在跑**，对方等多久都不会有结果。补跑就是把
    /// 说出口的承诺变成真的工具调用：把系统纠正塞回上下文，让她重来一轮。0 = 只记 WARN。
    claim_retry_rounds: usize,
    /// 对方安静多少秒后她主动出声（0 = 关闭主动出声）。
    ///
    /// 电话不能是"我说一句她答一句"：对方不说话时她一直静音，听起来像掉线。到点她会
    /// 主动说一句（"喂？你还在吗""怎么了呀"），也会借这一轮把没做完的事做完再报结果。
    /// 连续主动出声按倍数退避（20/40/80/160 秒），次数上限见 `idle_prompt_max`。
    ///
    /// 默认 20 秒是调出来的：第一版给 6 秒，真机上她刚讲完一句、对方还在听（或者
    /// 正等着她接着讲）就开始问"你还在听吗"——人的正常停顿被当成了掉线。计时从
    /// **她说完那一刻**起算，所以这个值要按"她说完之后对方多久没接话"来读。
    idle_prompt_secs: u64,
    /// 一次通话里连续主动出声的次数上限（对方一直不回应时）。
    ///
    /// 到顶就回到安静等待，避免变成不停催问；对方一开口计数归零。默认 3：足够把
    /// "喂？在吗""怎么了呀""那我先不吵你"这类探话说完，又不会显得急。
    idle_prompt_max: usize,
    /// 对方要她"一直说、不要停"时，最多连着讲几段（0 = 不连讲）。
    ///
    /// 模型一次只生成一段，段与段之间如果等对方开口，就变成一问一答的停顿；这个
    /// 上限管的是宿主替她"接下去"的次数。对方随时可以插话打断，打断即停。
    /// 默认 30 段：按每段最长 `max_reply_chars` 算够讲十几分钟，又不至于让她在
    /// 没人听的时候一直念下去（通话本身还有 `max_call_seconds` 兜底）。
    monologue_max_chunks: usize,
}

/// 空承诺补跑的硬上限：每多一轮就是一次额外的模型调用，电话里是实打实的延迟。
const MAX_CLAIM_RETRY_ROUNDS: usize = 5;
/// 连续主动出声的硬上限：再多就成了催问，比沉默更烦人。
const MAX_IDLE_PROMPTS: usize = 10;
/// 一次"一直说"最多连讲几段：按每段最长 `max_reply_chars` 算，200 段足以覆盖
/// 任何正常通话，同时保证这个旋钮不可能把一通电话变成无限循环。
const MAX_MONOLOGUE_CHUNKS: usize = 200;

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

    pub fn end_of_speech_frames(&self) -> u32 {
        self.end_of_speech_frames
    }

    pub fn barge_in_speech_frames(&self) -> u32 {
        self.barge_in_speech_frames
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

    pub fn max_reply_chars(&self) -> usize {
        self.max_reply_chars
    }

    pub fn history_turns(&self) -> usize {
        self.history_turns
    }

    pub fn greeting(&self) -> &str {
        &self.greeting
    }

    pub fn system_prompt(&self) -> &str {
        if self.system_prompt.is_empty() {
            DEFAULT_PHONE_PROMPT
        } else {
            &self.system_prompt
        }
    }

    pub fn allowed_callers(&self) -> &[i64] {
        &self.allowed_callers
    }

    pub fn refuse_message(&self) -> &str {
        &self.refuse_message
    }

    pub fn caller_allowlist_file(&self) -> &str {
        self.caller_allowlist_file.trim()
    }

    pub fn caller_allowlist_enabled(&self) -> bool {
        self.caller_allowlist_enabled
    }

    pub fn hangup_keywords(&self) -> &[String] {
        &self.hangup_keywords
    }

    pub fn farewell(&self) -> &str {
        self.farewell.trim()
    }

    /// 通话中对方这句话是不是"要求挂断"。
    pub fn is_hangup_request(&self, utterance: &str) -> bool {
        let text = utterance.trim();
        if text.is_empty() {
            return false;
        }
        self.hangup_keywords
            .iter()
            .map(|keyword| keyword.trim())
            .filter(|keyword| !keyword.is_empty())
            .any(|keyword| text.contains(keyword))
    }

    pub fn archive_to_memory(&self) -> bool {
        self.archive_to_memory
    }

    /// 漏接来电是否私聊通知主管理员。
    pub fn notify_missed_calls(&self) -> bool {
        self.notify_missed_calls
    }

    /// 是否允许主动外呼。
    pub fn outgoing_enabled(&self) -> bool {
        self.outgoing_enabled
    }

    /// 禁止外呼的时段；没配置或格式非法时为 `None`（格式非法在加载时就会报错）。
    ///
    /// `pub(crate)`：返回类型是 crate 内部的 `QuietHours`，不该出现在对外的 `pub` 签名里。
    pub(crate) fn outgoing_quiet_hours(&self) -> Option<crate::qq_call::QuietHours> {
        crate::qq_call::QuietHours::parse(&self.outgoing_quiet_hours)
    }

    pub fn outgoing_daily_limit(&self) -> u32 {
        self.outgoing_daily_limit
    }

    pub fn outgoing_min_interval_secs(&self) -> u64 {
        self.outgoing_min_interval_secs
    }

    /// 会话结束时是否让桥真的挂断电话。
    pub fn hangup_enabled(&self) -> bool {
        self.hangup_enabled
    }

    pub fn phone_tools_enabled(&self) -> bool {
        self.phone_tools_enabled
    }

    pub fn tool_filler(&self) -> &str {
        &self.tool_filler
    }

    /// 至少 1 轮：0 会让工具通道形同虚设，配置写错时按 1 处理而不是静默失效。
    pub fn tool_max_rounds(&self) -> usize {
        self.tool_max_rounds.max(1)
    }

    /// 空承诺补跑的轮数上限；配置写大了按上限收敛，不让一通电话无限重试。
    pub fn claim_retry_rounds(&self) -> usize {
        self.claim_retry_rounds.min(MAX_CLAIM_RETRY_ROUNDS)
    }

    /// 对方安静多少秒后她主动出声。
    pub fn idle_prompt_secs(&self) -> u64 {
        self.idle_prompt_secs
    }

    /// 连续主动出声的次数上限。
    pub fn idle_prompt_max(&self) -> usize {
        self.idle_prompt_max.min(MAX_IDLE_PROMPTS)
    }

    /// 连讲最多几段；配置写大了按上限收敛，不让一通电话无限念下去。
    pub fn monologue_max_chunks(&self) -> usize {
        self.monologue_max_chunks.min(MAX_MONOLOGUE_CHUNKS)
    }

    /// 该 QQ 号是否允许来电。白名单为空时只允许主管理员。
    pub fn caller_allowed(&self, caller: i64, main_admin: Option<i64>) -> bool {
        if self.allowed_callers.contains(&caller) {
            return true;
        }
        main_admin == Some(caller)
    }

    /// 单帧字节数（单声道 S16LE）。
    pub fn frame_bytes(&self) -> usize {
        (self.capture_sample_rate as usize * self.frame_ms as usize / 1000) * 2
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if !is_loopback_http_url(&self.bridge_url) {
            return Err(anyhow::anyhow!(
                "qq_call.bridge_url 必须是回环地址的 http 地址（127.0.0.1、localhost 或 [::1]）"
            ));
        }
        if !is_loopback_http_url(&self.asr_url) || !is_loopback_http_url(&self.tts_url) {
            return Err(anyhow::anyhow!(
                "qq_call.asr_url 与 qq_call.tts_url 必须是回环地址的 http 地址"
            ));
        }
        // 时段写法拼错要在加载时报错：静默忽略会让"我明明设了静默时段"变成一个不生效的
        // 开关，而它的失败方式恰恰是**半夜打电话**——最不该靠运气的那种。
        if !self.outgoing_quiet_hours.trim().is_empty()
            && crate::qq_call::QuietHours::parse(&self.outgoing_quiet_hours).is_none()
        {
            return Err(anyhow::anyhow!(
                "qq_call.outgoing_quiet_hours 格式无效：{}（应写成 23:00-08:00）",
                self.outgoing_quiet_hours
            ));
        }
        if self.outgoing_daily_limit > 50 {
            return Err(anyhow::anyhow!(
                "qq_call.outgoing_daily_limit 过大（上限 50）"
            ));
        }
        if self.outgoing_min_interval_secs > 86_400 {
            return Err(anyhow::anyhow!(
                "qq_call.outgoing_min_interval_secs 过大（上限 86400 秒）"
            ));
        }
        if self.bridge_token_env.trim().is_empty() && self.bridge_token_file.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "qq_call 必须配置 bridge_token_env 或 bridge_token_file"
            ));
        }
        if self.pulse_server.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "qq_call.pulse_server 必须指向桥隔离的 PulseAudio socket"
            ));
        }
        if self.capture_device.trim().is_empty() || self.playback_device.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "qq_call.capture_device 与 qq_call.playback_device 不能为空"
            ));
        }
        if !(8_000..=48_000).contains(&self.capture_sample_rate) {
            return Err(anyhow::anyhow!(
                "qq_call.capture_sample_rate 必须在 8000 到 48000 之间"
            ));
        }
        if !(8_000..=48_000).contains(&self.tts_sample_rate) {
            return Err(anyhow::anyhow!(
                "qq_call.tts_sample_rate 必须在 8000 到 48000 之间"
            ));
        }
        if !(10..=60).contains(&self.frame_ms)
            || !(self.capture_sample_rate * self.frame_ms).is_multiple_of(1000)
        {
            return Err(anyhow::anyhow!(
                "qq_call.frame_ms 必须在 10 到 60 之间，且采样率与帧长的乘积必须是 1000 的整数倍"
            ));
        }
        if !(50..=5_000).contains(&self.poll_interval_ms) {
            return Err(anyhow::anyhow!(
                "qq_call.poll_interval_ms 必须在 50 到 5000 之间"
            ));
        }
        if self.request_timeout_secs == 0 || self.request_timeout_secs > 30 {
            return Err(anyhow::anyhow!(
                "qq_call.request_timeout_secs 必须在 1 到 30 秒之间"
            ));
        }
        if self.max_call_seconds < 10 || self.max_call_seconds > 3_600 {
            return Err(anyhow::anyhow!(
                "qq_call.max_call_seconds 必须在 10 到 3600 秒之间"
            ));
        }
        if !(3..=200).contains(&self.end_of_speech_frames) {
            return Err(anyhow::anyhow!(
                "qq_call.end_of_speech_frames 必须在 3 到 200 之间"
            ));
        }
        if !(3..=200).contains(&self.barge_in_speech_frames) {
            return Err(anyhow::anyhow!(
                "qq_call.barge_in_speech_frames 必须在 3 到 200 之间"
            ));
        }
        if self.min_utterance_ms == 0 || self.min_utterance_ms > self.max_utterance_ms {
            return Err(anyhow::anyhow!(
                "qq_call.min_utterance_ms 必须大于 0 且不超过 max_utterance_ms"
            ));
        }
        if self.min_speech_ms > self.min_utterance_ms {
            return Err(anyhow::anyhow!(
                "qq_call.min_speech_ms 不能超过 min_utterance_ms"
            ));
        }
        if self.max_utterance_ms > 60_000 {
            return Err(anyhow::anyhow!("qq_call.max_utterance_ms 不能超过 60000"));
        }
        if self.asr_timeout_secs == 0 || self.asr_timeout_secs > 120 {
            return Err(anyhow::anyhow!(
                "qq_call.asr_timeout_secs 必须在 1 到 120 秒之间"
            ));
        }
        if self.tts_timeout_secs == 0 || self.tts_timeout_secs > 120 {
            return Err(anyhow::anyhow!(
                "qq_call.tts_timeout_secs 必须在 1 到 120 秒之间"
            ));
        }
        if !(20..=2_000).contains(&self.tts_playback_latency_ms) {
            return Err(anyhow::anyhow!(
                "qq_call.tts_playback_latency_ms 必须在 20 到 2000 之间"
            ));
        }
        if self.max_reply_chars == 0 || self.max_reply_chars > 500 {
            return Err(anyhow::anyhow!(
                "qq_call.max_reply_chars 必须在 1 到 500 之间"
            ));
        }
        if self.history_turns > 40 {
            return Err(anyhow::anyhow!("qq_call.history_turns 不能超过 40"));
        }
        if self.allowed_callers.iter().any(|caller| *caller <= 0) {
            return Err(anyhow::anyhow!(
                "qq_call.allowed_callers 必须是正整数 QQ 号"
            ));
        }
        // 留空是**合法**的：字段文档与唯一消费方（group_access 的
        // publish_caller_allowlist 见到空路径直接返回）都把空值当作"关闭接听授权、
        // 回到接通后婉拒"。原来这里无条件拒绝空值，与那两处直接矛盾——想退回旧行为
        // 的运维会被"不能为空"挡住，只能塞一个假路径。真正说不通的只有"打开了授权
        // 却不给路径"这一种组合，所以只拦它。
        if self.caller_allowlist_enabled && self.caller_allowlist_file.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "qq_call.caller_allowlist_enabled = true 时必须给出 caller_allowlist_file（留空即关闭接听授权）"
            ));
        }
        if self
            .hangup_keywords
            .iter()
            .any(|keyword| keyword.trim().is_empty())
        {
            return Err(anyhow::anyhow!("qq_call.hangup_keywords 不能有空字符串"));
        }
        if self.farewell.chars().count() > 200 {
            return Err(anyhow::anyhow!("qq_call.farewell 不能超过 200 字"));
        }
        if self.claim_retry_rounds > MAX_CLAIM_RETRY_ROUNDS {
            return Err(anyhow::anyhow!(
                "qq_call.claim_retry_rounds 不能超过 {MAX_CLAIM_RETRY_ROUNDS}（每轮都是一次额外的模型调用）"
            ));
        }
        if self.idle_prompt_secs != 0 && !(3..=120).contains(&self.idle_prompt_secs) {
            return Err(anyhow::anyhow!(
                "qq_call.idle_prompt_secs 必须是 0（关闭）或 3 到 120 秒之间"
            ));
        }
        if self.idle_prompt_max > MAX_IDLE_PROMPTS {
            return Err(anyhow::anyhow!(
                "qq_call.idle_prompt_max 不能超过 {MAX_IDLE_PROMPTS}"
            ));
        }
        if self.monologue_max_chunks > MAX_MONOLOGUE_CHUNKS {
            return Err(anyhow::anyhow!(
                "qq_call.monologue_max_chunks 不能超过 {MAX_MONOLOGUE_CHUNKS}"
            ));
        }
        Ok(())
    }
}

/// 电话模式内置提示。电话是低带宽通道：必须短、必须口语、不能有格式。
pub const DEFAULT_PHONE_PROMPT: &str = "你正在和对方打 QQ 语音电话。你只能说话，不能发文字、图片、表情或链接。\
回复必须是自然口语，通常一到两句话、不超过 40 字（对方让你多讲时除外，见说话长度约定），\
不要使用任何本提示未明确约定的标记符号、括号动作描写、emoji 或列表。\
对方说的是语音识别结果，可能有错别字、缺字或断句错误；听不清或明显不通顺时，用一句自然的追问确认，\
不要假装听懂。不要复述对方的话，不要解释自己是 AI。";

impl Default for QqCallConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bridge_url: "http://127.0.0.1:6110".to_string(),
            bridge_token_env: "KOVI_QQ_CALL_BRIDGE_TOKEN".to_string(),
            bridge_token_file: String::new(),
            poll_interval_ms: 250,
            request_timeout_secs: 5,
            max_call_seconds: 1_800,
            pulse_server: String::new(),
            pulse_cookie: String::new(),
            capture_device: "maibot_qq_speaker.monitor".to_string(),
            playback_device: "maibot_qq_mic".to_string(),
            capture_sample_rate: 16_000,
            frame_ms: 30,
            end_of_speech_frames: 18,
            barge_in_speech_frames: 18,
            min_utterance_ms: 700,
            min_speech_ms: 450,
            max_utterance_ms: 15_000,
            asr_url: "http://127.0.0.1:6120/v1/asr".to_string(),
            asr_timeout_secs: 20,
            tts_url: "http://127.0.0.1:6120/v1/tts".to_string(),
            tts_sample_rate: 24_000,
            tts_timeout_secs: 20,
            tts_playback_latency_ms: 80,
            max_reply_chars: 120,
            history_turns: 8,
            greeting: "喂，我在的，怎么啦？".to_string(),
            system_prompt: String::new(),
            allowed_callers: Vec::new(),
            refuse_message: "不好意思，我现在不方便接电话，晚点我打给你呀。".to_string(),
            caller_allowlist_file:
                "/home/ubuntu/napcat-qq-call/bridge/runtime/allowed-callers.json".to_string(),
            caller_allowlist_enabled: false,
            hangup_keywords: vec![
                "挂断".to_string(),
                "挂了吧".to_string(),
                "先挂".to_string(),
                "挂电话".to_string(),
                "挂了".to_string(),
                "不聊了".to_string(),
            ],
            farewell: "好，那我先挂啦，拜拜～".to_string(),
            hangup_enabled: true,
            archive_to_memory: true,
            notify_missed_calls: true,
            outgoing_enabled: true,
            // 三道闸门默认全放开：功能先能用，要收紧改配置即可，不必改代码。
            outgoing_quiet_hours: String::new(),
            outgoing_daily_limit: 0,
            outgoing_min_interval_secs: 0,
            phone_tools_enabled: true,
            tool_filler: "嗯……我看一下。".to_string(),
            tool_max_rounds: 3,
            claim_retry_rounds: 2,
            idle_prompt_secs: 20,
            idle_prompt_max: 3,
            monologue_max_chunks: 30,
        }
    }
}

/// 只接受回环地址的 http 地址，避免把桥或语音服务暴露到公网。
fn is_loopback_http_url(value: &str) -> bool {
    let rest = match value.strip_prefix("http://") {
        Some(rest) => rest,
        None => return false,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        match bracketed.split_once(']') {
            Some((host, _)) => host,
            None => return false,
        }
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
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
        assert!(
            config
                .caller_allowlist_file()
                .ends_with("allowed-callers.json")
        );
        assert!(config.is_hangup_request("那我先挂了吧"));
        assert!(!config.is_hangup_request("今天天气不错"));
    }

    #[test]
    fn hangup_requests_are_matched_inside_normal_speech() {
        let config = QqCallConfig::default();
        assert!(config.is_hangup_request("好，挂了吧，拜拜"));
        assert!(config.is_hangup_request("你先挂电话吧"));
        assert!(config.is_hangup_request("不聊了，我去吃饭"));
        assert!(!config.is_hangup_request(""));
        assert!(!config.is_hangup_request("   "));
        assert!(!config.is_hangup_request("我挂念你"));
    }

    #[test]
    fn allowlist_file_and_farewell_are_validated() {
        // 关闭状态下 validate 会直接放行，所以这里用"已启用"的最小配置。
        let enabled = || QqCallConfig {
            enabled: true,
            bridge_token_file: "/tmp/kovi-test-token".to_string(),
            pulse_server: "unix:/tmp/kovi-test-pulse".to_string(),
            ..QqCallConfig::default()
        };
        assert!(enabled().validate().is_ok());
        // 留空是合法的：文档与唯一消费方都把空路径当作"关闭这个能力、回到接通后婉拒"。
        // 只有"打开授权却不给路径"才说不通。
        let blank_file_capability_off = QqCallConfig {
            caller_allowlist_file: "   ".to_string(),
            caller_allowlist_enabled: false,
            ..enabled()
        };
        assert!(
            blank_file_capability_off.validate().is_ok(),
            "关掉接听授权时留空应当放行（这正是退回旧行为的方式）"
        );
        let blank_file_capability_on = QqCallConfig {
            caller_allowlist_file: "   ".to_string(),
            caller_allowlist_enabled: true,
            ..enabled()
        };
        assert!(
            blank_file_capability_on.validate().is_err(),
            "打开了接听授权却没有名单文件，说不通"
        );
        let empty_keyword = QqCallConfig {
            hangup_keywords: vec!["挂断".to_string(), "  ".to_string()],
            ..enabled()
        };
        assert!(empty_keyword.validate().is_err());
        let long_farewell = QqCallConfig {
            farewell: "啊".repeat(201),
            ..enabled()
        };
        assert!(long_farewell.validate().is_err());
    }

    #[test]
    fn hangup_is_enabled_by_default() {
        let config = QqCallConfig::default();
        assert!(config.hangup_enabled());
        assert!(config.notify_missed_calls());
        assert!(config.outgoing_enabled());
    }

    #[test]
    fn phone_tools_are_on_by_default_with_a_bounded_round_budget() {
        let config = QqCallConfig::default();
        assert!(config.phone_tools_enabled());
        assert!(!config.tool_filler().trim().is_empty());
        assert_eq!(config.tool_max_rounds(), 3);
        // 配成 0 等于把工具通道悄悄关掉，按 1 处理而不是静默失效。
        let zero = QqCallConfig {
            tool_max_rounds: 0,
            ..QqCallConfig::default()
        };
        assert_eq!(zero.tool_max_rounds(), 1);
    }

    #[test]
    fn proactive_speech_and_claim_retry_defaults_are_on_and_bounded() {
        let config = QqCallConfig::default();
        // 默认就要能"没人说话时她先开口"，否则电话还是我说一句她答一句。
        assert_eq!(config.idle_prompt_secs(), 20);
        assert_eq!(config.idle_prompt_max(), 3);
        // 空承诺默认补跑两轮：一轮可能又被模型糊弄过去，两轮足够逼出真调用。
        assert_eq!(config.claim_retry_rounds(), 2);
        // 单段 120 字 + 最多连讲 30 段：40 字只够一句，"一直说不要停"根本连不起来。
        assert_eq!(config.max_reply_chars(), 120);
        assert_eq!(config.monologue_max_chunks(), 30);
        // 配置写超上限时收敛，而不是让一通电话无限重试。
        let greedy = QqCallConfig {
            claim_retry_rounds: 99,
            idle_prompt_max: 99,
            monologue_max_chunks: 9_999,
            ..QqCallConfig::default()
        };
        assert_eq!(greedy.claim_retry_rounds(), 5);
        assert_eq!(greedy.idle_prompt_max(), 10);
        assert_eq!(greedy.monologue_max_chunks(), 200);
    }

    /// 三道外呼闸门：默认全放开，配错要**在加载时报错**。
    ///
    /// 静默时段拼错的失败方式是"半夜打了一通电话"——最不该靠运气的地方，所以它不能
    /// 静默失效。
    #[test]
    fn outgoing_guards_default_open_and_reject_bad_values() {
        let enabled = || QqCallConfig {
            enabled: true,
            bridge_token_file: "/tmp/kovi-test-token".to_string(),
            pulse_server: "unix:/tmp/kovi-test-pulse".to_string(),
            ..QqCallConfig::default()
        };

        // 默认全放开。
        let defaults = enabled();
        assert_eq!(defaults.outgoing_quiet_hours(), None);
        assert_eq!(defaults.outgoing_daily_limit(), 0);
        assert_eq!(defaults.outgoing_min_interval_secs(), 0);
        assert!(defaults.validate().is_ok());

        // 合法配置要能通过，并且真的能被解析出来。
        let configured = QqCallConfig {
            outgoing_quiet_hours: "23:00-08:00".to_string(),
            outgoing_daily_limit: 3,
            outgoing_min_interval_secs: 1800,
            ..enabled()
        };
        assert!(configured.validate().is_ok());
        assert!(configured.outgoing_quiet_hours().is_some());

        // 写错的时段必须报错，而不是当成"不限时段"。
        for bad in ["23:00", "25:00-08:00", "23:60-08:00", "晚上-早上"] {
            let config = QqCallConfig {
                outgoing_quiet_hours: bad.to_string(),
                ..enabled()
            };
            let error = config
                .validate()
                .expect_err(&format!("{bad:?} 是非法时段，必须报错"));
            assert!(
                error.to_string().contains("outgoing_quiet_hours"),
                "{error}"
            );
        }

        // 明显不合理的上限也拦住。
        for bad in [
            QqCallConfig {
                outgoing_daily_limit: 51,
                ..enabled()
            },
            QqCallConfig {
                outgoing_min_interval_secs: 90_000,
                ..enabled()
            },
        ] {
            assert!(bad.validate().is_err(), "超出上限该报错");
        }
    }

    #[test]
    fn out_of_range_proactive_knobs_are_rejected() {
        let enabled = || QqCallConfig {
            enabled: true,
            bridge_token_file: "/tmp/kovi-test-token".to_string(),
            pulse_server: "unix:/tmp/kovi-test-pulse".to_string(),
            ..QqCallConfig::default()
        };
        assert!(enabled().validate().is_ok());
        // 0 是"关闭"，合法；1、2 秒太急，等于催问。
        for secs in [0, 3, 120] {
            let config = QqCallConfig {
                idle_prompt_secs: secs,
                ..enabled()
            };
            assert!(config.validate().is_ok(), "{secs} 秒应被接受");
        }
        for secs in [1, 2, 121] {
            let config = QqCallConfig {
                idle_prompt_secs: secs,
                ..enabled()
            };
            assert!(config.validate().is_err(), "{secs} 秒应被拒绝");
        }
        for rounds in [6, 99] {
            let config = QqCallConfig {
                claim_retry_rounds: rounds,
                ..enabled()
            };
            assert!(config.validate().is_err(), "{rounds} 轮应被拒绝");
        }
        let too_many = QqCallConfig {
            idle_prompt_max: 11,
            ..enabled()
        };
        assert!(too_many.validate().is_err());
        let endless = QqCallConfig {
            monologue_max_chunks: 201,
            ..enabled()
        };
        assert!(endless.validate().is_err());
    }

    #[test]
    fn enabled_requires_bridge_token_and_pulse_server() {
        let config = QqCallConfig {
            enabled: true,
            ..QqCallConfig::default()
        };
        assert!(config.validate().is_err());

        let with_token = QqCallConfig {
            enabled: true,
            bridge_token_file: "/tmp/control.token".to_string(),
            ..QqCallConfig::default()
        };
        assert!(with_token.validate().is_err());

        let complete = QqCallConfig {
            enabled: true,
            bridge_token_file: "/tmp/control.token".to_string(),
            pulse_server: "unix:/tmp/pulse/native".to_string(),
            ..QqCallConfig::default()
        };
        assert!(complete.validate().is_ok());
    }

    #[test]
    fn non_loopback_endpoints_are_rejected() {
        for url in [
            "http://10.0.0.5:6110",
            "https://127.0.0.1:6110",
            "http://call.example.com:6110",
            "127.0.0.1:6110",
        ] {
            let config = QqCallConfig {
                enabled: true,
                bridge_url: url.to_string(),
                bridge_token_file: "/tmp/control.token".to_string(),
                pulse_server: "unix:/tmp/pulse/native".to_string(),
                ..QqCallConfig::default()
            };
            assert!(config.validate().is_err(), "{url} 应被拒绝");
        }
    }

    #[test]
    fn loopback_endpoints_are_accepted() {
        for url in [
            "http://127.0.0.1:6110",
            "http://localhost:6110/v1",
            "http://[::1]:6110",
        ] {
            let config = QqCallConfig {
                enabled: true,
                bridge_url: url.to_string(),
                bridge_token_file: "/tmp/control.token".to_string(),
                pulse_server: "unix:/tmp/pulse/native".to_string(),
                ..QqCallConfig::default()
            };
            assert!(config.validate().is_ok(), "{url} 应被接受");
        }
    }

    #[test]
    fn caller_allow_list_falls_back_to_main_admin() {
        let config = QqCallConfig::default();
        assert!(config.caller_allowed(10001, Some(10001)));
        assert!(!config.caller_allowed(10002, Some(10001)));

        let config = QqCallConfig {
            allowed_callers: vec![20002],
            ..QqCallConfig::default()
        };
        assert!(config.caller_allowed(20002, Some(10001)));
        assert!(config.caller_allowed(10001, Some(10001)));
        assert!(!config.caller_allowed(30003, Some(10001)));
    }

    #[test]
    fn frame_alignment_is_enforced() {
        let config = QqCallConfig {
            enabled: true,
            bridge_token_file: "/tmp/control.token".to_string(),
            pulse_server: "unix:/tmp/pulse/native".to_string(),
            capture_sample_rate: 22_050,
            frame_ms: 25,
            ..QqCallConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn empty_system_prompt_uses_builtin_phone_prompt() {
        let config = QqCallConfig::default();
        assert_eq!(config.system_prompt(), super::DEFAULT_PHONE_PROMPT);
        assert!(
            config
                .system_prompt()
                .contains("本提示未明确约定的标记符号")
        );
    }
}
