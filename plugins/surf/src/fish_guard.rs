// SPDX-License-Identifier: GPL-3.0-only
//! M14 QQ "fish guard": when several look-alike bots share a group, back off so
//! they do not flood it together. Port of surfcore `src/fish-guard.js` (59ec306).
//!
//! Pure judgement only; cooldown timers, persistence and hard send blocking are
//! the caller's job.

use std::collections::HashSet;
use std::sync::LazyLock;

use fancy_regex::Regex;
use serde::Serialize;

use crate::js::{self, Val};

/// `DEFAULT_QQ_FISH_GUARD.windowMs` — surfcore `src/fish-guard.js:16`.
pub const DEFAULT_WINDOW_MS: f64 = 10.0 * 60.0 * 1000.0;
/// `DEFAULT_QQ_FISH_GUARD.cooldownMs` — surfcore `src/fish-guard.js:17`.
pub const DEFAULT_COOLDOWN_MS: f64 = 10.0 * 60.0 * 1000.0;
/// Distinct fish senders that block. surfcore `src/fish-guard.js:19`.
pub const DEFAULT_MAX_FISH: f64 = 5.0;
/// Consecutive fish messages (≥2 senders) that block. surfcore `src/fish-guard.js:21`.
pub const DEFAULT_MAX_CONSECUTIVE_FISH: f64 = 5.0;
/// Consecutive messages from a single fish that block. surfcore `src/fish-guard.js:23`.
pub const DEFAULT_SINGLE_FISH_MAX_CONSECUTIVE: f64 = 5.0;
/// surfcore `src/fish-guard.js:25`.
pub const DEFAULT_MAX_FISH_MESSAGES: f64 = 8.0;
/// surfcore `src/fish-guard.js:26`.
pub const DEFAULT_MAX_FISH_RATIO: f64 = 0.6;
/// surfcore `src/fish-guard.js:27`.
pub const DEFAULT_MIN_SAMPLE: f64 = 8.0;
/// surfcore `src/fish-guard.js:28`.
pub const DEFAULT_MIN_FISH_SENDERS_FOR_RATIO: f64 = 2.0;
/// Tightened distinct-fish threshold in a "fish nest" group. surfcore `src/fish-guard.js:30`.
pub const DEFAULT_GROUP_NEST_MAX_FISH: f64 = 3.0;
/// surfcore `src/fish-guard.js:37`.
pub const DEFAULT_NAME_CONTAINS: [&str; 1] = ["肥鱼"];
/// surfcore `src/fish-guard.js:38`.
pub const DEFAULT_NAME_SUFFIXES: [&str; 3] = ["肥鱼", "fish", "鱼"];
/// surfcore `src/fish-guard.js:39`.
pub const DEFAULT_GROUP_NAME_SUFFIXES: [&str; 2] = ["肥鱼", "fish"];
/// Per-group trigger log cap. surfcore `src/fish-guard.js:284`.
pub const FISH_GUARD_LOG_MAX: usize = 30;

const KNOWN_KEYS: [&str; 21] = [
    "enabled",
    "windowMs",
    "cooldownMs",
    "maxFish",
    "maxConsecutiveFish",
    "singleFishMaxConsecutive",
    "maxFishMessages",
    "maxFishRatio",
    "minSample",
    "minFishSendersForRatio",
    "groupNestMaxFish",
    "groupNestIds",
    "namePrefixes",
    "nameContains",
    "nameSuffixes",
    "groupNameSuffixes",
    "exemptNames",
    "exemptIds",
    "fishIds",
    "bypassDirectAddress",
    "blockSends",
];

#[derive(Clone, Debug, PartialEq)]
pub struct FishGuardConfig {
    pub enabled: bool,
    pub window_ms: f64,
    pub cooldown_ms: f64,
    pub max_fish: f64,
    pub max_consecutive_fish: f64,
    pub single_fish_max_consecutive: f64,
    pub max_fish_messages: f64,
    pub max_fish_ratio: f64,
    pub min_sample: f64,
    pub min_fish_senders_for_ratio: f64,
    pub group_nest_max_fish: f64,
    pub group_nest_ids: Vec<String>,
    pub name_prefixes: Vec<String>,
    pub name_contains: Vec<String>,
    pub name_suffixes: Vec<String>,
    pub group_name_suffixes: Vec<String>,
    pub exempt_names: Vec<String>,
    pub exempt_ids: Vec<String>,
    pub fish_ids: Vec<String>,
    pub bypass_direct_address: bool,
    pub block_sends: bool,
    /// Unknown keys carried over by surfcore's `...src` spread.
    pub extra: Vec<(String, Val)>,
}

