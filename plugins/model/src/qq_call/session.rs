//! 一通电话的编排：采集 → VAD 切句 → 识别 → surf 回合 → 合成 → 播放。
//!
//! 两条并发链路，实时性要求不同：
//!
//! - **采集链**每 30 ms 读一帧、判一次语音，顺带检测插话与挂断；任何耗时工作
//!   都不放在这里。
//! - **回复链**做识别、模型和合成，天然是秒级的；它只通过一个有界队列接收语音
//!   片段，所以识别变慢只会让回复滞后，不会让通话「听不见」。
//!
//! 打断是单向的：采集链发现对方开口就置位，回复链在写播放流之前检查它。播放
//! 流本身可以随时被 `Playback::interrupt` 杀掉，最多丢一小块音频。

use super::audio::{Capture, Playback};
use super::bridge::{BridgeClient, CallState};
use super::vad::Segmenter;
use crate::config::QqCallConfig;
use crate::speech::SpeechClient;
use kovi::tokio::sync::mpsc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// 待回复队列上限。回复链明显落后时丢弃新片段，而不是无限堆积。
const JOB_QUEUE: usize = 4;
/// 桥状态轮询间隔。
const BRIDGE_POLL: Duration = Duration::from_millis(500);
/// 连续多少次桥请求失败就结束这通电话。
const BRIDGE_FAILURE_LIMIT: u32 = 5;
/// 结束通话时等回复链收尾的时间。
const RESPONDER_DRAIN: Duration = Duration::from_secs(3);

/// 一次通话的结果，只用于日志与后续统计。
pub(crate) struct CallOutcome {
    pub(crate) turns: u32,
    pub(crate) duration: Duration,
    pub(crate) reason: &'static str,
}

/// 打断信号，两级：
///
/// - `hard`：连续高能量人声达到 `barge_in_speech_frames`（默认 1.2 秒），必定打断；
/// - `word`：软打断时跑过一次预览识别，转写出了实词，立刻打断——不必等满
///   1.2 秒；如果只是「嗯/对」，保持为假，让她把话说完。
///
/// `epoch` 用来丢弃过期的预览结果：每次开始播放都会推进 epoch，在途的识别
/// 回来时 epoch 已变，就不会误停下一轮。
///
/// `speaking` 只在真正往播放流写音频时为真（合成等待期间不算）。采集链据此
/// 抬高起录门槛，挡住对端外放绕回来的回声。
pub(crate) struct BargeSignal {
    hard: AtomicBool,
    word: AtomicBool,
    epoch: AtomicU64,
    speaking: AtomicBool,
}

impl BargeSignal {
    fn new() -> Self {
        Self {
            hard: AtomicBool::new(false),
            word: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            speaking: AtomicBool::new(false),
        }
    }

    /// 开始一次播放：清掉上一轮的打断信号，并让在途的预览结果过期。
    fn arm(&self) {
        self.hard.store(false, Ordering::Relaxed);
        self.word.store(false, Ordering::Relaxed);
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    fn set_hard(&self) {
        self.hard.store(true, Ordering::Relaxed);
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    /// 预览识别确认是实词；只在 epoch 仍然匹配时生效。
    fn confirm_word(&self, epoch: u64) {
        if self.epoch.load(Ordering::Relaxed) == epoch {
            self.word.store(true, Ordering::Relaxed);
        }
    }

    fn interrupted(&self) -> bool {
        self.hard.load(Ordering::Relaxed) || self.word.load(Ordering::Relaxed)
    }

    fn set_speaking(&self, value: bool) {
        self.speaking.store(value, Ordering::Relaxed);
    }

    /// 她此刻是否正在往播放流里写音频。
    pub(crate) fn speaking(&self) -> bool {
        self.speaking.load(Ordering::Relaxed)
    }
}

/// 写播放流期间把 `speaking` 置位，离开作用域自动清掉。
struct SpeakingGuard<'a>(&'a BargeSignal);

impl Drop for SpeakingGuard<'_> {
    fn drop(&mut self) {
        self.0.set_speaking(false);
    }
}

