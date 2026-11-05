//! QQ 实时语音通话。
//!
//! QQ 的通话能力不在 OneBot 11 协议里，NapCat 也没有公开接口；现实可行的做法
//! 是把媒体链路交给一个独立的 NapCat AV 桥（外部插件 + 第二个加载 QQ 自带
//! AVSDK 的进程），桥负责来电信令、自动接听和原生音频设备，并在回环上暴露
//! 一个最小的通话状态接口。本模块因此只做四件事：
//!
//! 1. 轮询桥的 `GET /v1/calls/current`，把「已进房」当成一次会话的开始；
//! 2. 从桥的 speaker monitor 采集对方声音，用能量 VAD 切句；
//! 3. 调本机语音服务识别，再走 surf 的回合逻辑生成回复；
//! 4. 调本机语音服务合成，流式写进桥的虚拟麦克风。
//!
//! 默认关闭；`qq_call.enabled = false` 时不会启动任何任务、不会碰桥。

mod audio;
mod bridge;
mod session;
mod telephony;
mod vad;

use crate::config::QqCallConfig;
pub(crate) use bridge::BridgeClient;
use bridge::CallPhase;
use kovi::tokio::time::{Duration, sleep};
use std::sync::Arc;
use std::time::Instant;
use tracing::{info, warn};

/// 桥离线时重复日志的最短间隔，避免每 500 ms 刷一行。
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(300);

/// 启动通话监管任务。配置关闭时什么都不做。
pub(crate) fn spawn(main_admin: Option<i64>) {
    let config = crate::config::get().qq_call().clone();
    if !config.enabled() {
        info!("[qq_call] 未启用");
        return;
    }
    info!(
        "[qq_call] 已启用：桥={} 采集={} 播放={}",
        config.bridge_url(),
        config.capture_device(),
        config.playback_device()
    );
    kovi::tokio::spawn(async move {
        if let Err(error) = supervise(config, main_admin).await {
            warn!("[qq_call] 监管任务退出: {error}");
        }
    });
}

async fn supervise(config: QqCallConfig, main_admin: Option<i64>) -> anyhow::Result<()> {
    let bridge = Arc::new(BridgeClient::new(&config)?);
    let speech = Arc::new(crate::speech::SpeechClient::new(&config)?);
    let config = Arc::new(config);
    if let Err(error) = speech.health().await {
        warn!("[qq_call] 语音服务当前不可用（通话时会重试）: {error}");
    }
    let mut last_error_log = Instant::now()
        .checked_sub(ERROR_LOG_INTERVAL)
        .unwrap_or_else(Instant::now);
    let mut last_phase = CallPhase::Unknown;

    loop {
        if !crate::config::get().qq_call().enabled() {
            info!("[qq_call] 配置已关闭，监管任务退出");
            return Ok(());
        }
        match bridge.current_call().await {
            Ok(state) => {
                let phase = state.phase();
                if phase != last_phase {
                    info!("[qq_call] 桥阶段: {}", state.phase.as_str());
                    last_phase = phase;
                }
                if phase == CallPhase::Connected {
                    let outcome = session::run_call(
                        Arc::clone(&config),
                        Arc::clone(&bridge),
                        Arc::clone(&speech),
                        state,
                        main_admin,
                    )
                    .await;
                    info!(
                        "[qq_call] 本轮通话结束：轮数={} 时长={}s 原因={}",
                        outcome.turns,
                        outcome.duration.as_secs(),
                        outcome.reason
                    );
                    // 刚挂断的瞬间桥可能还停在 ending/ended；等一个轮询周期再读。
                    continue;
                }
            }
            Err(error) => {
                if last_error_log.elapsed() >= ERROR_LOG_INTERVAL {
                    warn!("[qq_call] 桥不可用: {error}");
                    last_error_log = Instant::now();
                }
            }
        }
        sleep(Duration::from_millis(config.poll_interval_ms().max(100))).await;
    }
}
