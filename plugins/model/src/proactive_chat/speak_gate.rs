//! 无依据主动开口之前的本地闸门。
//!
//! 想法来自「峰时少说、谷时多说」：在把回合交进 Core、花掉模型 token 之前，先用
//! 本机时钟和一枚骰子决定要不要开口。这里的代码是按芸汐现有的主动链路写的，
//! 不是把别的插件搬进来。
//!
//! 它不读消息正文，也不做关键词意图判断。有由头的跟进（承诺、未闭合线索、
//! 纪念日、唤醒、主人关怀）不进这里，仍走原来的配额、回复后缓和与夜间限制。
//! 动机打分、好奇子配额、`post_reply_calm` 都留在原处：这道闸只决定无依据的
//! 那一次要不要去问 Core。
//!
//! 命中线（万分比，10000 = 100%）：
//!
//! ```text
//! 命中线 = min(10000,
//!     峰或谷的基础百分比 × 100 × 时机因子
//!     + min(加成上限, 连着没中次数 × 每次加成) × 100)
//! ```
//!
//! 骰子落在命中线**以下**才放行。时机因子：距她上一次可见回复还很近时压低，
//! 冷了很久时抬高，中间或没有记录时为 1。连着没中只记在进程内存里，重启归零；
//! 掷中（含试运行掷中）清零。后面的配额或缓和仍可能拦住，那一次不算没掷中。

use chrono::{DateTime, Datelike, Timelike, Utc};
use std::sync::Mutex;

use crate::config::{ParsedSpeakWindow, SpeakGateConfig};

const RATE_SCALE: u32 = 10_000;

static CONSECUTIVE_MISSES: Mutex<u32> = Mutex::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PriceBand {
    Peak,
    Valley,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimingKind {
    Recent,
    Neutral,
    LongSilence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct GateFacts {
    band: PriceBand,
    timing: TimingKind,
    factor_millis: u32,
    base_percent: u8,
    boost_points: u32,
    pub(super) rate_bp: u32,
    roll_bp: u32,
    silence_secs: Option<u64>,
    misses: u32,
    dry_run: bool,
}

/// 一次本地闸门的结论。只有 [`SpeakGateDecision::Speak`] 可以接着提交回合。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpeakGateDecision {
    /// 闸门关着。调用方应退回原来的固定概率骰子，不要把这个值当成「拒绝」。
    Inactive,
    /// 时区或窗口解析失败。不掷骰、不提交。
    Unusable,
    Reject(GateFacts),
    /// 试运行掷中。记账，但不提交、不发出去。
    WouldSpeak(GateFacts),
    Speak(GateFacts),
}

impl SpeakGateDecision {
    pub(super) const fn admits_proactive_model_call(self) -> bool {
        matches!(self, Self::Speak(_))
    }

    #[cfg(test)]
    const fn rate_bp(self) -> Option<u32> {
        match self {
            Self::Reject(facts) | Self::WouldSpeak(facts) | Self::Speak(facts) => {
                Some(facts.rate_bp)
            }
            Self::Inactive | Self::Unusable => None,
        }
    }

    #[cfg(test)]
    const fn band(self) -> Option<PriceBand> {
        match self {
            Self::Reject(facts) | Self::WouldSpeak(facts) | Self::Speak(facts) => Some(facts.band),
            Self::Inactive | Self::Unusable => None,
        }
    }

    fn metric_key(self) -> Option<&'static str> {
        match self {
            Self::Inactive => None,
            Self::Unusable => Some("speak_gate_unusable"),
            Self::Reject(_) => Some("speak_gate_reject"),
            Self::WouldSpeak(_) => Some("speak_gate_would_speak"),
            Self::Speak(_) => Some("speak_gate_speak"),
        }
    }

    pub(super) fn log_line(self) -> String {
        match self {
            Self::Inactive => "[SPEAK_GATE] outcome=inactive".to_owned(),
            Self::Unusable => "[SPEAK_GATE] outcome=unusable reason=clock_or_window".to_owned(),
            Self::Reject(facts) => format_facts("reject", facts),
            Self::WouldSpeak(facts) => format_facts("would_speak", facts),
            Self::Speak(facts) => format_facts("speak", facts),
        }
    }
}

