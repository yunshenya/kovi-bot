// SPDX-License-Identifier: GPL-3.0-only
//! M27 memory card: the character's own long-term memory. Port of surfcore
//! `src/memory-card.js` (59ec306).
//!
//! One card (`memory-card.json`) is the single source of truth; it renders a
//! human-readable markdown and two prompt-injection blocks (QQ / B站), plus a
//! full archive (append-only JSONL) that is never forgotten. Human-like decay:
//! 清晰 → 清楚 → 模糊 → 只剩印象 → 遗忘, one step per day, with permanent
//! anchors for the first owner contact and anything the owner marked.
//!
//! Pure logic only: no wall clock (`now: f64` ms) and no real randomness. All
//! file persistence goes through [`crate::store::memory::MemoryCardStore`].
#![allow(clippy::collapsible_if)]

use std::sync::LazyLock;

use fancy_regex::Regex;
use serde::Serialize;

use crate::js::{self, Val};

mod card;
mod decay;
mod render;
mod sha1;
mod store_io;

pub use card::*;
pub use decay::*;
pub use render::*;
pub use store_io::*;

use sha1::sha1_hex;

/// 空串只代表明确共享。没有来源的老记录保留在档案里，不能凭空推定可对外复述。
pub(crate) fn conversation_scope(record: &Val) -> Option<&str> {
    if record.get("sensitive").truthy() {
        return None;
    }
    match record.get("conversationKey").as_str() {
        Some(key) if !key.is_empty() => Some(key),
        _ if !record.get("private").truthy() && record.get("scope").as_str() == Some("shared") => {
            Some("")
        }
        _ => None,
    }
}

/// `MEMORY_CARD_VERSION` — surfcore `src/memory-card.js:33`.
pub const MEMORY_CARD_VERSION: f64 = 1.0;
/// `DAY_MS` — surfcore `src/memory-card.js:34`.
pub const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
/// `MEMORY_CAPACITY_THRESHOLDS` — surfcore `src/memory-card.js:37`.
pub const MEMORY_CAPACITY_THRESHOLDS: [f64; 3] = [0.8, 0.9, 1.0];
/// `CLARITY_ORDER` — surfcore `src/memory-card.js:40`.
pub const CLARITY_ORDER: [&str; 5] = ["vivid", "clear", "fuzzy", "trace", "forgotten"];
/// `INITIAL_WINDOW_DAYS` — surfcore `src/memory-card.js:403`.
pub const INITIAL_WINDOW_DAYS: f64 = 30.0;
/// `FULL_MEMORY_CARD_VERSION` — surfcore `src/memory-card.js:660`.
pub const FULL_MEMORY_CARD_VERSION: f64 = 2.0;

/// `CLARITY_LABEL` — surfcore `src/memory-card.js:41`.
pub fn clarity_label(clarity: &str) -> Option<&'static str> {
    match clarity {
        "vivid" => Some("清晰"),
        "clear" => Some("清楚"),
        "fuzzy" => Some("模糊"),
        "trace" => Some("只剩印象"),
        "forgotten" => Some("已遗忘"),
        _ => None,
    }
}

/// `SOURCE_PLATFORM` — surfcore `src/memory-card.js:84`.
pub fn source_platform(source: &Val) -> Option<&'static str> {
    match source.to_js_string().as_str() {
        "qq-owner" | "qq-group" | "qq-private" | "qq-self" => Some("qq"),
        "pet-owner" | "pet-self" => Some("pet"),
        "bili-video" | "bili-dynamic" | "bili-comment" | "bili-diary" => Some("bili"),
        "manual" | "system" => Some("shared"),
        _ => None,
    }
}

static EMPTY: Val = Val::Undefined;

pub(crate) fn as_array(v: &Val) -> &[Val] {
    v.as_array().unwrap_or(&[])
}

/// `asObject` — `{}` for non-objects (and arrays).
pub(crate) fn as_object(v: &Val) -> &Val {
    if v.is_object() { v } else { &EMPTY }
}

pub(crate) fn bool_or(v: &Val, fallback: bool) -> bool {
    v.as_bool().unwrap_or(fallback)
}

