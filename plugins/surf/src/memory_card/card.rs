// SPDX-License-Identifier: GPL-3.0-only
//! Card/record shape, scoring, ingestion and the "first owner" logic.
//! Port of surfcore `src/memory-card.js` (59ec306).
#![allow(clippy::collapsible_if)]

use std::cmp::Ordering;
use std::sync::LazyLock;

use crate::js::{self, Val};

use super::*;

pub(crate) fn cmp_num(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}

fn tag_list(tags: &Val) -> Vec<String> {
    as_array(tags).iter().map(Val::to_js_string).collect()
}

/// `new Set(asArray(tags))` — insertion-ordered, deduplicated.
fn tag_set(tags: &Val) -> Vec<String> {
    let mut out = Vec::new();
    for t in tag_list(tags) {
        set_add(&mut out, &t);
    }
    out
}

fn set_delete(v: &mut Vec<String>, x: &str) {
    v.retain(|t| t != x);
}

fn set_add(v: &mut Vec<String>, x: &str) {
    if !v.iter().any(|t| t == x) {
        v.push(x.to_string());
    }
}

fn tags_val(v: &[String]) -> Val {
    Val::Arr(v.iter().map(Val::str).collect())
}

fn map_strings_slice(v: &Val, n: usize) -> Val {
    Val::Arr(
        as_array(v)
            .iter()
            .map(|x| Val::str(x.to_js_string()))
            .take(n)
            .collect(),
    )
}

/// `records` array clone/read helpers.
pub(crate) fn records(card: &Val) -> &[Val] {
    card.get("records").as_array().unwrap_or(&[])
}

pub(crate) fn records_mut(card: &mut Val) -> &mut Vec<Val> {
    match card {
        Val::Obj(entries) => {
            if !entries.iter().any(|(k, _)| k == "records") {
                entries.push(("records".into(), Val::Arr(Vec::new())));
            }
            match &mut entries.iter_mut().find(|(k, _)| k == "records").unwrap().1 {
                Val::Arr(a) => a,
                slot => {
                    *slot = Val::Arr(Vec::new());
                    match slot {
                        Val::Arr(a) => a,
                        _ => unreachable!(),
                    }
                }
            }
        }
        _ => {
            *card = Val::obj().with("records", Val::Arr(Vec::new()));
            records_mut(card)
        }
    }
}

pub(crate) fn field_mut<'a>(v: &'a mut Val, key: &str) -> &'a mut Val {
    if !v.is_object() {
        *v = Val::obj();
    }
    let Val::Obj(entries) = v else { unreachable!() };
    if let Some(i) = entries.iter().position(|(k, _)| k == key) {
        return &mut entries[i].1;
    }
    entries.push((key.to_string(), Val::Undefined));
    &mut entries.last_mut().unwrap().1
}

fn record_id(r: &Val) -> String {
    r.get("id").to_js_string()
}

#[cfg(test)]
pub(crate) fn find_record<'a>(card: &'a Val, id: &str) -> Option<&'a Val> {
    records(card).iter().find(|r| record_id(r) == id)
}

pub(crate) fn find_record_mut<'a>(card: &'a mut Val, id: &str) -> Option<&'a mut Val> {
    let idx = records(card).iter().position(|r| record_id(r) == id)?;
    Some(&mut records_mut(card)[idx])
}

pub(crate) fn stats_inc(card: &mut Val, key: &str, by: f64) {
    let cur = card.get("stats").get(key).to_number();
    let next = js::or_num(cur, 0.0) + by;
    field_mut(field_mut(card, "stats"), key).clone_from(&Val::Num(next));
}

pub(crate) fn meta_set(card: &mut Val, key: &str, value: Val) {
    *field_mut(field_mut(card, "meta"), key) = value;
}

/// `createEmptyCard(now)` — surfcore `src/memory-card.js:272`.
pub fn create_empty_card(now: f64) -> Val {
    let ts = Val::str(iso(now));
    let meta = Val::obj()
        .with("inboxSeen", Val::Arr(Vec::new()))
        .with("sourceSeen", Val::Arr(Vec::new()))
        .with("firstOwnerRecordId", "")
        .with("firstOwnerAt", "")
        .with("firstMetSource", "")
        .with("firstMetAt", "")
        .with("firstMetRecordIds", Val::Arr(Vec::new()))
        .with("firstMetEventId", "");
    let alerts = Val::obj()
        .with("level", 0.0)
        .with("at", Val::Null)
        .with("acknowledgedLevel", 0.0)
        .with("acknowledgedAt", Val::Null)
        .with("lastNotified", Val::obj());
    let stats = Val::obj()
        .with("ingested", 0.0)
        .with("fromBili", 0.0)
        .with("fromQq", 0.0)
        .with("decayed", 0.0)
        .with("compacted", 0.0)
        .with("forgotten", 0.0)
        .with("lastIngestAt", Val::Null)
        .with("lastDecayAt", Val::Null)
        .with("lastCompactionAt", Val::Null);
    Val::obj()
        .with("version", MEMORY_CARD_VERSION)
        .with("createdAt", ts.clone())
        .with("updatedAt", ts)
        .with("lastMaintenanceAt", "")
        .with("lastDecayDate", "")
        .with("meta", meta)
        .with("alerts", alerts)
        .with("stats", stats)
        .with("records", Val::Arr(Vec::new()))
}

/// `normalizeRecord(item)` — surfcore `src/memory-card.js:353`.
pub(crate) fn normalize_record(item: &Val, now: f64) -> Option<Val> {
    let raw = as_object(item);
    let text = js::trim(&raw.get("text").to_string_or_empty()).to_string();
    let title = js::trim(&raw.get("title").to_string_or_empty()).to_string();
    if text.is_empty() && title.is_empty() {
        return None;
    }
    let created_at = time_of(raw.get("createdAt"), now);
    let default_id = format!(
        "mem_{}",
        hash(
            &Val::str(format!(
                "{}|{}|{}",
                js::num_to_string(created_at),
                title,
                text
            )),
            16
        )
    );
    let id = if raw.get("id").is_nullish() {
        default_id
    } else {
        raw.get("id").to_js_string()
    };
    let platform = match raw.get("platform").as_str() {
        Some(p) if ["qq", "bili", "shared", "pet"].contains(&p) => p.to_string(),
        _ => source_platform(raw.get("source"))
            .unwrap_or("shared")
            .to_string(),
    };
    let scope = match raw.get("scope").as_str() {
        Some(p) if ["qq", "bili", "shared", "pet"].contains(&p) => p.to_string(),
        _ => "qq".to_string(),
    };
    let clarity = match raw.get("clarity").as_str() {
        Some(c) if CLARITY_ORDER.contains(&c) => c.to_string(),
        _ => "clear".to_string(),
    };
    let initial_tier = match raw.get("initialTier").as_str() {
        Some(t) if ["first10", "mid10", "late10", "after", "first-meet"].contains(&t) => {
            t.to_string()
        }
        _ => String::new(),
    };
    let ip = raw.get("initialProbability").to_number();
    let initial_probability = if ip.is_finite() {
        js::max(0.0, js::min(1.0, ip))
    } else {
        0.0
    };
    Some(
        Val::obj()
            .with("id", id)
            .with(
                "source",
                raw.get("source").or(&Val::str("system")).to_js_string(),
            )
            .with(
                "sourceId",
                raw.get("sourceId").or(&Val::str("")).to_js_string(),
            )
            .with("platform", platform)
            .with("scope", scope)
            .with(
                "kind",
                raw.get("kind").or(&Val::str("event")).to_js_string(),
            )
            .with("title", short(&Val::str(title), 80))
            .with("text", js::slice16(&text, 0, 1200))
            .with(
                "detail",
                js::slice16(&raw.get("detail").or(&Val::str("")).to_js_string(), 0, 600),
            )
            .with("tags", map_strings_slice(raw.get("tags"), 12))
            .with(
                "importance",
                clamp_int(raw.get("importance"), 20.0, 1.0, 100.0),
            )
            .with(
                "importanceReasons",
                map_strings_slice(raw.get("importanceReasons"), 12),
            )
            .with("emotional", clamp_int(raw.get("emotional"), 0.0, 0.0, 24.0))
            .with("pinned", raw.get("pinned").is_true())
            .with(
                "anchor",
                raw.get("anchor").is_true() || raw.get("pinned").is_true(),
            )
            .with("clarity", clarity)
            .with("createdAt", iso(created_at))
            .with(
                "lastSeenAt",
                iso(time_of(raw.get("lastSeenAt"), created_at)),
            )
            .with(
                "decaySteps",
                clamp_int(raw.get("decaySteps"), 0.0, 0.0, 999.0),
            )
            .with(
                "recallCount",
                clamp_int(raw.get("recallCount"), 0.0, 0.0, 999.0),
            )
            .with(
                "speaker",
                short(
                    &Val::str(raw.get("speaker").or(&Val::str("")).to_js_string()),
                    40,
                ),
            )
            .with(
                "groupId",
                raw.get("groupId").or(&Val::str("")).to_js_string(),
            )
            .with("private", raw.get("private").is_true())
            .with("manual", raw.get("manual").is_true())
            .with("sensitive", raw.get("sensitive").is_true())
            .with(
                "fullArchivedAt",
                raw.get("fullArchivedAt").or(&Val::str("")).to_js_string(),
            )
            .with(
                "botReply",
                js::slice16(
                    &raw.get("botReply").or(&Val::str("")).to_js_string(),
                    0,
                    600,
                ),
            )
            .with("isSelf", raw.get("isSelf").is_true())
            .with(
                "conversationKey",
                raw.get("conversationKey").or(&Val::str("")).to_js_string(),
            )
            .with("initialTier", initial_tier)
            .with("initialProbability", initial_probability)
            .with("isInitial", raw.get("isInitial").is_true())
            .with("firstMet", raw.get("firstMet").is_true())
            .with("mergedFrom", map_strings_slice(raw.get("mergedFrom"), 20)),
    )
}