/// 最近几轮对方说的话，用来识别「同一句被处理了两次」。
///
/// 电话链路没有回声消除：她播报时，对端外放的声音会从对方麦克风传回来，
/// 被 ASR 识别成一句像样的问句（实测「能听懂呀」会被补全成「能不能听懂？」），
/// 于是同一句话得到两次回复。逐字相同是最典型的形态，这里只抓这种。
struct RecentUtterances {
    entries: std::sync::Mutex<Vec<(Instant, String)>>,
}

/// 去重窗口：超过这个时间的相同句子视为对方真的又问了一遍。
const REPEAT_WINDOW: Duration = Duration::from_secs(15);
/// bigram Jaccard 相似度阈值。识别错一两个字仍然算重复。
const REPEAT_SIMILARITY: f32 = 0.85;
/// 她正在播报时，起录门槛额外抬高多少 dB。
///
/// 12 dB 是折中：对端外放绕回来的回声通常比播放电平低 10~20 dB，挡得住
/// 大部分；抬得再高会把正常音量的插话也挡掉。真打断仍走 1.2 秒的硬阈值，
/// 不受这个门槛影响。
const ECHO_ONSET_GATE_DB: f32 = 12.0;

impl RecentUtterances {
    fn new() -> Self {
        Self {
            entries: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// 这句话和最近 15 秒内的某句几乎一样吗？一样就返回 true，不登记。
    ///
    /// 短句（少于 4 个字）不参与：对方真的会连着问「喂？」「在吗？」，
    /// 把追问吞掉比多回一次糟得多。
    fn is_repeat(&self, text: &str) -> bool {
        let normalized = normalize_utterance(text);
        if normalized.chars().count() < 4 {
            return false;
        }
        let now = Instant::now();
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|(at, _)| now.duration_since(*at) < REPEAT_WINDOW);
        let repeated = guard
            .iter()
            .any(|(_, previous)| similar_text(&normalize_utterance(previous), &normalized));
        if !repeated {
            guard.push((now, text.to_owned()));
        }
        repeated
    }
}

/// 去掉空白与标点，只留下字本身再比较。
fn normalize_utterance(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace() && !is_preview_punctuation(*ch))
        .collect()
}

/// 两句是不是「同一句」。判据只有一条：整句几乎一样，或短的那句被长的
/// 完整包含且占比够高；再兜一层字符 bigram 相似度，容忍个别错字。
fn similar_text(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (short, long) = if a.chars().count() <= b.chars().count() {
        (a, b)
    } else {
        (b, a)
    };
    let short_len = short.chars().count();
    let long_len = long.chars().count();
    if short_len < 4 {
        return false;
    }
    if long.contains(short) && short_len * 4 >= long_len * 3 {
        return true;
    }
    let a_grams = bigrams(a);
    let b_grams = bigrams(b);
    if a_grams.is_empty() || b_grams.is_empty() {
        return false;
    }
    let shared = a_grams.iter().filter(|gram| b_grams.contains(gram)).count();
    let union = a_grams.len() + b_grams.len() - shared;
    union > 0 && (shared as f32 / union as f32) >= REPEAT_SIMILARITY
}

fn bigrams(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.windows(2).map(|pair| pair.iter().collect()).collect()
}

/// 预览识别的判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewVerdict {
    /// 没识别出内容（太短、噪声）。
    Empty,
    /// 只有「嗯/对/好的」这类附和。
    Filler,
    /// 出现了实词——这是真的在说话，可以抢先打断。
    Word,
}

/// 只用预览结果回答一个问题：这是实词，还是「嗯/对」这类附和？
///
/// 判错的代价不对称：把实词误判成附和，最多是继续按 1.2 秒硬打断兜底；
/// 把附和误判成实词，就是「她突然闭嘴」。所以字数和白名单都取得偏宽。
fn classify_preview(text: &str) -> PreviewVerdict {
    let cleaned: String = text
        .chars()
        .filter(|ch| !ch.is_whitespace() && !is_preview_punctuation(*ch))
        .collect();
    if cleaned.is_empty() {
        return PreviewVerdict::Empty;
    }
    if cleaned.chars().count() <= 3 && cleaned.chars().all(is_filler_char) {
        return PreviewVerdict::Filler;
    }
    PreviewVerdict::Word
}

fn is_preview_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '！'
            | '？'
            | '、'
            | '；'
            | '：'
            | ','
            | '.'
            | '!'
            | '?'
            | ';'
            | ':'
            | '…'
            | '~'
            | '～'
    )
}

