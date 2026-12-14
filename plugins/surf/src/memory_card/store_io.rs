// SPDX-License-Identifier: GPL-3.0-only
//! Store-backed memory-card functions (surfcore's `fs` calls, routed through
//! [`MemoryCardStore`]): load/save outputs, the full JSONL archive and its
//! stats, keyword recall, inbox append and the top-level maintenance pass.
//! Port of surfcore `src/memory-card.js` (59ec306).
#![allow(clippy::collapsible_if)]

use crate::js::{self, Val};
use crate::store::memory::{ArchiveSection, ArchivedLine, MemoryCardStore};

use super::card::{find_record_mut, records};
use super::render::{full_section_of, render_full_memory_card};
use super::*;

fn path(paths: &Val, key: &str) -> String {
    paths.get(key).to_js_string()
}

fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn json_pretty(v: &Val, indent: usize, out: &mut String) {
    match v {
        Val::Obj(entries) => {
            let items: Vec<&(String, Val)> =
                entries.iter().filter(|(_, v)| !v.is_undefined()).collect();
            if items.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, val)) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent + 2));
                write_json_str(k, out);
                out.push(':');
                out.push(' ');
                json_pretty(val, indent + 2, out);
            }
            out.push('\n');
            out.push_str(&" ".repeat(indent));
            out.push('}');
        }
        Val::Arr(a) => {
            if a.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('\n');
                out.push_str(&" ".repeat(indent + 2));
                if item.is_undefined() {
                    out.push_str("null");
                } else {
                    json_pretty(item, indent + 2, out);
                }
            }
            out.push('\n');
            out.push_str(&" ".repeat(indent));
            out.push(']');
        }
        Val::Undefined | Val::Null => out.push_str("null"),
        Val::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Val::Num(n) => {
            if n.is_finite() {
                out.push_str(&js::num_to_string(*n));
            } else {
                out.push_str("null");
            }
        }
        Val::Str(s) => write_json_str(s, out),
    }
}

/// `JSON.stringify(value, null, 2)`.
pub(crate) fn json_pretty_string(v: &Val) -> String {
    let mut out = String::new();
    json_pretty(v, 0, &mut out);
    out
}

/// `loadMemoryCard(paths)` — surfcore `src/memory-card.js:313`（只读版本）。
///
/// 读不到或解析失败都返回 `None`；**写回路径不要用它**：那会把坏文件当空卡
/// 覆盖掉。写回请用 [`load_memory_card_for_write`]。
pub fn load_memory_card(store: &dyn MemoryCardStore, paths: &Val, now: f64) -> Option<Val> {
    load_memory_card_checked(store, paths, now).ok().flatten()
}

/// 区分"文件不存在"与"JSON 坏了"：坏的那条把原文带回来。
fn load_memory_card_checked(
    store: &dyn MemoryCardStore,
    paths: &Val,
    now: f64,
) -> Result<Option<Val>, String> {
    let Some(raw) = store.read(&path(paths, "json")) else {
        return Ok(None);
    };
    let parsed: Val = serde_json::from_str(&raw).map_err(|_| raw)?;
    Ok(Some(normalize_card(&parsed, now)))
}

/// 写回路径专用：坏卡先把原文隔离到 `<file>.corrupt.<ms>`，再返回 `None`
/// （调用方会从空卡重建并在末尾写回）。
///
/// 为什么不能直接 `unwrap_or_else(create_empty_card)`：那会在下一次维护时用空卡
/// 盖掉唯一一份原文，而且**没有任何痕迹**。隔离后至少还能人工恢复。
pub(crate) fn load_memory_card_for_write(
    store: &mut dyn MemoryCardStore,
    paths: &Val,
    now: f64,
) -> Option<Val> {
    match load_memory_card_checked(store, paths, now) {
        Ok(card) => card,
        Err(raw) => {
            let file = path(paths, "json");
            let quarantine = format!("{file}.corrupt.{}", now as i64);
            store.write(&quarantine, &raw);
            tracing::warn!("记忆卡 JSON 解析失败，原文已隔离到 {quarantine}，本次从空卡重建");
            None
        }
    }
}

/// `createEmptyFullStats(now)` — surfcore `src/memory-card.js:669`.
pub fn create_empty_full_stats(now: f64) -> Val {
    Val::obj()
        .with("version", FULL_MEMORY_CARD_VERSION)
        .with("kind", "full")
        .with("createdAt", iso(now))
        .with("updatedAt", iso(now))
        .with("records", 0.0)
        .with("chars", 0.0)
        .with("bytes", 0.0)
        .with(
            "counts",
            Val::obj()
                .with("owner", 0.0)
                .with("bili", 0.0)
                .with("qq", 0.0)
                .with("other", 0.0),
        )
        .with("lastArchiveAt", Val::Null)
        .with("lastMigratedAt", Val::Null)
}

/// `loadFullStats(paths)` — surfcore `src/memory-card.js:684`.
pub fn load_full_stats(store: &dyn MemoryCardStore, paths: &Val, now: f64) -> Option<Val> {
    let raw = store.read(&path(paths, "fullStats"))?;
    let parsed: Val = serde_json::from_str(&raw).ok()?;
    let mut stats = create_empty_full_stats(now);
    if let Val::Obj(entries) = &parsed {
        for (k, v) in entries {
            stats.set(k, v.clone());
        }
    }
    let mut counts = create_empty_full_stats(now).get("counts").clone();
    if parsed.get("counts").is_object() {
        if let Val::Obj(entries) = parsed.get("counts") {
            for (k, v) in entries {
                counts.set(k, v.clone());
            }
        }
    }
    stats.set("counts", counts);
    Some(stats)
}

fn write_full_stats(store: &mut dyn MemoryCardStore, paths: &Val, stats: &Val) {
    store.write(
        &path(paths, "fullStats"),
        &format!("{}\n", json_pretty_string(stats)),
    );
}