/// `normalizeCard(raw)` — surfcore `src/memory-card.js:322`.
/// 截断时不受 2000 条上限约束的记录：钉住的，以及和主人相关的。
fn is_kept_outside_the_cap(record: &Val) -> bool {
    record.get("pinned").truthy()
        || as_array(record.get("tags"))
            .iter()
            .any(|tag| tag.to_js_string() == "owner")
}

pub fn normalize_card(raw: &Val, now: f64) -> Val {
    let base = create_empty_card(now);
    let input = as_object(raw);
    let mut card = base.clone();
    if let Val::Obj(entries) = input {
        for (k, v) in entries {
            card.set(k, v.clone());
        }
    }
    card.set("version", Val::Num(MEMORY_CARD_VERSION));

    let mut meta = base.get("meta").clone();
    if input.get("meta").is_object() {
        if let Val::Obj(entries) = input.get("meta") {
            for (k, v) in entries {
                meta.set(k, v.clone());
            }
        }
    }
    card.set("meta", meta);
    let mut alerts = base.get("alerts").clone();
    if input.get("alerts").is_object() {
        if let Val::Obj(entries) = input.get("alerts") {
            for (k, v) in entries {
                alerts.set(k, v.clone());
            }
        }
    }
    card.set("alerts", alerts);
    let mut stats = base.get("stats").clone();
    if input.get("stats").is_object() {
        if let Val::Obj(entries) = input.get("stats") {
            for (k, v) in entries {
                stats.set(k, v.clone());
            }
        }
    }
    card.set("stats", stats);
    card.set("records", Val::Arr(Vec::new()));

    let inbox_seen = Val::Arr(
        as_array(card.get("meta").get("inboxSeen"))
            .iter()
            .map(|x| Val::str(x.to_js_string()))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .take(5000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect(),
    );
    meta_set(&mut card, "inboxSeen", inbox_seen);
    let source_seen = Val::Arr(
        as_array(card.get("meta").get("sourceSeen"))
            .iter()
            .map(|x| Val::str(x.to_js_string()))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .take(5000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect(),
    );
    meta_set(&mut card, "sourceSeen", source_seen);
    let first_met_ids = Val::Arr(
        as_array(card.get("meta").get("firstMetRecordIds"))
            .iter()
            .map(|x| Val::str(x.to_js_string()))
            .filter(|s| s.truthy())
            .take(20)
            .collect(),
    );
    meta_set(&mut card, "firstMetRecordIds", first_met_ids);
    if !card.get("alerts").get("lastNotified").is_object() {
        *field_mut(field_mut(&mut card, "alerts"), "lastNotified") = Val::obj();
    }

    let mut out_records = Vec::new();
    for item in as_array(input.get("records")) {
        if let Some(rec) = normalize_record(item, now) {
            out_records.push(rec);
        }
    }
    if out_records.len() > 2000 {
        // 「钉住的」和「和主人的」不参与截断：折叠是拿整张记录表重建卡片，
        // 只按时间留最新的话，主人那些旧记录（往往也是最要紧的）会在这里就没了。
        let protected: Vec<Val> = out_records
            .iter()
            .filter(|r| is_kept_outside_the_cap(r))
            .cloned()
            .collect();
        let keep_rest = 2000usize.saturating_sub(protected.len());
        let mut rest: Vec<Val> = out_records
            .iter()
            .filter(|r| !is_kept_outside_the_cap(r))
            .cloned()
            .collect();
        if rest.len() > keep_rest {
            rest = rest.split_off(rest.len() - keep_rest);
        }
        let mut all = protected;
        all.extend(rest);
        all.sort_by(|a, b| {
            cmp_num(
                time_of(a.get("createdAt"), 0.0),
                time_of(b.get("createdAt"), 0.0),
            )
        });
        out_records = all;
    }
    card.set("records", Val::Arr(out_records));
    refresh_initial_state(&mut card);
    card
}

/// `initialProbabilityForOffset` — surfcore `src/memory-card.js:405`.
pub fn initial_probability_for_offset(day_offset: &Val) -> f64 {
    let n = day_offset.to_number();
    let day = js::max(0.0, if n.is_nan() { 0.0 } else { n });
    if day < 10.0 {
        0.9
    } else if day < 20.0 {
        0.55
    } else if day < 30.0 {
        0.3
    } else {
        0.03
    }
}

/// `initialTierForOffset` — surfcore `src/memory-card.js:413`.
fn initial_tier_for_offset(day_offset: &Val) -> &'static str {
    let n = day_offset.to_number();
    let day = js::max(0.0, if n.is_nan() { 0.0 } else { n });
    if day < 10.0 {
        "first10"
    } else if day < 20.0 {
        "mid10"
    } else if day < 30.0 {
        "late10"
    } else {
        "after"
    }
}

/// `stableInitialChance(id)` — surfcore `src/memory-card.js:421`.
fn stable_initial_chance(id: &str) -> f64 {
    let h = hash(&Val::str(format!("{id}:initial")), 8);
    let v = u64::from_str_radix(&h, 16).unwrap_or(0) as f64;
    v / 4_294_967_296.0
}

/// `refreshInitialState(card)` — surfcore `src/memory-card.js:430`.
pub fn refresh_initial_state(card: &mut Val) {
    if !card.is_object() || !matches!(card.get("records"), Val::Arr(_)) {
        return;
    }
    let n = records(card).len();
    let mut owner_idx: Vec<usize> = (0..n)
        .filter(|&i| {
            as_array(records(card)[i].get("tags"))
                .iter()
                .any(|t| t.to_js_string() == "owner")
        })
        .collect();
    owner_idx.sort_by(|&a, &b| {
        cmp_num(
            time_of(records(card)[a].get("createdAt"), 0.0),
            time_of(records(card)[b].get("createdAt"), 0.0),
        )
    });
    let earliest = owner_idx.first().copied();
    let stored_first_at = time_of(card.get("meta").get("firstOwnerAt"), 0.0);
    let earliest_at = earliest.map_or(0.0, |i| time_of(records(card)[i].get("createdAt"), 0.0));
    let first_at = if stored_first_at != 0.0 && earliest_at != 0.0 {
        js::min(stored_first_at, earliest_at)
    } else {
        stored_first_at + earliest_at
    };
    meta_set(
        card,
        "firstOwnerAt",
        Val::str(if first_at != 0.0 {
            iso(first_at)
        } else {
            String::new()
        }),
    );

    let manual = card.get("meta").get("firstMetSource").to_js_string() == "manual";
    let manual_ids: Vec<String> = if manual {
        as_array(card.get("meta").get("firstMetRecordIds"))
            .iter()
            .map(Val::to_js_string)
            .collect()
    } else {
        Vec::new()
    };
    let first_met_event_id = card.get("meta").get("firstMetEventId").to_js_string();
    let manual_event = if manual && !first_met_event_id.is_empty() {
        records(card)
            .iter()
            .find(|r| record_id(r) == first_met_event_id)
            .cloned()
    } else {
        None
    };
    let manual_records_len = if manual {
        records(card)
            .iter()
            .filter(|r| manual_ids.contains(&record_id(r)))
            .count()
    } else {
        0
    };
    let has_manual = manual && (manual_event.is_some() || manual_records_len > 0);

    let earliest_id = earliest.map(|i| record_id(&records(card)[i]));
    let earliest_created = earliest.map(|i| records(card)[i].get("createdAt").clone());
    if !has_manual {
        meta_set(
            card,
            "firstMetSource",
            Val::str(if earliest.is_some() { "auto" } else { "" }),
        );
        meta_set(
            card,
            "firstMetAt",
            earliest_created.clone().unwrap_or(Val::str("")),
        );
        meta_set(
            card,
            "firstMetRecordIds",
            Val::Arr(earliest_id.iter().map(|s| Val::str(s.clone())).collect()),
        );
        meta_set(
            card,
            "firstMetEventId",
            Val::str(earliest_id.clone().unwrap_or_default()),
        );
    }

    for i in 0..n {
        let mut tags = tag_set(records(card)[i].get("tags"));
        set_delete(&mut tags, "initial");
        {
            let r = &mut records_mut(card)[i];
            *field_mut(r, "firstMet") = Val::Bool(false);
            if r.get("kind").to_js_string() == "firstMeet" {
                *field_mut(r, "kind") = Val::str("event");
            }
            *field_mut(r, "initialTier") = Val::str("");
            *field_mut(r, "initialProbability") = Val::Num(0.0);
            *field_mut(r, "isInitial") = Val::Bool(false);
        }
        if !tags.iter().any(|t| t == "owner") {
            *field_mut(&mut records_mut(card)[i], "tags") = tags_val(&tags);
            continue;
        }
        let rid = record_id(&records(card)[i]);
        let is_manual_record =
            has_manual && (manual_ids.contains(&rid) || rid == first_met_event_id);
        let is_auto_record = !has_manual && earliest_id.as_deref() == Some(rid.as_str());
        if is_manual_record || is_auto_record {
            let r = &mut records_mut(card)[i];
            *field_mut(r, "firstMet") = Val::Bool(true);
            *field_mut(r, "pinned") = Val::Bool(true);
            *field_mut(r, "anchor") = Val::Bool(true);
            *field_mut(r, "kind") = Val::str("firstMeet");
            *field_mut(r, "importance") = Val::Num(100.0);
            *field_mut(r, "initialTier") = Val::str("first-meet");
            *field_mut(r, "initialProbability") = Val::Num(1.0);
            *field_mut(r, "isInitial") = Val::Bool(true);
            set_add(&mut tags, "initial");
            set_add(&mut tags, "first");
            *field_mut(r, "tags") = tags_val(&tags);
            continue;
        }
        let offset_days = if first_at != 0.0 {
            js::max(
                0.0,
                ((time_of(records(card)[i].get("createdAt"), first_at) - first_at) / DAY_MS)
                    .floor(),
            )
        } else {
            0.0
        };
        let probability = initial_probability_for_offset(&Val::Num(offset_days));
        let is_initial = stable_initial_chance(&rid) < probability;
        if is_initial {
            set_add(&mut tags, "initial");
        }
        let r = &mut records_mut(card)[i];
        *field_mut(r, "initialTier") = Val::str(initial_tier_for_offset(&Val::Num(offset_days)));
        *field_mut(r, "initialProbability") = Val::Num(probability);
        *field_mut(r, "isInitial") = Val::Bool(is_initial);
        *field_mut(r, "tags") = tags_val(&tags);
    }
}

/// `scoreMemory` — surfcore `src/memory-card.js:1080`.
pub fn score_memory(input: &Val, _config: &Val) -> Val {
    let text = input.get("text").or(&Val::str("")).to_js_string();
    let source = input.get("source").or(&Val::str("system")).to_js_string();
    let is_owner = input.get("isOwner").is_true();
    let is_private = input.get("isPrivate").is_true();
    let direct = input.get("direct").is_true();
    let is_first = input.get("isFirst").is_true();
    let emotional = detect_emotion_score(&Val::str(text.clone()));
    let mut reasons: Vec<String> = Vec::new();
    let mut importance = 8.0;

    if is_owner {
        importance += if is_private { 42.0 } else { 32.0 };
        reasons.push(
            if is_private {
                "主人私聊"
            } else {
                "主人在群里说话"
            }
            .into(),
        );
    }
    if direct {
        importance += 8.0;
        reasons.push("直接对你说的".into());
    }
    if emotional > 0.0 {
        importance += emotional;
        reasons.push(format!("情绪浓度 {}", js::num_to_string(emotional)));
    }
    if is_first {
        importance += 30.0;
        reasons.push("第一次 / 最早".into());
    }
    if js::test(&PROMISE_RE, &text) {
        importance += 16.0;
        reasons.push("约定 / 承诺".into());
    }
    if js::test(&CONFLICT_RE, &text) {
        importance += 14.0;
        reasons.push("矛盾 / 道歉 / 和好".into());
    }
    if js::test(&SELF_RE, &text) {
        importance += 5.0;
        reasons.push("关于自己".into());
    }
    if source.starts_with("bili") {
        let raw = input.get("score").to_number();
        let score_bonus = clamp(if raw.is_nan() { 0.0 } else { raw }, 0.0, 18.0);
        if score_bonus != 0.0 {
            importance += score_bonus;
            reasons.push(format!("B站打分 {}", js::num_to_string(score_bonus)));
        }
        if input.get("favorite").is_true() {
            importance += 8.0;
            reasons.push("收藏了".into());
        }
        if input.get("anecdote").truthy() {
            importance += 4.0;
            reasons.push("日记里写过".into());
        }
    }
    if js::len16(&text) < 6 {
        importance -= 12.0;
        reasons.push("太短 / 信息量低".into());
    }
    let mi = input.get("manualImportance").to_number();
    if mi.is_finite() {
        importance = mi;
        reasons.push("手动设定".into());
    }

    let mut kind = "event";
    if is_first {
        kind = "first";
    } else if is_owner {
        kind = "owner";
    } else if emotional >= 14.0 {
        kind = "emotion";
    } else if js::test(&CONFLICT_RE, &text) {
        kind = "conflict";
    } else if js::test(&PROMISE_RE, &text) {
        kind = "promise";
    }

    let mut pinned =
        input.get("pinned").is_true() || (is_first && (is_owner || importance >= 60.0));
    if is_first && is_owner {
        importance = 100.0;
        pinned = true;
    }
    importance = js::round(clamp(importance, 1.0, 100.0));
    if pinned {
        kind = if is_first { "first" } else { kind };
    }

    let mut tags = tag_set(input.get("tags"));
    if is_owner {
        set_add(&mut tags, "owner");
    }
    if emotional >= 8.0 {
        set_add(&mut tags, "emotion");
    }
    if is_first {
        set_add(&mut tags, "first");
    }
    if source.starts_with("bili") {
        set_add(&mut tags, "bili");
    }
    if source.starts_with("qq") {
        set_add(&mut tags, "qq");
    }

    let scope = match input.get("scope") {
        v if !v.is_nullish() => v.clone(),
        _ => Val::str(if source.starts_with("qq") {
            "qq"
        } else if source.starts_with("bili") {
            "bili"
        } else {
            "shared"
        }),
    };
    let platform = match input.get("platform") {
        v if !v.is_nullish() => v.clone(),
        _ => Val::str(source_platform(&Val::str(source)).unwrap_or("shared")),
    };

    Val::obj()
        .with("importance", importance)
        .with(
            "reasons",
            Val::Arr(reasons.into_iter().map(Val::str).collect()),
        )
        .with("emotional", emotional)
        .with("kind", kind)
        .with("pinned", pinned)
        .with(
            "tags",
            Val::Arr(tags.into_iter().take(12).map(Val::str).collect()),
        )
        .with("scope", scope)
        .with("platform", platform)
}

/// `makeRecord` — surfcore `src/memory-card.js:1169`.
fn make_record(input: &Val, now: f64) -> Option<Val> {
    let scope = match input.get("scope") {
        v if !v.is_nullish() => v.clone(),
        _ => Val::str("qq"),
    };
    let clean_text = redact_for_memory(
        input.get("text"),
        &Val::obj()
            .with("scope", scope.clone())
            .with("maxChars", 600.0),
    );
    let clean_title = redact_for_memory(
        input.get("title").or(&Val::str("")),
        &Val::obj()
            .with("scope", scope.clone())
            .with("maxChars", 100.0),
    );
    if clean_text.is_empty() && clean_title.is_empty() {
        return None;
    }
    let mut scored_input = input.clone();
    scored_input.set("text", Val::str(clean_text.clone()));
    let scored = score_memory(&scored_input, &Val::obj());
    let created_at = time_of(input.get("createdAt"), now);
    let src = input.get("source").to_js_string();
    let src_id = input.get("sourceId").or(&Val::str("")).to_js_string();
    let id = format!(
        "mem_{}",
        hash(
            &Val::str(format!(
                "{}|{}|{}|{}|{}",
                src,
                src_id,
                js::num_to_string(created_at),
                clean_title,
                clean_text
            )),
            14
        )
    );
    let sensitive = input.get("sensitive").is_true()
        || js::test(&SENSITIVE_TOPIC_RE, &format!("{clean_title} {clean_text}"));
    Some(
        Val::obj()
            .with("id", id)
            .with(
                "source",
                input.get("source").or(&Val::str("system")).to_js_string(),
            )
            .with("sourceId", src_id)
            .with("platform", scored.get("platform").clone())
            .with("scope", scored.get("scope").clone())
            .with("kind", scored.get("kind").clone())
            .with(
                "title",
                short(
                    &Val::str(if clean_title.is_empty() {
                        clean_text.clone()
                    } else {
                        clean_title.clone()
                    }),
                    80,
                ),
            )
            .with("text", clean_text)
            .with(
                "detail",
                redact_for_memory(
                    input.get("detail").or(&Val::str("")),
                    &Val::obj().with("scope", scope).with("maxChars", 500.0),
                ),
            )
            .with("tags", scored.get("tags").clone())
            .with("importance", scored.get("importance").clone())
            .with("importanceReasons", scored.get("reasons").clone())
            .with("emotional", scored.get("emotional").clone())
            .with("pinned", scored.get("pinned").clone())
            .with("anchor", scored.get("pinned").clone())
            .with(
                "clarity",
                if scored.get("pinned").truthy() || scored.get("importance").to_number() >= 65.0 {
                    "vivid"
                } else {
                    "clear"
                },
            )
            .with("createdAt", iso(created_at))
            .with(
                "lastSeenAt",
                iso(time_of(input.get("lastSeenAt"), created_at)),
            )
            .with("decaySteps", 0.0)
            .with("recallCount", 0.0)
            .with(
                "speaker",
                short(
                    &Val::str(input.get("speaker").or(&Val::str("")).to_js_string()),
                    40,
                ),
            )
            .with(
                "groupId",
                input.get("groupId").or(&Val::str("")).to_js_string(),
            )
            .with("private", input.get("private").is_true())
            .with("manual", input.get("manual").is_true())
            .with("sensitive", sensitive)
            .with(
                "fullArchivedAt",
                input.get("fullArchivedAt").or(&Val::str("")).to_js_string(),
            )
            .with(
                "botReply",
                js::slice16(
                    &input.get("botReply").or(&Val::str("")).to_js_string(),
                    0,
                    600,
                ),
            )
            .with("isSelf", input.get("isSelf").is_true())
            .with(
                "conversationKey",
                input
                    .get("conversationKey")
                    .or(&Val::str(""))
                    .to_js_string(),
            )
            .with("initialTier", "")
            .with("initialProbability", 0.0)
            .with("isInitial", false)
            .with("firstMet", false)
            .with("mergedFrom", Val::Arr(Vec::new())),
    )
}

/// Normalized fields are strings. Keep the JS coercion for imported cards.
fn js_text(value: &Val) -> std::borrow::Cow<'_, str> {
    match value {
        Val::Str(s) => s.as_str().into(),
        _ => value.to_js_string().into(),
    }
}

