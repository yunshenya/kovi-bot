// SPDX-License-Identifier: GPL-3.0-only
//! Human-like clarity decay and compaction.
//! Port of surfcore `src/memory-card.js` (59ec306).

use crate::js::{self, Val};

use super::card::*;
use super::render::render_memory_card;
use super::*;

/// `ownerImportant(record, cfg)` — surfcore `src/memory-card.js:1528`.
fn owner_important(record: &Val, cfg: &MemoryCardConfig) -> bool {
    as_array(record.get("tags"))
        .iter()
        .any(|t| t.to_js_string() == "owner")
        && record.get("importance").to_number() >= cfg.min_owner_importance
}

/// `targetClarity(record, config, now)` — surfcore `src/memory-card.js:1533`.
pub fn target_clarity(record: &Val, config: &Val, now: f64) -> String {
    let cfg = normalize_memory_card_config(config);
    if record.get("pinned").truthy() {
        return "vivid".into();
    }
    let age_days = js::max(0.0, (now - time_of(record.get("createdAt"), now)) / DAY_MS);
    let since_seen_days = js::max(0.0, (now - time_of(record.get("lastSeenAt"), now)) / DAY_MS);
    let protected_initial = record.get("isInitial").is_true();
    let oi = owner_important(record, &cfg);
    if age_days > cfg.forget_after_days
        && record.get("importance").to_number() < 50.0
        && !oi
        && !protected_initial
    {
        return "forgotten".into();
    }
    let mut retention = {
        let n = record.get("importance").to_number();
        if n.is_nan() { 0.0 } else { n }
    };
    retention += js::min(
        12.0,
        {
            let n = record.get("recallCount").to_number();
            if n.is_nan() { 0.0 } else { n }
        } * 2.0,
    );
    if age_days <= cfg.recent_days {
        retention += 18.0;
    }
    if since_seen_days <= 2.0 {
        retention += 8.0;
    }
    let penalty_rate = if oi || protected_initial { 0.12 } else { 0.35 };
    retention -= js::min(
        80.0,
        js::max(0.0, age_days - cfg.fuzzy_after_days) * penalty_rate,
    );
    if oi || protected_initial {
        retention = js::max(retention, 55.0);
    }
    if age_days <= cfg.recent_days {
        retention = js::max(retention, 50.0);
    }
    if retention >= 68.0 {
        "vivid".into()
    } else if retention >= 46.0 {
        "clear".into()
    } else if retention >= 24.0 {
        "fuzzy".into()
    } else if retention >= 12.0 {
        "trace".into()
    } else {
        "forgotten".into()
    }
}

fn clarity_index(c: &str) -> Option<usize> {
    CLARITY_ORDER.iter().position(|x| *x == c)
}

/// `applyDailyDecay(card, config, now, { force, steps })` — surfcore `src/memory-card.js:1562`.
pub fn apply_daily_decay(card: &mut Val, config: &Val, now: f64, force: bool, steps: &Val) -> bool {
    let cfg_val = normalize_memory_card_config(config).to_val();
    let today = today_key(now);
    if !force && card.get("lastDecayDate").to_js_string() == today {
        return false;
    }
    let steps_n = steps.to_number();
    let passes = js::max(
        1.0,
        js::min(
            30.0,
            if steps_n.is_nan() || js::round(steps_n) == 0.0 {
                1.0
            } else {
                js::round(steps_n)
            },
        ),
    ) as usize;
    let mut changed = false;
    for _ in 0..passes {
        let mut pass_changed = false;
        let mut keep: Vec<Val> = Vec::new();
        for idx in 0..records(card).len() {
            let current = {
                let c = records(card)[idx].get("clarity").to_js_string();
                if CLARITY_ORDER.contains(&c.as_str()) {
                    c
                } else {
                    "clear".to_string()
                }
            };
            let current_index = clarity_index(&current).unwrap_or(1);
            let target = target_clarity(&records(card)[idx].clone(), &cfg_val, now);
            let target_index = clarity_index(&target).unwrap_or(4);
            if target_index > current_index {
                let next = CLARITY_ORDER[current_index + 1];
                if next == "forgotten" {
                    stats_inc(card, "forgotten", 1.0);
                    pass_changed = true;
                    continue;
                }
                let r = &mut records_mut(card)[idx];
                *field_mut(r, "clarity") = Val::str(next);
                let ds = r.get("decaySteps").to_number();
                *field_mut(r, "decaySteps") = Val::Num(js::or_num(ds, 0.0) + 1.0);
                pass_changed = true;
            } else if target_index < current_index {
                let r = &mut records_mut(card)[idx];
                *field_mut(r, "clarity") = Val::str(CLARITY_ORDER[current_index - 1]);
                pass_changed = true;
            }
            keep.push(records(card)[idx].clone());
        }
        *records_mut(card) = keep;
        if !pass_changed {
            break;
        }
        changed = true;
    }
    *field_mut(card, "lastDecayDate") = Val::str(today);
    if changed {
        stats_inc(card, "decayed", 1.0);
        *field_mut(field_mut(card, "stats"), "lastDecayAt") = Val::str(iso(now));
        *field_mut(card, "updatedAt") = Val::str(iso(now));
    }
    changed
}