/// `statsFromJsonl(paths, now)` — surfcore `src/memory-card.js:723`.
///
/// 行表实现直接给累计量（[`MemoryCardStore::archive_totals`]），不必把整份档案
/// 读回来；内存实现退回逐行扫描，与 surfcore 逐字节一致。
fn stats_from_jsonl(store: &dyn MemoryCardStore, paths: &Val, now: f64) -> Val {
    let mut stats = create_empty_full_stats(now);
    let file = path(paths, "fullJsonl");
    if let Some(totals) = store.archive_totals(&file) {
        stats.set("records", Val::Num(totals.records as f64));
        stats.set("chars", Val::Num(totals.chars as f64));
        stats.set("bytes", Val::Num(totals.bytes as f64));
        let mut counts = stats.get("counts").clone();
        for section in ArchiveSection::ALL {
            let n = totals.counts[section.index()];
            if n > 0 {
                counts.set(section.as_str(), Val::Num(n as f64));
            }
        }
        stats.set("counts", counts);
        stats.set("updatedAt", Val::str(iso(now)));
        return stats;
    }
    if let Some(text) = store.read(&file) {
        for line in text.split('\n') {
            if line.trim().is_empty() {
                continue;
            }
            stats.set("records", Val::Num(stats.get("records").to_number() + 1.0));
            stats.set(
                "bytes",
                Val::Num(stats.get("bytes").to_number() + js::len16(line) as f64 + 1.0),
            );
            if let Ok(record) = serde_json::from_str::<Val>(line) {
                stats.set(
                    "chars",
                    Val::Num(
                        stats.get("chars").to_number()
                            + js::len16(&record.get("text").or(&Val::str("")).to_js_string())
                                as f64,
                    ),
                );
                let section = full_section_of(&record);
                let counts = stats.get("counts");
                let cur = counts.get(section).to_number();
                let mut counts = counts.clone();
                counts.set(section, Val::Num(js::or_num(cur, 0.0) + 1.0));
                stats.set("counts", counts);
            }
        }
        if let Some(size) = store.size(&path(paths, "fullJsonl")) {
            stats.set("bytes", Val::Num(size as f64));
        }
        stats.set("updatedAt", Val::str(iso(now)));
    }
    stats
}

fn archived_line(record: &Val, now: f64) -> Option<ArchivedLine> {
    let rec = normalize_record(record, now)?;
    let mut archived = rec;
    archived.set("clarity", Val::str("vivid"));
    archived.set("decaySteps", Val::Num(0.0));
    archived.set("archivedAt", Val::str(iso(now)));
    archived.set(
        "text",
        Val::str(js::slice16(
            &record
                .get("text")
                .or(archived.get("text"))
                .or(&Val::str(""))
                .to_js_string(),
            0,
            4000,
        )),
    );
    // 派生量按**归档后**的文本算：截断到 4000 字符之后的那一份才是档案里的内容，
    // 统计重建与增量记账因此对得上（原先一处用原文本、一处用截断文本）。
    let chars = js::len16(&archived.get("text").or(&Val::str("")).to_js_string()) as u64;
    Some(ArchivedLine {
        record_id: archived.get("id").to_string_or_empty(),
        line: archived.to_json_string(),
        chars,
        section: full_section_of(&archived).parse().unwrap_or_default(),
    })
}

/// 记录表里还没进过档的记录 → 归档行。
///
/// 全量档案原先只跟着卡片走：卡片按 `maxRecords` 截断，没进过卡片的记录永远
/// 轮不到归档（线上 9,180 条记录只归档了 4,611 条）。这里改成按「归档表里没有
/// 这个 id」补齐，和卡片窗口无关。
pub fn missing_archive_lines(
    records: &[Val],
    known: &std::collections::HashSet<String>,
    now: f64,
) -> Vec<ArchivedLine> {
    records
        .iter()
        .filter_map(|record| {
            let id = record.get("id").to_string_or_empty();
            if id.is_empty() || known.contains(&id) {
                return None;
            }
            archived_line(record, now)
        })
        .collect()
}

/// 把记录表里缺失的记录补写进全量档案，返回补了几条。
///
/// 统计文件是增量攒的，补写之后就和档案对不上了，所以顺手作废它——下次
/// `ensure_full_archive` 会按累计量重建。
pub fn backfill_full_archive(
    store: &mut dyn MemoryCardStore,
    paths: &Val,
    records: &[Val],
    known: &std::collections::HashSet<String>,
    now: f64,
) -> usize {
    let lines = missing_archive_lines(records, known, now);
    if lines.is_empty() {
        return 0;
    }
    let added = lines.len();
    store.append_archive(&path(paths, "fullJsonl"), &lines);
    store.remove(&path(paths, "fullStats"));
    added
}

/// `ensureFullArchive(paths, config, now)` — surfcore `src/memory-card.js:745`.
pub fn ensure_full_archive(store: &mut dyn MemoryCardStore, paths: &Val, now: f64) -> Val {
    if let Some(mut stats) = load_full_stats(store, paths, now) {
        if let Some(size) = store.size(&path(paths, "fullJsonl")) {
            stats.set("bytes", Val::Num(size as f64));
        }
        return stats;
    }
    if store.exists(&path(paths, "fullJson")) && !store.exists(&path(paths, "fullJsonl")) {
        let mut records_vals: Vec<Val> = Vec::new();
        if let Some(raw) = store.read(&path(paths, "fullJson")) {
            if let Ok(parsed) = serde_json::from_str::<Val>(&raw) {
                records_vals = match &parsed {
                    Val::Arr(a) => a.clone(),
                    _ => as_array(parsed.get("records")).to_vec(),
                };
            }
        }
        let lines: Vec<ArchivedLine> = records_vals
            .iter()
            .filter_map(|r| archived_line(r, now))
            .collect();
        if !lines.is_empty() {
            store.append_archive(&path(paths, "fullJsonl"), &lines);
        } else if !store.exists(&path(paths, "fullJsonl")) {
            store.write(&path(paths, "fullJsonl"), "");
        }
        let mut stats = stats_from_jsonl(store, paths, now);
        stats.set("lastMigratedAt", Val::str(iso(now)));
        store.rename(
            &path(paths, "fullJson"),
            &format!("{}.legacy-{}", path(paths, "fullJson"), now as i64),
        );
        write_full_stats(store, paths, &stats);
        return stats;
    }
    let stats = if store.exists(&path(paths, "fullJsonl")) {
        stats_from_jsonl(store, paths, now)
    } else {
        let stats = create_empty_full_stats(now);
        store.write(&path(paths, "fullJsonl"), "");
        stats
    };
    write_full_stats(store, paths, &stats);
    stats
}