fn is_filler_char(ch: char) -> bool {
    matches!(
        ch,
        '嗯' | '恩'
            | '啊'
            | '哦'
            | '噢'
            | '喔'
            | '呃'
            | '饿'
            | '额'
            | '对'
            | '是'
            | '好'
            | '行'
            | '诶'
            | '欸'
            | '哎'
            | '唉'
            | '呀'
            | '吖'
            | '哈'
            | '嘿'
            | '唔'
            | '哟'
            | '嘛'
            | '吧'
            | '呗'
            | '啦'
            | '咯'
            | '的'
            | '了'
    )
}

/// 跑完一通电话，直到对方挂断、桥掉线或到时长上限。
pub(crate) async fn run_call(
    config: Arc<QqCallConfig>,
    bridge: Arc<BridgeClient>,
    speech: Arc<SpeechClient>,
    state: CallState,
    main_admin: Option<i64>,
) -> CallOutcome {
    let started = Instant::now();
    let Some(peer) = state.peer() else {
        warn!("[qq_call] 桥报告已接通，但拿不到对端 QQ 号；不进入通话");
        return CallOutcome {
            turns: 0,
            duration: started.elapsed(),
            reason: "no-peer",
        };
    };
    let name = state.display_name();
    if !config.caller_allowed(peer, main_admin) {
        warn!("[qq_call] 拒绝未授权来电 peer={peer}");
        let barge = BargeSignal::new();
        let _ = speak(&speech, &config, config.refuse_message(), &barge).await;
        let _ = bridge.hangup().await;
        return CallOutcome {
            turns: 0,
            duration: started.elapsed(),
            reason: "refused",
        };
    }

    info!(
        "[qq_call] 通话开始 peer={peer} name={} 采样率={} 帧={}ms",
        name,
        config.capture_sample_rate(),
        config.frame_ms()
    );

    let ended = Arc::new(AtomicBool::new(false));
    let barge = Arc::new(BargeSignal::new());
    let mut capture = match Capture::spawn(&config) {
        Ok(capture) => capture,
        Err(error) => {
            warn!("[qq_call] 无法启动采集: {error}");
            let _ = bridge.hangup().await;
            return CallOutcome {
                turns: 0,
                duration: started.elapsed(),
                reason: "capture-failed",
            };
        }
    };

    // 桥状态独立轮询：采集循环不能因为一次桥请求而停 5 秒。
    let poll_ended = Arc::clone(&ended);
    let poll_bridge = Arc::clone(&bridge);
    let poll = kovi::tokio::spawn(async move {
        let mut failures = 0_u32;
        loop {
            kovi::tokio::time::sleep(BRIDGE_POLL).await;
            match poll_bridge.current_call().await {
                Ok(state) => {
                    failures = 0;
                    if !state.phase().is_live() {
                        info!("[qq_call] 桥报告通话结束: {}", state.phase.as_str());
                        poll_ended.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                Err(error) => {
                    failures += 1;
                    warn!("[qq_call] 桥状态读取失败（{failures}）: {error}");
                    if failures >= BRIDGE_FAILURE_LIMIT {
                        poll_ended.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
    });

    // 开场白：先出声，让对方知道通了。有近期聊天就生成一句上下文开场，
    // 生成失败、超时或没有历史时回退固定问候。
    let greet = crate::surf_entry::call_greeting(peer, &name)
        .await
        .unwrap_or_else(|| config.greeting().trim().to_owned());
    if !greet.is_empty() {
        info!("[qq_call] 开场白: {}", truncate(&greet, 60));
        let barge = Arc::clone(&barge);
        if let Err(error) = speak(&speech, &config, &greet, &barge).await {
            warn!("[qq_call] 开场白失败: {error}");
        }
    }

    let (utterances, receiver) = mpsc::channel::<Vec<u8>>(JOB_QUEUE);
    // 两段语音之间补 200 ms 静音，合并后交给同一次识别。
    let merge_gap = vec![0u8; (config.capture_sample_rate() as usize * 2) / 5];
    // 回声去重：这一通电话里对方已经说过的句子。
    let recent_utterances = RecentUtterances::new();
    let responder = {
        let config = Arc::clone(&config);
        let speech = Arc::clone(&speech);
        let bridge = Arc::clone(&bridge);
        let barge = Arc::clone(&barge);
        let ended = Arc::clone(&ended);
        let name = name.clone();
        kovi::tokio::spawn(async move {
            let mut turns = 0_u32;
            let mut receiver = receiver;
            // 冷场提示：对方一直不说话时主动出声，最多 `idle_prompt_max` 次。
            // 放在回复链里而不是采集链里，是因为这里正好是「没在说话」的位置：
            // 回复链在 `respond_once` 期间不会走到超时分支。
            let idle_after = Duration::from_secs(config.idle_prompt_seconds().max(3));
            let idle_text = config.idle_prompt().trim().to_owned();
            let idle_max = config.idle_prompt_max();
            let mut idle_count = 0_u32;
            let mut idle_deadline = Instant::now() + idle_after;
            loop {
                let wait = idle_deadline.saturating_duration_since(Instant::now());
                match kovi::tokio::time::timeout(wait, receiver.recv()).await {
                    Ok(Some(pcm)) => {
                        if ended.load(Ordering::Relaxed) {
                            break;
                        }
                        // 她还在说话/思考时对方又说了几句：不要在下一轮把它们丢掉，
                        // 合成一段再识别，上下文才接得上。
                        let mut merged = pcm;
                        let mut merged_count = 1_usize;
                        while let Ok(next) = receiver.try_recv() {
                            merged.extend_from_slice(&merge_gap);
                            merged.extend_from_slice(&next);
                            merged_count += 1;
                        }
                        if merged_count > 1 {
                            info!("[qq_call] 合并 {merged_count} 段语音为一个回合");
                        }
                        turns += 1;
                        let runtime = CallRuntime {
                            speech: &speech,
                            config: &config,
                            bridge: &bridge,
                            recent: &recent_utterances,
                        };
                        if let Err(error) =
                            respond_once(&runtime, peer, &name, &merged, &barge, &ended).await
                        {
                            warn!("[qq_call] 第 {turns} 轮失败: {error}");
                        }
                        // 这一轮可能跑了十几秒；从「她说完」重新起算冷场计时，
                        // 否则刚挂完一句就立刻追问「还在吗」。
                        idle_deadline = Instant::now() + idle_after;
                        idle_count = 0;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        if ended.load(Ordering::Relaxed) {
                            break;
                        }
                        if idle_text.is_empty() || idle_count >= idle_max {
                            // 提示次数用完了：把 deadline 推远，等对方开口或通话结束。
                            idle_deadline = Instant::now() + Duration::from_secs(3_600);
                            continue;
                        }
                        idle_count += 1;
                        info!(
                            "[qq_call] 对方沉默 {}s，主动出声（第 {} 次）",
                            idle_after.as_secs(),
                            idle_count
                        );
                        if let Err(error) = speak(&speech, &config, &idle_text, &barge).await {
                            warn!("[qq_call] 冷场提示失败: {error}");
                        }
                        idle_deadline = Instant::now() + idle_after;
                    }
                }
            }
            turns
        })
    };

    let mut segmenter = Segmenter::new(
        config.frame_ms(),
        config.end_of_speech_frames(),
        config.barge_in_speech_frames(),
        config.soft_barge_speech_frames(),
        config.max_utterance_ms(),
        config.min_utterance_ms(),
        config.min_speech_ms(),
    );
    let max_duration = Duration::from_secs(config.max_call_seconds().max(30));
    let (reason, timed_out, capture_failed) = loop {
        if ended.load(Ordering::Relaxed) {
            break ("bridge-ended", false, false);
        }
        if started.elapsed() >= max_duration {
            break ("max-duration", true, false);
        }
        let frame = kovi::tokio::time::timeout(Duration::from_millis(1_000), capture.next_frame());
        match frame.await {
            Ok(Ok(bytes)) => {
                // 她正在播报时抬高起录门槛：对端外放绕回来的声音电平通常只比
                // 播放低十几 dB，不挡就会被当成一句话录下来，得到两次回复。
                segmenter.set_onset_gate(if barge.speaking() {
                    ECHO_ONSET_GATE_DB
                } else {
                    0.0
                });
                let outcome = segmenter.push(bytes);
                if outcome.soft_started
                    && let Some(preview) = outcome.preview
                {
                    spawn_preview(&speech, &barge, &config, preview);
                }
                if outcome.speech_started {
                    barge.set_hard();
                }
                if let Some(utterance) = outcome.utterance
                    && utterances.try_send(utterance).is_err()
                {
                    // 回复链忙不过来了：丢掉最新片段，别让通话延迟无限增长。
                    warn!("[qq_call] 回复链积压，丢弃一段语音");
                }
            }
            Ok(Err(error)) => {
                warn!("[qq_call] 采集结束: {error}");
                break ("capture-ended", false, true);
            }
            Err(_) => {
                // 1 秒没有整帧：parec 可能卡住。继续轮询桥状态，别在这里空等。
                continue;
            }
        }
    };

    ended.store(true, Ordering::Relaxed);
    poll.abort();
    capture.shutdown().await;
    drop(utterances);
    let turns = kovi::tokio::time::timeout(RESPONDER_DRAIN, responder)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(0);

    if timed_out || capture_failed {
        let _ = bridge.hangup().await;
    }
    let duration = started.elapsed();
    info!(
        "[qq_call] 通话结束 peer={peer} 轮数={turns} 时长={}s 原因={reason}",
        duration.as_secs()
    );
    CallOutcome {
        turns,
        duration,
        reason,
    }
}

/// 回复链共享的服务句柄，避免把三个引用一股脑塞进每个函数参数。
struct CallRuntime<'a> {
    /// 用 `Arc` 而不是 `&SpeechClient`：分句流水线要把「合成下一句」交给
    /// 独立任务，任务必须能拿到 `'static` 的所有权。
    speech: &'a Arc<SpeechClient>,
    config: &'a QqCallConfig,
    bridge: &'a Arc<BridgeClient>,
    /// 去重用：这一通电话里对方已经说过的句子。
    recent: &'a RecentUtterances,
}

/// 一轮：识别 → 回合 → 播放。
async fn respond_once(
    runtime: &CallRuntime<'_>,
    peer: i64,
    name: &str,
    pcm: &[u8],
    barge: &BargeSignal,
    ended: &AtomicBool,
) -> anyhow::Result<()> {
    let sample_rate = runtime.config.capture_sample_rate();
    // VAD 预筛：键盘声、咳嗽、电视声经常被 ASR 补全成一句像话的短句，
    // 然后得到一次莫名其妙的回复。先问一句「这段有没有人声」。
    match runtime.speech.vad(pcm, sample_rate).await {
        Ok(false) => {
            info!("[qq_call] VAD 判定这段不是人声，跳过");
            return Ok(());
        }
        Ok(true) => {}
        Err(error) => {
            // 预筛失败就放行：过滤器挂了不能连人话也听不见。
            debug!("[qq_call] VAD 不可用（放行）: {error}");
        }
    }
    let text = runtime
        .speech
        .transcribe(pcm, runtime.config.capture_sample_rate())
        .await
        .map_err(|error| anyhow::anyhow!("识别失败: {error}"))?;
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    info!(
        "[qq_call] 对方说（{} 字）: {}",
        text.chars().count(),
        truncate(text, 120)
    );

    // 她播报时对端外放的声音会绕回来，被识别成一句像样的问句；同一句在
    // 15 秒内第二次出现，按回声处理，不再回一轮。
    if runtime.recent.is_repeat(text) {
        info!(
            "[qq_call] 跳过重复语音（多半是对端回声）: {}",
            truncate(text, 60)
        );
        return Ok(());
    }

    let Some(reply) = crate::surf_entry::run_call_turn(peer, name, text, runtime.bridge).await
    else {
        return Ok(());
    };
    if ended.load(Ordering::Relaxed) {
        return Ok(());
    }
    let reply = for_speech(&reply, runtime.config.max_reply_chars());
    info!(
        "[qq_call] 她回（{} 字）: {}",
        reply.chars().count(),
        truncate(&reply, 120)
    );
    speak(runtime.speech, runtime.config, &reply, barge).await
}

/// 合成并播放一段话。对方开口时中断播放。
///
/// 长回复走「首句优先」：第一句先合成先播，剩下的在播第一句时并行合成。
/// 这样首包只等一句话，而不是等整段；句间再补一点停顿，听感反而更像换气。
async fn speak(
    speech: &Arc<SpeechClient>,
    config: &QqCallConfig,
    text: &str,
    barge: &BargeSignal,
) -> anyhow::Result<()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    barge.arm();
    let (first, rest) = split_first_sentence(text);
    if rest.is_empty() {
        return speak_whole(speech, config, text, barge).await;
    }

    let mut first_stream = speech
        .synthesize(first)
        .await
        .map_err(|error| anyhow::anyhow!("合成失败: {error}"))?;
    let rate = first_stream.sample_rate();
    let mut playback = Playback::spawn(config, rate)
        .map_err(|error| anyhow::anyhow!("无法播放合成音频: {error}"))?;

    // 先挂上「合成剩下的」，再去播第一句：并行的部分越大，首包优势越明显。
    let rest_task = {
        let speech = Arc::clone(speech);
        let rest = rest.to_owned();
        kovi::tokio::spawn(async move { speech.synthesize(&rest).await })
    };
    if let Err(error) = pump(&mut playback, &mut first_stream, barge).await {
        rest_task.abort();
        return Err(error);
    }
    if barge.interrupted() {
        rest_task.abort();
        playback.interrupt().await;
        return Ok(());
    }

    // 句间换气。真人说完一句会停一百多毫秒，不是无缝连读。
    playback
        .write(&silence_pcm(rate, sentence_gap_ms()))
        .await
        .map_err(|error| anyhow::anyhow!("写入句间停顿失败: {error}"))?;
    let mut rest_stream = match rest_task.await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return Err(error),
        Err(error) => return Err(anyhow::anyhow!("合成剩余部分失败: {error}")),
    };
    if let Err(error) = pump(&mut playback, &mut rest_stream, barge).await {
        playback.interrupt().await;
        return Err(error);
    }
    if barge.interrupted() {
        playback.interrupt().await;
        return Ok(());
    }
    playback
        .finish()
        .await
        .map_err(|error| anyhow::anyhow!("播放收尾失败: {error}"))
}

/// 单段合成：整句一次请求，边收边播。
async fn speak_whole(
    speech: &SpeechClient,
    config: &QqCallConfig,
    text: &str,
    barge: &BargeSignal,
) -> anyhow::Result<()> {
    let mut stream = speech
        .synthesize(text)
        .await
        .map_err(|error| anyhow::anyhow!("合成失败: {error}"))?;
    let rate = stream.sample_rate();
    let mut playback = Playback::spawn(config, rate)
        .map_err(|error| anyhow::anyhow!("无法播放合成音频: {error}"))?;
    pump(&mut playback, &mut stream, barge).await?;
    if barge.interrupted() {
        playback.interrupt().await;
        return Ok(());
    }
    playback
        .finish()
        .await
        .map_err(|error| anyhow::anyhow!("播放收尾失败: {error}"))
}

/// 软打断时异步跑一次预览识别，确认对方是在说话还是只「嗯」了一声。
///
/// 结果只在 epoch 未变时生效：如果这一轮播放已经结束/换了，旧结果不会
/// 误停下一段。失败一律忽略——预览只是打断提速，不是通话的前提。
fn spawn_preview(
    speech: &Arc<SpeechClient>,
    barge: &Arc<BargeSignal>,
    config: &QqCallConfig,
    pcm: Vec<u8>,
) {
    if config.asr_preview_url().trim().is_empty() {
        return;
    }
    let epoch = barge.epoch();
    let speech = Arc::clone(speech);
    let barge = Arc::clone(barge);
    let sample_rate = config.capture_sample_rate();
    kovi::tokio::spawn(async move {
        match speech.preview(&pcm, sample_rate).await {
            Ok(text) if classify_preview(&text) == PreviewVerdict::Word => {
                info!(
                    "[qq_call] 预览识别到实词，抢先打断: {}",
                    truncate(&text, 40)
                );
                barge.confirm_word(epoch);
            }
            Ok(_) => {}
            Err(error) => {
                // 服务忙、超时都只影响打断提速，不影响通话本身。
                debug!("[qq_call] 预览识别未完成（忽略）: {error}");
            }
        }
    });
}

/// 把一条合成流写进播放流，直到读完或被打断。
///
/// 只在真正写音频时才把 `speaking` 置位：合成等待期间采集链不该被
/// 回声门槛限制，否则对方在等首包时说的话会被吞掉。
async fn pump(
    playback: &mut Playback,
    stream: &mut crate::speech::SpeechStream,
    barge: &BargeSignal,
) -> anyhow::Result<()> {
    let mut speaking: Option<SpeakingGuard<'_>> = None;
    loop {
        if barge.interrupted() {
            info!("[qq_call] 对方插话，打断播放");
            return Ok(());
        }
        match stream
            .next_chunk()
            .await
            .map_err(|error| anyhow::anyhow!("读取合成音频失败: {error}"))?
        {
            Some(chunk) => {
                if speaking.is_none() {
                    barge.set_speaking(true);
                    speaking = Some(SpeakingGuard(barge));
                }
                playback
                    .write(&chunk)
                    .await
                    .map_err(|error| anyhow::anyhow!("写入播放流失败: {error}"))?;
            }
            None => return Ok(()),
        }
    }
}

/// 句间停顿长度。真人的换气不是固定值，80~220 ms 抖一下反而更像说话。
///
/// 不引入随机数依赖：用时钟纳秒的低位做抖动，够用且不影响可测试性
/// （测试不依赖具体值）。
fn sentence_gap_ms() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    80 + nanos % 141
}

/// 生成一段静音 PCM（单声道 S16LE）。
fn silence_pcm(sample_rate: u32, millis: u32) -> Vec<u8> {
    let samples = sample_rate as usize * millis as usize / 1_000;
    vec![0_u8; samples * 2]
}

/// 在第一句结束处切开。只认句末标点，不切逗号——逗号切开会毁掉韵律。
///
/// 连续的句末标点（`……`、`！？`）一起归第一句，避免把半截标点念成一句。
fn split_first_sentence(text: &str) -> (&str, &str) {
    let mut cut = None;
    for (index, ch) in text.char_indices() {
        if matches!(ch, '。' | '！' | '？' | '!' | '?' | '…' | '；' | ';' | '\n') {
            cut = Some(index + ch.len_utf8());
        } else if let Some(position) = cut {
            return (text[..position].trim(), text[position..].trim());
        }
    }
    (text.trim(), "")
}

/// 按字符数截断，不切坏 UTF-8。
fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    text.chars().take(max_chars).collect()
}

/// 把模型输出整理成「能念出来的话」。
///
/// 模型在聊天里会写括号舞台说明、Markdown、换行；电话里这些都会被念出来。
/// 这里去掉括号说明、压平空白，并尽量在句末标点处截断——硬切会把半句话念给
/// 对方听。
fn for_speech(text: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut depth = 0_u32;
    for ch in text.chars() {
        match ch {
            '（' | '(' | '【' | '[' => depth += 1,
            '）' | ')' | '】' | ']' => depth = depth.saturating_sub(1),
            '\n' | '\r' | '\t' => {
                if depth == 0 && !cleaned.ends_with(' ') {
                    cleaned.push(' ');
                }
            }
            '*' | '`' | '#' if depth == 0 => {}
            _ if depth == 0 => cleaned.push(ch),
            _ => {}
        }
    }
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() <= max_chars {
        return cleaned;
    }
    // 在预算内最后一个句末标点处截断；没有就退到逗号；再没有才硬切。
    let mut budget = 0_usize;
    let mut cut = None;
    for (index, ch) in cleaned.char_indices() {
        budget += 1;
        if budget > max_chars {
            break;
        }
        if matches!(ch, '。' | '！' | '？' | '!' | '?' | '…' | '；' | ';') {
            cut = Some(index + ch.len_utf8());
        }
        if cut.is_none() && matches!(ch, '，' | ',' | '、') {
            cut = Some(index + ch.len_utf8());
        }
    }
    match cut {
        Some(end) => cleaned[..end].trim().to_owned(),
        None => cleaned.chars().take(max_chars).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::truncate;

    #[test]
    fn truncate_keeps_utf8_whole() {
        assert_eq!(truncate("你好呀", 2), "你好");
        assert_eq!(truncate("你好呀", 8), "你好呀");
        assert_eq!(truncate("", 3), "");
    }

    #[test]
    fn speech_text_drops_stage_directions_and_markdown() {
        let text = "（笑）好呀，**我等你**。\n你先忙。";
        assert_eq!(super::for_speech(text, 80), "好呀，我等你。 你先忙。");
    }

    #[test]
    fn speech_text_cuts_at_the_last_sentence_end() {
        let text = "第一句话说完了。第二句话还没说完就被截断";
        assert_eq!(super::for_speech(text, 12), "第一句话说完了。");
    }

    #[test]
    fn speech_text_falls_back_to_comma_then_hard_cut() {
        assert_eq!(super::for_speech("前面很长很长，后面", 7), "前面很长很长，");
        assert_eq!(super::for_speech("没有标点的一句话", 4), "没有标点");
    }

    #[test]
    fn first_sentence_splits_at_sentence_end() {
        assert_eq!(
            super::split_first_sentence("你好呀。今天怎么样？"),
            ("你好呀。", "今天怎么样？")
        );
        assert_eq!(
            super::split_first_sentence("好！？真的吗"),
            ("好！？", "真的吗"),
            "连续句末标点应一起归第一句"
        );
    }

    #[test]
    fn first_sentence_keeps_single_sentence_whole() {
        assert_eq!(
            super::split_first_sentence("没有句末标点的一句话"),
            ("没有句末标点的一句话", "")
        );
        assert_eq!(super::split_first_sentence("……"), ("……", ""));
        assert_eq!(super::split_first_sentence(""), ("", ""));
    }

    #[test]
    fn first_sentence_does_not_split_at_commas() {
        assert_eq!(
            super::split_first_sentence("先说一句，再说一句。然后"),
            ("先说一句，再说一句。", "然后")
        );
    }

    #[test]
    fn first_sentence_treats_newline_as_end() {
        assert_eq!(
            super::split_first_sentence("第一行\n第二行"),
            ("第一行", "第二行")
        );
    }

    #[test]
    fn preview_classification_separates_fillers_from_words() {
        use super::PreviewVerdict;

        assert_eq!(super::classify_preview("嗯。"), PreviewVerdict::Filler);
        assert_eq!(super::classify_preview("对对对"), PreviewVerdict::Filler);
        assert_eq!(super::classify_preview("好的呀"), PreviewVerdict::Filler);
        assert_eq!(super::classify_preview("   "), PreviewVerdict::Empty);
        assert_eq!(
            super::classify_preview("嗯，你说什么"),
            PreviewVerdict::Word
        );
        assert_eq!(super::classify_preview("我觉得可以"), PreviewVerdict::Word);
        assert_eq!(
            super::classify_preview("今天"),
            PreviewVerdict::Word,
            "两个字的实词不是附和"
        );
    }

    #[test]
    fn sentence_gap_stays_in_a_human_range() {
        for _ in 0..200 {
            let gap = super::sentence_gap_ms();
            assert!(
                (80..=220).contains(&gap),
                "换气停顿应在 80~220 ms，实际 {gap}"
            );
        }
    }

    #[test]
    fn repeated_utterance_is_detected() {
        let recent = super::RecentUtterances::new();
        assert!(!recent.is_repeat("能不能听懂？"));
        assert!(recent.is_repeat("能不能听懂？"), "逐字重复应被识别为回声");
    }

    #[test]
    fn one_word_recognition_drift_still_counts_as_repeat() {
        let recent = super::RecentUtterances::new();
        assert!(!recent.is_repeat("今天天气不错"));
        assert!(
            recent.is_repeat("今天天气不错呀"),
            "只多一个语气词仍算同一句"
        );
    }

    #[test]
    fn different_questions_are_not_deduped() {
        let recent = super::RecentUtterances::new();
        assert!(!recent.is_repeat("能不能听懂？"));
        assert!(
            !recent.is_repeat("不是怎么一直重复啊"),
            "措辞不同就是新问题"
        );
        assert!(!recent.is_repeat("你怎么一直重复？"));
    }

    #[test]
    fn short_utterances_never_deduped() {
        let recent = super::RecentUtterances::new();
        assert!(!recent.is_repeat("喂？"));
        assert!(!recent.is_repeat("喂？"), "短追问不参与去重");
    }
}