impl Default for FishGuardConfig {
    fn default() -> Self {
        normalize_qq_fish_guard(&Val::Undefined)
    }
}

impl FishGuardConfig {
    /// The normalised object exactly as surfcore returns it.
    pub fn to_val(&self) -> Val {
        let list = |v: &[String]| Val::Arr(v.iter().map(|s| Val::str(s.as_str())).collect());
        let mut out = Val::obj();
        for (k, v) in &self.extra {
            out.set(k, v.clone());
        }
        out.with("enabled", self.enabled)
            .with("windowMs", self.window_ms)
            .with("cooldownMs", self.cooldown_ms)
            .with("maxFish", self.max_fish)
            .with("maxConsecutiveFish", self.max_consecutive_fish)
            .with("singleFishMaxConsecutive", self.single_fish_max_consecutive)
            .with("maxFishMessages", self.max_fish_messages)
            .with("maxFishRatio", self.max_fish_ratio)
            .with("minSample", self.min_sample)
            .with("minFishSendersForRatio", self.min_fish_senders_for_ratio)
            .with("groupNestMaxFish", self.group_nest_max_fish)
            .with("groupNestIds", list(&self.group_nest_ids))
            .with("namePrefixes", list(&self.name_prefixes))
            .with("nameSuffixes", list(&self.name_suffixes))
            .with("nameContains", list(&self.name_contains))
            .with("groupNameSuffixes", list(&self.group_name_suffixes))
            .with("exemptNames", list(&self.exempt_names))
            .with("exemptIds", list(&self.exempt_ids))
            .with("fishIds", list(&self.fish_ids))
            .with("bypassDirectAddress", self.bypass_direct_address)
            .with("blockSends", self.block_sends)
    }
}

fn as_bool(v: &Val, fallback: bool) -> bool {
    v.as_bool().unwrap_or(fallback)
}

fn clamp_int(v: &Val, fallback: f64, min: f64, max: f64) -> f64 {
    let n = v.to_number();
    if !n.is_finite() {
        return fallback;
    }
    js::round(n).max(min).min(max)
}

fn clamp_number(v: &Val, fallback: f64, min: f64, max: f64) -> f64 {
    let n = v.to_number();
    if !n.is_finite() {
        return fallback;
    }
    n.max(min).min(max)
}

static LIST_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"[\s,，;；]+", ""));

/// `cleanList` — surfcore `src/fish-guard.js:58`.
fn clean_list(value: &Val, max: usize) -> Vec<String> {
    let items: Vec<String> = match value {
        Val::Arr(a) => a.iter().map(Val::to_string_or_empty).collect(),
        v => {
            let s = v.to_string_or_empty();
            LIST_SPLIT_RE
                .split(&s)
                .filter_map(Result::ok)
                .map(str::to_string)
                .collect()
        }
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let t = js::trim(&item).to_string();
        if !t.is_empty() && seen.insert(t.clone()) {
            out.push(t);
        }
    }
    out.truncate(max);
    out
}

fn qq_ids(list: Vec<String>) -> Vec<String> {
    list.into_iter()
        .filter(|x| (4..=15).contains(&x.len()) && x.bytes().all(|b| b.is_ascii_digit()))
        .collect()
}

fn defaults_list(items: &[&str]) -> Val {
    Val::Arr(items.iter().map(|s| Val::str(*s)).collect())
}