/// `archiveDecayedToFull(paths, decayed, config, now)` — surfcore `src/memory-card.js:790`.
pub fn archive_decayed_to_full(
    store: &mut dyn MemoryCardStore,
    paths: &Val,
    decayed: &mut Val,
    now: f64,
) -> f64 {
    refresh_initial_state(decayed);
    let mut stats = ensure_full_archive(store, paths, now);
    let pending: Vec<String> = records(decayed)
        .iter()
        .filter(|r| !r.get("id").to_js_string().is_empty() && !r.get("fullArchivedAt").truthy())
        .map(|r| r.get("id").to_js_string())
        .collect();
    if pending.is_empty() {
        return 0.0;
    }
    let mut lines: Vec<ArchivedLine> = Vec::new();
    let mut chars = 0.0;
    let mut counts = [("owner", 0.0), ("bili", 0.0), ("qq", 0.0), ("other", 0.0)];
    for id in &pending {
        let Some(record) = find_record_mut(decayed, id) else {
            continue;
        };
        let snapshot = record.clone();
        if let Some(archived) = archived_line(&snapshot, now) {
            chars += archived.chars as f64;
            let section = archived.section.as_str();
            for c in counts.iter_mut() {
                if c.0 == section {
                    c.1 += 1.0;
                }
            }
            lines.push(archived);
        }
    }
    if !lines.is_empty() {
        store.append_archive(&path(paths, "fullJsonl"), &lines);
        stats.set(
            "records",
            Val::Num(stats.get("records").to_number() + lines.len() as f64),
        );
        stats.set("chars", Val::Num(stats.get("chars").to_number() + chars));
        if let Some(size) = store.size(&path(paths, "fullJsonl")) {
            stats.set("bytes", Val::Num(size as f64));
        }
        let mut stats_counts = stats.get("counts").clone();
        for (key, inc) in counts {
            let cur = stats_counts.get(key).to_number();
            stats_counts.set(key, Val::Num(js::or_num(cur, 0.0) + inc));
        }
        stats.set("counts", stats_counts);
        stats.set("updatedAt", Val::str(iso(now)));
        stats.set("lastArchiveAt", Val::str(iso(now)));
        write_full_stats(store, paths, &stats);
    }
    let stamp = iso(now);
    for id in &pending {
        if let Some(record) = find_record_mut(decayed, id) {
            *super::card::field_mut(record, "fullArchivedAt") = Val::str(stamp.clone());
        }
    }
    lines.len() as f64
}

fn normalize_archived_record(raw: &Val, now: f64) -> Option<Val> {
    let mut record = normalize_record(raw, now)?;
    record.set("clarity", Val::str("vivid"));
    record.set(
        "text",
        Val::str(js::slice16(
            &raw.get("text").or(record.get("text")).to_js_string(),
            0,
            4000,
        )),
    );
    Some(record)
}

/// `readAllFullRecords(paths, { maxBytes })` — surfcore `src/memory-card.js:833`.
pub fn read_all_full_records(
    store: &dyn MemoryCardStore,
    paths: &Val,
    max_bytes: f64,
    now: f64,
) -> Option<Val> {
    let size = store.size(&path(paths, "fullJsonl"))?;
    if size as f64 > max_bytes {
        return None;
    }
    let text = store.read(&path(paths, "fullJsonl"))?;
    let mut out = Vec::new();
    for line in text.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(parsed) = serde_json::from_str::<Val>(line) {
            if let Some(record) = normalize_archived_record(&parsed, now) {
                out.push(record);
            }
        }
    }
    Some(Val::Arr(out))
}

/// `tailFullRecords(paths, limit, { maxReadBytes })` — surfcore `src/memory-card.js:955`.
pub fn tail_full_records(
    store: &dyn MemoryCardStore,
    paths: &Val,
    limit: &Val,
    max_read_bytes: f64,
    now: f64,
) -> Val {
    tail_matching(store, paths, limit, max_read_bytes, now, |_| true)
}

fn tail_matching(
    store: &dyn MemoryCardStore,
    paths: &Val,
    limit: &Val,
    max_read_bytes: f64,
    now: f64,
    visible: impl Fn(&Val) -> bool,
) -> Val {
    let n = limit.to_number();
    let max = js::max(
        1.0,
        js::min(500.0, if n.is_nan() || n == 0.0 { 40.0 } else { n }),
    ) as usize;
    let Some(size) = store.size(&path(paths, "fullJsonl")) else {
        return Val::Arr(Vec::new());
    };
    let start = js::max(0.0, size as f64 - max_read_bytes);
    let Some(text) = store.read_from(&path(paths, "fullJsonl"), start as u64) else {
        return Val::Arr(Vec::new());
    };
    let lines: Vec<&str> = text.split('\n').filter(|l| !l.is_empty()).collect();
    let mut out: Vec<Val> = Vec::new();
    for line in lines.iter().rev() {
        if out.len() >= max {
            break;
        }
        if let Ok(parsed) = serde_json::from_str::<Val>(line)
            && let Some(record) = normalize_archived_record(&parsed, now)
            && visible(&record)
        {
            out.push(record);
        }
    }
    Val::Arr(out)
}

/// `scanFullRecords(paths, visitor, { maxScanBytes, chunkBytes })` — surfcore
/// `src/memory-card.js:982`. Returns the visited records (the JS count equals
/// the number of scanned non-empty lines).
pub fn scan_full_records(
    store: &dyn MemoryCardStore,
    paths: &Val,
    max_scan_bytes: f64,
    chunk_bytes: f64,
    now: f64,
) -> Vec<Val> {
    let Some(size) = store.size(&path(paths, "fullJsonl")) else {
        return Vec::new();
    };
    let start = js::max(0.0, size as f64 - js::max(chunk_bytes, max_scan_bytes));
    let Some(text) = store.read_from(&path(paths, "fullJsonl"), start as u64) else {
        return Vec::new();
    };
    let mut lines: Vec<&str> = text.split('\n').collect();
    let carry = lines.pop().unwrap_or("");
    let mut out = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(parsed) = serde_json::from_str::<Val>(line) {
            if let Some(record) = normalize_archived_record(&parsed, now) {
                out.push(record);
            }
        }
    }
    if !carry.trim().is_empty() {
        if let Ok(parsed) = serde_json::from_str::<Val>(carry) {
            if let Some(record) = normalize_archived_record(&parsed, now) {
                out.push(record);
            }
        }
    }
    out
}

