// SPDX-License-Identifier: GPL-3.0-only
//! M20 daily token/CNY budget, pure part: limit parsing, usage
//! normalisation, threshold hits (80% alert, 100% block) and messages.
//! Port of surfcore `src/token-budget.js` (59ec306). File persistence
//! (`readBudget`/`writeDailyUsage`/`takeAlert`…) is not ported: kovi keeps
//! this state in Postgres (P3).

use serde::Serialize;

use crate::js::{self, Val};

/// surfcore `src/token-budget.js:27`.
pub const ALERT_RATIO: f64 = 0.8;
/// surfcore `src/token-budget.js:28`.
pub const SCOPES: [&str; 4] = ["qq", "bili", "other", "total"];
/// surfcore `src/token-budget.js:29`.
pub const CATEGORY_SCOPES: [&str; 3] = ["qq", "bili", "other"];
/// surfcore `src/token-budget.js:30`.
pub const UNIT_KEYS: [&str; 2] = ["cny", "tokens"];
/// Default QQ daily limit in CNY (others unlimited). surfcore `src/token-budget.js:45`.
pub const DEFAULT_QQ_LIMIT_CNY: f64 = 8.0;

/// `SCOPE_LABELS` — surfcore `src/token-budget.js:31`.
pub fn scope_label(scope: &str) -> &str {
    match scope {
        "qq" => "QQ",
        "bili" => "B站",
        "other" => "其他",
        "total" => "总额",
        s => s,
    }
}

