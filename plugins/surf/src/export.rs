// SPDX-License-Identifier: GPL-3.0-only
//! DB / in-memory state → the JSON shapes surfcore writes under `state/` and
//! the character memory directory. Parity tests compare these strings (or
//! their parsed values) with fixtures produced from surfcore itself.
//!
//! `social-v2.json` is `saveSocialV2State` (`src/bridge.js:10348`).
//! `slang.json` is a JSON array of normalised entries.
//! `stickers.json` is a JSON array of sticker entries.
//! Audit streams are JSONL. `token-usage.jsonl` is the ledger lines.

use crate::js::Val;
use crate::social::{self, export_social_v2};
use chrono::TimeZone;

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

pub fn today_key(now: f64) -> String {
    match crate::token_guard::DEFAULT_TZ.timestamp_millis_opt(now as i64) {
        chrono::LocalResult::Single(t) | chrono::LocalResult::Ambiguous(t, _) => {
            t.format("%Y-%m-%d").to_string()
        }
        chrono::LocalResult::None => String::new(),
    }
}