/// `normalizeQqFishGuard` — surfcore `src/fish-guard.js:63`.
pub fn normalize_qq_fish_guard(raw: &Val) -> FishGuardConfig {
    let src = if matches!(raw, Val::Obj(_) | Val::Arr(_)) {
        raw
    } else {
        &Val::Undefined
    };
    let window_ms = clamp_int(
        src.get("windowMs"),
        DEFAULT_WINDOW_MS,
        60_000.0,
        24.0 * 60.0 * 60.0 * 1000.0,
    );
    let extra = match src {
        Val::Obj(entries) => entries
            .iter()
            .filter(|(k, _)| !KNOWN_KEYS.contains(&k.as_str()))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let or_default = |key: &str, d: &[&str]| clean_list(src.get(key).or(&defaults_list(d)), 50);
    FishGuardConfig {
        enabled: as_bool(src.get("enabled"), true),
        window_ms,
        cooldown_ms: clamp_int(
            src.get("cooldownMs"),
            window_ms.max(DEFAULT_COOLDOWN_MS),
            60_000.0,
            24.0 * 60.0 * 60.0 * 1000.0,
        ),
        max_fish: clamp_int(src.get("maxFish"), DEFAULT_MAX_FISH, 2.0, 20.0),
        max_consecutive_fish: clamp_int(
            src.get("maxConsecutiveFish"),
            DEFAULT_MAX_CONSECUTIVE_FISH,
            2.0,
            30.0,
        ),
        single_fish_max_consecutive: clamp_int(
            src.get("singleFishMaxConsecutive"),
            DEFAULT_SINGLE_FISH_MAX_CONSECUTIVE,
            2.0,
            50.0,
        ),
        max_fish_messages: clamp_int(
            src.get("maxFishMessages"),
            DEFAULT_MAX_FISH_MESSAGES,
            2.0,
            100.0,
        ),
        max_fish_ratio: clamp_number(src.get("maxFishRatio"), DEFAULT_MAX_FISH_RATIO, 0.0, 1.0),
        min_sample: clamp_int(src.get("minSample"), DEFAULT_MIN_SAMPLE, 2.0, 200.0),
        min_fish_senders_for_ratio: clamp_int(
            src.get("minFishSendersForRatio"),
            DEFAULT_MIN_FISH_SENDERS_FOR_RATIO,
            1.0,
            20.0,
        ),
        group_nest_max_fish: clamp_int(
            src.get("groupNestMaxFish"),
            DEFAULT_GROUP_NEST_MAX_FISH,
            2.0,
            20.0,
        ),
        group_nest_ids: qq_ids(clean_list(src.get("groupNestIds"), 200)),
        name_prefixes: or_default("namePrefixes", &[]),
        name_suffixes: or_default("nameSuffixes", &DEFAULT_NAME_SUFFIXES),
        name_contains: or_default("nameContains", &DEFAULT_NAME_CONTAINS),
        group_name_suffixes: or_default("groupNameSuffixes", &DEFAULT_GROUP_NAME_SUFFIXES),
        exempt_names: clean_list(src.get("exemptNames"), 200),
        exempt_ids: qq_ids(clean_list(src.get("exemptIds"), 200)),
        fish_ids: qq_ids(clean_list(src.get("fishIds"), 200)),
        bypass_direct_address: as_bool(src.get("bypassDirectAddress"), true),
        block_sends: as_bool(src.get("blockSends"), true),
        extra,
    }
}

static ZW_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"[\u200B-\u200D\uFEFF]", "g"));
static TRAIL_PUNCT_RE: LazyLock<Regex> =
    LazyLock::new(|| js::regex(r"[\s_\-—·.。,，!！?？~～]+$", "g"));
static TRAIL_DIGITS_RE: LazyLock<Regex> = LazyLock::new(|| js::regex("[0-9０-９]+$", "g"));
static EMOJI_RE: LazyLock<Regex> =
    LazyLock::new(|| js::regex(r"[\u{1F000}-\u{1FAFF}\u{2600}-\u{27BF}]", "gu"));
static WS_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\s+", "g"));

/// `normalizeName` — surfcore `src/fish-guard.js:93`.
pub fn normalize_name(value: &str) -> String {
    let s = js::replace_all(&ZW_RE, value, "");
    let s = js::replace_all(&TRAIL_PUNCT_RE, &s, "");
    let s = js::replace_all(&TRAIL_DIGITS_RE, &s, "");
    let s = js::replace_all(&EMOJI_RE, &s, "");
    js::replace_all(&WS_RE, &s, "").to_lowercase()
}

/// `isFishName` — surfcore `src/fish-guard.js:113`.
pub fn is_fish_name(name: &str, cfg: &FishGuardConfig) -> bool {
    let n = normalize_name(name);
    if n.is_empty() || cfg.exempt_names.iter().any(|x| normalize_name(x) == n) {
        return false;
    }
    let hit = |list: &[String], f: &dyn Fn(&str) -> bool| {
        list.iter().any(|k| {
            let k = normalize_name(k);
            !k.is_empty() && f(&k)
        })
    };
    hit(&cfg.name_prefixes, &|k| n.starts_with(k))
        || hit(&cfg.name_contains, &|k| n.contains(k))
        || hit(&cfg.name_suffixes, &|k| n.ends_with(k))
}

