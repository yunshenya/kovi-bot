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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// 待回复队列上限。回复链明显落后时丢弃新片段，而不是无限堆积。
const JOB_QUEUE: usize = 4;
/// 桥状态轮询间隔。
const BRIDGE_POLL: Duration = Duration::from_millis(500);
/// 连续多少次桥请求失败就结束这通电话。
const BRIDGE_FAILURE_LIMIT: u32 = 5;
/// 结束通话时等回复链收尾的时间。
const RESPONDER_DRAIN: Duration = Duration::from_secs(3);

/// 回复链共享的两个开关：插话与挂断。
#[derive(Clone)]
struct CallFlags {
    barge: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
}

/// 一次通话的结果，只用于日志与后续统计。
pub(crate) struct CallOutcome {
    pub(crate) turns: u32,
    pub(crate) duration: Duration,
    pub(crate) reason: &'static str,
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
        let barge = AtomicBool::new(false);
        let _ = speak(&speech, &config, config.refuse_message(), &barge, None).await;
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
    let barge = Arc::new(AtomicBool::new(false));
    let flags = CallFlags {
        barge: Arc::clone(&barge),
        ended: Arc::clone(&ended),
    };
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

    // 开场白：先出声，让对方知道通了。
    let greet = config.greeting().trim().to_owned();
    if !greet.is_empty() {
        let barge = Arc::clone(&barge);
        if let Err(error) = speak(&speech, &config, &greet, &barge, None).await {
            warn!("[qq_call] 开场白失败: {error}");
        }
    }

    // 垫音：在 LLM 回合的空档里先“嗯……”一声。合成本身失败不影响通话。
    let filler = prepare_filler(&speech).await;
    if filler.is_some() {
        info!("[qq_call] 垫音已就绪");
    }

    let (utterances, receiver) = mpsc::channel::<Vec<u8>>(JOB_QUEUE);
    let responder = {
        let config = Arc::clone(&config);
        let speech = Arc::clone(&speech);
        let flags = flags.clone();
        let name = name.clone();
        let filler = filler.clone();
        kovi::tokio::spawn(async move {
            let mut turns = 0_u32;
            let mut receiver = receiver;
            while let Some(pcm) = receiver.recv().await {
                if flags.ended.load(Ordering::Relaxed) {
                    break;
                }
                turns += 1;
                if let Err(error) =
                    respond_once(&speech, &config, peer, &name, &pcm, &flags, filler.clone()).await
                {
                    warn!("[qq_call] 第 {turns} 轮失败: {error}");
                }
            }
            turns
        })
    };

    let mut segmenter = Segmenter::new(
        config.frame_ms(),
        config.end_of_speech_frames(),
        config.barge_in_speech_frames(),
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
                let outcome = segmenter.push(bytes);
                if outcome.speech_started {
                    barge.store(true, Ordering::Relaxed);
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

/// 一轮：识别 → 回合 → 播放。
async fn respond_once(
    speech: &SpeechClient,
    config: &QqCallConfig,
    peer: i64,
    name: &str,
    pcm: &[u8],
    flags: &CallFlags,
    filler: Option<(Vec<u8>, u32)>,
) -> anyhow::Result<()> {
    let text = speech
        .transcribe(pcm, config.capture_sample_rate())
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

    // 垫音先开口，把模型这几秒的空档填上；它和回复共用同一条 pacat 流，
    // 所以不会出现两条音频叠在一起。
    flags.barge.store(false, Ordering::Relaxed);
    let mut playback = match filler {
        Some((pcm, rate)) => match Playback::spawn(config, rate) {
            Ok(mut playback) => {
                if let Err(error) = playback.write(&pcm).await {
                    warn!("[qq_call] 垫音写入失败: {error}");
                    playback.interrupt().await;
                    None
                } else {
                    Some(playback)
                }
            }
            Err(error) => {
                warn!("[qq_call] 垫音播放流启动失败: {error}");
                None
            }
        },
        None => None,
    };

    let Some(reply) = crate::surf_entry::run_call_turn(peer, name, text).await else {
        if let Some(playback) = playback.as_mut() {
            let _ = playback.finish().await;
        }
        return Ok(());
    };
    if flags.ended.load(Ordering::Relaxed) {
        if let Some(playback) = playback.as_mut() {
            playback.interrupt().await;
        }
        return Ok(());
    }
    let reply = for_speech(&reply, config.max_reply_chars());
    info!(
        "[qq_call] 她回（{} 字）: {}",
        reply.chars().count(),
        truncate(&reply, 120)
    );
    speak(speech, config, &reply, &flags.barge, playback).await
}

/// 预合成一句很短的垫音，用来填住模型回合的空档。
async fn prepare_filler(speech: &SpeechClient) -> Option<(Vec<u8>, u32)> {
    let mut stream = match speech.synthesize("嗯……").await {
        Ok(stream) => stream,
        Err(error) => {
            warn!("[qq_call] 垫音合成失败，跳过: {error}");
            return None;
        }
    };
    let rate = stream.sample_rate();
    let mut pcm = Vec::new();
    loop {
        match stream.next_chunk().await {
            Ok(Some(chunk)) => pcm.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(error) => {
                warn!("[qq_call] 垫音读取失败，跳过: {error}");
                return None;
            }
        }
    }
    if pcm.is_empty() {
        return None;
    }
    Some((pcm, rate))
}

/// 合成并播放一段话。对方开口时中断播放。
async fn speak(
    speech: &SpeechClient,
    config: &QqCallConfig,
    text: &str,
    barge: &AtomicBool,
    playback: Option<Playback>,
) -> anyhow::Result<()> {
    let text = text.trim();
    if text.is_empty() {
        if let Some(mut playback) = playback {
            playback.finish().await.ok();
        }
        return Ok(());
    }
    let mut stream = speech
        .synthesize(text)
        .await
        .map_err(|error| anyhow::anyhow!("合成失败: {error}"))?;
    let rate = stream.sample_rate();
    let mut playback = match playback {
        Some(playback) if playback.sample_rate() == rate => playback,
        Some(mut old) => {
            old.interrupt().await;
            Playback::spawn(config, rate)
                .map_err(|error| anyhow::anyhow!("无法播放合成音频: {error}"))?
        }
        None => {
            barge.store(false, Ordering::Relaxed);
            Playback::spawn(config, rate)
                .map_err(|error| anyhow::anyhow!("无法播放合成音频: {error}"))?
        }
    };
    loop {
        if barge.load(Ordering::Relaxed) {
            info!("[qq_call] 对方插话，打断播放");
            playback.interrupt().await;
            return Ok(());
        }
        match stream
            .next_chunk()
            .await
            .map_err(|error| anyhow::anyhow!("读取合成音频失败: {error}"))?
        {
            Some(chunk) => playback
                .write(&chunk)
                .await
                .map_err(|error| anyhow::anyhow!("写入播放流失败: {error}"))?,
            None => break,
        }
    }
    playback
        .finish()
        .await
        .map_err(|error| anyhow::anyhow!("播放收尾失败: {error}"))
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
}
