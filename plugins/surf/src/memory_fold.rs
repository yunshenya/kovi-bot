// SPDX-License-Identifier: GPL-3.0-only
//! Fold `surf_memory_records` rows into the memory-card artifact.
//!
//! surfcore's card file is the source of truth (`normalizeCard` +
//! `renderMemoryCard` / `saveMemoryCardOutputs`). The Postgres table is the
//! SQL copy of those records (P3). Merging appends ids the card does not
//! already have, then runs the same normaliser and prompt render. Inbox lines
//! stay inbox until the 10-minute maintenance pass (P7); this fold does not
//! re-score text.

use std::collections::{HashMap, HashSet};

use crate::js::Val;
use crate::memory_card::{
    create_empty_card, normalize_card, render_memory_card, save_memory_card_outputs,
};
use crate::store::memory::{
    FILE_CARD, FILE_FULL_JSONL, FILE_FULL_MARKDOWN, FILE_FULL_STATS, FILE_INBOX, FILE_MARKDOWN,
    FILE_PROMPT_BILI, FILE_PROMPT_QQ, MemoryCardStore,
};

/// File names the engine addresses inside one character's memory directory.
pub fn flat_memory_paths() -> Val {
    Val::obj()
        .with("dir", "")
        .with("json", FILE_CARD)
        .with("markdown", FILE_MARKDOWN)
        .with("promptQq", FILE_PROMPT_QQ)
        .with("promptBili", FILE_PROMPT_BILI)
        .with("inbox", FILE_INBOX)
        .with("fullJsonl", FILE_FULL_JSONL)
        .with("fullStats", FILE_FULL_STATS)
        .with("fullMarkdown", FILE_FULL_MARKDOWN)
        .with("fullJson", "memory-card-full.json")
}

/// `normalizeCard` over `existing.records` plus any `rows` whose id is new.
/// Row order is preserved; ids already on the card are skipped.
pub fn fold_records(existing: &Val, rows: &[Val], now: f64) -> Val {
    let base = if existing.is_object() {
        existing.clone()
    } else {
        create_empty_card(now)
    };
    let mut records = base
        .get("records")
        .as_array()
        .map(|a| a.to_vec())
        .unwrap_or_default();
    let mut seen: HashSet<String> = records
        .iter()
        .map(|r| r.get("id").to_string_or_empty())
        .filter(|id| !id.is_empty())
        .collect();
    for row in rows {
        let id = row.get("id").to_string_or_empty();
        if id.is_empty() || !seen.insert(id) {
            continue;
        }
        records.push(row.clone());
    }
    let mut raw = base;
    raw.set("records", Val::Arr(records));
    normalize_card(&raw, now)
}

/// Write `memory-card.json` and both prompt blocks. Returns the QQ prompt
/// (the string `readPromptBlock(..., 'qq')` would return, without the
/// trailing newline the file stores).
pub fn merge_records_into_store(store: &mut dyn MemoryCardStore, rows: &[Val], now: f64) -> String {
    merge_with_prompts(store, rows, now).global
}

pub(crate) fn merge_with_prompts(
    store: &mut dyn MemoryCardStore,
    rows: &[Val],
    now: f64,
) -> MemoryPrompts {
    let paths = flat_memory_paths();
    let existing =
        crate::memory_card::load_memory_card_for_write(store, &paths, now).unwrap_or_else(Val::obj);
    let card = fold_records(&existing, rows, now);
    let rendered = save_memory_card_outputs(store, &paths, &card, &Val::Undefined, now);
    MemoryPrompts::from_card(rendered.get("promptQq").to_js_string(), &card, now)
}

/// 只有后台导出可以读取 global。唤醒按会话取卡，无本地记录时只回落到明确共享的记录。
pub(crate) struct MemoryPrompts {
    pub global: String,
    pub by_scope: HashMap<String, String>,
}

impl MemoryPrompts {
    pub fn from_card(global: String, card: &Val, now: f64) -> Self {
        // 在折叠或维护时遍历一次；每个分桶单独排重要性、推断昵称和裁剪。
        let mut buckets: HashMap<&str, Vec<Val>> = HashMap::new();
        for record in card.get("records").as_array().unwrap_or_default() {
            if let Some(scope) = crate::memory_card::conversation_scope(record) {
                buckets.entry(scope).or_default().push(record.clone());
            }
        }
        let by_scope = buckets
            .into_iter()
            .filter_map(|(scope, rows)| {
                let block = prompt_qq(&Val::obj().with("records", rows), now);
                (!block.is_empty()).then(|| (scope.to_owned(), block))
            })
            .collect();
        Self { global, by_scope }
    }
}

/// QQ prompt for an already-normalised card, same options the fixture uses.
pub fn prompt_qq(card: &Val, now: f64) -> String {
    render_memory_card(
        card,
        &Val::obj()
            .with("platform", "qq")
            .with("maxChars", 2200.0)
            .with("now", now),
        now,
    )
}