/// `findDuplicate` — surfcore `src/memory-card.js:1216`.
fn find_duplicate_index(card: &Val, record: &Val, now: f64) -> Option<usize> {
    let source_id = js_text(record.get("sourceId"));
    if !source_id.is_empty() {
        if let Some(i) = records(card)
            .iter()
            .position(|item| js_text(item.get("sourceId")) == source_id)
        {
            return Some(i);
        }
    }
    let source = js_text(record.get("source"));
    let speaker = js_text(record.get("speaker"));
    let text = js_text(record.get("text"));
    let window_ms = 2.0 * DAY_MS;
    let created = time_of(record.get("createdAt"), now);
    records(card).iter().position(|item| {
        js_text(item.get("source")) == source
            && js_text(item.get("speaker")) == speaker
            && js_text(item.get("text")) == text
            && (time_of(item.get("createdAt"), created) - created).abs() <= window_ms
    })
}

fn trim_record_limit(card: &mut Val, limit: f64) {
    let rows = records(card);
    let candidates: Vec<_> = rows
        .iter()
        .filter(|r| {
            !r.get("pinned").truthy()
                && !r.get("isInitial").truthy()
                && !as_array(r.get("tags"))
                    .iter()
                    .any(|t| js_text(t) == "owner")
        })
        .map(|r| (r, r.get("importance").to_number()))
        .collect();

    // Usually only the incoming record crosses the cap. min_by keeps the
    // first tie, just like the stable sort. Only parse dates for equal scores.
    if candidates.len() <= 1
        || ((rows.len() - 1) as f64 <= limit && candidates.iter().all(|(_, score)| !score.is_nan()))
    {
        let Some((row, _)) = candidates.into_iter().min_by(|(a, x), (b, y)| {
            cmp_num(*x, *y).then_with(|| {
                cmp_num(
                    time_of(a.get("createdAt"), 0.0),
                    time_of(b.get("createdAt"), 0.0),
                )
            })
        }) else {
            return;
        };
        let victim = record_id(row);
        records_mut(card).retain(|item| js_text(item.get("id")) != victim);
        stats_inc(card, "forgotten", 1.0);
        return;
    }

    // Imported cards may exceed the cap by many rows. Preserve stable order
    // and the old per-candidate counter even when one ID removes several rows.
    let mut ranked: Vec<_> = candidates
        .into_iter()
        .map(|(r, score)| (r, score, time_of(r.get("createdAt"), 0.0)))
        .collect();
    ranked.sort_by(|(_, a, ta), (_, b, tb)| cmp_num(*a, *b).then(cmp_num(*ta, *tb)));
    let mut counts = std::collections::HashMap::new();
    for row in rows {
        *counts.entry(js_text(row.get("id"))).or_insert(0usize) += 1;
    }
    let mut remaining = rows.len();
    let mut victims = std::collections::HashSet::new();
    let mut forgotten = 0;
    for (row, _, _) in ranked {
        if remaining as f64 <= limit {
            break;
        }
        let id = js_text(row.get("id"));
        if let Some(count) = counts.remove(&id) {
            remaining -= count;
            victims.insert(id.into_owned());
        }
        forgotten += 1;
    }
    records_mut(card).retain(|item| !victims.contains(js_text(item.get("id")).as_ref()));
    for _ in 0..forgotten {
        stats_inc(card, "forgotten", 1.0);
    }
}

