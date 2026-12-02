// SPDX-License-Identifier: GPL-3.0-only
//! surfcore default configuration constants (reserved2 engine), copied
//! verbatim from `loadConfig()` in surfcore `src/bridge.js` (59ec306).
//! Each item cites the defining line. Persona-specific defaults
//! (surfcore's 小鲸鱼 keyword list) are kept only as the parity reference;
//! the live vocabulary comes from the role pack ([`crate::persona`]).

/// `socialV2.autoReplyCheckMs` — surfcore `src/bridge.js:892`.
pub const AUTO_REPLY_CHECK_MS: f64 = 30000.0;
/// `socialV2.wake.defaultMode` — surfcore `src/bridge.js:928`.
pub const WAKE_DEFAULT_MODE: &str = "diving";
/// `socialV2.wake.preSleepWaitMs` — surfcore `src/bridge.js:930`.
pub const PRE_SLEEP_WAIT_MS: f64 = 300000.0;
/// `socialV2.wake.recommendedDefaultInfinite` — surfcore `src/bridge.js:931`.
pub const RECOMMENDED_DEFAULT_INFINITE: bool = true;
/// `socialV2.wake.sleepMinMs` — surfcore `src/bridge.js:932`.
pub const SLEEP_MIN_MS: f64 = 60000.0;
/// `socialV2.wake.recommendedSleepMinMs` — surfcore `src/bridge.js:934`.
pub const RECOMMENDED_SLEEP_MIN_MS: f64 = 300000.0;
/// `socialV2.wake.recommendedSleepMaxMs` — surfcore `src/bridge.js:935`.
pub const RECOMMENDED_SLEEP_MAX_MS: f64 = 7200000.0;
/// `socialV2.wake.recommendedProbability` — surfcore `src/bridge.js:936`.
/// 2026-11-04：0.05 → 0.15。主人要求她在群里更主动地接话；这个值同时是
/// 新会话的默认概率与提示里的推荐值。
pub const RECOMMENDED_PROBABILITY: f64 = 0.15;
/// 大群（≥200 人或 10 分钟 ≥60 条）也保留一点主动机会。surfcore 的 large
/// 档位把 probability 完全关掉，结果活跃群只剩 @ 能叫醒她；这里给 large
/// 单独一条低频通道，避免把大群变成完全静音。
pub const LARGE_GROUP_SOFT_PROBABILITY: f64 = 0.02;
/// 大群未点名插话的最小间隔。普通群用更短的 [`INTERJECT_COOLDOWN_MS`]。
///
/// 2026-11-13：30 分钟 → 60 分钟。大群的兜底通道要比普通群更紧，否则
/// 「大群插话比小群还密」——原来的 30 分钟和普通群调完后的间隔一样长。
pub const LARGE_GROUP_SOFT_GAP_MS: f64 = 60.0 * 60.0 * 1000.0;
/// 普通群里，两次没被点名的 probability 插话至少隔这么久。
///
/// 2026-11-13：10 分钟 → 30 分钟。线上群 641996763 一天里 33 条发言有 30 条
/// 来自没被点名的软唤醒（probability 23 条），群友已经在说「咋老插话呢」
/// 「闭嘴」。配合 [`INTERJECT_PER_HOUR`] = 1，实际节奏是「一小时最多一次」。
pub const INTERJECT_COOLDOWN_MS: f64 = 30.0 * 60.0 * 1000.0;
/// 同一群一小时内最多几次没被点名的 probability 插话。
///
/// 2026-11-13：4 → 1。滑动一小时窗口里只要插过一句，这一小时就不再开口；
/// 想让她在某个群更活跃，应该调该群的 `probability`，而不是放开小时上限。
pub const INTERJECT_PER_HOUR: usize = 1;
/// 大群的小时上限，比普通群更低——两个都是 1，这里保留独立的常量是因为
/// 大群还有更长的间隔，将来也可能再单独下调。
pub const LARGE_INTERJECT_PER_HOUR: usize = 1;
/// `socialV2.wake.maxWakePerMinute` — surfcore `src/bridge.js:944`.
pub const MAX_WAKE_PER_MINUTE: f64 = 1.0;
/// `socialV2.wake.maxWakePerHour` — surfcore `src/bridge.js:945`.
pub const MAX_WAKE_PER_HOUR: f64 = 12.0;
/// `socialV2.wake.noActionLimit` — surfcore `src/bridge.js:946`.
pub const NO_ACTION_LIMIT: f64 = 3.0;
/// `socialV2.wake.backlogMaxSessions` — surfcore `src/bridge.js:949`.
pub const BACKLOG_MAX_SESSIONS: f64 = 3.0;
/// `socialV2.send.burstMaxMessages` — surfcore `src/bridge.js:954`.
pub const BURST_MAX_MESSAGES: f64 = 8.0;
/// `socialV2.send.burstIntervalMinMs` — surfcore `src/bridge.js:955`.
pub const BURST_INTERVAL_MIN_MS: f64 = 1000.0;
/// `socialV2.send.burstIntervalMaxMs` — surfcore `src/bridge.js:956`.
pub const BURST_INTERVAL_MAX_MS: f64 = 3000.0;
/// `socialV2.send.longGapProbability` — surfcore `src/bridge.js:957`.
pub const LONG_GAP_PROBABILITY: f64 = 0.2;
/// `socialV2.send.longGapMinMs` — surfcore `src/bridge.js:958`.
pub const LONG_GAP_MIN_MS: f64 = 5000.0;
/// `socialV2.send.longGapMaxMs` — surfcore `src/bridge.js:959`.
pub const LONG_GAP_MAX_MS: f64 = 10000.0;
/// `socialV2.send.maxSendPerMinute` — surfcore `src/bridge.js:960`.
pub const MAX_SEND_PER_MINUTE: f64 = 8.0;
/// `socialV2.send.maxSendPerHour` — surfcore `src/bridge.js:961`.
pub const MAX_SEND_PER_HOUR: f64 = 60.0;
/// `socialV2.send.maxMessageChars` — surfcore `src/bridge.js:962`.
pub const MAX_MESSAGE_CHARS: f64 = 500.0;
/// `socialV2.send.maxGapMs` — surfcore `src/bridge.js:963`.
pub const MAX_GAP_MS: f64 = 10000.0;
/// `socialV2.send.gapBaseMs` — surfcore `src/bridge.js:964`.
pub const GAP_BASE_MS: f64 = 800.0;
/// `socialV2.send.gapPerCharMs` — surfcore `src/bridge.js:965`.
pub const GAP_PER_CHAR_MS: f64 = 20.0;
/// 分条间隔的产品口径（**不是** surfcore 原值）：2026-12-02 主人反馈「打字太快」，
/// auto 档从 1–3s 放到 2–5s。`compute_gaps_v2` 的 surfcore 默认值保持原样，
/// 由发送工具显式传这份配置。
pub const SEND_GAP_MIN_MS: f64 = 2_000.0;
pub const SEND_GAP_MAX_MS: f64 = 5_000.0;
/// Consecutive OneBot failures before auto-wakes pause. surfcore
/// `SEND_CHANNEL_SUSPEND_MS` — `src/bridge.js:3770`.
pub const SEND_CHANNEL_SUSPEND_MS: f64 = 30.0 * 60.0 * 1000.0;
/// `socialV2.wait.defaultMs` — surfcore `src/bridge.js:979`.
pub const WAIT_DEFAULT_MS: f64 = 30000.0;
/// `socialV2.wait.minMs` — surfcore `src/bridge.js:980`.
pub const WAIT_MIN_MS: f64 = 5000.0;
/// `socialV2.wait.maxMs` — surfcore `src/bridge.js:981`.
pub const WAIT_MAX_MS: f64 = 600000.0;
/// `socialV2.wait.defaultQuietMs` — surfcore `src/bridge.js:982`.
pub const WAIT_DEFAULT_QUIET_MS: f64 = 8000.0;
/// `socialV2.wait.minQuietAfterNewMs` — surfcore `src/bridge.js:983`.
pub const WAIT_MIN_QUIET_AFTER_NEW_MS: f64 = 10000.0;
/// `socialV2.sticker.promptMaxStickers` — surfcore `src/bridge.js:990`.
pub const STICKER_PROMPT_MAX: f64 = 8.0;
/// `socialV2.proactive.checkIntervalMinMs` — surfcore `src/bridge.js:1000`.
pub const PROACTIVE_CHECK_MIN_MS: f64 = 1_800_000.0;
/// `socialV2.proactive.checkIntervalMaxMs` — surfcore `src/bridge.js:1001`.
pub const PROACTIVE_CHECK_MAX_MS: f64 = 5_400_000.0;
/// `socialV2.proactive.idleThresholdMs` — surfcore `src/bridge.js:1002`.
pub const PROACTIVE_IDLE_THRESHOLD_MS: f64 = 900_000.0;
/// `socialV2.proactive.probability` — surfcore `src/bridge.js:1003`.
pub const PROACTIVE_PROBABILITY: f64 = 0.3;
/// 主动冒泡的“新鲜度”上限：群安静超过 45 分钟，最近一条已经是旧话，
/// 这时候再醒就是翻旧账。`group_quiet` 只要求安静 ≥15 分钟，需要这个上界
/// 把“刚安静下来”的窗口夹出来。
pub(crate) const PROACTIVE_STALE_MS: f64 = 45.0 * 60.0 * 1000.0;

