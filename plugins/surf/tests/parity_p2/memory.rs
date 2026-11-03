// SPDX-License-Identifier: GPL-3.0-only
//! P2 memory-card parity handlers (fn names prefixed `mc.`). Returns `None`
//! for names this module does not own.
use surf::js::Val;
use surf::memory_card as mc;

/// JS default parameter: `undefined` → default.
fn dflt(v: &Val, d: Val) -> Val {
    if v.is_undefined() { d } else { v.clone() }
}

fn clone_card(a: &Val) -> Val {
    a.get("card").clone()
}

pub fn run(fname: &str, a: &Val, case: &Val) -> Option<Result<Val, String>> {
    if !fname.starts_with("mc.") {
        return None;
    }
    let now = case.get("now").to_number();
    let v = match fname {
        "mc.normalizeMemoryCardConfig" => mc::normalize_memory_card_config(a.get("input")).to_val(),
        "mc.redactForMemory" => mc::redact_for_memory(a.get("text"), a.get("opts")).into(),
        "mc.detectEmotionScore" => Val::Num(mc::detect_emotion_score(a.get("text"))),
        "mc.looksNoteworthyMessage" => {
            mc::looks_noteworthy_message(a.get("text"), a.get("opts")).into()
        }
        "mc.createEmptyCard" => mc::create_empty_card(a.get("now").to_number()),
        "mc.normalizeCard" => mc::normalize_card(a.get("raw"), now),
        "mc.initialProbabilityForOffset" => {
            Val::Num(mc::initial_probability_for_offset(a.get("n")))
        }
        "mc.refreshInitialState" => {
            let mut card = clone_card(a);
            mc::refresh_initial_state(&mut card);
            card
        }
        "mc.designateFirstMeeting" => {
            let mut card = clone_card(a);
            let result = mc::designate_first_meeting(&mut card, a.get("ids"), now);
            Val::obj().with("result", result).with("card", card)
        }
        "mc.mergeMemories" => {
            let mut card = clone_card(a);
            let o = a.get("opts");
            let title = dflt(o.get("title"), Val::str(""));
            let pinned = match o.get("pinned") {
                Val::Undefined => true,
                v => v.truthy(),
            };
            let result = mc::merge_memories(&mut card, a.get("ids"), &title, pinned, now);
            Val::obj().with("result", result).with("card", card)
        }
        "mc.clearFirstMeeting" => {
            let mut card = clone_card(a);
            let result = mc::clear_first_meeting(&mut card);
            Val::obj().with("result", result).with("card", card)
        }
        "mc.scoreMemory" => mc::score_memory(a.get("input"), a.get("config")),
        "mc.addMemoryRecord" => {
            let mut card = clone_card(a);
            let result = mc::add_memory_record(&mut card, a.get("input"), a.get("config"), now);
            Val::obj().with("result", result).with("card", card)
        }
        "mc.addManualMemory" => {
            let mut card = clone_card(a);
            let result = mc::add_manual_memory(&mut card, a.get("payload"), a.get("config"), now);
            Val::obj().with("result", result).with("card", card)
        }
        "mc.touchMemories" => {
            let mut card = clone_card(a);
            let count = mc::touch_memories(&mut card, a.get("text"), now);
            Val::obj().with("count", count).with("card", card)
        }
        "mc.ingestInboxLines" => {
            let mut card = clone_card(a);
            let result = mc::ingest_inbox_lines(&mut card, a.get("lines"), a.get("config"), now);
            Val::obj().with("result", result).with("card", card)
        }
        "mc.ingestBiliEntries" => {
            let mut card = clone_card(a);
            let result = mc::ingest_bili_entries(&mut card, a.get("entries"), a.get("config"), now);
            Val::obj().with("result", result).with("card", card)
        }
        "mc.targetClarity" => mc::target_clarity(a.get("record"), a.get("config"), now).into(),
        "mc.applyDailyDecay" => {
            let mut card = clone_card(a);
            let steps = dflt(a.get("steps"), Val::Num(1.0));
            let changed = mc::apply_daily_decay(
                &mut card,
                a.get("config"),
                now,
                a.get("force").truthy(),
                &steps,
            );
            Val::obj().with("changed", changed).with("card", card)
        }
        "mc.decayDaysBetween" => Val::Num(mc::decay_days_between(a.get("fromDate"), now)),
        "mc.needsDailyDecay" => mc::needs_daily_decay(a.get("card"), a.get("config"), now).into(),
        "mc.compactMemoryCard" => {
            let mut card = clone_card(a);
            let o = a.get("opts");
            let ratio = dflt(o.get("targetRatio"), Val::Num(0.85));
            let steps = mc::compact_memory_card(&mut card, a.get("config"), &ratio, now);
            Val::obj().with("steps", steps).with("card", card)
        }
        "mc.renderMemoryCard" => {
            let options = Val::obj()
                .with("config", dflt(a.get("config"), Val::obj()))
                .with("full", a.get("full").clone())
                .with("platform", a.get("platform").clone())
                .with("maxChars", a.get("maxChars").clone())
                .with("now", now);
            mc::render_memory_card(a.get("card"), &options, now).into()
        }
        "mc.memoryCardStatus" => mc::memory_card_status(a.get("card"), a.get("config"), now),
        "mc.renderFullMemoryCard" => {
            mc::render_full_memory_card(a.get("records"), now, a.get("truncated").truthy()).into()
        }
        "mc.shouldNotifyOwner" => {
            let cooldown = dflt(a.get("cooldownMs"), Val::Num(12.0 * 60.0 * 60.0 * 1000.0));
            mc::should_notify_owner(
                a.get("card"),
                a.get("level").to_number(),
                now,
                cooldown.to_number(),
            )
            .into()
        }
        "mc.markOwnerNotified" => {
            let mut card = clone_card(a);
            mc::mark_owner_notified(&mut card, a.get("level").to_number(), now);
            card
        }
        "mc.createEmptyFullStats" => mc::create_empty_full_stats(a.get("now").to_number()),
        "mc.resolveMemoryCardPaths" => mc::resolve_memory_card_paths(a.get("dir")),
        _ => return None,
    };
    Some(Ok(v))
}