/// Result of an internal add (record is a clone; mutate the card by id).
pub(crate) struct AddOutcome {
    pub added: bool,
    pub record: Val,
}

/// `addMemoryRecord` internals — surfcore `src/memory-card.js:1230`.
pub(crate) fn add_memory_record_inner(
    card: &mut Val,
    input: &Val,
    cfg: &MemoryCardConfig,
    now: f64,
) -> AddOutcome {
    let Some(record) = make_record(input, now) else {
        return AddOutcome {
            added: false,
            record: Val::Null,
        };
    };
    if let Some(i) = find_duplicate_index(card, &record, now) {
        let dup = {
            let r = &mut records_mut(card)[i];
            *field_mut(r, "lastSeenAt") = Val::str(iso(now));
            let recall = r.get("recallCount").to_number();
            *field_mut(r, "recallCount") = Val::Num(js::min(999.0, js::or_num(recall, 0.0) + 1.0));
            r.clone()
        };
        *field_mut(card, "updatedAt") = Val::str(iso(now));
        return AddOutcome {
            added: false,
            record: dup,
        };
    }
    records_mut(card).push(record.clone());
    stats_inc(card, "ingested", 1.0);
    *field_mut(card, "updatedAt") = Val::str(iso(now));
    if records(card).len() as f64 > cfg.max_records {
        trim_record_limit(card, cfg.max_records);
    }
    // The appended row is last unless its entire ID was evicted. Reuse the
    // owned value in both cases, preserving the first match on ID collisions.
    let rid = js_text(record.get("id"));
    let earlier = records(card)
        .split_last()
        .and_then(|(_, prefix)| prefix.iter().find(|r| js_text(r.get("id")) == rid));
    AddOutcome {
        added: true,
        record: earlier.cloned().unwrap_or(record),
    }
}

/// `addMemoryRecord` — surfcore `src/memory-card.js:1230`.
pub fn add_memory_record(card: &mut Val, input: &Val, config: &Val, now: f64) -> Val {
    let cfg = normalize_memory_card_config(config);
    let out = add_memory_record_inner(card, input, &cfg, now);
    Val::obj().with("added", out.added).with(
        "record",
        if out.added || !out.record.is_nullish() {
            out.record
        } else {
            Val::Null
        },
    )
}

