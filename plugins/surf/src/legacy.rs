// SPDX-License-Identifier: GPL-3.0-only
//! Legacy kovi -> surf data migration (P3), used by the `surf-migrate-legacy`
//! binary.
//!
//! Reads (SELECT only, over a pool opened with `default_transaction_read_only=on`):
//! `yunxi_memories`, `yunxi_relation_notes`, `yunxi_gag_entries`,
//! `kovi_bot_sticker_memory`, `kovi_bot_reminders`, plus the identity tables
//! needed to turn UUIDs back into QQ keys, and the `[model.access_list]`
//! whitelist from `kovi.plugin.toml`. Writes `surf_*` rows with deterministic
//! ids and upserts, so re-running converges to the same rows (idempotent).
//! Every field that cannot be carried 1:1 is counted in [`Report::lossy`].

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx_core::query::query;
use sqlx_core::query_as::query_as;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::types::Json;
use sqlx_postgres::{PgPool, Postgres};
use uuid::Uuid;

use crate::js::Val;
use crate::memory_card::normalize_record;

/// surfcore M27 constants used for the initial clarity (doc §M27).
const FUZZY_AFTER_DAYS: f64 = 7.0;
const FORGET_AFTER_DAYS: f64 = 60.0;
const FORGET_BELOW_IMPORTANCE: i64 = 50;
const MIN_OWNER_IMPORTANCE: i64 = 65;
const VIVID_IMPORTANCE: i64 = 68;

#[derive(Debug, Clone)]
pub struct Options {
    /// Character id the memory/purpose rows belong to.
    pub character_id: String,
    /// Owner QQ number; memories scoped to the owner's person become `owner_related`.
    pub owner_qq: Option<i64>,
    /// `[model.access_list]` from kovi.plugin.toml, already parsed.
    pub access_list: Option<AccessList>,
    /// Reference "now" for clarity ageing (ms since epoch).
    pub now_ms: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessList {
    pub friends: Vec<i64>,
    pub groups: Vec<i64>,
}

impl AccessList {
    /// Parse the `[model.access_list]` table of a kovi.plugin.toml.
    pub fn from_plugin_toml(text: &str) -> anyhow::Result<Option<Self>> {
        let doc: toml::Value = toml::from_str(text)?;
        let Some(list) = doc.get("model").and_then(|m| m.get("access_list")) else {
            return Ok(None);
        };
        let ids = |key: &str| -> Vec<i64> {
            list.get(key)
                .and_then(toml::Value::as_array)
                .map(|a| a.iter().filter_map(toml::Value::as_integer).collect())
                .unwrap_or_default()
        };
        Ok(Some(Self {
            friends: ids("friends"),
            groups: ids("groups"),
        }))
    }
}

#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub struct TableReport {
    /// Rows read from the legacy table.
    pub read: u64,
    /// surf rows produced.
    pub written: u64,
    /// Rows that could not be carried over at all.
    pub skipped: u64,
}

#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub struct Report {
    pub dry_run: bool,
    pub tables: BTreeMap<String, TableReport>,
    /// `"<legacy table>.<field>: what is lost"` -> affected rows.
    pub lossy: BTreeMap<String, u64>,
    /// Legacy tables that do not exist in the source database.
    pub missing_tables: Vec<String>,
}

impl Report {
    fn table(&mut self, name: &str) -> &mut TableReport {
        self.tables.entry(name.to_string()).or_default()
    }
    fn lossy(&mut self, what: &str, n: u64) {
        if n > 0 {
            *self.lossy.entry(what.to_string()).or_default() += n;
        }
    }
}