/// `clamp(value, min, max)` — surfcore `src/memory-card.js:111`.
pub(crate) fn clamp(value: f64, min: f64, max: f64) -> f64 {
    if !value.is_finite() {
        return min;
    }
    js::min(max, js::max(min, value))
}

/// `clampInt` — surfcore `src/memory-card.js:117`.
pub(crate) fn clamp_int(v: &Val, fallback: f64, min: f64, max: f64) -> f64 {
    let n = v.to_number();
    if !n.is_finite() {
        return fallback;
    }
    js::round(clamp(n, min, max))
}

/// `normalizeCharLimit` — surfcore `src/memory-card.js:124`.
fn normalize_char_limit(v: &Val, fallback: f64) -> f64 {
    let n = v.to_number();
    if !n.is_finite() || n < 0.0 {
        return fallback;
    }
    if n == 0.0 {
        return 0.0;
    }
    js::max(2000.0, js::round(n))
}

/// `hash(value, len = 16)` — surfcore `src/memory-card.js:203`.
pub(crate) fn hash(value: &Val, len: usize) -> String {
    let full = sha1_hex(&value.to_string_or_empty());
    full.chars().take(len).collect()
}

/// `short(text, max = 80)` — surfcore `src/memory-card.js:207`.
pub(crate) fn short(text: &Val, max: usize) -> String {
    let s = js::replace_all(&WS_RE, &text.to_string_or_empty(), " ");
    let s = js::trim(&s).to_string();
    if js::len16(&s) > max {
        format!("{}…", js::slice16(&s, 0, max))
    } else {
        s
    }
}

pub(crate) fn count_matches(re: &Regex, s: &str) -> usize {
    re.captures_iter(s).flatten().count()
}

pub(crate) fn iso(now: f64) -> String {
    use chrono::TimeZone;
    match chrono::Utc.timestamp_millis_opt(now as i64) {
        chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => {
            use chrono::SecondsFormat;
            t.to_rfc3339_opts(SecondsFormat::Millis, true)
        }
        chrono::LocalResult::None => String::new(),
    }
}

fn local_date(now: f64) -> Option<chrono::NaiveDate> {
    use chrono::TimeZone;
    crate::token_guard::DEFAULT_TZ
        .timestamp_millis_opt(now as i64)
        .earliest()
        .map(|t| t.date_naive())
}

/// `todayKey(now)` — surfcore `src/memory-card.js:189` (Asia/Shanghai).
pub(crate) fn today_key(now: f64) -> String {
    use chrono::Datelike;
    local_date(now).map_or(String::new(), |d| {
        format!("{}-{:02}-{:02}", d.year(), d.month(), d.day())
    })
}

/// `dateOnly(value)` — surfcore `src/memory-card.js:212` (Asia/Shanghai).
pub(crate) fn date_only(value: &Val) -> String {
    let t = match value {
        Val::Num(n) => *n,
        v => date_parse(&v.to_string_or_empty()),
    };
    if !t.is_finite() {
        return "????-??-??".into();
    }
    use chrono::Datelike;
    local_date(t).map_or_else(
        || "????-??-??".into(),
        |d| format!("{}-{:02}-{:02}", d.year(), d.month(), d.day()),
    )
}

/// `timeOf(value, fallback)` — surfcore `src/memory-card.js:198`.
pub(crate) fn time_of(value: &Val, fallback: f64) -> f64 {
    let t = match value {
        Val::Num(n) => *n,
        v => date_parse(&v.to_string_or_empty()),
    };
    if t.is_finite() { t } else { fallback }
}