/// 一个发言人是否算 fish：主人不算，显式豁免的 QQ 号/昵称也不算。
///
/// 入站时只判定一次并写进消息记录，密度统计读这条记录；不要在别处再写一套
/// 只看昵称的判定，否则会出现「昵称豁免了、但 `sender_is_fish` 还是 true」
/// 的半套豁免。
#[must_use]
pub fn is_fish_sender(name: &str, user_id: &str, is_owner: bool, cfg: &FishGuardConfig) -> bool {
    if is_owner {
        return false;
    }
    if !user_id.is_empty() && cfg.exempt_ids.iter().any(|id| id == user_id) {
        return false;
    }
    is_fish_name(name, cfg) || (!user_id.is_empty() && cfg.fish_ids.iter().any(|id| id == user_id))
}

/// `isFishGroupName` — surfcore `src/fish-guard.js:130`.
pub fn is_fish_group_name(name: &str, cfg: &FishGuardConfig) -> bool {
    let n = normalize_name(name);
    !n.is_empty()
        && cfg.group_name_suffixes.iter().any(|k| {
            let k = normalize_name(k);
            !k.is_empty() && n.contains(&k)
        })
}

/// `senderFish` — surfcore `src/fish-guard.js:142`.
fn sender_fish(msg: &Val, cfg: &FishGuardConfig) -> bool {
    if !msg.truthy() || msg.get("isSelf").truthy() || msg.get("isOwner").truthy() {
        return false;
    }
    let uid = msg.get("userId");
    let uid = if uid.is_nullish() {
        String::new()
    } else {
        uid.to_js_string()
    };
    if !uid.is_empty() && cfg.exempt_ids.contains(&uid) {
        return false;
    }
    if !uid.is_empty() && cfg.fish_ids.contains(&uid) {
        return true;
    }
    msg.get("fish").is_true() || is_fish_name(&msg.get("sender").to_string_or_empty(), cfg)
}

