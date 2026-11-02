// SPDX-License-Identifier: GPL-3.0-only
//! DB / in-memory state → the JSON shapes surfcore writes under `state/` and
//! the character memory directory. Parity tests compare these strings (or
//! their parsed values) with fixtures produced from surfcore itself.
//!
//! `social-v2.json` is `saveSocialV2State` (`src/bridge.js:10348`).
//! `slang.json` is a JSON array of normalised entries.
//! `stickers.json` is a JSON array of sticker entries.
//! Audit streams are JSONL. `token-usage.jsonl` is the ledger lines.
//! `token-usage-daily.json` is `writeDailyUsage` (`src/token-budget.js:284`).

use crate::js::Val;
use crate::social::{self, export_social_v2};
use crate::token_budget::{local_day_key, normalize_usage};

pub fn social_v2_document(paused: bool, conversations: &[(String, Val)]) -> String {
    social::pretty_json(&export_social_v2(paused, conversations))
}

pub fn slang_document(entries: &[Val]) -> String {
    let (kept, _) = crate::slang::cap_slang_entries(entries, crate::constants::SLANG_MAX_ENTRIES);
    social::pretty_json(&Val::Arr(kept))
}

pub fn stickers_document(entries: &[Val]) -> String {
    social::pretty_json(&Val::Arr(entries.to_vec()))
}

pub fn jsonl(rows: &[Val]) -> String {
    let mut out = String::new();
    for row in rows {
        out.push_str(&row.to_json_string());
        out.push('\n');
    }
    out
}

/// One day's `token-usage-daily.json` from per-bucket `{cost, tokens}` pairs.
pub fn daily_document(day: &str, at_ms: f64, qq: &Val, bili: &Val, other: &Val) -> String {
    let usage = normalize_usage(
        &Val::obj()
            .with("qq", qq.clone())
            .with("bili", bili.clone())
            .with("other", other.clone()),
    );
    let pair = |cost: f64, tokens: f64| Val::obj().with("cost", cost).with("tokens", tokens);
    let doc = Val::obj()
        .with("day", day)
        .with("at", at_ms)
        .with("source", "surf")
        .with("qq", pair(usage.qq.cost, usage.qq.tokens))
        .with("bili", pair(usage.bili.cost, usage.bili.tokens))
        .with("other", pair(usage.other.cost, usage.other.tokens))
        .with("total", pair(usage.total.cost, usage.total.tokens))
        .with("sessions", Val::obj());
    social::pretty_json(&doc)
}

pub fn today_key(now: f64) -> String {
    local_day_key(now, crate::token_guard::DEFAULT_TZ)
}