/// `decayDaysBetween(fromDate, now)` — surfcore `src/memory-card.js:1607`.
pub fn decay_days_between(from_date: &Val, now: f64) -> f64 {
    if !from_date.truthy() {
        return 1.0;
    }
    let from = date_parse(&format!("{}T00:00:00", from_date.to_js_string()));
    if !from.is_finite() {
        return 1.0;
    }
    let days = ((now - from) / DAY_MS).floor();
    js::max(1.0, js::min(30.0, days))
}

/// `needsDailyDecay(card, config, now)` — surfcore `src/memory-card.js:1615`.
pub fn needs_daily_decay(card: &Val, config: &Val, now: f64) -> bool {
    let cfg = normalize_memory_card_config(config);
    if card.get("lastDecayDate").to_js_string() == today_key(now) {
        return false;
    }
    let hour = js_local_hour(now);
    hour >= cfg.daily_hour
}

fn js_local_hour(now: f64) -> f64 {
    use chrono::{TimeZone, Timelike};
    crate::token_guard::DEFAULT_TZ
        .timestamp_millis_opt(now as i64)
        .earliest()
        .map_or(0.0, |t| t.hour() as f64)
}

/// `stepDown(record)` — surfcore `src/memory-card.js:1622`.
fn step_down(record: &mut Val) -> bool {
    let clarity = record.get("clarity").to_js_string();
    let Some(index) = clarity_index(&clarity) else {
        *field_mut(record, "clarity") = Val::str("clear");
        return false;
    };
    let next = CLARITY_ORDER.get(index + 1).copied();
    match next {
        None | Some("forgotten") => false,
        Some(next) => {
            *field_mut(record, "clarity") = Val::str(next);
            let ds = record.get("decaySteps").to_number();
            *field_mut(record, "decaySteps") = Val::Num(js::or_num(ds, 0.0) + 1.0);
            true
        }
    }
}