pub fn prompt_bili(card: &Val, now: f64) -> String {
    render_memory_card(
        card,
        &Val::obj()
            .with("platform", "bili")
            .with("maxChars", 1800.0)
            .with("now", now),
        now,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_card::load_memory_card;
    use crate::store::memory::InMemoryMemoryCardStore;

    fn fixture_records() -> Vec<Val> {
        let fx: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/p4-expected.json")).unwrap();
        // The fixture stores the rendered prompt, not the input records. Rebuild
        // the two records the generator used (synthetic 甲/乙).
        let now = 1_793_000_000_000.0_f64;
        let day = 86_400_000.0;
        let rec = |id: &str,
                   source: &str,
                   text: &str,
                   importance: f64,
                   pinned: bool,
                   clarity: &str,
                   speaker: &str,
                   ago: f64,
                   private: bool,
                   group: &str,
                   first: bool,
                   tags: Vec<&str>| {
            let at = crate::memory_card::iso(now - ago);
            Val::obj()
                .with("id", id)
                .with("source", source)
                .with("sourceId", "")
                .with("platform", "qq")
                .with("scope", "qq")
                .with("kind", "event")
                .with("title", "")
                .with("text", text)
                .with("detail", "")
                .with("tags", Val::Arr(tags.into_iter().map(Val::str).collect()))
                .with("importance", importance)
                .with("importanceReasons", Val::Arr(vec![]))
                .with("emotional", 0.0)
                .with("pinned", pinned)
                .with("anchor", pinned)
                .with("clarity", clarity)
                .with("createdAt", at.clone())
                .with("lastSeenAt", at)
                .with("decaySteps", 0.0)
                .with("recallCount", 0.0)
                .with("speaker", speaker)
                .with("groupId", group)
                .with("private", private)
                .with("manual", false)
                .with("sensitive", false)
                .with("fullArchivedAt", "")
                .with("botReply", "")
                .with("isSelf", false)
                .with(
                    "conversationKey",
                    if private { "private:10001" } else { "group:42" },
                )
                .with("initialTier", "")
                .with("initialProbability", 0.0)
                .with("isInitial", false)
                .with("firstMet", first)
                .with("mergedFrom", Val::Arr(vec![]))
        };
        let _ = fx;
        vec![
            rec(
                "mem_a",
                "qq-owner",
                "主人甲说芸汐记得喝水",
                80.0,
                true,
                "vivid",
                "甲",
                2.0 * day,
                true,
                "",
                true,
                vec![],
            ),
            rec(
                "mem_b",
                "qq-group",
                "乙在群里约好周末看电影",
                55.0,
                false,
                "clear",
                "乙",
                day,
                false,
                "42",
                false,
                vec!["约定"],
            ),
        ]
    }

    #[test]
    fn folded_prompt_matches_surfcore() {
        let now = 1_793_000_000_000.0;
        let fx: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/p4-expected.json")).unwrap();
        let rows = fixture_records();
        let card = fold_records(&Val::obj(), &rows, now);
        let ids: Vec<String> = card
            .get("records")
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.get("id").to_js_string())
            .collect();
        let exp: Vec<String> = fx["memory"]["ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, exp);
        assert_eq!(
            prompt_qq(&card, now),
            fx["memory"]["promptQq"].as_str().unwrap()
        );
        assert_eq!(
            prompt_bili(&card, now),
            fx["memory"]["promptBili"].as_str().unwrap()
        );

        let mut store = InMemoryMemoryCardStore::new();
        let block = merge_records_into_store(&mut store, &rows, now);
        assert_eq!(block, fx["memory"]["promptQq"].as_str().unwrap());
        // Second fold does not duplicate ids.
        let again = merge_records_into_store(&mut store, &rows, now);
        assert_eq!(again, block);
        let card2 = load_memory_card(&store, &flat_memory_paths(), now).unwrap();
        assert_eq!(card2.get("records").as_array().unwrap().len(), 2);
    }

    #[test]
    fn wakes_use_normalized_local_cards_and_only_explicit_public_fallback() {
        use crate::inbound::{Host, HostCfg};
        use crate::persona::RolePack;
        use crate::rng::SeqRng;
        use crate::rollout::RolloutStage;
        let now = 1_793_000_000_000.0;
        let mut store = InMemoryMemoryCardStore::new();
        let row = |id: &str, key: &str| {
            Val::obj()
                .with("id", id)
                .with("text", id)
                .with("pinned", true)
                .with("conversationKey", key)
        };
        let records = [
            row("本群烘焙", "group:42"),
            row("私人面试", "private:10001").with("scope", "shared"),
            row("公开郊游", "").with("scope", "shared"),
            row("无来源笔记", ""),
            row("私人笔记", "")
                .with("scope", "shared")
                .with("private", true),
            row("敏感记录", "")
                .with("scope", "shared")
                .with("sensitive", true),
        ];
        let prompts = merge_with_prompts(&mut store, &records, now);
        assert!(prompts.global.contains("私人面试") && prompts.global.contains("本群烘焙"));
        assert!(prompts.by_scope["group:42"].contains("本群烘焙"));
        assert_eq!(
            load_memory_card(&store, &flat_memory_paths(), now)
                .unwrap()
                .get("records")
                .as_array()
                .unwrap()
                .len(),
            records.len()
        );
        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        cfg.owner_qq = "10001".into();
        cfg.rollout = RolloutStage::Full;
        cfg.background = true;
        cfg.token_guard.enabled = false;
        let mut host = Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.0; 32])));
        assert!(crate::loops::maintain_memory_if_due(
            &mut host, &mut store, now
        ));
        assert!(host.memory_prompt.contains("私人面试"));
        for (key, keep, reject) in [
            ("group:42", "本群烘焙", "私人面试"),
            ("private:10001", "私人面试", "本群烘焙"),
            ("group:420", "公开郊游", "私人面试"),
        ] {
            let st = host.conv_mut(key);
            st.set("pendingWakeReason", Val::str("atMention"));
            st.set("pendingWakeDueAt", Val::Num(now));
            let fired = host.pump(now);
            let prompt = fired[0].prompt.as_ref().unwrap();
            assert!(prompt.contains(keep), "{key} 缺少 {keep}");
            for secret in [reject, "无来源笔记", "敏感记录", "私人笔记"] {
                assert!(!prompt.contains(secret), "{key} 不应看见 {secret}");
            }
        }
    }
}