/// `Date.parse` for the ECMAScript date-time string format (the only shape
/// surfcore stores). Date-only strings are UTC, date-times without an offset
/// are local (Asia/Shanghai); anything unrecognised is `NaN`.
pub(crate) fn date_parse(s: &str) -> f64 {
    let s = js::trim(s);
    if s.is_empty() {
        return f64::NAN;
    }
    let b = s.as_bytes();
    let digits = |i: usize, n: usize| -> Option<u32> {
        if i + n > b.len() || !b[i..i + n].iter().all(u8::is_ascii_digit) {
            return None;
        }
        s[i..i + n].parse().ok()
    };
    let mut i = 0;
    // Sign is not part of the format but tolerate a leading year sign? No: NaN.
    let year = match digits(0, 4) {
        Some(y) => y as i32,
        None => return f64::NAN,
    };
    i += 4;
    let mut month = 1u32;
    let mut day = 1u32;
    let mut has_date = false;
    if b.get(i) == Some(&b'-') {
        match digits(i + 1, 2) {
            Some(m) => month = m,
            None => return f64::NAN,
        }
        i += 3;
        if b.get(i) == Some(&b'-') {
            match digits(i + 1, 2) {
                Some(d) => day = d,
                None => return f64::NAN,
            }
            i += 3;
            has_date = true;
        }
    }
    let _ = has_date;
    let (mut hour, mut minute, mut second, mut milli) = (0i64, 0i64, 0i64, 0i64);
    let mut has_time = false;
    let mut offset_min: Option<i64> = None;
    if matches!(b.get(i), Some(b'T') | Some(b' ')) && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
        has_time = true;
        i += 1;
        match digits(i, 2) {
            Some(h) => hour = h as i64,
            None => return f64::NAN,
        }
        i += 2;
        let colon = b.get(i) == Some(&b':');
        if colon {
            i += 1;
        }
        match digits(i, 2) {
            Some(m) => minute = m as i64,
            None => return f64::NAN,
        }
        i += 2;
        if b.get(i) == Some(&b':') {
            i += 1;
            match digits(i, 2) {
                Some(sec) => second = sec as i64,
                None => return f64::NAN,
            }
            i += 2;
            if b.get(i) == Some(&b'.') {
                i += 1;
                let start = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                if i == start {
                    return f64::NAN;
                }
                let frac = &s[start..i];
                let mut ms = 0i64;
                let mut nd = 0u32;
                for ch in frac.chars().take(3) {
                    ms = ms * 10 + i64::from(ch.to_digit(10).unwrap_or(0));
                    nd += 1;
                }
                for _ in nd..3 {
                    ms *= 10;
                }
                milli = ms;
            }
        }
        // timezone
        match b.get(i) {
            Some(b'Z') => {
                offset_min = Some(0);
                i += 1;
            }
            Some(c @ (b'+' | b'-')) => {
                let sign = if *c == b'+' { 1 } else { -1 };
                i += 1;
                let oh = match digits(i, 2) {
                    Some(h) => h as i64,
                    None => return f64::NAN,
                };
                i += 2;
                if b.get(i) == Some(&b':') {
                    i += 1;
                }
                let om = match digits(i, 2) {
                    Some(m) => m as i64,
                    None => return f64::NAN,
                };
                i += 2;
                offset_min = Some(sign * (oh * 60 + om));
            }
            _ => {}
        }
    }
    if i != b.len() {
        return f64::NAN;
    }
    if month == 0 || month > 12 || day == 0 || day > 31 {
        return f64::NAN;
    }
    if hour > 24 || minute > 59 || second > 59 {
        return f64::NAN;
    }
    let date = match chrono::NaiveDate::from_ymd_opt(year, month, day) {
        Some(d) => d,
        None => return f64::NAN,
    };
    let naive = date.and_hms_milli_opt(hour as u32, minute as u32, second as u32, milli as u32);
    let naive = match naive {
        Some(n) => n,
        None => return f64::NAN,
    };
    if let Some(off) = offset_min {
        let utc = naive - chrono::Duration::minutes(off);
        return utc.and_utc().timestamp_millis() as f64;
    }
    if !has_time {
        // date-only → UTC midnight
        return naive.and_utc().timestamp_millis() as f64;
    }
    use chrono::TimeZone;
    crate::token_guard::DEFAULT_TZ
        .from_local_datetime(&naive)
        .earliest()
        .map(|t| t.timestamp_millis() as f64)
        .unwrap_or(f64::NAN)
}