fn format_facts(outcome: &str, facts: GateFacts) -> String {
    let silence = facts
        .silence_secs
        .map_or_else(|| "none".to_owned(), |secs| secs.to_string());
    format!(
        "[SPEAK_GATE] outcome={outcome} band={} base={}% timing={} factor={:.3} boost_points={} rate={} roll={} silence_secs={silence} misses={} dry_run={}",
        band_slug(facts.band),
        facts.base_percent,
        timing_slug(facts.timing),
        f64::from(facts.factor_millis) / 1000.0,
        facts.boost_points,
        format_percent(facts.rate_bp),
        format_percent(facts.roll_bp),
        facts.misses,
        facts.dry_run,
    )
}

/// 闸门没放行时，不得进入会花模型 token 的提交。
pub(super) fn admits_proactive_model_call(decision: &SpeakGateDecision) -> bool {
    decision.admits_proactive_model_call()
}

pub(super) fn record(decision: &SpeakGateDecision) {
    if let Some(key) = decision.metric_key() {
        crate::metrics::record_named(key, 1);
    }
    if !matches!(decision, SpeakGateDecision::Inactive) {
        kovi::log::info!("{}", decision.log_line());
    }
}

/// 生产路径：读连击计数、掷本地骰子、按结果更新计数。不调用模型。
pub(super) fn sample(config: &SpeakGateConfig, silence_secs: Option<u64>) -> SpeakGateDecision {
    use rand::RngExt;
    let roll_bp = rand::rng().random_range(0..RATE_SCALE);
    sample_at(config, Utc::now(), silence_secs, roll_bp)
}

fn sample_at(
    config: &SpeakGateConfig,
    now: DateTime<Utc>,
    silence_secs: Option<u64>,
    roll_bp: u32,
) -> SpeakGateDecision {
    let mut misses = CONSECUTIVE_MISSES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let decision = decide(config, now, silence_secs, *misses, roll_bp);
    match decision {
        SpeakGateDecision::Reject(_) => *misses = misses.saturating_add(1),
        SpeakGateDecision::Speak(_) | SpeakGateDecision::WouldSpeak(_) => *misses = 0,
        SpeakGateDecision::Inactive | SpeakGateDecision::Unusable => {}
    }
    decision
}

pub(super) fn decide(
    config: &SpeakGateConfig,
    now: DateTime<Utc>,
    silence_secs: Option<u64>,
    consecutive_misses: u32,
    roll_bp: u32,
) -> SpeakGateDecision {
    if !config.enabled() {
        return SpeakGateDecision::Inactive;
    }
    let Some(band) = price_band(config, now) else {
        return SpeakGateDecision::Unusable;
    };
    let (timing, factor_millis) = timing_factor(config, silence_secs);
    let base_percent = match band {
        PriceBand::Peak => config.peak_percent(),
        PriceBand::Valley => config.valley_percent(),
    };
    let boost_points = consecutive_misses
        .saturating_mul(u32::from(config.miss_boost_points()))
        .min(u32::from(config.miss_boost_cap_points()));
    let rate_bp = rate_basis_points(base_percent, factor_millis, boost_points);
    let facts = GateFacts {
        band,
        timing,
        factor_millis,
        base_percent,
        boost_points,
        rate_bp,
        roll_bp,
        silence_secs,
        misses: consecutive_misses,
        dry_run: config.dry_run(),
    };
    let landed = roll_bp < rate_bp;
    match (landed, config.dry_run()) {
        (false, _) => SpeakGateDecision::Reject(facts),
        (true, true) => SpeakGateDecision::WouldSpeak(facts),
        (true, false) => SpeakGateDecision::Speak(facts),
    }
}

fn price_band(config: &SpeakGateConfig, now: DateTime<Utc>) -> Option<PriceBand> {
    let timezone = config.resolved_timezone()?;
    let windows = config.parsed_windows()?;
    let local = now.with_timezone(&timezone);
    let minute = u16::try_from(local.hour()).ok()? * 60 + u16::try_from(local.minute()).ok()?;
    let workday = local.weekday().num_days_from_monday() < 5;
    let peak = windows
        .iter()
        .any(|window| window_covers(window, minute, workday));
    Some(if peak {
        PriceBand::Peak
    } else {
        PriceBand::Valley
    })
}

fn window_covers(window: &ParsedSpeakWindow, minute: u16, workday: bool) -> bool {
    let day_ok = !window.weekdays_only || workday;
    day_ok && minute >= window.start_minute && minute < window.end_minute
}