fn sender_key(m: &Val) -> String {
    let uid = m.get("userId");
    if uid.is_nullish() {
        format!(
            "name:{}",
            normalize_name(&m.get("sender").to_string_or_empty())
        )
    } else {
        format!("id:{}", uid.to_js_string())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FishAssessment {
    pub enabled: bool,
    pub blocked: bool,
    pub reason: &'static str,
    pub fish_count: f64,
    pub fish_messages: f64,
    pub total_messages: f64,
    pub fish_ratio: f64,
    pub consecutive_fish: f64,
    pub consecutive_fish_senders: f64,
    pub group_is_fish_nest: bool,
    pub effective_max_fish: f64,
    pub window_ms: f64,
    pub fish_names: Vec<String>,
}

impl FishAssessment {
    pub fn to_val(&self) -> Val {
        serde_json::to_value(self)
            .map(|v| Val::from_json(&v))
            .unwrap_or_default()
    }
}

/// `assessFishDensity` — surfcore `src/fish-guard.js:156`.
pub fn assess_fish_density(
    messages: &Val,
    now: f64,
    cfg: &FishGuardConfig,
    group_name: &str,
    group_id: &Val,
) -> FishAssessment {
    let mut out = FishAssessment {
        enabled: cfg.enabled,
        blocked: false,
        reason: "",
        fish_count: 0.0,
        fish_messages: 0.0,
        total_messages: 0.0,
        fish_ratio: 0.0,
        consecutive_fish: 0.0,
        consecutive_fish_senders: 0.0,
        group_is_fish_nest: false,
        effective_max_fish: cfg.max_fish,
        window_ms: cfg.window_ms,
        fish_names: Vec::new(),
    };
    if !cfg.enabled {
        return out;
    }
    let all = messages.as_array().unwrap_or(&[]);
    let cutoff = now - cfg.window_ms;
    let recent_all: Vec<&Val> = all
        .iter()
        .filter(|m| {
            let t = m.get("time");
            let t = if t.truthy() { t.to_number() } else { 0.0 };
            m.truthy() && !m.get("kind").strict_eq(&Val::str("poke")) && t > cutoff
        })
        .collect();
    let recent_others: Vec<&Val> = recent_all
        .iter()
        .copied()
        .filter(|m| !m.get("isSelf").truthy())
        .collect();
    let group_is_fish_nest = is_fish_group_name(group_name, cfg)
        || (group_id.truthy() && cfg.group_nest_ids.contains(&group_id.to_js_string()));
    let effective_max_fish = if group_is_fish_nest {
        cfg.max_fish.min(cfg.group_nest_max_fish)
    } else {
        cfg.max_fish
    };

    let fish_list: Vec<&Val> = recent_others
        .iter()
        .copied()
        .filter(|m| sender_fish(m, cfg))
        .collect();
    let fish_ids: HashSet<String> = fish_list.iter().map(|m| sender_key(m)).collect();
    let mut fish_names = Vec::new();
    for m in &fish_list {
        let name = js::trim(&m.get("sender").to_string_or_empty()).to_string();
        if !name.is_empty() && !fish_names.contains(&name) {
            fish_names.push(name);
        }
    }
    fish_names.truncate(10);
    let mut consecutive_fish = 0.0;
    let mut consecutive_senders = HashSet::new();
    for msg in recent_all.iter().rev() {
        if !sender_fish(msg, cfg) {
            break;
        }
        consecutive_fish += 1.0;
        consecutive_senders.insert(sender_key(msg));
    }
    let total_messages = recent_others.len() as f64;
    let fish_messages = fish_list.len() as f64;
    let fish_ratio = if total_messages > 0.0 {
        fish_messages / total_messages
    } else {
        0.0
    };
    let fish_count = fish_ids.len() as f64;
    let senders = consecutive_senders.len() as f64;

    let reason = if fish_count >= effective_max_fish {
        "fish-count"
    } else if consecutive_fish >= cfg.max_consecutive_fish && senders >= 2.0 {
        "fish-streak"
    } else if consecutive_fish >= cfg.single_fish_max_consecutive {
        "fish-streak-single"
    } else if total_messages >= cfg.min_sample
        && fish_messages >= cfg.max_fish_messages
        && fish_ratio >= cfg.max_fish_ratio
        && fish_count >= cfg.min_fish_senders_for_ratio
    {
        "fish-ratio"
    } else {
        ""
    };
    out.enabled = true;
    out.blocked = !reason.is_empty();
    out.reason = reason;
    out.fish_count = fish_count;
    out.fish_messages = fish_messages;
    out.total_messages = total_messages;
    out.fish_ratio = fish_ratio;
    out.consecutive_fish = consecutive_fish;
    out.consecutive_fish_senders = senders;
    out.group_is_fish_nest = group_is_fish_nest;
    out.effective_max_fish = effective_max_fish;
    out.fish_names = fish_names;
    out
}

/// `fishGuardReasonText` — surfcore `src/fish-guard.js:228`. Takes the
/// assessment as a loose object (persisted cooldown records carry `until`).
pub fn fish_guard_reason_text(a: &Val, now: f64) -> String {
    if !a.truthy() {
        return String::new();
    }
    let reason = a.get("reason");
    if reason.strict_eq(&Val::str("cooldown"))
        || (!reason.truthy() && a.get("until").to_number() > now)
    {
        let left = js::max(1.0, ((a.get("until").to_number() - now) / 60000.0).ceil());
        let left = js::or_num(left, 1.0);
        return format!(
            "上一轮鱼群保护的冷却还没结束（还剩约 {} 分钟）",
            js::num_to_string(left)
        );
    }
    if !a.get("blocked").truthy() {
        return String::new();
    }
    let s = |k: &str| a.get(k).to_js_string();
    match reason.as_str() {
        Some("fish-count") => format!(
            "最近 {} 分钟有 {} 条不同的鱼在说话（阈值 {}{}）",
            js::num_to_string(js::round(a.get("windowMs").to_number() / 60000.0)),
            s("fishCount"),
            s("effectiveMaxFish"),
            if a.get("groupIsFishNest").truthy() {
                "，本群像鱼窝"
            } else {
                ""
            }
        ),
        Some("fish-streak") => format!(
            "最近连续 {} 条消息都来自鱼（{} 条鱼）",
            s("consecutiveFish"),
            s("consecutiveFishSenders")
        ),
        Some("fish-streak-single") => {
            format!("同一只鱼最近连续发了 {} 条消息", s("consecutiveFish"))
        }
        _ => format!(
            "最近 {}/{} 条消息来自鱼（占比 {}%）",
            s("fishMessages"),
            s("totalMessages"),
            js::num_to_string(js::round(a.get("fishRatio").to_number() * 100.0))
        ),
    }
}

/// `fishGuardPromptLine` — surfcore `src/fish-guard.js:250`.
pub fn fish_guard_prompt_line(a: &Val, bypass: bool, now: f64) -> String {
    if !a.truthy() || (!a.get("blocked").truthy() && !a.get("rawBlocked").truthy()) {
        return String::new();
    }
    let reason = fish_guard_reason_text(a, now);
    let reason = if reason.is_empty() {
        "鱼群密度保护生效".to_string()
    } else {
        reason
    };
    if bypass {
        format!(
            "【鱼群保护】{reason}。你是因为被直接叫到/管理员点名才获准发言的：只回这一句，不要主动展开、不要接别人的闲聊，回完就收尾。"
        )
    } else {
        format!(
            "【鱼群保护】{reason}。保护期内不要主动发言；只有被直接 @ / 引用 / 管理员点名时才回，且只回一句。"
        )
    }
}

/// `appendFishGuardTrigger` — surfcore `src/fish-guard.js:268`. Mutates the
/// per-session state object in place (keeps at most 30 entries).
pub fn append_fish_guard_trigger(
    state: &mut Val,
    key: &str,
    group_name: &str,
    until: &Val,
    now: f64,
    assessment: &Val,
) {
    if !state.is_object() {
        return;
    }
    let mut log = match state.get("fishGuardLog") {
        Val::Arr(a) => a.clone(),
        _ => Vec::new(),
    };
    let group_id = key
        .strip_prefix("group:")
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or("");
    let n = |k: &str| js::or_num(assessment.get(k).to_number(), 0.0);
    log.push(
        Val::obj()
            .with("at", now)
            .with("groupId", group_id)
            .with("groupName", group_name)
            .with("reason", assessment.get("reason").to_string_or_empty())
            .with("fishCount", n("fishCount"))
            .with("fishMessages", n("fishMessages"))
            .with("totalMessages", n("totalMessages"))
            .with("fishRatio", n("fishRatio"))
            .with("consecutiveFish", n("consecutiveFish"))
            .with("until", js::or_num(until.to_number(), 0.0)),
    );
    if log.len() > FISH_GUARD_LOG_MAX {
        log.drain(..log.len() - FISH_GUARD_LOG_MAX);
    }
    state.set("fishGuardLog", Val::Arr(log));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fish_names() {
        let cfg = FishGuardConfig::default();
        assert!(is_fish_name("大肥鱼2", &cfg));
        assert!(is_fish_name("咸鱼✨", &cfg));
        assert!(is_fish_name("Robo Fish_", &cfg));
        assert!(!is_fish_name("芸汐", &cfg));
        assert!(is_fish_group_name("摸鱼肥鱼窝", &cfg));
    }

    /// 名字带“鱼”的真人成员必须在豁免表里才不被当成 fish；变异掉
    /// `exempt_names` 检查，第一条断言立刻红。
    #[test]
    fn exempt_names_are_not_fish() {
        let mut cfg = FishGuardConfig::default();
        cfg.exempt_names.push("韭菜胖头鱼".into());
        assert!(!is_fish_name("韭菜胖头鱼", &cfg));
        assert!(is_fish_name("咸鱼", &cfg));
    }

    /// QQ 号豁免要作用在「这个发言人算不算 fish」上，而不只是密度统计里；
    /// 变异掉 `exempt_ids` 的早退，第一条断言立刻红。
    #[test]
    fn exempt_ids_are_not_fish_senders() {
        let mut cfg = FishGuardConfig::default();
        cfg.exempt_ids.push("2936381527".into());
        assert!(!is_fish_sender("咸鱼", "2936381527", false, &cfg));
        assert!(is_fish_sender("咸鱼", "10002", false, &cfg));
        assert!(!is_fish_sender("咸鱼", "2936381527", true, &cfg));
    }

    #[test]
    fn five_distinct_fish_block() {
        let now = 1_000_000_000.0;
        let msgs: Vec<Val> = (0..5)
            .map(|i| {
                Val::obj()
                    .with("sender", format!("鱼{i}号鱼"))
                    .with("userId", format!("1000{i}"))
                    .with("time", now - 1000.0)
            })
            .collect();
        let a = assess_fish_density(
            &Val::Arr(msgs),
            now,
            &FishGuardConfig::default(),
            "",
            &Val::Undefined,
        );
        assert_eq!(a.reason, "fish-count");
    }
}