/// 群聊里可按人节流的硬直呼（@ / 叫名字 / 拍一拍）在她刚发完言后的冷却：
/// 这段时间里新的直呼不立即唤醒，排到窗口结束、和后面的消息合并成一次回答。
/// `admin` 是运维指令、`private` 是私聊，不走这条。
pub(crate) const DIRECT_WAKE_MIN_GAP_MS: f64 = 45_000.0;
/// 硬直呼的滑动窗口与窗口内上限：10 分钟最多 3 轮。
pub(crate) const DIRECT_WAKE_WINDOW_MS: f64 = 600_000.0;
pub(crate) const DIRECT_WAKES_PER_WINDOW: usize = 3;
/// 撞上 10 分钟上限时，最多愿意等这么久再补一次；再久就不补了（补上来
/// 的是几分钟前的话）。
pub(crate) const DIRECT_RETRY_MAX_MS: f64 = 120_000.0;
/// `socialV2.context.recentLimit` — surfcore `src/bridge.js:1010`.
pub const CONTEXT_RECENT_LIMIT: f64 = 100.0;
/// `socialV2.context.unreadLimit` — surfcore `src/bridge.js:1011`.
pub const CONTEXT_UNREAD_LIMIT: f64 = 30.0;
/// `socialV2.context.contextWindow` — surfcore `src/bridge.js:1012`.
pub const CONTEXT_WINDOW: f64 = 20.0;
// `wakeMessageLimit` / `wakeRecentLimit` / `wakeMaxChars` / `wakeFoldOld`
// 随 JSON 快照一起退役：唤醒改成真正的多轮 messages 后，窗口与每条长度由
// `chat_turns` 的 `HISTORY_TURNS` / `CURRENT_MESSAGES` / `_CHARS` 决定。
/// `socialV2.history.limit` — surfcore `src/bridge.js:1025`.
pub const HISTORY_LIMIT: f64 = 30.0;
/// `socialV2.history.maxAgeMinutes` — surfcore `src/bridge.js:1026`.
pub const HISTORY_MAX_AGE_MINUTES: f64 = 720.0;
/// `socialV2.initialPromptMaxChars` — surfcore `src/bridge.js:1032`.
pub const INITIAL_PROMPT_MAX_CHARS: f64 = 2000.0;
/// `socialV2.media.maxBytes` — surfcore `src/bridge.js:1036`.
pub const MEDIA_MAX_BYTES: f64 = 8_388_608.0;
/// `socialV2.media.maxPixels` — surfcore `src/bridge.js:1037`.
pub const MEDIA_MAX_PIXELS: f64 = 64_000_000.0;
/// `socialV2.media.maxCount` — surfcore `src/bridge.js:1038`.
pub const MEDIA_MAX_COUNT: f64 = 5.0;
/// `socialV2.wake.recommendedKeywords` (小鲸鱼 persona; parity reference only) — surfcore `src/bridge.js:937`.
pub const SURFCORE_RECOMMENDED_KEYWORDS: [&str; 16] = [
    "小鲸鱼",
    "DeepSeek",
    "deepseek",
    "DS",
    "D老师",
    "d老师",
    "D指导",
    "d指导",
    "D师傅",
    "d师傅",
    "深度求索",
    "大肥鱼",
    "鲸鱼",
    "DeepSeek V3",
    "DeepSeek R1",
    "R1",
];
/// `social.mustReplyKeywords` (小鲸鱼 persona; parity reference only) — surfcore `src/bridge.js:880`.
pub const SURFCORE_MUST_REPLY_KEYWORDS: [&str; 6] =
    ["deepseek", "小鲸鱼", "大肥鱼", "鲸鱼", "d指导", "在吗"];
/// per-session media store cap — surfcore `src/bridge.js:9377`.
pub const MAX_MEDIA_STORE_PER_KEY: f64 = 500.0;
/// busy-period pending wake reasons cap — surfcore `src/bridge.js:13741`.
pub const PENDING_WAKE_REASONS_MAX: usize = 20;
/// mode refresh / health poll — surfcore `src/bridge.js:3698`.
pub const CHECK_DSH_INTERVAL_MS: f64 = 5000.0;
/// history catch-up throttle — surfcore `src/bridge.js:14052`.
pub const HISTORY_CATCHUP_THROTTLE_MS: f64 = 10000.0;
/// `SLANG_MAX_ENTRIES` — surfcore `src/slang-learner.js:46`.
pub const SLANG_MAX_ENTRIES: f64 = 2000.0;