/// `compactMemoryCard(card, config, { targetRatio, now })` — surfcore `src/memory-card.js:1636`.
pub fn compact_memory_card(card: &mut Val, config: &Val, target_ratio: &Val, now: f64) -> f64 {
    let cfg = normalize_memory_card_config(config);
    let current_chars = js::len16(&render_memory_card(
        card,
        &Val::obj()
            .with("config", config.clone())
            .with("full", true)
            .with("now", now),
        now,
    )) as f64;
    let base_chars = if cfg.max_chars > 0.0 {
        cfg.max_chars
    } else if cfg.warn_chars > 0.0 {
        cfg.warn_chars
    } else {
        current_chars
    };
    let ratio = clamp(target_ratio.to_number(), 0.3, 0.95);
    let target_chars = js::max(400.0, (base_chars * ratio).floor());
    let mut guard = 0;
    let mut steps = 0.0;
    loop {
        guard += 1;
        if guard > 5000 {
            break;
        }
        let chars = js::len16(&render_memory_card(
            card,
            &Val::obj()
                .with("config", config.clone())
                .with("full", true)
                .with("now", now),
            now,
        )) as f64;
        if chars <= target_chars {
            break;
        }
        let mut candidates: Vec<Val> = records(card)
            .iter()
            .filter(|r| {
                !r.get("pinned").truthy()
                    && !r.get("isInitial").truthy()
                    && !(as_array(r.get("tags"))
                        .iter()
                        .any(|t| t.to_js_string() == "owner")
                        && r.get("importance").to_number() >= cfg.min_owner_importance)
            })
            .cloned()
            .collect();
        if candidates.is_empty() {
            break;
        }
        candidates.sort_by(|a, b| {
            let importance = {
                let n = a.get("importance").to_number();
                if n.is_nan() { 0.0 } else { n }
            } - {
                let n = b.get("importance").to_number();
                if n.is_nan() { 0.0 } else { n }
            };
            if importance != 0.0 {
                return cmp_num(importance, 0.0);
            }
            let age = time_of(a.get("createdAt"), 0.0) - time_of(b.get("createdAt"), 0.0);
            if age != 0.0 {
                return cmp_num(age, 0.0);
            }
            let ia = clarity_index(&a.get("clarity").to_js_string()).map_or(-1, |x| x as i64);
            let ib = clarity_index(&b.get("clarity").to_js_string()).map_or(-1, |x| x as i64);
            ia.cmp(&ib)
        });
        let victim_id = candidates[0].get("id").to_js_string();
        let victim_clarity = candidates[0].get("clarity").to_js_string();
        if victim_clarity == "trace" {
            records_mut(card).retain(|r| r.get("id").to_js_string() != victim_id);
            stats_inc(card, "forgotten", 1.0);
            steps += 1.0;
            continue;
        }
        let Some(victim) = find_record_mut(card, &victim_id) else {
            break;
        };
        if !step_down(victim) {
            break;
        }
        steps += 1.0;
    }
    if steps > 0.0 {
        stats_inc(card, "compacted", 1.0);
        *field_mut(field_mut(card, "stats"), "lastCompactionAt") = Val::str(iso(now));
        *field_mut(card, "updatedAt") = Val::str(iso(now));
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_793_000_000_000.0;
    const DAY: f64 = DAY_MS;

    #[test]
    fn target_clarity_matches_human_rules() {
        let c = Val::obj();
        let pinned = Val::obj()
            .with("pinned", true)
            .with("importance", 1.0)
            .with("createdAt", iso(NOW - 200.0 * DAY));
        assert_eq!(target_clarity(&pinned, &c, NOW), "vivid");
        let recent = Val::obj()
            .with("pinned", false)
            .with("importance", 5.0)
            .with("createdAt", iso(NOW - DAY))
            .with("lastSeenAt", iso(NOW - DAY));
        assert_eq!(target_clarity(&recent, &c, NOW), "clear");
        let old = Val::obj()
            .with("pinned", false)
            .with("importance", 10.0)
            .with("createdAt", iso(NOW - 80.0 * DAY))
            .with("lastSeenAt", iso(NOW - 80.0 * DAY));
        assert_eq!(target_clarity(&old, &c, NOW), "forgotten");
        let owner = Val::obj()
            .with("tags", Val::Arr(vec![Val::str("owner")]))
            .with("pinned", false)
            .with("importance", 70.0)
            .with("createdAt", iso(NOW - 30.0 * DAY))
            .with("lastSeenAt", iso(NOW - 30.0 * DAY));
        assert_eq!(target_clarity(&owner, &c, NOW), "clear");
        let initial = Val::obj()
            .with("isInitial", true)
            .with("pinned", false)
            .with("importance", 5.0)
            .with("createdAt", iso(NOW - 200.0 * DAY))
            .with("lastSeenAt", iso(NOW - 200.0 * DAY));
        assert_eq!(target_clarity(&initial, &c, NOW), "clear");
    }

    #[test]
    fn daily_decay_drops_one_step_per_pass_and_keeps_anchors() {
        let mut card = create_empty_card(NOW - 90.0 * DAY);
        add_memory_record(
            &mut card,
            &Val::obj()
                .with("source", "bili-video")
                .with("sourceId", "bili:old")
                .with("text", "看过一个很普通的视频，没什么特别的")
                .with("title", "很普通的视频")
                .with("score", 2.0)
                .with("scope", "bili")
                .with("platform", "bili")
                .with("createdAt", NOW - 80.0 * DAY)
                .with("lastSeenAt", NOW - 80.0 * DAY),
            &Val::obj(),
            NOW - 80.0 * DAY,
        );
        let old = records(&card)[0].get("id").to_js_string();
        let anchor = add_memory_record(
            &mut card,
            &Val::obj()
                .with("source", "qq-owner")
                .with("text", "最早的一句话")
                .with("isOwner", true)
                .with("isPrivate", true)
                .with("direct", true)
                .with("isFirst", true)
                .with("createdAt", NOW - 100.0 * DAY)
                .with("lastSeenAt", NOW - 100.0 * DAY),
            &Val::obj(),
            NOW - 100.0 * DAY,
        )
        .get("record")
        .get("id")
        .to_js_string();
        assert!(apply_daily_decay(
            &mut card,
            &Val::obj(),
            NOW,
            true,
            &Val::Num(1.0)
        ));
        assert_eq!(
            find_record(&card, &old)
                .unwrap()
                .get("clarity")
                .to_js_string(),
            "fuzzy"
        );
        for i in 0..12 {
            apply_daily_decay(
                &mut card,
                &Val::obj(),
                NOW + f64::from(i) * DAY,
                true,
                &Val::Num(1.0),
            );
        }
        assert!(find_record(&card, &anchor).is_some());
        assert_eq!(
            find_record(&card, &anchor)
                .unwrap()
                .get("clarity")
                .to_js_string(),
            "vivid"
        );
        assert!(find_record(&card, &old).is_none());
        assert!(card.get("stats").get("forgotten").to_number() >= 1.0);
    }

    #[test]
    fn decay_days_between_and_needs_daily_decay() {
        assert_eq!(decay_days_between(&Val::str("2026-10-26"), NOW), 1.0);
        assert_eq!(decay_days_between(&Val::str("2026-10-20"), NOW), 6.0);
        assert_eq!(decay_days_between(&Val::str("2026-09-01"), NOW), 30.0);
        assert_eq!(decay_days_between(&Val::str(""), NOW), 1.0);
        assert_eq!(decay_days_between(&Val::Null, NOW), 1.0);
        let card = create_empty_card(NOW);
        assert!(needs_daily_decay(&card, &Val::obj(), NOW));
        assert!(!needs_daily_decay(
            &card,
            &Val::obj().with("dailyHour", 23.0),
            NOW
        ));
        let mut card2 = create_empty_card(NOW);
        card2.set("lastDecayDate", Val::str(today_key(NOW)));
        assert!(!needs_daily_decay(&card2, &Val::obj(), NOW));
    }

    #[test]
    fn compact_shrinks_and_keeps_anchors_and_owner_memories() {
        let mut card = create_empty_card(NOW);
        for i in 0..40 {
            add_memory_record(
                &mut card,
                &Val::obj()
                    .with("source", "bili-video")
                    .with("sourceId", format!("bili:{i}"))
                    .with(
                        "text",
                        format!(
                            "第 {i} 个普通视频，记录一点没什么重要的内容，只是为了把容量撑大一点。"
                        ),
                    )
                    .with("title", format!("普通视频 {i}"))
                    .with("score", 1.0)
                    .with("scope", "bili")
                    .with("platform", "bili")
                    .with("createdAt", NOW - f64::from(i + 1) * DAY)
                    .with("lastSeenAt", NOW - f64::from(i + 1) * DAY),
                &Val::obj(),
                NOW,
            );
        }
        let anchor = add_memory_record(
            &mut card,
            &Val::obj()
                .with("source", "qq-owner")
                .with("text", "最早和主人说话，这件事永远记得")
                .with("isOwner", true)
                .with("isPrivate", true)
                .with("direct", true)
                .with("isFirst", true)
                .with("createdAt", NOW - 100.0 * DAY),
            &Val::obj(),
            NOW,
        )
        .get("record")
        .get("id")
        .to_js_string();
        let owner = add_memory_record(
            &mut card,
            &Val::obj()
                .with("source", "qq-owner")
                .with("text", "主人说最喜欢角色了，抱抱")
                .with("isOwner", true)
                .with("isPrivate", true)
                .with("direct", true)
                .with("createdAt", NOW - 30.0 * DAY),
            &Val::obj(),
            NOW,
        )
        .get("record")
        .get("id")
        .to_js_string();
        let cfg = Val::obj().with("maxChars", 2000.0);
        let render = |card: &Val| {
            crate::memory_card::render_memory_card(
                card,
                &Val::obj()
                    .with("config", cfg.clone())
                    .with("full", true)
                    .with("now", NOW),
                NOW,
            )
        };
        let before = js::len16(&render(&card));
        assert!(before > 2000, "precondition: {before}");
        let steps = compact_memory_card(&mut card, &cfg, &Val::Num(0.8), NOW);
        assert!(steps > 0.0);
        assert!(js::len16(&render(&card)) < before);
        let anchor_rec = find_record(&card, &anchor).unwrap();
        assert!(anchor_rec.get("pinned").truthy());
        assert_eq!(anchor_rec.get("clarity").to_js_string(), "vivid");
        assert!(find_record(&card, &owner).is_some());
    }
}