/// Everything the migration will write, computed from the source alone.
#[derive(Debug, Default, Clone)]
pub struct Plan {
    pub memory_records: Vec<MemoryRow>,
    /// key -> (member_impressions object, active_topics array)
    pub conversations: BTreeMap<String, (serde_json::Map<String, Value>, Vec<Value>)>,
    pub stickers: Vec<StickerRow>,
    pub access: Vec<(&'static str, i64)>,
    pub reminders: Vec<ReminderRow>,
    pub report: Report,
}

#[derive(Debug, Clone)]
pub struct MemoryRow {
    pub id: String,
    pub origin_id: String,
    pub scope: String,
    pub text: String,
    pub importance: i16,
    pub clarity: String,
    pub owner_related: bool,
    pub created_at: DateTime<Utc>,
    pub record: Value,
}

#[derive(Debug, Clone)]
pub struct StickerRow {
    pub id: String,
    pub remark: String,
    pub payload: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct ReminderRow {
    pub id: String,
    pub key: String,
    pub creator_user_id: i64,
    pub kind: String,
    pub message: String,
    pub payload: Value,
    pub due_at: DateTime<Utc>,
    pub timezone: String,
    pub repeat_kind: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
}

async fn table_exists(pool: &PgPool, table: &str) -> anyhow::Result<bool> {
    Ok(
        query_scalar::<Postgres, bool>("SELECT to_regclass($1) IS NOT NULL")
            .bind(table)
            .fetch_one(pool)
            .await?,
    )
}

/// Initial clarity from age (M27 rules, approximated without decay history).
pub fn initial_clarity(age_days: f64, importance: i64, owner_related: bool) -> &'static str {
    let protected = owner_related && importance >= MIN_OWNER_IMPORTANCE;
    if age_days < FUZZY_AFTER_DAYS {
        if importance >= VIVID_IMPORTANCE {
            "vivid"
        } else {
            "clear"
        }
    } else if age_days < FORGET_AFTER_DAYS || protected {
        "fuzzy"
    } else if importance < FORGET_BELOW_IMPORTANCE && !owner_related {
        "forgotten"
    } else {
        "trace"
    }
}

/// QQ session key for a kovi external conversation id.
/// `group:<gid>` -> `group:<gid>`; `direct:<bot>:<user>` -> `private:<user>`.
pub fn session_key(external_id: &str) -> Option<String> {
    let parts: Vec<&str> = external_id.split(':').collect();
    let positive = |s: &str| s.parse::<i64>().ok().filter(|v| *v > 0);
    match parts.as_slice() {
        ["group", gid] => positive(gid).map(|g| format!("group:{g}")),
        ["direct", _bot, user] => positive(user).map(|u| format!("private:{u}")),
        _ => None,
    }
}

/// Read the legacy database and compute the plan (no writes anywhere).
pub async fn plan(source: &PgPool, opts: &Options) -> anyhow::Result<Plan> {
    let mut plan = Plan::default();
    // Only SELECTs below; the CLI additionally opens the source pool with
    // `default_transaction_read_only=on` so a bug cannot write legacy tables.

    // ---- identity maps ----
    let mut person_qq: HashMap<Uuid, i64> = HashMap::new();
    if table_exists(source, "yunxi_external_identities").await? {
        let rows: Vec<(Uuid, String)> = query_as::<Postgres, (Uuid, String)>(
            "SELECT person_id, external_id FROM yunxi_external_identities WHERE platform = 'qq'",
        )
        .fetch_all(source)
        .await?;
        for (pid, ext) in rows {
            if let Ok(qq) = ext.parse::<i64>() {
                person_qq.insert(pid, qq);
            }
        }
    }
    let owner_person: Option<Uuid> = opts
        .owner_qq
        .and_then(|qq| person_qq.iter().find(|(_, v)| **v == qq).map(|(k, _)| *k));
    let mut conv_key: HashMap<Uuid, String> = HashMap::new();
    if table_exists(source, "yunxi_external_conversations").await? {
        let rows: Vec<(Uuid, String)> = query_as::<Postgres, (Uuid, String)>(
            "SELECT conversation_id, external_id FROM yunxi_external_conversations WHERE platform = 'qq'",
        )
        .fetch_all(source)
        .await?;
        for (cid, ext) in rows {
            if let Some(key) = session_key(&ext) {
                conv_key.insert(cid, key);
            }
        }
    }

    // ---- yunxi_memories -> surf_memory_records ----
    if table_exists(source, "yunxi_memories").await? {
        type Row = (
            Uuid,
            String,
            Option<Uuid>,
            String,
            String,
            i16,
            Json<Value>,
            Option<String>,
            Option<String>,
            DateTime<Utc>,
        );
        let rows: Vec<Row> = query_as::<Postgres, Row>(
            "SELECT id, scope_kind, scope_id, kind, content, importance, tags, subject, source, occurred_at
             FROM yunxi_memories ORDER BY occurred_at, id",
        )
        .fetch_all(source)
        .await?;
        let r = &mut plan.report;
        r.table("yunxi_memories").read = rows.len() as u64;
        let (mut zero_imp, mut cut, mut subj, mut scope_lost) = (0, 0, 0, 0);
        for (
            id,
            scope_kind,
            scope_id,
            kind,
            content,
            importance,
            Json(tags),
            subject,
            source_,
            occurred_at,
        ) in rows
        {
            let owner_related =
                scope_kind == "person" && scope_id.is_some() && scope_id == owner_person;
            let mut imp = i64::from(importance).clamp(1, 100);
            if importance < 1 {
                zero_imp += 1;
            }
            if owner_related {
                imp = imp.max(MIN_OWNER_IMPORTANCE);
            }
            if content.encode_utf16().count() > 1200 {
                cut += 1;
            }
            if subject.is_some() {
                subj += 1;
            }
            if scope_kind != "global" {
                scope_lost += 1;
            }
            let age_days = (opts.now_ms - occurred_at.timestamp_millis() as f64) / 86_400_000.0;
            let clarity = initial_clarity(age_days, imp, owner_related);
            let mut tag_list: Vec<Value> = tags.as_array().cloned().unwrap_or_default();
            tag_list.retain(Value::is_string);
            let speaker = match (scope_kind.as_str(), scope_id) {
                ("person", Some(pid)) => person_qq
                    .get(&pid)
                    .map(|q| q.to_string())
                    .unwrap_or_default(),
                _ => String::new(),
            };
            let group_id = match (scope_kind.as_str(), scope_id) {
                ("conversation", Some(cid)) => conv_key
                    .get(&cid)
                    .and_then(|k| k.strip_prefix("group:"))
                    .unwrap_or_default()
                    .to_string(),
                _ => String::new(),
            };
            let raw = json!({
                "id": format!("kovi_{id}"),
                "source": "kovi-legacy",
                "sourceId": id.to_string(),
                "platform": "qq",
                "scope": "qq",
                "kind": kind,
                "title": subject.clone().unwrap_or_default(),
                "text": content,
                "tags": tag_list,
                "importance": imp,
                "clarity": clarity,
                "createdAt": occurred_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "lastSeenAt": occurred_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "speaker": speaker,
                "groupId": group_id,
                "private": scope_kind == "person",
                "manual": source_.as_deref() == Some("manual"),
            });
            let Some(record) = normalize_record(&Val::from_json(&raw), opts.now_ms) else {
                r.table("yunxi_memories").skipped += 1;
                continue;
            };
            let record = record.to_json();
            plan.memory_records.push(MemoryRow {
                id: format!("kovi_{id}"),
                origin_id: id.to_string(),
                scope: "qq".into(),
                text: record["text"].as_str().unwrap_or_default().to_string(),
                importance: record["importance"].as_f64().unwrap_or(20.0).round() as i16,
                clarity: clarity.into(),
                owner_related,
                created_at: occurred_at,
                record,
            });
        }
        r.table("yunxi_memories").written = plan.memory_records.len() as u64;
        r.lossy(
            "yunxi_memories.importance: 0 raised to surf minimum 1",
            zero_imp,
        );
        r.lossy(
            "yunxi_memories.content: truncated to 1200 UTF-16 units (normalizeRecord)",
            cut,
        );
        r.lossy(
            "yunxi_memories.subject: kept only as title (80 chars)",
            subj,
        );
        r.lossy(
            "yunxi_memories.scope_kind/scope_id: collapsed to scope=qq (+speaker/groupId)",
            scope_lost,
        );
        r.lossy(
            "yunxi_memories.created_at/source/embeddings: not carried (occurred_at used)",
            plan.memory_records.len() as u64,
        );
    } else {
        plan.report.missing_tables.push("yunxi_memories".into());
    }

    // ---- yunxi_relation_notes -> surf_conversations.member_impressions ----
    if table_exists(source, "yunxi_relation_notes").await? {
        type Row = (
            String,
            Option<Uuid>,
            String,
            String,
            String,
            i32,
            DateTime<Utc>,
        );
        let rows: Vec<Row> = query_as::<Postgres, Row>(
            "SELECT scope_kind, scope_id, target_key, target_label, note, confidence_milli, observed_at
             FROM yunxi_relation_notes ORDER BY scope_key, target_key",
        )
        .fetch_all(source)
        .await?;
        let total = rows.len() as u64;
        let (mut written, mut skipped) = (0, 0);
        for (scope_kind, scope_id, target_key, target_label, note, confidence, observed_at) in rows
        {
            let key = match (scope_kind.as_str(), scope_id) {
                ("conversation", Some(cid)) => conv_key.get(&cid).cloned(),
                ("person", Some(pid)) => person_qq.get(&pid).map(|q| format!("private:{q}")),
                _ => None,
            };
            let Some(key) = key else {
                skipped += 1;
                continue;
            };
            let entry = plan.conversations.entry(key).or_default();
            entry.0.insert(
                target_key.clone(),
                json!({
                    "name": target_label,
                    "impression": note,
                    "confidence": f64::from(confidence) / 1000.0,
                    "updatedAt": observed_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    "source": "kovi-legacy",
                }),
            );
            written += 1;
        }
        let t = plan.report.table("yunxi_relation_notes");
        t.read = total;
        t.written = written;
        t.skipped = skipped;
        plan.report.lossy(
            "yunxi_relation_notes.scope=global|unmapped: no surf session to attach to",
            skipped,
        );
        plan.report
            .lossy("yunxi_relation_notes.source_event_id: dropped", written);
    } else {
        plan.report
            .missing_tables
            .push("yunxi_relation_notes".into());
    }

    // ---- yunxi_gag_entries -> surf_conversations.active_topics ----
    if table_exists(source, "yunxi_gag_entries").await? {
        type Row = (
            Uuid,
            String,
            Option<String>,
            String,
            String,
            String,
            i64,
            i32,
            DateTime<Utc>,
            DateTime<Utc>,
        );
        let rows: Vec<Row> = query_as::<Postgres, Row>(
            "SELECT id, scope_kind, scope_id, kind, text, state, occurrence, importance, created_at, updated_at
             FROM yunxi_gag_entries ORDER BY created_at, id",
        )
        .fetch_all(source)
        .await?;
        let total = rows.len() as u64;
        let (mut written, mut skipped, mut closed) = (0, 0, 0);
        for (
            id,
            scope_kind,
            scope_id,
            kind,
            text,
            state,
            occurrence,
            importance,
            created_at,
            updated_at,
        ) in rows
        {
            let key = match scope_kind.as_str() {
                "person" => scope_id
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .and_then(|pid| person_qq.get(&pid))
                    .map(|q| format!("private:{q}")),
                _ => None,
            };
            let Some(key) = key else {
                skipped += 1;
                continue;
            };
            if state != "open" {
                closed += 1;
            }
            plan.conversations.entry(key).or_default().1.push(json!({
                "id": format!("kovi-gag:{id}"),
                "topic": text,
                "kind": kind,
                "state": state,
                "occurrence": occurrence,
                "importance": importance,
                "createdAt": created_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "updatedAt": updated_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "source": "kovi-legacy",
            }));
            written += 1;
        }
        let t = plan.report.table("yunxi_gag_entries");
        t.read = total;
        t.written = written;
        t.skipped = skipped;
        plan.report.lossy(
            "yunxi_gag_entries: person scope mapped to private:<qq>, not to group chats",
            written,
        );
        plan.report.lossy(
            "yunxi_gag_entries.state!=open: carried but surf has no closed-topic semantics",
            closed,
        );
        plan.report
            .lossy("yunxi_gag_entries.scope unmapped: dropped", skipped);
    } else {
        plan.report.missing_tables.push("yunxi_gag_entries".into());
    }

    // ---- kovi_bot_sticker_memory -> surf_stickers ----
    if table_exists(source, "kovi_bot_sticker_memory").await? {
        type Row = (String, String, i64, String, i64, Option<i64>, DateTime<Utc>);
        let rows: Vec<Row> = query_as::<Postgres, Row>(
            "SELECT sticker_key, scope_type, scope_id, label, learned_by, learned_in_group, created_at
             FROM kovi_bot_sticker_memory ORDER BY sticker_key, (scope_type <> 'global'), scope_type, scope_id",
        )
        .fetch_all(source)
        .await?;
        let total = rows.len() as u64;
        let mut by_key: BTreeMap<String, StickerRow> = BTreeMap::new();
        let mut scoped_merged = 0;
        for (key, scope_type, scope_id, label, learned_by, learned_in_group, created_at) in rows {
            if let Some(existing) = by_key.get_mut(&key) {
                scoped_merged += 1;
                if let Some(arr) = existing.payload["scopedLabels"].as_array_mut() {
                    arr.push(json!({"scope": scope_type, "scopeId": scope_id, "label": label}));
                }
                continue;
            }
            by_key.insert(
                key.clone(),
                StickerRow {
                    id: format!("kovi:{key}"),
                    remark: label.clone(),
                    payload: json!({
                        "legacyKey": key,
                        "source": "kovi-legacy",
                        "learnedBy": learned_by,
                        "learnedInGroup": learned_in_group,
                        "legacyScope": {"type": scope_type, "id": scope_id},
                        "scopedLabels": [],
                    }),
                    created_at,
                },
            );
        }
        plan.stickers = by_key.into_values().collect();
        let t = plan.report.table("kovi_bot_sticker_memory");
        t.read = total;
        t.written = plan.stickers.len() as u64;
        plan.report.lossy(
            "kovi_bot_sticker_memory: number/emotions not inferred (needs inferStickerMeta in P4)",
            plan.stickers.len() as u64,
        );
        plan.report.lossy(
            "kovi_bot_sticker_memory: extra scoped labels folded into payload.scopedLabels",
            scoped_merged,
        );
        plan.report.lossy(
            "kovi_bot_sticker_memory: no image bytes/file in legacy table (sticker_key only)",
            plan.stickers.len() as u64,
        );
    } else {
        plan.report
            .missing_tables
            .push("kovi_bot_sticker_memory".into());
    }

    // ---- whitelist ----
    if let Some(list) = &opts.access_list {
        for f in &list.friends {
            plan.access.push(("friend", *f));
        }
        for g in &list.groups {
            plan.access.push(("group", *g));
        }
        let bad = plan.access.iter().filter(|(_, id)| *id <= 0).count() as u64;
        plan.access.retain(|(_, id)| *id > 0);
        let t = plan.report.table("kovi.plugin.toml[model.access_list]");
        t.read = plan.access.len() as u64 + bad;
        t.written = plan.access.len() as u64;
        t.skipped = bad;
    }

    // ---- kovi_bot_reminders -> surf_reminders (pending only) ----
    if table_exists(source, "kovi_bot_reminders").await? {
        type Row = (
            i64,
            String,
            i64,
            i64,
            String,
            String,
            Json<Value>,
            DateTime<Utc>,
            String,
            String,
            String,
            DateTime<Utc>,
        );
        let rows: Vec<Row> = query_as::<Postgres, Row>(
            "SELECT id, scope_type, scope_id, creator_user_id, kind, message, payload, due_at, timezone,
                    repeat_kind, status, created_at
             FROM kovi_bot_reminders ORDER BY id",
        )
        .fetch_all(source)
        .await?;
        let total = rows.len() as u64;
        let mut skipped = 0;
        for (
            id,
            scope_type,
            scope_id,
            creator,
            kind,
            message,
            Json(payload),
            due_at,
            tz,
            repeat,
            status,
            created_at,
        ) in rows
        {
            if status != "pending" || scope_id <= 0 {
                skipped += 1;
                continue;
            }
            plan.reminders.push(ReminderRow {
                id: format!("kovi:{id}"),
                key: format!("{scope_type}:{scope_id}"),
                creator_user_id: creator,
                kind,
                message,
                payload,
                due_at,
                timezone: tz,
                repeat_kind: repeat,
                status,
                created_at,
            });
        }
        let t = plan.report.table("kovi_bot_reminders");
        t.read = total;
        t.written = plan.reminders.len() as u64;
        t.skipped = skipped;
        plan.report.lossy(
            "kovi_bot_reminders: non-pending rows (history) not carried",
            skipped,
        );
        plan.report.lossy(
            "kovi_bot_reminders.lease/delivery/attempt columns: dropped",
            plan.reminders.len() as u64,
        );
    } else {
        plan.report.missing_tables.push("kovi_bot_reminders".into());
    }

    plan.report.table("surf_conversations").written = plan.conversations.len() as u64;
    Ok(plan)
}

/// Write the plan into surf tables in one transaction. Idempotent.
pub async fn apply(target: &PgPool, character_id: &str, plan: &Plan) -> anyhow::Result<()> {
    crate::pg::migrate(target).await?;
    let mut tx = target.begin().await?;
    for m in &plan.memory_records {
        query(
            "INSERT INTO surf_memory_records
               (character_id, id, scope, text, importance, clarity, pinned, owner_related,
                created_at, record, origin, origin_id)
             VALUES ($1, $2, $3, $4, $5, $6, FALSE, $7, $8, $9, 'kovi-legacy', $10)
             ON CONFLICT (character_id, id) DO UPDATE SET
               scope = EXCLUDED.scope, text = EXCLUDED.text, importance = EXCLUDED.importance,
               clarity = EXCLUDED.clarity, owner_related = EXCLUDED.owner_related,
               created_at = EXCLUDED.created_at, record = EXCLUDED.record",
        )
        .bind(character_id)
        .bind(&m.id)
        .bind(&m.scope)
        .bind(&m.text)
        .bind(m.importance)
        .bind(&m.clarity)
        .bind(m.owner_related)
        .bind(m.created_at)
        .bind(Json(&m.record))
        .bind(&m.origin_id)
        .execute(&mut *tx)
        .await?;
    }
    for (key, (impressions, topics)) in &plan.conversations {
        query(
            "INSERT INTO surf_conversations (key, member_impressions, active_topics)
             VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET
               member_impressions = surf_conversations.member_impressions || EXCLUDED.member_impressions,
               active_topics = (
                 SELECT COALESCE(jsonb_agg(t ORDER BY t->>'id'), '[]'::jsonb) FROM (
                   SELECT t FROM jsonb_array_elements(surf_conversations.active_topics) t
                    WHERE NOT (t->>'id' = ANY (SELECT e->>'id' FROM jsonb_array_elements(EXCLUDED.active_topics) e))
                   UNION ALL
                   SELECT t FROM jsonb_array_elements(EXCLUDED.active_topics) t
                 ) merged),
               updated_at = NOW()",
        )
        .bind(key)
        .bind(Json(Value::Object(impressions.clone())))
        .bind(Json(Value::Array(topics.clone())))
        .execute(&mut *tx)
        .await?;
    }
    for s in &plan.stickers {
        query(
            "INSERT INTO surf_stickers (id, remark, payload, origin, created_at)
             VALUES ($1, $2, $3, 'kovi-legacy', $4)
             ON CONFLICT (id) DO UPDATE SET remark = EXCLUDED.remark, payload = EXCLUDED.payload,
               updated_at = NOW()",
        )
        .bind(&s.id)
        .bind(&s.remark)
        .bind(Json(&s.payload))
        .bind(s.created_at)
        .execute(&mut *tx)
        .await?;
    }
    for (kind, id) in &plan.access {
        query(
            "INSERT INTO surf_access_list (kind, target_id, origin) VALUES ($1, $2, 'kovi-legacy')
             ON CONFLICT (kind, target_id) DO NOTHING",
        )
        .bind(*kind)
        .bind(*id)
        .execute(&mut *tx)
        .await?;
    }
    for r in &plan.reminders {
        query(
            "INSERT INTO surf_reminders (id, key, creator_user_id, kind, message, payload, due_at,
                                         timezone, repeat_kind, status, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
             ON CONFLICT (id) DO UPDATE SET key = EXCLUDED.key, message = EXCLUDED.message,
               payload = EXCLUDED.payload, due_at = EXCLUDED.due_at, status = EXCLUDED.status",
        )
        .bind(&r.id)
        .bind(&r.key)
        .bind(r.creator_user_id)
        .bind(&r.kind)
        .bind(&r.message)
        .bind(Json(&r.payload))
        .bind(r.due_at)
        .bind(&r.timezone)
        .bind(&r.repeat_kind)
        .bind(&r.status)
        .bind(r.created_at)
        .execute(&mut *tx)
        .await?;
    }
    query("INSERT INTO surf_migration_runs (report) VALUES ($1)")
        .bind(Json(&plan.report))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_keys() {
        assert_eq!(session_key("group:123").as_deref(), Some("group:123"));
        assert_eq!(session_key("direct:1:456").as_deref(), Some("private:456"));
        assert_eq!(session_key("direct:1:0"), None);
        assert_eq!(session_key("system:x"), None);
    }

    #[test]
    fn clarity_rules() {
        assert_eq!(initial_clarity(1.0, 80, false), "vivid");
        assert_eq!(initial_clarity(1.0, 40, false), "clear");
        assert_eq!(initial_clarity(10.0, 40, false), "fuzzy");
        assert_eq!(initial_clarity(90.0, 40, false), "forgotten");
        assert_eq!(initial_clarity(90.0, 60, false), "trace");
        assert_eq!(initial_clarity(90.0, 70, true), "fuzzy");
    }

    #[test]
    fn access_list_parses_example() {
        let text = include_str!("../../../kovi.plugin.example.toml");
        assert_eq!(
            AccessList::from_plugin_toml(text).unwrap(),
            Some(AccessList::default())
        );
        let text = "[model.access_list]\nfriends = [1, 2]\ngroups = [3]\n";
        assert_eq!(
            AccessList::from_plugin_toml(text).unwrap(),
            Some(AccessList {
                friends: vec![1, 2],
                groups: vec![3]
            })
        );
    }
}