/// `toLocaleString('zh-CN', { hour12: false })` — surfcore `src/memory-card.js:883`.
/// Node/ICU renders e.g. `2026/10/26 15:33:20` (padded time, unpadded M/D).
pub(crate) fn locale_string_zh_cn(now: f64) -> String {
    use chrono::{Datelike, TimeZone, Timelike};
    let Some(t) = crate::token_guard::DEFAULT_TZ
        .timestamp_millis_opt(now as i64)
        .earliest()
    else {
        return String::new();
    };
    format!(
        "{}/{}/{} {:02}:{:02}:{:02}",
        t.year(),
        t.month(),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

/// `normalizeMemoryCardConfig` — surfcore `src/memory-card.js:136`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCardConfig {
    pub enabled: bool,
    pub max_chars: f64,
    pub warn_chars: f64,
    pub qq_inject_max_chars: f64,
    pub bili_inject_max_chars: f64,
    pub recent_days: f64,
    pub fuzzy_after_days: f64,
    pub forget_after_days: f64,
    pub daily_hour: f64,
    pub min_owner_importance: f64,
    pub auto_compact: bool,
    pub notify_owner: bool,
    pub include_qq_in_bili: bool,
    pub max_records: f64,
    pub full_max_bytes: f64,
    pub full_max_records: f64,
    pub full_markdown_max_bytes: f64,
}

impl MemoryCardConfig {
    pub fn inject_qq(&self) -> f64 {
        self.qq_inject_max_chars
    }
    pub fn inject_bili(&self) -> f64 {
        self.bili_inject_max_chars
    }

    /// The normalised object exactly as surfcore returns it.
    pub fn to_val(&self) -> Val {
        Val::obj()
            .with("enabled", self.enabled)
            .with("maxChars", self.max_chars)
            .with("warnChars", self.warn_chars)
            .with(
                "injectMaxChars",
                Val::obj()
                    .with("qq", self.qq_inject_max_chars)
                    .with("bili", self.bili_inject_max_chars),
            )
            .with("recentDays", self.recent_days)
            .with("fuzzyAfterDays", self.fuzzy_after_days)
            .with("forgetAfterDays", self.forget_after_days)
            .with("dailyHour", self.daily_hour)
            .with("minOwnerImportance", self.min_owner_importance)
            .with("autoCompact", self.auto_compact)
            .with("notifyOwner", self.notify_owner)
            .with("includeQqInBili", self.include_qq_in_bili)
            .with("maxRecords", self.max_records)
            .with("fullMaxBytes", self.full_max_bytes)
            .with("fullMaxRecords", self.full_max_records)
            .with("fullMarkdownMaxBytes", self.full_markdown_max_bytes)
    }
}

/// `DEFAULT_MEMORY_CARD_CONFIG` — surfcore `src/memory-card.js:49`.
pub fn default_memory_card_config() -> MemoryCardConfig {
    MemoryCardConfig {
        enabled: true,
        max_chars: 0.0,
        warn_chars: 60000.0,
        qq_inject_max_chars: 2200.0,
        bili_inject_max_chars: 2000.0,
        recent_days: 7.0,
        fuzzy_after_days: 7.0,
        forget_after_days: 60.0,
        daily_hour: 4.0,
        min_owner_importance: 65.0,
        auto_compact: true,
        notify_owner: true,
        include_qq_in_bili: false,
        max_records: 600.0,
        full_max_bytes: 10.0 * 1024.0 * 1024.0 * 1024.0,
        full_max_records: 0.0,
        full_markdown_max_bytes: 5.0 * 1024.0 * 1024.0,
    }
}

/// `normalizeMemoryCardConfig` — surfcore `src/memory-card.js:136`.
pub fn normalize_memory_card_config(input: &Val) -> MemoryCardConfig {
    let d = default_memory_card_config();
    let raw = if input.is_object() { input } else { &EMPTY };
    let inject = if raw.get("injectMaxChars").is_object() {
        raw.get("injectMaxChars")
    } else {
        &EMPTY
    };
    let full_bytes = raw.get("fullMaxBytes").to_number();
    let full_max_bytes = if full_bytes.is_finite() && full_bytes >= 0.0 {
        if full_bytes == 0.0 {
            0.0
        } else {
            js::min(
                100.0 * 1024.0 * 1024.0 * 1024.0,
                js::max(10.0 * 1024.0 * 1024.0, full_bytes),
            )
        }
    } else {
        d.full_max_bytes
    };
    let full_records = raw.get("fullMaxRecords").to_number();
    let full_max_records = if full_records.is_finite() && full_records >= 0.0 {
        if full_records == 0.0 {
            0.0
        } else {
            js::min(10_000_000.0, js::max(1000.0, js::round(full_records)))
        }
    } else {
        d.full_max_records
    };
    MemoryCardConfig {
        enabled: bool_or(raw.get("enabled"), d.enabled),
        max_chars: normalize_char_limit(raw.get("maxChars"), d.max_chars),
        warn_chars: normalize_char_limit(raw.get("warnChars"), d.warn_chars),
        qq_inject_max_chars: clamp_int(inject.get("qq"), d.qq_inject_max_chars, 400.0, 8000.0),
        bili_inject_max_chars: clamp_int(
            inject.get("bili"),
            d.bili_inject_max_chars,
            400.0,
            8000.0,
        ),
        recent_days: clamp_int(raw.get("recentDays"), d.recent_days, 1.0, 60.0),
        fuzzy_after_days: clamp_int(raw.get("fuzzyAfterDays"), d.fuzzy_after_days, 0.0, 60.0),
        forget_after_days: clamp_int(raw.get("forgetAfterDays"), d.forget_after_days, 7.0, 365.0),
        daily_hour: clamp_int(raw.get("dailyHour"), d.daily_hour, 0.0, 23.0),
        min_owner_importance: clamp_int(
            raw.get("minOwnerImportance"),
            d.min_owner_importance,
            50.0,
            100.0,
        ),
        auto_compact: bool_or(raw.get("autoCompact"), d.auto_compact),
        notify_owner: bool_or(raw.get("notifyOwner"), d.notify_owner),
        include_qq_in_bili: bool_or(raw.get("includeQqInBili"), d.include_qq_in_bili),
        max_records: clamp_int(raw.get("maxRecords"), d.max_records, 100.0, 2000.0),
        full_max_bytes,
        full_max_records,
        full_markdown_max_bytes: clamp_int(
            raw.get("fullMarkdownMaxBytes"),
            d.full_markdown_max_bytes,
            1024.0 * 1024.0,
            50.0 * 1024.0 * 1024.0,
        ),
    }
}

/// `resolveMemoryCardPaths(memoryDir)` — surfcore `src/memory-card.js:170`.
/// Pure path joining (no filesystem access).
pub fn resolve_memory_card_paths(memory_dir: &Val) -> Val {
    use std::path::Path;
    let dir = memory_dir.to_string_or_empty();
    let p = |name: &str| Path::new(&dir).join(name).to_string_lossy().into_owned();
    let json = p("memory-card.json");
    let markdown = p("memory-card.md");
    let prompt_qq = p("memory-card-prompt-qq.md");
    let prompt_bili = p("memory-card-prompt-bili.md");
    let inbox = p("memory-inbox.jsonl");
    let full_jsonl = p("memory-card-full.jsonl");
    let full_stats = p("memory-card-full-stats.json");
    let full_markdown = p("memory-card-full.md");
    let full_json = p("memory-card-full.json");
    Val::obj()
        .with("dir", dir)
        .with("json", json)
        .with("markdown", markdown)
        .with("promptQq", prompt_qq)
        .with("promptBili", prompt_bili)
        .with("inbox", inbox)
        .with("fullJsonl", full_jsonl)
        .with("fullStats", full_stats)
        .with("fullMarkdown", full_markdown)
        .with("fullJson", full_json)
}

// ── regexes ─────────────────────────────────────────────────────────────

pub(crate) static WS_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\s+", "g"));
static CONTROL_RE: LazyLock<Regex> =
    LazyLock::new(|| js::regex(r"[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]", "g"));
static CRLF_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\r\n?", "g"));
static SECRET_KV_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        r"\b(token|password|passwd|secret|api[_-]?key|cookie|authorization|bearer)\b\s*[:=：]\s*[^\s，。；]+",
        "gi",
    )
});
static SECRET_CN_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        r"(密码|口令|密钥|令牌|验证码)\s*(?:是|为|[:=：])\s*[^\s，。；]+",
        "g",
    )
});
static TOKEN_SHAPE_RE: LazyLock<Regex> =
    LazyLock::new(|| js::regex(r"\b(?:sk|ghp|gho|xoxb|xoxp)[-_][A-Za-z0-9_-]{8,}\b", "g"));