pub(crate) fn text_tokens(text: &Val, limit: usize) -> Vec<String> {
    let s = text.to_string_or_empty();
    let mut tokens: Vec<String> = Vec::new();
    for segment in SEGMENT_RE.split(&s).flatten() {
        if segment.is_empty() {
            continue;
        }
        let len = js::len16(segment);
        if js::test(&CJK_RE, segment) {
            let mut i = 0usize;
            while i + 2 <= len && tokens.len() < limit {
                let token = js::slice16(segment, i, i + 2);
                if !js::test(&STOP_BIGRAM_RE, &token) {
                    tokens.push(token);
                }
                i += 1;
            }
        } else if len >= 3 && tokens.len() < limit {
            tokens.push(segment.to_string());
        }
    }
    let mut out: Vec<String> = Vec::new();
    for t in tokens {
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out.truncate(limit);
    out
}

static SEGMENT_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"[^\u4e00-\u9fa5A-Za-z0-9]+", ""));
static CJK_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"[\u4e00-\u9fa5]", ""));
static STOP_BIGRAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "^(一个|这个|那个|就是|什么|怎么|可以|不是|没有|还是|已经|我们|你们|他们|自己|现在|今天|明天|昨天|然后|因为|所以)$",
        "",
    )
});

/// `touchMemories` — surfcore `src/memory-card.js:1259`.
pub fn touch_memories(card: &mut Val, text: &Val, now: f64) -> f64 {
    let haystack = text.to_string_or_empty();
    if js::len16(&haystack) < 4 {
        return 0.0;
    }
    let unique = text_tokens(&Val::str(haystack), 24);
    if unique.is_empty() {
        return 0.0;
    }
    // The original ID lookup always targets the first row, including each
    // later occurrence of a duplicate ID. Remember misses as well as hits.
    let rows = records(card);
    let mut first = std::collections::HashMap::with_capacity(rows.len());
    let mut hits = Vec::with_capacity(5);
    for (index, row) in rows.iter().enumerate() {
        let hit = first.entry(js_text(row.get("id"))).or_insert_with(|| {
            let title = js_text(row.get("title"));
            let body = js_text(row.get("text"));
            // Tokens cannot contain the space that separates title and text.
            unique
                .iter()
                .any(|t| title.contains(t.as_str()) || body.contains(t.as_str()))
                .then_some(index)
        });
        if let Some(i) = *hit {
            hits.push(i);
            if hits.len() == 5 {
                break;
            }
        }
    }
    for &i in &hits {
        let r = &mut records_mut(card)[i];
        *field_mut(r, "lastSeenAt") = Val::str(iso(now));
        let recall = r.get("recallCount").to_number();
        *field_mut(r, "recallCount") = Val::Num(js::min(999.0, js::or_num(recall, 0.0) + 1.0));
    }
    hits.len() as f64
}

fn parse_line(raw: &str) -> Option<Val> {
    serde_json::from_str::<Val>(raw).ok()
}

fn is_objectish(v: &Val) -> bool {
    v.is_object() || matches!(v, Val::Arr(_))
}

/// `ingestInboxLines` — surfcore `src/memory-card.js:1278`.
pub fn ingest_inbox_lines(card: &mut Val, lines: &Val, config: &Val, now: f64) -> Val {
    let cfg = normalize_memory_card_config(config);
    let mut added = 0.0;
    let mut added_pet = 0.0;
    let mut touched = 0.0;
    let mut seen: Vec<String> = as_array(card.get("meta").get("inboxSeen"))
        .iter()
        .map(Val::to_js_string)
        .collect();

    for line in as_array(lines) {
        let raw = js::trim(&line.to_string_or_empty()).to_string();
        if raw.is_empty() {
            continue;
        }
        let Some(item) = parse_line(&raw) else {
            continue;
        };
        if !is_objectish(&item) {
            continue;
        }
        let text = js::trim(&item.get("text").or(&Val::str("")).to_js_string()).to_string();
        if text.is_empty() || text.starts_with('/') || js::test(&MEDIA_TAG_RE, &text) {
            continue;
        }
        let at = time_of(item.get("at"), now);
        let inbox_key = hash(
            &Val::str(format!(
                "{}|{}|{}",
                date_only(&Val::Num(at)),
                item.get("senderId").or(&Val::str("")).to_js_string(),
                text
            )),
            20,
        );
        if seen.contains(&inbox_key) {
            continue;
        }
        seen.push(inbox_key);

        let is_owner = item.get("isOwner").is_true();
        let is_private =
            item.get("private").is_true() || item.get("kind").to_js_string() == "private";
        let direct = item.get("direct").is_true() || item.get("quoteSelf").is_true() || is_owner;
        let conversation_key = item.get("conversationKey").or(&Val::str("")).to_js_string();

        let is_pet = item
            .get("platform")
            .or(&Val::str(""))
            .to_js_string()
            .to_lowercase()
            == "pet";
        if is_pet {
            if item.get("isSelf").is_true() {
                let cutoff = 30.0 * 60.0 * 1000.0;
                let mut cands: Vec<(usize, f64)> = records(card)
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| {
                        r.get("source").to_js_string() == "pet-owner"
                            && !r.get("botReply").truthy()
                            && (at - time_of(r.get("createdAt"), 0.0)).abs() <= cutoff
                    })
                    .map(|(i, r)| (i, time_of(r.get("createdAt"), 0.0)))
                    .collect();
                cands.sort_by(|a, b| cmp_num(b.1, a.1));
                if let Some((i, _)) = cands.first() {
                    let r = &mut records_mut(card)[*i];
                    *field_mut(r, "botReply") = Val::str(js::slice16(&text, 0, 600));
                    *field_mut(r, "lastSeenAt") = Val::str(iso(at));
                    let rc = r.get("recallCount").to_number();
                    *field_mut(r, "recallCount") =
                        Val::Num(js::min(999.0, js::or_num(rc, 0.0) + 1.0));
                    touched += 1.0;
                    continue;
                }
                let speaker = {
                    let s = short(
                        &Val::str(item.get("sender").or(&Val::str("角色")).to_js_string()),
                        24,
                    );
                    if s.is_empty() {
                        "角色".to_string()
                    } else {
                        s
                    }
                };
                let out = add_memory_record_inner(
                    card,
                    &Val::obj()
                        .with("source", "pet-self")
                        .with("sourceId", "")
                        .with("platform", "pet")
                        .with("scope", "pet")
                        .with("text", text.clone())
                        .with(
                            "title",
                            format!(
                                "桌宠 · {}主动说：{}",
                                speaker,
                                short(&Val::str(text.clone()), 22)
                            ),
                        )
                        .with("isSelf", true)
                        .with("isPrivate", true)
                        .with("direct", true)
                        .with("createdAt", at)
                        .with("lastSeenAt", at)
                        .with("speaker", speaker)
                        .with("private", true)
                        .with("conversationKey", "pet")
                        .with("tags", Val::Arr(vec![Val::str("pet"), Val::str("self")]))
                        .with("manualImportance", 30.0),
                    &cfg,
                    now,
                );
                if out.added {
                    added += 1.0;
                    added_pet += 1.0;
                    touched += touch_memories(card, &Val::str(text), at);
                }
                continue;
            }
            let out = add_memory_record_inner(
                card,
                &Val::obj()
                    .with("source", "pet-owner")
                    .with("sourceId", "")
                    .with("platform", "pet")
                    .with("scope", "pet")
                    .with("text", text.clone())
                    .with(
                        "title",
                        format!("桌宠 · 和主人：{}", short(&Val::str(text.clone()), 22)),
                    )
                    .with("isOwner", true)
                    .with("isPrivate", true)
                    .with("direct", true)
                    .with("createdAt", at)
                    .with("lastSeenAt", at)
                    .with("speaker", "主人")
                    .with("private", true)
                    .with("conversationKey", "pet")
                    .with("tags", Val::Arr(vec![Val::str("pet"), Val::str("owner")])),
                &cfg,
                now,
            );
            if out.added {
                added += 1.0;
                added_pet += 1.0;
                touched += touch_memories(card, &Val::str(text), at);
            }
            continue;
        }

        if item.get("isSelf").is_true() {
            let cutoff = 30.0 * 60.0 * 1000.0;
            let mut cands: Vec<(usize, f64)> = records(card)
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    r.get("source").to_js_string() == "qq-owner"
                        && !r.get("botReply").truthy()
                        && (at - time_of(r.get("createdAt"), 0.0)).abs() <= cutoff
                        && (if !conversation_key.is_empty() {
                            r.get("conversationKey").to_js_string() == conversation_key
                        } else {
                            r.get("private").is_true() == is_private
                        })
                })
                .map(|(i, r)| (i, time_of(r.get("createdAt"), 0.0)))
                .collect();
            cands.sort_by(|a, b| cmp_num(b.1, a.1));
            if let Some((i, _)) = cands.first() {
                let r = &mut records_mut(card)[*i];
                *field_mut(r, "botReply") = Val::str(js::slice16(&text, 0, 600));
                *field_mut(r, "lastSeenAt") = Val::str(iso(at));
                let rc = r.get("recallCount").to_number();
                *field_mut(r, "recallCount") = Val::Num(js::min(999.0, js::or_num(rc, 0.0) + 1.0));
                touched += 1.0;
                continue;
            }
            let speaker = {
                let s = short(
                    &Val::str(item.get("sender").or(&Val::str("角色")).to_js_string()),
                    24,
                );
                if s.is_empty() {
                    "角色".to_string()
                } else {
                    s
                }
            };
            let out = add_memory_record_inner(
                card,
                &Val::obj()
                    .with("source", "qq-self")
                    .with("sourceId", "")
                    .with("text", text.clone())
                    .with(
                        "title",
                        format!("{}：{}", speaker, short(&Val::str(text.clone()), 24)),
                    )
                    .with("isSelf", true)
                    .with("isPrivate", is_private)
                    .with("direct", true)
                    .with("createdAt", at)
                    .with("lastSeenAt", at)
                    .with("speaker", speaker)
                    .with(
                        "groupId",
                        item.get("groupId").or(&Val::str("")).to_js_string(),
                    )
                    .with("private", is_private)
                    .with("conversationKey", conversation_key.clone())
                    .with("tags", Val::Arr(vec![Val::str("qq"), Val::str("self")]))
                    .with("manualImportance", 35.0),
                &cfg,
                now,
            );
            if out.added {
                added += 1.0;
                touched += touch_memories(card, &Val::str(text), at);
            }
            continue;
        }

        let mut is_first = false;
        if is_owner && !card.get("meta").get("firstOwnerRecordId").truthy() {
            let mut owners: Vec<(usize, f64)> = records(card)
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    as_array(r.get("tags"))
                        .iter()
                        .any(|t| t.to_js_string() == "owner")
                })
                .map(|(i, r)| (i, time_of(r.get("createdAt"), 0.0)))
                .collect();
            owners.sort_by(|a, b| cmp_num(a.1, b.1));
            if let Some((i, _)) = owners.first() {
                let existing_id = record_id(&records(card)[*i]);
                let r = &mut records_mut(card)[*i];
                *field_mut(r, "pinned") = Val::Bool(true);
                *field_mut(r, "anchor") = Val::Bool(true);
                *field_mut(r, "kind") = Val::str("first");
                *field_mut(r, "importance") = Val::Num(100.0);
                *field_mut(r, "clarity") = Val::str("vivid");
                *field_mut(r, "title") = Val::str("最早和主人说话");
                meta_set(card, "firstOwnerRecordId", Val::str(existing_id));
            } else {
                is_first = true;
            }
        }
        let source = if is_owner {
            "qq-owner"
        } else if is_private {
            "qq-private"
        } else {
            "qq-group"
        };
        let speaker = if is_owner {
            "主人".to_string()
        } else {
            let s = short(
                &Val::str(
                    item.get("sender")
                        .or(item.get("senderName"))
                        .or(&Val::str("群友"))
                        .to_js_string(),
                ),
                24,
            );
            if s.is_empty() {
                "群友".to_string()
            } else {
                s
            }
        };
        let title = if is_first {
            "最早和主人说话".to_string()
        } else if is_owner {
            format!("和主人：{}", short(&Val::str(text.clone()), 24))
        } else {
            format!("{}：{}", speaker, short(&Val::str(text.clone()), 24))
        };
        let out = add_memory_record_inner(
            card,
            &Val::obj()
                .with("source", source)
                .with("sourceId", "")
                .with("text", text.clone())
                .with("title", title)
                .with("detail", "")
                .with("isOwner", is_owner)
                .with("isPrivate", is_private)
                .with("direct", direct)
                .with("isFirst", is_first)
                .with("createdAt", at)
                .with("lastSeenAt", at)
                .with("speaker", speaker)
                .with(
                    "groupId",
                    item.get("groupId").or(&Val::str("")).to_js_string(),
                )
                .with("private", is_private)
                .with("conversationKey", conversation_key.clone())
                .with(
                    "tags",
                    if is_owner {
                        Val::Arr(vec![Val::str("owner")])
                    } else {
                        Val::Arr(Vec::new())
                    },
                ),
            &cfg,
            now,
        );
        if out.added {
            added += 1.0;
            if is_first && !out.record.is_nullish() {
                let rid = record_id(&out.record);
                if let Some(r) = find_record_mut(card, &rid) {
                    *field_mut(r, "pinned") = Val::Bool(true);
                    *field_mut(r, "anchor") = Val::Bool(true);
                    *field_mut(r, "kind") = Val::str("first");
                    *field_mut(r, "importance") = Val::Num(100.0);
                    *field_mut(r, "clarity") = Val::str("vivid");
                }
                meta_set(card, "firstOwnerRecordId", Val::str(rid));
            }
            touched += touch_memories(card, &Val::str(text), at);
        }
    }

    let mut tail: Vec<String> = seen;
    if tail.len() > 3000 {
        tail = tail.split_off(tail.len() - 3000);
    }
    meta_set(
        card,
        "inboxSeen",
        Val::Arr(tail.into_iter().map(Val::str).collect()),
    );
    if added > 0.0 {
        let added_qq = js::max(0.0, added - added_pet);
        if added_qq != 0.0 {
            stats_inc(card, "fromQq", added_qq);
        }
        if added_pet != 0.0 {
            stats_inc(card, "fromPet", added_pet);
        }
        *field_mut(field_mut(card, "stats"), "lastIngestAt") = Val::str(iso(now));
    }
    Val::obj()
        .with("added", added)
        .with("addedPet", added_pet)
        .with("touched", touched)
}