/// `textTokens(text, limit)` — surfcore `src/memory-card.js:1062`.
fn text_tokens(text: &str, limit: usize) -> Vec<String> {
    super::card::text_tokens(&Val::str(text), limit)
}

/// `recallFullMemory(paths, query, { limit, maxScanBytes })` — surfcore `src/memory-card.js:1025`.
pub fn recall_full_memory(
    store: &dyn MemoryCardStore,
    paths: &Val,
    query: &Val,
    limit: &Val,
    max_scan_bytes: f64,
    now: f64,
) -> Val {
    recall_matching(store, paths, query, limit, max_scan_bytes, now, |_| true)
}

/// 先按会话和敏感性过滤，再排序和截断，避免其他群的结果挤掉本群的命中。
pub(crate) fn recall_matching(
    store: &dyn MemoryCardStore,
    paths: &Val,
    query: &Val,
    limit: &Val,
    max_scan_bytes: f64,
    now: f64,
    visible: impl Fn(&Val) -> bool,
) -> Val {
    let q = js::trim(&query.to_string_or_empty()).to_string();
    let n = limit.to_number();
    let max = js::max(
        1.0,
        js::min(200.0, if n.is_nan() || n == 0.0 { 30.0 } else { n }),
    ) as usize;
    if q.is_empty() {
        let tail = tail_matching(
            store,
            paths,
            &Val::Num(max as f64),
            2.0 * 1024.0 * 1024.0,
            now,
            visible,
        );
        let mut out = Vec::new();
        for mut r in as_array(&tail).to_vec() {
            r.set("matchScore", Val::Num(0.0));
            out.push(r);
        }
        return Val::Arr(out);
    }
    let tokens = text_tokens(&q, 20);
    let mut scored: Vec<Val> = Vec::new();
    for record in scan_full_records(store, paths, max_scan_bytes, 1024.0 * 1024.0, now) {
        if !visible(&record) {
            continue;
        }
        let hay = format!(
            "{} {} {} {}",
            record.get("title").to_js_string(),
            record.get("text").to_js_string(),
            record.get("speaker").to_js_string(),
            as_array(record.get("tags"))
                .iter()
                .map(Val::to_js_string)
                .collect::<Vec<_>>()
                .join(" ")
        );
        let mut score = 0.0;
        for token in &tokens {
            if hay.contains(token.as_str()) {
                score += js::min(4.0, js::len16(token) as f64);
            }
        }
        if score == 0.0 && hay.contains(&q) {
            score = 1.0;
        }
        if score != 0.0 {
            let mut r = record;
            r.set("matchScore", Val::Num(score));
            scored.push(r);
        }
    }
    scored.sort_by(|a, b| {
        let by_score = b.get("matchScore").to_number() - a.get("matchScore").to_number();
        if by_score != 0.0 {
            return by_score
                .partial_cmp(&0.0)
                .unwrap_or(std::cmp::Ordering::Equal);
        }
        (time_of(b.get("createdAt"), 0.0) - time_of(a.get("createdAt"), 0.0))
            .partial_cmp(&0.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored.truncate(max);
    Val::Arr(scored)
}

/// `fullMemoryCardStatus(paths, config, now)` — surfcore `src/memory-card.js:902`.
pub fn full_memory_card_status(
    store: &dyn MemoryCardStore,
    paths: &Val,
    config: &Val,
    now: f64,
) -> Val {
    let cfg = normalize_memory_card_config(config);
    let mut stats = load_full_stats(store, paths, now);
    if stats.is_none() {
        if store.exists(&path(paths, "fullJsonl")) {
            stats = Some(stats_from_jsonl(store, paths, now));
        } else if store.exists(&path(paths, "fullJson")) {
            if let Some(raw) = store.read(&path(paths, "fullJson")) {
                if let Ok(parsed) = serde_json::from_str::<Val>(&raw) {
                    let list = match &parsed {
                        Val::Arr(a) => a.clone(),
                        _ => as_array(parsed.get("records")).to_vec(),
                    };
                    let mut s = create_empty_full_stats(now);
                    s.set("records", Val::Num(list.len() as f64));
                    for record in &list {
                        s.set(
                            "chars",
                            Val::Num(
                                s.get("chars").to_number()
                                    + js::len16(
                                        &record.get("text").or(&Val::str("")).to_js_string(),
                                    ) as f64,
                            ),
                        );
                        let section = full_section_of(record);
                        let counts = s.get("counts");
                        let cur = counts.get(section).to_number();
                        let mut counts = counts.clone();
                        counts.set(section, Val::Num(js::or_num(cur, 0.0) + 1.0));
                        s.set("counts", counts);
                    }
                    if let Some(size) = store.size(&path(paths, "fullJson")) {
                        s.set("bytes", Val::Num(size as f64));
                    }
                    stats = Some(s);
                }
            }
            if stats.is_none() {
                stats = Some(create_empty_full_stats(now));
            }
        } else {
            stats = Some(create_empty_full_stats(now));
        }
    }
    let mut stats = stats.unwrap();
    if store.exists(&path(paths, "fullJsonl")) {
        if let Some(size) = store.size(&path(paths, "fullJsonl")) {
            stats.set("bytes", Val::Num(size as f64));
        }
    }
    let bytes = stats.get("bytes").to_number();
    let ratio = if cfg.full_max_bytes > 0.0 {
        bytes / cfg.full_max_bytes
    } else {
        0.0
    };
    let mut level = 0.0;
    if ratio >= MEMORY_CAPACITY_THRESHOLDS[2] {
        level = 3.0;
    } else if ratio >= MEMORY_CAPACITY_THRESHOLDS[1] {
        level = 2.0;
    } else if ratio >= MEMORY_CAPACITY_THRESHOLDS[0] {
        level = 1.0;
    }
    let records_n = stats.get("records").to_number();
    let mut counts = stats.get("counts").clone();
    counts.set("total", Val::Num(records_n));
    Val::obj()
        .with("chars", stats.get("chars").clone())
        .with("bytes", bytes)
        .with("maxBytes", cfg.full_max_bytes)
        .with("unlimited", cfg.full_max_bytes == 0.0)
        .with("percent", js::round(ratio * 1000.0) / 10.0)
        .with("level", level)
        .with(
            "levelLabel",
            if cfg.full_max_bytes == 0.0 {
                "全量卡不限制大小".to_string()
            } else {
                [
                    "全量卡正常",
                    "全量卡较大（80%）",
                    "全量卡接近上限（90%）",
                    "全量卡超过上限（100%）",
                ][level as usize]
                    .to_string()
            },
        )
        .with("counts", counts)
        .with("records", records_n)
        .with("maxRecords", cfg.full_max_records)
        .with(
            "overRecords",
            cfg.full_max_records > 0.0 && records_n > cfg.full_max_records,
        )
        .with("updatedAt", stats.get("updatedAt").clone())
        .with("lastArchiveAt", stats.get("lastArchiveAt").clone())
        .with("lastMigratedAt", stats.get("lastMigratedAt").clone())
}

/// `saveFullMemoryCard(paths, config, now)` — surfcore `src/memory-card.js:1043`.
pub fn save_full_memory_card(
    store: &mut dyn MemoryCardStore,
    paths: &Val,
    config: &Val,
    now: f64,
) -> Val {
    let cfg = normalize_memory_card_config(config);
    let stats = ensure_full_archive(store, paths, now);
    let markdown = if stats.get("bytes").to_number() > cfg.full_markdown_max_bytes {
        [
            "# 记忆卡（全量存档）",
            "",
            &format!(
                "> 档案 {} MB，已超过 md 导出阈值 {} MB。",
                js::to_fixed(stats.get("bytes").to_number() / 1024.0 / 1024.0, 1),
                js::to_fixed(cfg.full_markdown_max_bytes / 1024.0 / 1024.0, 0)
            ),
            "> 为避免再复制一份大文件，这里只保留占位；完整内容见 `memory-card-full.jsonl`，用控制台搜索或 `recallFullMemory()` 读取。",
        ]
        .join("\n")
    } else {
        let records = read_all_full_records(store, paths, cfg.full_markdown_max_bytes, now)
            .unwrap_or(Val::Arr(Vec::new()));
        render_full_memory_card(&records, now, false)
    };
    store.write(&path(paths, "fullMarkdown"), &format!("{markdown}\n"));
    Val::obj()
        .with("markdown", markdown)
        .with("status", full_memory_card_status(store, paths, config, now))
}

/// `readPromptBlock(paths, platform)` — surfcore `src/memory-card.js:1851`.
pub fn read_prompt_block(store: &dyn MemoryCardStore, paths: &Val, platform: &str) -> String {
    let file = if platform == "bili" {
        path(paths, "promptBili")
    } else {
        path(paths, "promptQq")
    };
    store
        .read(&file)
        .map_or_else(String::new, |t| js::trim(&t).to_string())
}

/// `saveMemoryCardOutputs(paths, card, config, now)` — surfcore `src/memory-card.js:1911`.
pub fn save_memory_card_outputs(
    store: &mut dyn MemoryCardStore,
    paths: &Val,
    card: &Val,
    config: &Val,
    now: f64,
) -> Val {
    let cfg = normalize_memory_card_config(config);
    let full = render_memory_card(
        card,
        &Val::obj()
            .with("config", config.clone())
            .with("full", true)
            .with("now", now),
        now,
    );
    let prompt_qq = render_memory_card(
        card,
        &Val::obj()
            .with("config", config.clone())
            .with("platform", "qq")
            .with("maxChars", cfg.qq_inject_max_chars)
            .with("now", now),
        now,
    );
    let prompt_bili = render_memory_card(
        card,
        &Val::obj()
            .with("config", config.clone())
            .with("platform", "bili")
            .with("maxChars", cfg.bili_inject_max_chars)
            .with("now", now),
        now,
    );
    store.write(
        &path(paths, "json"),
        &format!("{}\n", json_pretty_string(card)),
    );
    store.write(&path(paths, "markdown"), &format!("{full}\n"));
    let qq_text = if prompt_qq.is_empty() {
        String::new()
    } else {
        format!("{prompt_qq}\n")
    };
    let bili_text = if prompt_bili.is_empty() {
        String::new()
    } else {
        format!("{prompt_bili}\n")
    };
    store.write(&path(paths, "promptQq"), &qq_text);
    store.write(&path(paths, "promptBili"), &bili_text);
    Val::obj()
        .with("full", full)
        .with("promptQq", prompt_qq)
        .with("promptBili", prompt_bili)
        .with("status", memory_card_status(card, config, now))
}

/// `appendMemoryInboxEvent(paths, event, { maxBytes })` — surfcore `src/memory-card.js:2030`.
pub fn append_memory_inbox_event(
    store: &mut dyn MemoryCardStore,
    paths: &Val,
    event: &Val,
    max_bytes: f64,
    now: f64,
) -> bool {
    let text = redact_for_memory(
        event.get("text"),
        &Val::obj().with("scope", "qq").with("maxChars", 500.0),
    );
    if text.is_empty() || text.starts_with('/') {
        return false;
    }
    let inbox = path(paths, "inbox");
    if let Some(size) = store.size(&inbox) {
        if size as f64 > max_bytes {
            store.remove(&format!("{inbox}.1"));
            store.rename(&inbox, &format!("{inbox}.1"));
        }
    }
    let kind_private = event.get("kind").to_js_string() == "private";
    let line = Val::obj()
        .with("at", iso(time_of(event.get("at"), now)))
        .with(
            "platform",
            if event.get("platform").to_js_string() == "pet" {
                "pet"
            } else {
                "qq"
            },
        )
        .with("kind", if kind_private { "private" } else { "group" })
        .with("sender", short(event.get("sender").or(&Val::str("")), 40))
        .with(
            "senderId",
            event.get("senderId").or(&Val::str("")).to_js_string(),
        )
        .with(
            "groupId",
            event.get("groupId").or(&Val::str("")).to_js_string(),
        )
        .with("isOwner", event.get("isOwner").is_true())
        .with("isSelf", event.get("isSelf").is_true())
        .with(
            "conversationKey",
            event
                .get("conversationKey")
                .or(&Val::str(""))
                .to_js_string(),
        )
        .with("private", event.get("private").is_true() || kind_private)
        .with("direct", event.get("direct").is_true())
        .with("quoteSelf", event.get("quoteSelf").is_true())
        .with("text", text);
    store.append(&inbox, &format!("{}\n", line.to_json_string()));
    true
}

/// 只记录已处理的完整前缀。文件轮转、被替换或截短后不能拿旧偏移直接切。
fn inbox_cursor(text: &str) -> Val {
    Val::obj()
        .with("bytes", text.len() as f64)
        .with("digest", sha1_hex(text))
}

/// 旧版每次持锁遍历两份 inbox，但只保留 3000 个去重键。首次升级只接续
/// 在上轮开始前已整份落库的文件。还要核对宿主在入站锁内打的时间戳，
/// 避免数据库时钟落后时跳过新消息。时间无法确认的文件仍走正常摄入。
pub(crate) fn seed_inbox_cursors(store: &mut dyn MemoryCardStore, files: &[(String, i64)]) {
    use crate::store::memory::FILE_CARD;
    let Some(raw) = store.read(FILE_CARD) else {
        return;
    };
    let Ok(mut card) = serde_json::from_str::<Val>(&raw) else {
        return;
    };
    let meta = card.get("meta");
    if !meta.is_object() || !meta.get("inboxCursors").is_undefined() {
        return;
    }
    let last = time_of(card.get("lastMaintenanceAt"), 0.0);
    let cursors: Vec<_> = files
        .iter()
        .filter(|(_, updated)| (*updated as f64) < last)
        .filter_map(|(name, _)| store.read(name))
        .filter(|text| {
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .all(|line| {
                    serde_json::from_str::<Val>(line)
                        .is_ok_and(|event| time_of(event.get("at"), f64::INFINITY) < last)
                })
        })
        .map(|text| inbox_cursor(&text))
        .collect();
    if !cursors.is_empty() {
        super::card::meta_set(&mut card, "inboxCursors", Val::Arr(cursors));
        store.write(FILE_CARD, &card.to_json_string());
    }
}

/// 按内容而非文件名同时匹配当前文件和 .1。只保存这两份的进度，卡片和
/// 游标由同一事务写回。正常追加时不再解析、评分或触碰以前的任何消息。
fn unread_inbox(store: &dyn MemoryCardStore, paths: &Val, card: &mut Val) -> Val {
    let cursors = as_array(card.get("meta").get("inboxCursors"));
    let mut next = Vec::new();
    let mut lines = Vec::new();
    let inbox = path(paths, "inbox");
    for name in [&inbox, &format!("{inbox}.1")] {
        let Some(text) = store.read(name) else {
            continue;
        };
        let start = cursors
            .iter()
            .filter_map(|cursor| {
                let bytes = cursor.get("bytes").to_number() as usize;
                let prefix = text.get(..bytes)?;
                if !prefix.ends_with('\n')
                    && bytes != text.len()
                    && !text[bytes..].starts_with('\n')
                {
                    return None;
                }
                (cursor.get("digest").as_str()? == sha1_hex(prefix)).then_some(bytes)
            })
            .max()
            .unwrap_or(0);
        lines.extend(
            text[start..]
                .lines()
                .filter(|s| !s.trim().is_empty())
                .map(Val::str),
        );
        next.push(inbox_cursor(&text));
    }
    super::card::meta_set(card, "inboxCursors", Val::Arr(next));
    Val::Arr(lines)
}

/// `maintainMemoryCard({ ... })` — surfcore `src/memory-card.js:1945`.
/// 传入明确的行时保留离线调用语义。生产维护传 None，从存储读取增量。
#[allow(clippy::too_many_arguments)]
pub fn maintain_memory_card<'a>(
    store: &mut dyn MemoryCardStore,
    paths: &Val,
    config: &Val,
    bili_entries: &Val,
    inbox_lines: impl Into<Option<&'a Val>>,
    now: f64,
    force_decay: bool,
    full_paths: Option<&Val>,
    full_config: &Val,
) -> Val {
    let cfg_val = normalize_memory_card_config(config).to_val();
    let full_cfg_val = normalize_memory_card_config(full_config).to_val();
    let mut card =
        load_memory_card_for_write(store, paths, now).unwrap_or_else(|| create_empty_card(now));
    let mut changed = false;

    let bili = ingest_bili_entries(&mut card, bili_entries, &cfg_val, now);
    if bili.get("added").to_number() > 0.0 {
        changed = true;
    }
    let delta;
    let lines = match inbox_lines.into() {
        Some(lines) => lines,
        None => {
            delta = unread_inbox(store, paths, &mut card);
            &delta
        }
    };
    let qq = ingest_inbox_lines(&mut card, lines, &cfg_val, now);
    if qq.get("added").to_number() > 0.0 {
        changed = true;
    }
    let full_added = if let Some(fp) = full_paths {
        archive_decayed_to_full(store, fp, &mut card, now)
    } else {
        0.0
    };
    if full_added > 0.0 {
        changed = true;
    }
    if force_decay || needs_daily_decay(&card, &cfg_val, now) {
        let steps = if force_decay {
            Val::Num(1.0)
        } else {
            Val::Num(decay_days_between(
                &Val::str(card.get("lastDecayDate").to_js_string()),
                now,
            ))
        };
        if apply_daily_decay(&mut card, &cfg_val, now, force_decay, &steps) {
            changed = true;
        }
    }
    let mut status = memory_card_status(&card, &cfg_val, now);
    let peak_level = status.get("level").to_number();
    if status.get("ratio").to_number() >= 1.0 && normalize_memory_card_config(&cfg_val).auto_compact
    {
        let steps = compact_memory_card(&mut card, &cfg_val, &Val::Num(0.9), now);
        if steps > 0.0 {
            changed = true;
        }
        status = memory_card_status(&card, &cfg_val, now);
    }
    let alert_level = js::max(status.get("level").to_number(), peak_level);
    if alert_level > 0.0 {
        if card.get("alerts").get("level").to_number() != alert_level
            || !card.get("alerts").get("at").truthy()
        {
            *super::card::field_mut(super::card::field_mut(&mut card, "alerts"), "level") =
                Val::Num(alert_level);
            *super::card::field_mut(super::card::field_mut(&mut card, "alerts"), "at") =
                Val::str(iso(now));
            changed = true;
        }
    } else if card.get("alerts").get("level").to_number() != 0.0
        || card.get("alerts").get("acknowledgedLevel").to_number() != 0.0
    {
        *super::card::field_mut(super::card::field_mut(&mut card, "alerts"), "level") =
            Val::Num(0.0);
        *super::card::field_mut(
            super::card::field_mut(&mut card, "alerts"),
            "acknowledgedLevel",
        ) = Val::Num(0.0);
        *super::card::field_mut(super::card::field_mut(&mut card, "alerts"), "at") = Val::Null;
        changed = true;
    }
    *super::card::field_mut(&mut card, "lastMaintenanceAt") = Val::str(iso(now));
    *super::card::field_mut(&mut card, "updatedAt") = Val::str(iso(now));

    let saved = save_memory_card_outputs(store, paths, &card, &cfg_val, now);
    let full_saved = full_paths.map(|fp| save_full_memory_card(store, fp, &full_cfg_val, now));
    let mut out = Val::obj()
        .with("card", card)
        .with("changed", changed)
        .with("bili", bili.get("added").clone())
        .with(
            "qq",
            js::max(
                0.0,
                qq.get("added").to_number() - qq.get("addedPet").to_number(),
            ),
        )
        .with("pet", qq.get("addedPet").clone())
        .with("full", saved.get("full").clone())
        .with("promptQq", saved.get("promptQq").clone())
        .with("promptBili", saved.get("promptBili").clone())
        .with("status", saved.get("status").clone());
    out.set(
        "full",
        match full_saved {
            Some(fs) => Val::obj()
                .with("added", full_added)
                .with("status", fs.get("status").clone())
                .with("markdown", fs.get("markdown").clone()),
            None => Val::Null,
        },
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::memory::InMemoryMemoryCardStore;

    const NOW: f64 = 1_793_000_000_000.0;

    #[test]
    fn missing_archive_lines_skips_records_the_archive_already_has() {
        let records = vec![
            Val::obj()
                .with("id", "a")
                .with("text", "甲")
                .with("platform", "qq"),
            Val::obj()
                .with("id", "b")
                .with("text", "乙")
                .with("platform", "qq"),
            Val::obj().with("id", "").with("text", "丙"),
        ];
        let known: std::collections::HashSet<String> = ["a".to_string()].into_iter().collect();
        let lines = missing_archive_lines(&records, &known, NOW);
        assert_eq!(lines.len(), 1, "只补归档表里没有的那条");
        assert_eq!(lines[0].record_id, "b");
    }

    #[test]
    fn backfill_writes_the_missing_lines_and_invalidates_stats() {
        let mut store = InMemoryMemoryCardStore::new();
        let p = paths();
        store.write(&path(&p, "fullJsonl"), "");
        store.write(&path(&p, "fullStats"), "{}");

        let records = vec![
            Val::obj()
                .with("id", "a")
                .with("text", "甲")
                .with("platform", "qq"),
            Val::obj()
                .with("id", "b")
                .with("text", "乙")
                .with("platform", "qq"),
        ];
        let known: std::collections::HashSet<String> = ["a".to_string()].into_iter().collect();
        let added = backfill_full_archive(&mut store, &p, &records, &known, NOW);
        assert_eq!(added, 1);
        let text = store.read(&path(&p, "fullJsonl")).expect("archive");
        assert!(text.contains("\"id\":\"b\""), "补的是 b");
        assert!(!text.contains("\"id\":\"a\""), "a 已归档，不该重写");
        assert!(!store.exists(&path(&p, "fullStats")), "统计文件要作废");
    }

    fn paths() -> Val {
        resolve_memory_card_paths(&Val::str("/mem"))
    }

    fn cfg() -> Val {
        Val::obj().with("maxChars", 4000.0).with(
            "injectMaxChars",
            Val::obj().with("qq", 900.0).with("bili", 700.0),
        )
    }

    fn inbox_line(json: &str) -> Val {
        Val::str(json)
    }

    #[test]
    fn legacy_cursor_rejects_events_newer_than_the_database_clock() {
        use crate::store::memory::{FILE_CARD, FILE_INBOX};
        let mut store = InMemoryMemoryCardStore::new();
        let card = create_empty_card(NOW).with("lastMaintenanceAt", iso(NOW));
        store.write(FILE_CARD, &card.to_json_string());
        let line = Val::obj().with("at", iso(NOW + 1.)).with("text", "新消息");
        store.write(FILE_INBOX, &line.to_json_string());
        seed_inbox_cursors(&mut store, &[(FILE_INBOX.to_string(), NOW as i64 - 1000)]);
        let paths = crate::memory_fold::flat_memory_paths();
        let mut card = load_memory_card(&store, &paths, NOW).unwrap();
        assert_eq!(
            unread_inbox(&store, &paths, &mut card),
            Val::Arr(vec![Val::str(line.to_json_string())])
        );
    }

    #[test]
    fn cursor_tracks_both_inboxes_across_append_rotation_and_replacement() {
        use crate::store::memory::FILE_INBOX;
        let paths = crate::memory_fold::flat_memory_paths();
        let mut store = InMemoryMemoryCardStore::new();
        let mut card = create_empty_card(NOW);
        let rotated = format!("{FILE_INBOX}.1");
        store.write(FILE_INBOX, &"旧消息\n".repeat(3001));
        store.write(&rotated, "更早的消息\n");
        assert_eq!(
            as_array(&unread_inbox(&store, &paths, &mut card)).len(),
            3002
        );
        // 即使 inboxSeen 为空，归一化后的卡片仍能从上轮读取位置继续。
        let mut card = normalize_card(&card, NOW);
        assert!(as_array(&unread_inbox(&store, &paths, &mut card)).is_empty());
        store.append(FILE_INBOX, "刚追加\n");
        store.rename(FILE_INBOX, &rotated);
        store.write(FILE_INBOX, "新文件\n");
        assert_eq!(
            unread_inbox(&store, &paths, &mut card),
            Val::Arr(vec![Val::str("新文件"), Val::str("刚追加")])
        );
        store.write(FILE_INBOX, "同长度\n");
        assert_eq!(
            unread_inbox(&store, &paths, &mut card),
            Val::Arr(vec![Val::str("同长度")])
        );
    }

    #[test]
    fn maintain_writes_outputs_and_is_idempotent() {
        let mut store = InMemoryMemoryCardStore::new();
        let p = paths();
        let c = cfg();
        let inbox = Val::Arr(vec![inbox_line(
            r#"{"at":"2026-10-26T15:00:00+08:00","kind":"private","sender":"主人","senderId":"10001","isOwner":true,"private":true,"direct":true,"text":"今天也最喜欢角色了"}"#,
        )]);
        let bili = Val::Arr(vec![
            Val::obj()
                .with("id", "bv:keep")
                .with("type", "video")
                .with("title", "一个视频")
                .with("reason", "很好看")
                .with("score", 15.0)
                .with("at", "2026-10-25T20:00:00+08:00"),
        ]);
        let first =
            maintain_memory_card(&mut store, &p, &c, &bili, &inbox, NOW, false, Some(&p), &c);
        assert_eq!(first.get("qq").to_number(), 1.0);
        assert_eq!(first.get("bili").to_number(), 1.0);
        assert!(first.get("changed").truthy());
        assert!(store.text(&path(&p, "json")).is_some());
        assert!(store.text(&path(&p, "markdown")).is_some());
        let qq_block = read_prompt_block(&store, &p, "qq");
        assert!(qq_block.contains("记忆卡"));
        assert!(load_memory_card(&store, &p, NOW).is_some());

        // full archive got the records; recall finds them
        let full = read_all_full_records(&store, &p, 5.0 * 1024.0 * 1024.0, NOW).unwrap();
        assert!(as_array(&full).len() >= 2);
        let status = full_memory_card_status(&store, &p, &c, NOW);
        assert!(status.get("records").to_number() >= 2.0);
        let recalled = recall_full_memory(
            &store,
            &p,
            &Val::str("视频"),
            &Val::Num(5.0),
            200.0 * 1024.0 * 1024.0,
            NOW,
        );
        assert!(!as_array(&recalled).is_empty());

        // second run: nothing new, inbox/source seen dedup
        let second = maintain_memory_card(
            &mut store,
            &p,
            &c,
            &bili,
            &inbox,
            NOW + 60_000.0,
            false,
            Some(&p),
            &c,
        );
        assert_eq!(second.get("qq").to_number(), 0.0);
        assert_eq!(second.get("bili").to_number(), 0.0);
    }

    #[test]
    fn inbox_append_redacts_and_rotates() {
        let mut store = InMemoryMemoryCardStore::new();
        let p = paths();
        let ok = append_memory_inbox_event(
            &mut store,
            &p,
            &Val::obj()
                .with("text", "密码是 hunter2，手机 13800138000")
                .with("isOwner", true)
                .with("kind", "private"),
            1024.0 * 1024.0,
            NOW,
        );
        assert!(ok);
        let text = store.text(&path(&p, "inbox")).unwrap();
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("13800138000"));
        // slash commands are refused
        assert!(!append_memory_inbox_event(
            &mut store,
            &p,
            &Val::obj().with("text", "/help"),
            1024.0 * 1024.0,
            NOW
        ));
        // tiny cap forces rotation into `.1`, which read_inbox_lines still sees
        let p2 = resolve_memory_card_paths(&Val::str("/mem2"));
        append_memory_inbox_event(
            &mut store,
            &p2,
            &Val::obj().with("text", "第一条".repeat(10)),
            1.0,
            NOW,
        );
        append_memory_inbox_event(
            &mut store,
            &p2,
            &Val::obj().with("text", "第二条"),
            1.0,
            NOW + 1000.0,
        );
        assert!(store.exists(&format!("{}.1", path(&p2, "inbox"))));
    }

    #[test]
    fn legacy_full_json_migrates_to_jsonl() {
        let mut store = InMemoryMemoryCardStore::new();
        let p = paths();
        store.write(
            &path(&p, "fullJson"),
            r#"[{"id":"old1","source":"qq-owner","text":"很久以前的一条全量记忆","tags":["owner"]}]"#,
        );
        let stats = ensure_full_archive(&mut store, &p, NOW);
        assert_eq!(stats.get("records").to_number(), 1.0);
        assert!(store.exists(&format!("{}.legacy-{}", path(&p, "fullJson"), NOW as i64)));
        let records = read_all_full_records(&store, &p, 5.0 * 1024.0 * 1024.0, NOW).unwrap();
        assert_eq!(as_array(&records).len(), 1);
        assert_eq!(as_array(&records)[0].get("clarity").to_js_string(), "vivid");
    }

    #[test]
    fn save_outputs_respects_inject_budgets() {
        let mut store = InMemoryMemoryCardStore::new();
        let p = paths();
        let c = cfg();
        let mut card = create_empty_card(NOW);
        for i in 0..30 {
            add_memory_record(
                &mut card,
                &Val::obj()
                    .with("source", "qq-owner")
                    .with("text", format!("主人和角色的第 {i} 次聊天，说了一些很长很长的话，用来测试提示词裁剪是否生效。"))
                    .with("isOwner", true)
                    .with("isPrivate", true)
                    .with("direct", true)
                    .with("createdAt", NOW - f64::from(i) * DAY_MS),
                &c,
                NOW,
            );
        }
        let saved = save_memory_card_outputs(&mut store, &p, &card, &c, NOW);
        assert!(js::len16(&saved.get("promptQq").to_js_string()) <= 900);
        assert!(js::len16(&saved.get("promptBili").to_js_string()) <= 700);
        assert!(saved.get("full").to_js_string().contains("记忆卡"));
    }

    /// 坏卡不能被空卡静默覆盖：先隔离原文，再从空卡重建。
    ///
    /// 变异：把 maintain 里的 `load_memory_card_for_write` 换回
    /// `load_memory_card` ⇒ 隔离文件不存在，本用例红。
    #[test]
    fn corrupt_card_is_quarantined_before_rebuild() {
        let mut store = InMemoryMemoryCardStore::new();
        let p = paths();
        let file = path(&p, "json");
        store.write(&file, "{ this is not json");
        let c = cfg();
        let _ = maintain_memory_card(
            &mut store,
            &p,
            &c,
            &Val::Arr(vec![]),
            &Val::Arr(vec![]),
            NOW,
            false,
            Some(&p),
            &c,
        );
        let quarantine = format!("{file}.corrupt.{}", NOW as i64);
        assert_eq!(
            store.text(&quarantine),
            Some("{ this is not json"),
            "原文必须先隔离，不能被空卡覆盖"
        );
        assert!(
            load_memory_card(&store, &p, NOW).is_some(),
            "隔离之后应从空卡重建出合法 JSON"
        );
    }
}