static LONG_RUN_RE: LazyLock<Regex> =
    LazyLock::new(|| js::regex(r"\b[A-Za-z0-9+/_-]{32,}={0,2}\b", "g"));
static PHONE_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\b1[3-9]\d{9}\b", "g"));
static ID_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\b\d{15,19}\b", "g"));
static URL_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"https?://[^\s，。；）)]+", "gi"));
static NUMS_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"(?<!\d)\d{5,12}(?!\d)", "g"));
static SPACES_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"[ \t]+", "g"));
static NEWLINES_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\n{2,}", "g"));

pub(crate) static EMOTION_STRONG_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "喜欢|想念|想你|舍不得|难过|委屈|哭|心疼|感动|害怕|孤单|抱歉|对不起|谢谢|抱抱|亲亲|陪伴|永远|最爱|在乎|重要",
        "g",
    )
});
pub(crate) static EMOTION_MEDIUM_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "开心|高兴|笑死|可爱|温柔|生气|烦|郁闷|害羞|讨厌|夸|凶|累|困|饿|紧张|激动|委屈",
        "g",
    )
});
pub(crate) static FIRST_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "第一次|初次|头一次|最早|最开始|初次见面|认识你|刚认识|纪念日|第一天",
        "",
    )
});
pub(crate) static PROMISE_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "答应|约定|说好|以后|下次|记得|不要忘|别忘了|发誓|保证|我会",
        "",
    )
});
pub(crate) static CONFLICT_RE: LazyLock<Regex> =
    LazyLock::new(|| js::regex("吵架|生气|道歉|对不起|和好|误会|不理你|冷战|凶你|原谅", ""));