static MEDIA_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| js::regex(r"^\[(图片|表情|转发消息|拍一拍)\]", ""));

/// `ingestBiliEntries` — surfcore `src/memory-card.js:1478`.
pub fn ingest_bili_entries(card: &mut Val, entries: &Val, config: &Val, now: f64) -> Val {
    let cfg = normalize_memory_card_config(config);
    let mut added = 0.0;
    let mut seen: Vec<String> = as_array(card.get("meta").get("sourceSeen"))
        .iter()
        .map(Val::to_js_string)
        .collect();
    for entry in as_array(entries) {
        if added >= 300.0 {
            break;
        }
        if !is_objectish(entry) {
            continue;
        }
        let source_id = js::trim(&entry.get("id").or(&Val::str("")).to_js_string()).to_string();
        if source_id.is_empty() || seen.contains(&source_id) {
            continue;
        }
        seen.push(source_id.clone());
        let ttype = entry.get("type").or(&Val::str("video")).to_js_string();
        let title = redact_for_memory(
            entry.get("title").or(entry.get("text")).or(&Val::str("")),
            &Val::obj().with("scope", "bili").with("maxChars", 100.0),
        );
        let reason = redact_for_memory(
            entry.get("reason").or(entry.get("quote")).or(&Val::str("")),
            &Val::obj().with("scope", "bili").with("maxChars", 220.0),
        );
        let anecdote = redact_for_memory(
            entry.get("anecdote").or(&Val::str("")),
            &Val::obj().with("scope", "bili").with("maxChars", 260.0),
        );
        let body = if ttype == "dynamic" {
            redact_for_memory(
                entry.get("text").or(entry.get("title")).or(&Val::str("")),
                &Val::obj().with("scope", "bili").with("maxChars", 400.0),
            )
        } else if ttype == "comment" {
            format!(
                "在 B 站评论：{}",
                redact_for_memory(
                    entry.get("note").or(entry.get("text")).or(&Val::str("")),
                    &Val::obj().with("scope", "bili").with("maxChars", 300.0),
                )
            )
        } else if !reason.is_empty() {
            reason.clone()
        } else if !anecdote.is_empty() {
            anecdote.clone()
        } else {
            redact_for_memory(
                entry.get("text").or(&Val::str("")),
                &Val::obj().with("scope", "bili").with("maxChars", 300.0),
            )
        };
        if title.is_empty() && body.is_empty() {
            continue;
        }
        let display_title = if js::test(&BOOK_TITLE_RE, &title) {
            title.clone()
        } else {
            format!("《{title}》")
        };
        let text = if ttype == "video" {
            format!(
                "在 B 站看了{}{}",
                short(&Val::str(display_title), 60),
                if !body.is_empty() {
                    format!("：{}", short(&Val::str(body.clone()), 260))
                } else {
                    String::new()
                }
            )
        } else {
            body.clone()
        };
        let mem_title = if ttype == "dynamic" {
            format!(
                "B站动态：{}",
                short(
                    &Val::str(if !body.is_empty() {
                        body.clone()
                    } else {
                        title.clone()
                    }),
                    30
                )
            )
        } else if ttype == "video" {
            format!("看过《{}》", short(&Val::str(title.clone()), 40))
        } else {
            short(
                &Val::str(if !title.is_empty() {
                    title.clone()
                } else {
                    body.clone()
                }),
                40,
            )
        };
        let detail = if !anecdote.is_empty() && body != anecdote {
            anecdote.clone()
        } else {
            String::new()
        };
        let created = time_of(entry.get("at"), time_of(entry.get("date"), now));
        let source = format!(
            "bili-{}",
            if ttype == "dynamic" {
                "dynamic"
            } else if ttype == "comment" {
                "comment"
            } else {
                "video"
            }
        );
        let out = add_memory_record_inner(
            card,
            &Val::obj()
                .with("source", source)
                .with("sourceId", source_id)
                .with("text", text)
                .with("title", mem_title)
                .with("detail", detail)
                .with("score", entry.get("score").clone())
                .with("favorite", entry.get("favorite").is_true())
                .with("anecdote", !anecdote.is_empty())
                .with("createdAt", created)
                .with("lastSeenAt", created)
                .with(
                    "tags",
                    Val::Arr(vec![Val::str("bili"), Val::str(ttype.clone())]),
                )
                .with("scope", "bili")
                .with("platform", "bili"),
            &cfg,
            now,
        );
        if out.added {
            added += 1.0;
        }
    }
    let mut tail = seen;
    if tail.len() > 5000 {
        tail = tail.split_off(tail.len() - 5000);
    }
    meta_set(
        card,
        "sourceSeen",
        Val::Arr(tail.into_iter().map(Val::str).collect()),
    );
    if added > 0.0 {
        stats_inc(card, "fromBili", added);
        *field_mut(field_mut(card, "stats"), "lastIngestAt") = Val::str(iso(now));
    }
    Val::obj().with("added", added)
}