/// `UNIT_LABELS` — surfcore `src/token-budget.js:32`.
pub fn unit_label(unit: &str) -> &str {
    match unit {
        "cny" => "元",
        "tokens" => "token",
        u => u,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct LimitPair {
    pub cny: Option<f64>,
    pub tokens: Option<f64>,
}

impl LimitPair {
    fn get(&self, unit: &str) -> Option<f64> {
        if unit == "cny" { self.cny } else { self.tokens }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Limits {
    pub qq: LimitPair,
    pub bili: LimitPair,
    pub other: LimitPair,
    pub total: LimitPair,
}

impl Limits {
    pub fn to_val(&self) -> Val {
        serde_json::to_value(self)
            .map(|v| Val::from_json(&v))
            .unwrap_or_default()
    }
}

/// `DEFAULT_LIMITS` — surfcore `src/token-budget.js:44`.
pub fn default_limits() -> Limits {
    Limits {
        qq: LimitPair {
            cny: Some(DEFAULT_QQ_LIMIT_CNY),
            tokens: None,
        },
        ..Limits::default()
    }
}

fn normalize_cny(n: f64) -> Option<f64> {
    if !n.is_finite() || n <= 0.0 {
        None
    } else {
        Some(js::round(n * 10000.0) / 10000.0)
    }
}

fn normalize_token_count(n: f64) -> Option<f64> {
    if !n.is_finite() || n <= 0.0 {
        None
    } else {
        Some(js::round(n))
    }
}

/// The text is not a recognisable amount (surfcore returns `undefined`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unparseable;

/// Result of parsing a limit string: `Ok(None)` = unlimited, `Err(Unparseable)` =
/// unparseable (JS `undefined`).
pub type Parsed = Result<Option<f64>, Unparseable>;

fn is_decimal(s: &str) -> bool {
    let (int, frac) = match s.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    !int.is_empty()
        && int.bytes().all(|b| b.is_ascii_digit())
        && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
}

fn remove_separators(s: &str) -> String {
    s.chars()
        .filter(|&c| c != ',' && c != '，' && !js::is_js_ws(c))
        .collect()
}

/// `parseCnyText` — surfcore `src/token-budget.js:71`.
pub fn parse_cny_text(input: &Val) -> Parsed {
    let raw = js::trim(&input.to_string_or_empty()).to_string();
    if raw.is_empty() {
        return Ok(None);
    }
    let cleaned: String = raw.chars().filter(|&c| c != '¥' && c != '￥').collect();
    let cleaned = strip_ci_alternation(&cleaned, &["人民币", "元", "块", "cny"]);
    let cleaned = remove_separators(&cleaned);
    if !is_decimal(&cleaned) {
        return Err(Unparseable);
    }
    Ok(normalize_cny(js::string_to_number(&cleaned)))
}

/// Left-to-right removal of any alternative, ASCII case-insensitive, like
/// `s.replace(/(?:a|b|…)/gi, '')`.
fn strip_ci_alternation(s: &str, alts: &[&str]) -> String {
    let mut out = String::new();
    let mut i = 0;
    'outer: while i < s.len() {
        for alt in alts {
            let end = i + alt.len();
            if end <= s.len() && s.is_char_boundary(end) && s[i..end].eq_ignore_ascii_case(alt) {
                i = end;
                continue 'outer;
            }
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// `parseTokenText` — surfcore `src/token-budget.js:87`.
pub fn parse_token_text(input: &Val) -> Parsed {
    let raw = js::trim(&input.to_string_or_empty()).to_string();
    if raw.is_empty() {
        return Ok(None);
    }
    // /(?:tokens?|个)/gi — "tokens" before "token" keeps the greedy `s?`.
    let cleaned = strip_ci_alternation(&raw, &["tokens", "token", "个"]);
    let cleaned = remove_separators(&cleaned).to_lowercase();
    let (num, unit) = match cleaned.char_indices().last() {
        Some((i, c)) if matches!(c, 'k' | 'm' | 'b' | '万' | '亿') => (&cleaned[..i], Some(c)),
        _ => (cleaned.as_str(), None),
    };
    if !is_decimal(num) {
        return Err(Unparseable);
    }
    let multiplier = match unit {
        Some('k') => 1e3,
        Some('m') => 1e6,
        Some('b') => 1e9,
        Some('万') => 1e4,
        Some('亿') => 1e8,
        _ => 1.0,
    };
    let n = js::string_to_number(num) * multiplier;
    Ok(if n.is_finite() && n > 0.0 {
        Some(js::round(n))
    } else {
        None
    })
}

fn parse_cny_value(v: &Val) -> Result<Option<f64>, String> {
    match v {
        Val::Str(s) => parse_cny_text(v).map_err(|Unparseable| format!("无法识别人民币额度：{s}")),
        _ => Ok(normalize_cny(v.to_number())),
    }
}

fn parse_token_value(v: &Val) -> Result<Option<f64>, String> {
    match v {
        Val::Str(s) => {
            parse_token_text(v).map_err(|Unparseable| format!("无法识别 token 额度：{s}"))
        }
        _ => Ok(normalize_token_count(v.to_number())),
    }
}

/// `normalizeLimitPair` — surfcore `src/token-budget.js:109`. A string that
/// cannot be parsed is an error, never silently "unlimited".
pub fn normalize_limit_pair(input: &Val) -> Result<LimitPair, String> {
    match input {
        Val::Undefined | Val::Null => Ok(LimitPair::default()),
        Val::Num(_) | Val::Str(_) => Ok(LimitPair {
            cny: parse_cny_value(input)?,
            tokens: None,
        }),
        _ if !input.is_object() => Ok(LimitPair::default()),
        _ => {
            if input.has("value")
                && let Some(unit) = input.get("unit").as_str()
            {
                return if unit == "token" || unit == "tokens" {
                    Ok(LimitPair {
                        cny: None,
                        tokens: parse_token_value(input.get("value"))?,
                    })
                } else {
                    Ok(LimitPair {
                        cny: parse_cny_value(input.get("value"))?,
                        tokens: None,
                    })
                };
            }
            Ok(LimitPair {
                cny: parse_cny_value(input.get("cny").or(input.get("yuan")).or(input.get("CNY")))?,
                tokens: parse_token_value(
                    input
                        .get("tokens")
                        .or(input.get("token"))
                        .or(input.get("Tokens")),
                )?,
            })
        }
    }
}

/// `normalizeLimits` — surfcore `src/token-budget.js:149`. Missing scopes use
/// `fallback` (default limits).
pub fn normalize_limits(input: &Val, fallback: &Limits) -> Result<Limits, String> {
    let source = if input.is_object() {
        if input.get("limits").is_object() {
            input.get("limits")
        } else {
            input
        }
    } else {
        &Val::Undefined
    };
    let pick = |scope: &str, fb: &LimitPair| -> Result<LimitPair, String> {
        match source.get(scope) {
            Val::Undefined | Val::Null => Ok(*fb),
            v => normalize_limit_pair(v),
        }
    };
    Ok(Limits {
        qq: pick("qq", &fallback.qq)?,
        bili: pick("bili", &fallback.bili)?,
        other: pick("other", &fallback.other)?,
        total: pick("total", &fallback.total)?,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct UsagePair {
    pub cost: f64,
    pub tokens: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Usage {
    pub qq: UsagePair,
    pub bili: UsagePair,
    pub other: UsagePair,
    pub total: UsagePair,
}

impl Usage {
    fn get(&self, scope: &str) -> UsagePair {
        match scope {
            "qq" => self.qq,
            "bili" => self.bili,
            "other" => self.other,
            _ => self.total,
        }
    }
}

/// `normalizeUsagePair` — surfcore `src/token-budget.js:165`.
pub fn normalize_usage_pair(input: &Val) -> UsagePair {
    let cost = input.get("cost").or(input.get("cny")).to_number();
    let tokens = input.get("tokens").or(input.get("totalTokens")).to_number();
    UsagePair {
        cost: if cost.is_finite() && cost > 0.0 {
            cost
        } else {
            0.0
        },
        tokens: if tokens.is_finite() && tokens > 0.0 {
            js::round(tokens)
        } else {
            0.0
        },
    }
}

/// `normalizeUsage` — surfcore `src/token-budget.js:186`. `total` is always
/// the sum of the three categories.
pub fn normalize_usage(input: &Val) -> Usage {
    let qq = normalize_usage_pair(input.get("qq"));
    let bili = normalize_usage_pair(input.get("bili"));
    let other = normalize_usage_pair(input.get("other"));
    let total = UsagePair {
        cost: qq.cost + bili.cost + other.cost,
        tokens: qq.tokens + bili.tokens + other.tokens,
    };
    Usage {
        qq,
        bili,
        other,
        total,
    }
}

/// `ratioOf` — surfcore `src/token-budget.js:301`.
pub fn ratio_of(used: f64, limit: f64) -> Option<f64> {
    if !limit.is_finite() || limit <= 0.0 {
        return None;
    }
    Some(
        if used.is_finite() && used > 0.0 {
            used
        } else {
            0.0
        } / limit,
    )
}

fn group_thousands(value: f64) -> String {
    let n = js::max(0.0, js::round(js::or_num(value, 0.0)));
    let s = js::num_to_string(n);
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return s;
    }
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `formatMoney` — surfcore `src/token-budget.js:334`.
pub fn format_money(value: &Val) -> String {
    let n = js::max(0.0, js::or_num(value.to_number(), 0.0));
    let fixed = js::to_fixed(n, 2);
    let (int, dec) = fixed.split_once('.').unwrap_or((&fixed, ""));
    format!("¥{}.{}", group_thousands(js::string_to_number(int)), dec)
}

/// `formatTokens` — surfcore `src/token-budget.js:341`.
pub fn format_tokens(value: &Val) -> String {
    group_thousands(value.to_number())
}

fn format_limit(limit: f64, unit: &str) -> String {
    if !limit.is_finite() || limit <= 0.0 {
        return "不限".into();
    }
    if unit == "cny" {
        format_money(&Val::Num(limit))
    } else {
        format!("{} token", format_tokens(&Val::Num(limit)))
    }
}

fn format_used(used: f64, unit: &str) -> String {
    if unit == "cny" {
        format_money(&Val::Num(used))
    } else {
        format!("{} token", format_tokens(&Val::Num(used)))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetHit {
    pub scope: &'static str,
    pub scope_label: &'static str,
    pub unit: &'static str,
    pub unit_label: &'static str,
    pub used: f64,
    pub limit: f64,
    pub ratio: f64,
    pub threshold: f64,
}

/// `collectHits` — surfcore `src/token-budget.js:361`. `limits` is the raw
/// (or normalised) limits object; `scopes` restricts which scopes count.
pub fn collect_hits(
    usage: &Val,
    limits: &Val,
    threshold: f64,
    scopes: &[String],
) -> Result<Vec<BudgetHit>, String> {
    let normalized = normalize_usage(usage);
    let mut out = Vec::new();
    for scope in SCOPES {
        if !scopes.iter().any(|s| s == scope) {
            continue;
        }
        let used_pair = normalized.get(scope);
        let limit_pair = normalize_limit_pair(limits.get(scope))?;
        for unit in UNIT_KEYS {
            let Some(limit) = limit_pair.get(unit).filter(|l| l.is_finite() && *l > 0.0) else {
                continue;
            };
            let used = if unit == "cny" {
                used_pair.cost
            } else {
                used_pair.tokens
            };
            if let Some(ratio) = ratio_of(used, limit).filter(|r| *r >= threshold) {
                out.push(BudgetHit {
                    scope,
                    scope_label: scope_label(scope),
                    unit,
                    unit_label: unit_label(unit),
                    used,
                    limit,
                    ratio,
                    threshold,
                });
            }
        }
    }
    let idx = |list: &[&str], v: &str| list.iter().position(|x| *x == v).unwrap_or(0);
    out.sort_by(|a, b| {
        b.ratio
            .partial_cmp(&a.ratio)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(idx(&SCOPES, a.scope).cmp(&idx(&SCOPES, b.scope)))
            .then(idx(&UNIT_KEYS, a.unit).cmp(&idx(&UNIT_KEYS, b.unit)))
    });
    Ok(out)
}

pub fn all_scopes() -> Vec<String> {
    SCOPES.iter().map(|s| s.to_string()).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct BudgetVerdict {
    pub blocked: bool,
    pub hits: Vec<BudgetHit>,
    /// `scope → hit?`, in the order of the requested scopes.
    pub scopes: Vec<(String, bool)>,
}

impl BudgetVerdict {
    pub fn to_val(&self) -> Val {
        let hits = serde_json::to_value(&self.hits)
            .map(|v| Val::from_json(&v))
            .unwrap_or_default();
        let mut scopes = Val::obj();
        for (k, v) in &self.scopes {
            scopes.set(k, Val::Bool(*v));
        }
        Val::obj()
            .with("blocked", self.blocked)
            .with("hits", hits)
            .with("scopes", scopes)
    }
}

/// `evaluateBudget` — surfcore `src/token-budget.js:395`. Blocks at 100%.
pub fn evaluate_budget(
    usage: &Val,
    limits: &Val,
    scopes: &[String],
) -> Result<BudgetVerdict, String> {
    let hits = collect_hits(usage, limits, 1.0, scopes)?;
    let scopes_out = scopes
        .iter()
        .map(|s| (s.clone(), hits.iter().any(|h| h.scope == s)))
        .collect();
    Ok(BudgetVerdict {
        blocked: !hits.is_empty(),
        hits,
        scopes: scopes_out,
    })
}

/// `collectAlerts` — surfcore `src/token-budget.js:403`. 80% reminders.
pub fn collect_alerts(usage: &Val, limits: &Val) -> Result<Vec<BudgetHit>, String> {
    collect_hits(usage, limits, ALERT_RATIO, &all_scopes())
}

/// `describeHit` — surfcore `src/token-budget.js:407`.
pub fn describe_hit(hit: &BudgetHit) -> String {
    format!(
        "{}：{} / {}（{}%）",
        hit.scope_label,
        format_used(hit.used, hit.unit),
        format_limit(hit.limit, hit.unit),
        js::to_fixed(hit.ratio * 100.0, 1)
    )
}

/// Default block-message prefix. surfcore `src/token-budget.js:461`.
pub const BLOCK_MESSAGE_PREFIX: &str = "Token 额度";

/// `blockMessage` — surfcore `src/token-budget.js:461`.
pub fn block_message(hits: &[BudgetHit], prefix: &str) -> String {
    let text = hits.iter().map(describe_hit).collect::<Vec<_>>().join("；");
    if text.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}：{text}")
    }
}

/// `localDayKey` — surfcore `src/token-budget.js:200`. `YYYY-MM-DD` of `now`
/// in the bot's local zone.
pub fn local_day_key(now: f64, tz: chrono_tz::Tz) -> String {
    use chrono::TimeZone;
    match tz.timestamp_millis_opt(now as i64) {
        chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => {
            t.format("%Y-%m-%d").to_string()
        }
        chrono::LocalResult::None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_limits() {
        assert_eq!(parse_cny_text(&Val::str("¥8.5元")), Ok(Some(8.5)));
        assert_eq!(parse_cny_text(&Val::str("8 CNY")), Ok(Some(8.0)));
        assert_eq!(parse_cny_text(&Val::str("bad")), Err(Unparseable));
        assert_eq!(
            parse_token_text(&Val::str("1.5亿")),
            Ok(Some(150_000_000.0))
        );
        assert_eq!(
            parse_token_text(&Val::str("8M tokens")),
            Ok(Some(8_000_000.0))
        );
        assert!(normalize_limit_pair(&Val::str("bad")).is_err());
    }

    #[test]
    fn formats() {
        assert_eq!(format_money(&Val::Num(1234567.891)), "¥1,234,567.89");
        assert_eq!(format_tokens(&Val::Num(999.0)), "999");
    }

    #[test]
    fn blocks_at_full() {
        let usage = Val::obj().with("qq", Val::obj().with("cost", 9.0));
        let limits = default_limits().to_val();
        let v = evaluate_budget(&usage, &limits, &all_scopes()).unwrap();
        assert!(v.blocked);
        assert_eq!(
            block_message(&v.hits, BLOCK_MESSAGE_PREFIX),
            "Token 额度：QQ：¥9.00 / ¥8.00（112.5%）"
        );
    }
}