pub(crate) static SELF_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        r"我(?:喜欢|讨厌|想要|是|会|在|叫)|我的|wo(?:喜欢|讨厌|想要|是|会)",
        "i",
    )
});
static EXCLAIM_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"[!！]", ""));
static OWNER_WORD_RE: LazyLock<Regex> = LazyLock::new(|| js::regex("主人|管理员", ""));
pub(crate) static SENSITIVE_TOPIC_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "政治|时政|新闻|大选|两会|习近平|总统|首相|政府|国务院|外交部|国防|军事|战争|俄乌|乌克兰|俄罗斯|巴以|以色列|巴勒斯坦|加沙|特朗普|拜登|普京|泽连斯基|选举|台湾|台独|南海|香港|新疆|西藏|六四|文革|法轮|股市|A股|美股|制裁|联合国|明星|娱乐圈|综艺|八卦|绯闻|恋情|分手|离婚|塌房|饭圈|偶像|爱豆|追星",
        "",
    )
});

/// `redactForMemory` — surfcore `src/memory-card.js:228`.
pub fn redact_for_memory(text: &Val, opts: &Val) -> String {
    let scope = match opts.get("scope") {
        Val::Undefined => "qq".to_string(),
        v => v.to_js_string(),
    };
    let max_chars = if opts.get("maxChars").is_undefined() {
        Val::Num(600.0)
    } else {
        opts.get("maxChars").clone()
    };
    let mut s = js::replace_all(&CONTROL_RE, &text.to_string_or_empty(), " ");
    s = js::replace_all(&CRLF_RE, &s, "\n");
    s = js::replace_all_with(&SECRET_KV_RE, &s, |c| {
        format!("{}=[已隐藏]", c.get(1).map(|m| m.as_str()).unwrap_or(""))
    });
    s = js::replace_all_with(&SECRET_CN_RE, &s, |c| {
        format!("{}=[已隐藏]", c.get(1).map(|m| m.as_str()).unwrap_or(""))
    });
    s = js::replace_all(&TOKEN_SHAPE_RE, &s, "[令牌已隐藏]");
    s = js::replace_all(&LONG_RUN_RE, &s, "[长串已隐藏]");
    s = js::replace_all(&PHONE_RE, &s, "[手机号已隐藏]");
    s = js::replace_all(&ID_RE, &s, "[证件号已隐藏]");
    s = js::replace_all(&URL_RE, &s, "（链接已省略）");
    if scope != "qq" {
        s = js::replace_all(&NUMS_RE, &s, "[号码已隐藏]");
    }
    s = js::replace_all(&SPACES_RE, &s, " ");
    s = js::replace_all(&NEWLINES_RE, &s, "\n");
    let s = js::trim(&s).to_string();
    let limit = clamp_int(&max_chars, 600.0, 100.0, 4000.0);
    if js::len16(&s) as f64 > limit {
        format!("{}…", js::slice16(&s, 0, limit as usize))
    } else {
        s
    }
}