fn timing_factor(config: &SpeakGateConfig, silence_secs: Option<u64>) -> (TimingKind, u32) {
    match silence_secs {
        Some(secs) if config.recent_chat_secs() > 0 && secs < config.recent_chat_secs() => (
            TimingKind::Recent,
            factor_millis(config.recent_chat_factor()),
        ),
        Some(secs) if secs >= config.long_silence_secs() => (
            TimingKind::LongSilence,
            factor_millis(config.long_silence_factor()),
        ),
        _ => (TimingKind::Neutral, 1_000),
    }
}

fn factor_millis(factor: f64) -> u32 {
    let millis = (factor * 1000.0).round();
    if !(0.0..=5_000.0).contains(&millis) {
        return 1_000;
    }
    // 范围已经钉在 0..=5000，转成整数不会截断。
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        millis as u32
    }
}

fn rate_basis_points(base_percent: u8, factor_millis: u32, boost_points: u32) -> u32 {
    let scaled = u64::from(base_percent) * 100 * u64::from(factor_millis) / 1_000;
    let boost = u64::from(boost_points) * 100;
    u32::try_from((scaled + boost).min(u64::from(RATE_SCALE))).unwrap_or(RATE_SCALE)
}

fn format_percent(basis_points: u32) -> String {
    format!("{}.{:02}%", basis_points / 100, basis_points % 100)
}

const fn band_slug(band: PriceBand) -> &'static str {
    match band {
        PriceBand::Peak => "peak",
        PriceBand::Valley => "valley",
    }
}