static BOOK_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| js::regex("^《.*》$", ""));

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_793_000_000_000.0;

    fn cfg() -> Val {
        Val::obj().with("maxChars", 4000.0).with(
            "injectMaxChars",
            Val::obj().with("qq", 900.0).with("bili", 700.0),
        )
    }

    fn ingest(card: &mut Val, items: &[Val], now: f64) -> Val {
        let lines = Val::Arr(items.iter().map(|i| Val::str(i.to_json_string())).collect());
        ingest_inbox_lines(card, &lines, &cfg(), now)
    }

    #[test]
    fn folding_keeps_owner_records_beyond_the_card_cap() {
        // 主人这条排在最前面：按插入顺序截尾时它第一个出局（这正是不保护时的
        // 真实行为——折叠是拿整张表按行序重建的）。
        let mut incoming: Vec<Val> = vec![
            Val::obj()
                .with("text", "主人说他明天要出差")
                .with("tags", Val::Arr(vec![Val::str("owner")]))
                .with("createdAt", NOW - 5_000.0 * 60_000.0),
        ];
        incoming.extend((0..2000).map(|i| {
            Val::obj()
                .with("text", format!("群聊第 {i} 条"))
                .with("createdAt", NOW - f64::from(i) * 60_000.0)
        }));
        let mut card = create_empty_card(NOW);
        card.set("records", Val::Arr(incoming));
        let folded = normalize_card(&card, NOW);
        let texts: Vec<String> = records(&folded)
            .iter()
            .map(|r| r.get("text").to_js_string())
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("出差")),
            "折叠截断不该把主人的旧记录丢掉"
        );
        assert_eq!(texts.len(), 2000, "上限本身还是要守");
    }

    #[test]
    fn owner_records_survive_the_record_cap_even_when_they_score_low() {
        let mut card = create_empty_card(NOW);
        // maxRecords 的下限钳在 100，想试淘汰只能凑够这个量。
        let cfg = Val::obj().with("maxRecords", 100.0);
        let normal = |i: i64| {
            Val::obj()
                .with("text", format!("群里聊的第 {i} 条，内容够长够有信息量"))
                .with("createdAt", NOW - (200 - i) as f64 * 60_000.0)
        };
        for i in 0..60 {
            add_memory_record(&mut card, &normal(i), &cfg, NOW);
        }
        // 主人这条又短又旧：按重要度和时间排序它都该先被淘汰，而且它不是第一条
        // （首条会被 isInitial 保护，那样测不出淘汰规则）。
        add_memory_record(
            &mut card,
            &Val::obj()
                .with("source", "qq-owner")
                .with("text", "嗯")
                .with("isOwner", true)
                // 手动压到 1 分：保证它是全场最低分，旧规则下第一个被淘汰。
                .with("manualImportance", 1.0)
                .with("createdAt", NOW - 150.0 * 60_000.0),
            &cfg,
            NOW,
        );
        for i in 60..110 {
            add_memory_record(&mut card, &normal(i), &cfg, NOW);
        }
        let texts: Vec<String> = records(&card)
            .iter()
            .map(|r| r.get("text").to_js_string())
            .collect();
        assert!(
            texts.iter().any(|t| t == "嗯"),
            "和主人的记忆不该被上限挤掉：{texts:?}"
        );
        assert!(records(&card).len() <= 100, "{}", texts.len());
    }

    #[test]
    fn touch_uses_first_id_for_hits_and_misses_and_stops_after_five() {
        let row = |id: &str, text: &str| Val::obj().with("id", id).with("text", text);
        let mut card = create_empty_card(NOW).with(
            "records",
            Val::Arr(vec![
                row("miss", "no"),
                row("miss", "orange"),
                row("7", "no").with("title", "orange"),
                row("ignored", "no").with("id", 7.0),
                row("a", "orange"),
                row("b", "orange"),
                row("c", "orange"),
                row("d", "orange"),
            ]),
        );
        assert_eq!(touch_memories(&mut card, &Val::str("orange"), NOW), 5.0);
        let counts: Vec<_> = records(&card)
            .iter()
            .map(|row| js::or_num(row.get("recallCount").to_number(), 0.0))
            .collect();
        assert_eq!(counts, [0., 0., 2., 0., 1., 1., 1., 0.]);
    }

    #[test]
    fn duplicate_prefers_source_id_then_inclusive_two_day_window() {
        let input = Val::obj()
            .with("sourceId", "42")
            .with("source", "qq")
            .with("speaker", "7")
            .with("text", "hello")
            .with("createdAt", NOW);
        let card = create_empty_card(NOW).with(
            "records",
            Val::Arr(vec![
                input
                    .clone()
                    .with("sourceId", "")
                    .with("createdAt", NOW - 2.0 * DAY_MS - 1.0),
                input
                    .clone()
                    .with("sourceId", "")
                    .with("speaker", 7.0)
                    .with("createdAt", NOW - 2.0 * DAY_MS),
                Val::obj().with("sourceId", 42.0),
            ]),
        );
        assert_eq!(find_duplicate_index(&card, &input, NOW), Some(2));
        assert_eq!(
            find_duplicate_index(&card, &input.with("sourceId", ""), NOW),
            Some(1)
        );
    }

    #[test]
    fn cap_keeps_protected_rows_and_evicts_the_first_oldest_tie() {
        let row = |id: &str, at: f64| {
            Val::obj()
                .with("id", id)
                .with("importance", 1.0)
                .with("createdAt", at)
        };
        let mut card = create_empty_card(NOW).with(
            "records",
            Val::Arr(vec![
                row("pin", 1.0).with("pinned", true),
                row("initial", 1.0).with("isInitial", true),
                row("owner", 1.0).with("tags", Val::Arr(vec![Val::str("owner")])),
                row("newer", 3.0),
                row("oldest", 2.0),
                row("tie", 2.0),
            ]),
        );
        let mut config = default_memory_card_config();
        config.max_records = 6.0;
        let input = Val::obj().with("text", "new record").with("speaker", "one");
        let added = add_memory_record_inner(&mut card, &input, &config, NOW);
        assert!(added.added);
        assert_eq!(records(&card).len(), 6);
        assert!(find_record(&card, "oldest").is_none());
        // Same ID, different speaker: the second insert still returns the first row.
        let second =
            add_memory_record_inner(&mut card, &input.with("speaker", "two"), &config, NOW);
        assert!(second.added);
        assert_eq!(second.record.get("speaker").as_str(), Some("one"));
        assert!(find_record(&card, "tie").is_none());
    }

    #[test]
    fn batch_cap_counts_candidates_and_removes_whole_id_groups() {
        let row = |id: &str, score: f64| Val::obj().with("id", id).with("importance", score);
        let mut card = create_empty_card(NOW).with(
            "records",
            Val::Arr(vec![row("a", 1.), row("a", 1.), row("c", 3.), row("b", 2.)]),
        );
        let mut config = default_memory_card_config();
        config.max_records = 2.0;
        let input = Val::obj()
            .with("text", "new record")
            .with("manualImportance", 50.);
        let added = add_memory_record_inner(&mut card, &input, &config, NOW);
        assert!(added.added);
        assert_eq!(records(&card).len(), 2);
        assert_eq!(record_id(&records(&card)[0]), "c");
        assert_eq!(card.get("stats").get("forgotten").to_number(), 3.0);
    }

    fn by_text(card: &Val, t: &str) -> Val {
        records(card)
            .iter()
            .find(|r| r.get("text").to_js_string() == t)
            .cloned()
            .expect("record")
    }

    #[test]
    fn score_ranks_owner_emotion_above_casual() {
        let first = score_memory(
            &Val::obj()
                .with("text", "主人第一次对wo说：以后就是一家人了，最喜欢角色")
                .with("isOwner", true)
                .with("isPrivate", true)
                .with("direct", true)
                .with("isFirst", true),
            &Val::obj(),
        );
        assert_eq!(first.get("importance").to_number(), 100.0);
        assert!(first.get("pinned").is_true());
        assert_eq!(first.get("kind").to_js_string(), "first");
        let owner_emotion = score_memory(
            &Val::obj()
                .with("text", "主人说今天有点难过，想抱抱角色")
                .with("isOwner", true)
                .with("isPrivate", true)
                .with("direct", true),
            &Val::obj(),
        );
        let owner_casual = score_memory(
            &Val::obj()
                .with("text", "主人：在吗，帮我看看这个报错")
                .with("isOwner", true)
                .with("isPrivate", true)
                .with("direct", true),
            &Val::obj(),
        );
        let chatter = score_memory(
            &Val::obj().with("text", "哈哈哈这个视频好好笑"),
            &Val::obj(),
        );
        assert!(
            owner_emotion.get("importance").to_number()
                > owner_casual.get("importance").to_number()
        );
        assert!(owner_casual.get("importance").to_number() > chatter.get("importance").to_number());
    }

    #[test]
    fn first_owner_message_becomes_anchor_and_inbox_dedupes() {
        let mut card = create_empty_card(NOW);
        let lines = vec![
            Val::obj()
                .with("at", "2026-10-20T10:00:00+08:00")
                .with("kind", "group")
                .with("sender", "甲")
                .with("senderId", "10002")
                .with("text", "角色在吗")
                .with("direct", true),
            Val::obj()
                .with("at", "2026-10-20T10:01:00+08:00")
                .with("kind", "private")
                .with("sender", "主人")
                .with("senderId", "10001")
                .with("text", "角色，今天过得怎么样呀")
                .with("isOwner", true)
                .with("private", true)
                .with("direct", true),
            Val::obj()
                .with("at", "2026-10-21T10:01:00+08:00")
                .with("kind", "private")
                .with("sender", "主人")
                .with("senderId", "10001")
                .with("text", "角色，今天过得怎么样呀")
                .with("isOwner", true)
                .with("private", true)
                .with("direct", true),
            Val::obj()
                .with("at", "2026-10-21T23:00:00+08:00")
                .with("kind", "private")
                .with("sender", "主人")
                .with("senderId", "10001")
                .with("text", "晚安，角色")
                .with("isOwner", true)
                .with("private", true)
                .with("direct", true),
        ];
        let result = ingest(&mut card, &lines, NOW);
        assert_eq!(result.get("added").to_number(), 3.0);
        let owners = records(&card)
            .iter()
            .filter(|r| {
                as_array(r.get("tags"))
                    .iter()
                    .any(|t| t.to_js_string() == "owner")
            })
            .count();
        assert_eq!(owners, 2);
        let anchor = records(&card)
            .iter()
            .find(|r| r.get("pinned").truthy())
            .cloned()
            .expect("anchor");
        assert_eq!(anchor.get("kind").to_js_string(), "first");
        assert_eq!(anchor.get("importance").to_number(), 100.0);
        assert_eq!(anchor.get("text").to_js_string(), "角色，今天过得怎么样呀");
        let again = ingest(&mut card, &lines, NOW);
        assert_eq!(again.get("added").to_number(), 0.0);
    }

    #[test]
    fn self_message_merges_into_owner_record() {
        let mut card = create_empty_card(NOW - 10.0 * DAY_MS);
        let lines = vec![
            Val::obj()
                .with("at", iso(NOW - 5.0 * 60_000.0))
                .with("kind", "private")
                .with("sender", "主人")
                .with("senderId", "1")
                .with("isOwner", true)
                .with("private", true)
                .with("direct", true)
                .with("conversationKey", "private:1")
                .with("text", "今天有点想你了"),
            Val::obj()
                .with("at", iso(NOW - 4.0 * 60_000.0))
                .with("kind", "private")
                .with("sender", "角色")
                .with("senderId", "2")
                .with("isSelf", true)
                .with("private", true)
                .with("conversationKey", "private:1")
                .with("text", "wo也想你，抱抱"),
        ];
        let result = ingest(&mut card, &lines, NOW);
        assert_eq!(result.get("added").to_number(), 1.0);
        let owner = records(&card)
            .iter()
            .find(|r| {
                as_array(r.get("tags"))
                    .iter()
                    .any(|t| t.to_js_string() == "owner")
            })
            .cloned()
            .expect("owner");
        assert_eq!(owner.get("botReply").to_js_string(), "wo也想你，抱抱");
    }

    #[test]
    fn bili_ingest_dedupes_and_qq_stays_out_of_bili_prompt() {
        let mut card = create_empty_card(NOW);
        ingest(
            &mut card,
            &[Val::obj()
                .with("at", iso(NOW - 60_000.0))
                .with("kind", "private")
                .with("sender", "主人")
                .with("isOwner", true)
                .with("private", true)
                .with("direct", true)
                .with("text", "今天想你了，别告诉别人")],
            NOW,
        );
        let entries = Val::Arr(vec![
            Val::obj()
                .with("id", "bv:BV1aaa")
                .with("type", "video")
                .with("title", "鲸鱼娘学黑话")
                .with("reason", "AI 运营号自己学黑话")
                .with("score", 14.0)
                .with("at", iso(NOW - DAY_MS)),
        ]);
        assert_eq!(
            ingest_bili_entries(&mut card, &entries, &cfg(), NOW)
                .get("added")
                .to_number(),
            1.0
        );
        assert_eq!(
            ingest_bili_entries(&mut card, &entries, &cfg(), NOW)
                .get("added")
                .to_number(),
            0.0
        );
        let bili_prompt = render_memory_card(
            &card,
            &Val::obj()
                .with("config", cfg())
                .with("platform", "bili")
                .with("maxChars", 2000.0)
                .with("now", NOW),
            NOW,
        );
        assert!(bili_prompt.contains("鲸鱼娘学黑话"));
        assert!(!bili_prompt.contains("今天想你了"));
        let qq_prompt = render_memory_card(
            &card,
            &Val::obj()
                .with("config", cfg())
                .with("platform", "qq")
                .with("maxChars", 2000.0)
                .with("now", NOW),
            NOW,
        );
        assert!(qq_prompt.contains("今天想你了"));
    }

    #[test]
    fn initial_tiers_follow_offsets() {
        assert_eq!(initial_probability_for_offset(&Val::Num(0.0)), 0.9);
        assert_eq!(initial_probability_for_offset(&Val::Num(9.0)), 0.9);
        assert_eq!(initial_probability_for_offset(&Val::Num(10.0)), 0.55);
        assert_eq!(initial_probability_for_offset(&Val::Num(20.0)), 0.3);
        assert_eq!(initial_probability_for_offset(&Val::Num(30.0)), 0.03);
        let first_at = NOW - 60.0 * DAY_MS;
        let mut card = create_empty_card(first_at);
        for (i, text) in ["最早认识的那天", "一起聊到很晚", "主人夸了我", "很久以后"]
            .iter()
            .enumerate()
        {
            let offset = [0.0, 5.0, 15.0, 40.0][i];
            add_memory_record(
                &mut card,
                &Val::obj()
                    .with("source", "qq-owner")
                    .with("text", *text)
                    .with("isOwner", true)
                    .with("isPrivate", true)
                    .with("direct", true)
                    .with("createdAt", first_at + offset * DAY_MS)
                    .with("lastSeenAt", first_at + offset * DAY_MS),
                &cfg(),
                NOW,
            );
        }
        refresh_initial_state(&mut card);
        let day0 = by_text(&card, "最早认识的那天");
        let day5 = by_text(&card, "一起聊到很晚");
        let day15 = by_text(&card, "主人夸了我");
        let day40 = by_text(&card, "很久以后");
        assert!(day0.get("firstMet").is_true());
        assert_eq!(day0.get("initialTier").to_js_string(), "first-meet");
        assert_eq!(day5.get("initialTier").to_js_string(), "first10");
        assert_eq!(day15.get("initialTier").to_js_string(), "mid10");
        assert_eq!(day40.get("initialTier").to_js_string(), "after");
        assert!(day0.get("tags").to_json_string().contains("\"initial\""));
    }
}