/// `detectEmotionScore` — surfcore `src/memory-card.js:253`.
pub fn detect_emotion_score(text: &Val) -> f64 {
    let s = text.to_string_or_empty();
    let strong = count_matches(&EMOTION_STRONG_RE, &s) as f64;
    let medium = count_matches(&EMOTION_MEDIUM_RE, &s) as f64;
    let exclaim = if js::test(&EXCLAIM_RE, &s) { 1.0 } else { 0.0 };
    js::min(24.0, strong * 8.0 + medium * 3.0 + exclaim)
}

/// `looksNoteworthyMessage` — surfcore `src/memory-card.js:263`.
pub fn looks_noteworthy_message(text: &Val, opts: &Val) -> bool {
    let s = text.to_string_or_empty();
    if js::len16(&s) < 6 {
        return false;
    }
    if detect_emotion_score(text) > 0.0
        || js::test(&FIRST_RE, &s)
        || js::test(&PROMISE_RE, &s)
        || js::test(&CONFLICT_RE, &s)
        || js::test(&OWNER_WORD_RE, &s)
    {
        return true;
    }
    as_array(opts.get("names"))
        .iter()
        .any(|name| name.truthy() && s.contains(&name.to_js_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_match_node_sha1() {
        assert_eq!(hash(&Val::str("abc"), 16), "a9993e364706816a");
        assert_eq!(hash(&Val::Undefined, 16), "da39a3ee5e6b4b0d");
    }

    #[test]
    fn emotions_and_redaction() {
        assert_eq!(detect_emotion_score(&Val::str("好想你！")), 9.0);
        let out = redact_for_memory(
            &Val::str("token=sk-abcdefghijk 手机 13800138000 看看 https://x.y/z"),
            &Val::obj(),
        );
        assert!(out.contains("[已隐藏]"));
        assert!(out.contains("[手机号已隐藏]"));
        assert!(out.contains("（链接已省略）"));
        let shared = redact_for_memory(
            &Val::str("QQ 10001 和 20003"),
            &Val::obj().with("scope", "shared"),
        );
        assert!(!shared.contains("10001"));
    }

    #[test]
    fn parses_js_dates() {
        assert_eq!(date_parse("2026-10-26T15:33:20+08:00"), 1793000000000.0);
        assert_eq!(date_parse("2026-10-26T07:33:20.000Z"), 1793000000000.0);
        assert_eq!(date_parse("2026-10-26T15:33:20"), 1793000000000.0);
        assert!(date_parse("nope").is_nan());
        assert_eq!(today_key(1793000000000.0), "2026-10-26");
        assert_eq!(locale_string_zh_cn(1793000000000.0), "2026/10/26 15:33:20");
    }

    #[test]
    fn config_clamps_bad_values() {
        let c = normalize_memory_card_config(
            &Val::obj()
                .with("maxChars", -1.0)
                .with("recentDays", "x")
                .with("injectMaxChars", Val::obj().with("qq", 0.0))
                .with("dailyHour", 999.0),
        );
        assert_eq!(c.max_chars, 0.0);
        assert_eq!(c.warn_chars, 60000.0);
        assert_eq!(c.recent_days, 7.0);
        assert_eq!(c.qq_inject_max_chars, 400.0);
        assert_eq!(c.daily_hour, 23.0);
    }
}