const fn timing_slug(timing: TimingKind) -> &'static str {
    match timing {
        TimingKind::Recent => "recent",
        TimingKind::Neutral => "neutral",
        TimingKind::LongSilence => "long_silence",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CONSECUTIVE_MISSES, PriceBand, SpeakGateDecision, admits_proactive_model_call, decide,
        sample_at,
    };
    use crate::config::{SpeakGateConfig, SpeakGateWindow};
    use chrono::{DateTime, TimeZone, Utc};

    fn shanghai(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        chrono_tz::Asia::Shanghai
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("上海没有夏令时，这一刻唯一")
            .with_timezone(&Utc)
    }

    /// 2026-10-21 是周三，10:00 落在默认峰时里。
    fn wednesday_morning() -> DateTime<Utc> {
        shanghai(2026, 10, 21, 10, 0)
    }

    fn saturday_morning() -> DateTime<Utc> {
        shanghai(2026, 10, 24, 10, 0)
    }

    fn rate(
        config: &SpeakGateConfig,
        now: DateTime<Utc>,
        silence: Option<u64>,
        misses: u32,
    ) -> u32 {
        decide(config, now, silence, misses, 0)
            .rate_bp()
            .expect("开着的闸门必须给出命中线")
    }

    #[test]
    fn dry_run_hit_and_a_miss_do_not_admit_a_model_call() {
        let live = SpeakGateConfig::default();
        let dry = SpeakGateConfig::default().with_dry_run(true);
        let valley = saturday_morning();
        let peak = wednesday_morning();
        // 谷时中性命中线 60%。roll 10% 掷中。
        let would = decide(&dry, valley, Some(3_600), 0, 1_000);
        assert!(
            matches!(would, SpeakGateDecision::WouldSpeak(_)),
            "试运行掷中必须记成 would-speak，而不是真的放行"
        );
        assert!(!admits_proactive_model_call(&would));
        let line = would.log_line();
        assert!(line.contains("outcome=would_speak"), "{line}");
        assert!(line.contains("dry_run=true"), "{line}");
        assert!(line.contains("band=valley"), "{line}");
        assert!(!line.contains("用户"), "日志里不该出现消息正文一类的词");

        let speak = decide(&live, valley, Some(3_600), 0, 1_000);
        assert!(matches!(speak, SpeakGateDecision::Speak(_)));
        assert!(admits_proactive_model_call(&speak));

        // 峰时中性命中线 20%。roll 90% 没中。试运行也不放行。
        let missed = decide(&dry, peak, Some(3_600), 0, 9_000);
        assert!(matches!(missed, SpeakGateDecision::Reject(_)));
        assert!(!admits_proactive_model_call(&missed));
        assert!(missed.log_line().contains("outcome=reject"));

        let boundary = decide(&live, peak, Some(3_600), 0, 2_000);
        assert!(
            matches!(boundary, SpeakGateDecision::Reject(_)),
            "掷到命中线本身不算掷中"
        );
        assert!(matches!(
            decide(&live, peak, Some(3_600), 0, 1_999),
            SpeakGateDecision::Speak(_)
        ));
    }

    #[test]
    fn a_disabled_gate_does_not_roll_and_a_bad_clock_does_not_spend() {
        let off = decide(
            &SpeakGateConfig::default().disabled(),
            wednesday_morning(),
            None,
            0,
            0,
        );
        assert!(matches!(off, SpeakGateDecision::Inactive));
        assert!(!admits_proactive_model_call(&off));

        let broken = decide(
            &SpeakGateConfig::default().with_timezone("Not/AZone"),
            wednesday_morning(),
            None,
            0,
            0,
        );
        assert!(matches!(broken, SpeakGateDecision::Unusable));
        assert!(!admits_proactive_model_call(&broken));
        assert!(broken.log_line().contains("outcome=unusable"));
    }

    #[test]
    fn peak_hours_speak_less_often_than_valley_hours() {
        let config = SpeakGateConfig::default();
        let silence = Some(3_600);
        let peak = rate(&config, wednesday_morning(), silence, 0);
        let lunch = rate(&config, shanghai(2026, 10, 21, 13, 0), silence, 0);
        let afternoon = rate(&config, shanghai(2026, 10, 21, 15, 30), silence, 0);
        let evening = rate(&config, shanghai(2026, 10, 21, 18, 0), silence, 0);
        let saturday = rate(&config, saturday_morning(), silence, 0);
        let sunday = rate(&config, shanghai(2026, 10, 25, 15, 0), silence, 0);
        assert_eq!(peak, 2_000, "工作日 10:00 是峰时 20%");
        assert_eq!(afternoon, 2_000, "工作日 15:30 仍是峰时");
        assert_eq!(lunch, 6_000, "午休 13:00 是谷时 60%");
        assert_eq!(evening, 6_000, "18:00 起算谷时");
        assert_eq!(saturday, 6_000, "周六上午不算峰时");
        assert_eq!(sunday, 6_000, "周日下午不算峰时");
        assert!(saturday > peak);

        // 落在两条命中线之间的同一枚骰子：谷时放行，峰时拒绝。
        let roll = 3_000;
        assert!(matches!(
            decide(&config, saturday_morning(), silence, 0, roll),
            SpeakGateDecision::Speak(_)
        ));
        assert!(matches!(
            decide(&config, wednesday_morning(), silence, 0, roll),
            SpeakGateDecision::Reject(_)
        ));
        assert_eq!(
            decide(&config, shanghai(2026, 10, 21, 9, 0), silence, 0, 0).band(),
            Some(PriceBand::Peak),
            "09:00 含在峰时里"
        );
        assert_eq!(
            decide(&config, shanghai(2026, 10, 21, 12, 0), silence, 0, 0).band(),
            Some(PriceBand::Valley),
            "12:00 不含在上午峰时里"
        );
        assert_eq!(
            decide(&config, shanghai(2026, 10, 21, 14, 0), silence, 0, 0).band(),
            Some(PriceBand::Peak)
        );
    }

    #[test]
    fn windows_follow_the_configured_timezone_and_can_ignore_weekdays() {
        let config = SpeakGateConfig::default().with_timezone("UTC");
        // 上海 10:00 = UTC 02:00，不在 UTC 的 09–12 里，所以是谷时。
        let at_shanghai_morning = wednesday_morning();
        assert_eq!(
            decide(&config, at_shanghai_morning, Some(3_600), 0, 0).band(),
            Some(PriceBand::Valley)
        );
        let utc_morning = chrono_tz::UTC
            .with_ymd_and_hms(2026, 10, 21, 10, 0, 0)
            .single()
            .expect("UTC 10:00")
            .with_timezone(&Utc);
        assert_eq!(
            decide(&config, utc_morning, Some(3_600), 0, 0).band(),
            Some(PriceBand::Peak)
        );

        let weekend_window = SpeakGateConfig::default()
            .with_windows(vec![SpeakGateWindow::at("10:00", "11:00", false)]);
        assert_eq!(
            decide(&weekend_window, saturday_morning(), Some(3_600), 0, 0).band(),
            Some(PriceBand::Peak),
            "weekdays_only = false 时周末也能算峰时"
        );
        let always_valley = SpeakGateConfig::default().with_windows(Vec::new());
        assert_eq!(
            decide(&always_valley, wednesday_morning(), Some(3_600), 0, 0).band(),
            Some(PriceBand::Valley)
        );
    }

    #[test]
    fn soon_after_chatting_suppresses_and_a_long_silence_raises() {
        let config = SpeakGateConfig::default();
        let now = wednesday_morning();
        let recent = rate(&config, now, Some(60), 0);
        let just_out = rate(&config, now, Some(1_200), 0);
        let neutral = rate(&config, now, Some(3_600), 0);
        let almost_long = rate(&config, now, Some(21_599), 0);
        let long = rate(&config, now, Some(21_600), 0);
        let unknown = rate(&config, now, None, 0);
        assert_eq!(recent, 300, "20% × 0.15 = 3%");
        assert!(recent < neutral);
        assert_eq!(just_out, neutral, "刚满 20 分钟不再算刚聊过");
        assert_eq!(neutral, 2_000);
        assert_eq!(almost_long, neutral);
        assert_eq!(long, 3_000, "20% × 1.5 = 30%");
        assert!(long > neutral);
        assert_eq!(unknown, neutral, "没有回复记录时不假装已经冷了很久");

        // 同一枚 5% 的骰子：刚聊过拒绝，中性放行。
        assert!(matches!(
            decide(&config, now, Some(60), 0, 500),
            SpeakGateDecision::Reject(_)
        ));
        assert!(matches!(
            decide(&config, now, Some(3_600), 0, 500),
            SpeakGateDecision::Speak(_)
        ));
    }

    #[test]
    fn consecutive_misses_raise_the_rate_until_the_cap() {
        let config = SpeakGateConfig::default();
        let now = wednesday_morning();
        let silence = Some(3_600);
        let none = rate(&config, now, silence, 0);
        let two = rate(&config, now, silence, 2);
        let at_cap = rate(&config, now, silence, 4);
        let over = rate(&config, now, silence, 9);
        assert_eq!(none, 2_000);
        assert_eq!(two, 4_000, "两次没中各加 10 个百分点");
        assert_eq!(at_cap, 6_000, "四次没中顶到 +40");
        assert_eq!(over, at_cap, "超过上限不再加");
        assert!(two > none);

        // 25% 的骰子：零次没中时峰时 20% 拒绝，两次没中后 40% 放行。
        assert!(matches!(
            decide(&config, now, silence, 0, 2_500),
            SpeakGateDecision::Reject(_)
        ));
        assert!(matches!(
            decide(&config, now, silence, 2, 2_500),
            SpeakGateDecision::Speak(_)
        ));
    }

    #[test]
    fn the_miss_counter_climbs_on_a_reject_and_clears_when_a_roll_lands() {
        let mut guard = CONSECUTIVE_MISSES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = 0;
        drop(guard);

        let config = SpeakGateConfig::default();
        let now = wednesday_morning();
        let silence = Some(3_600);
        // 峰时 20%，35% 的骰子没中；一次没中之后是 30%，仍然没中。
        assert!(matches!(
            sample_at(&config, now, silence, 3_500),
            SpeakGateDecision::Reject(_)
        ));
        assert!(matches!(
            sample_at(&config, now, silence, 3_500),
            SpeakGateDecision::Reject(_)
        ));
        // 两次没中之后命中线是 40%，同一枚骰子掷中，计数清零。
        let landed = sample_at(&config, now, silence, 3_500);
        assert!(
            matches!(landed, SpeakGateDecision::Speak(_)),
            "连击加成必须真的改变下一次放行，而不是只改一个没人读的计数"
        );
        assert_eq!(*CONSECUTIVE_MISSES.lock().unwrap(), 0);

        let dry = SpeakGateConfig::default().with_dry_run(true);
        assert!(matches!(
            sample_at(&dry, now, silence, 9_000),
            SpeakGateDecision::Reject(_)
        ));
        let would = sample_at(&dry, now, silence, 0);
        assert!(matches!(would, SpeakGateDecision::WouldSpeak(_)));
        assert!(!admits_proactive_model_call(&would));
        assert_eq!(
            *CONSECUTIVE_MISSES.lock().unwrap(),
            0,
            "试运行掷中也清零，但仍然不放行模型"
        );
    }
}
