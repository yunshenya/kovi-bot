// SPDX-License-Identifier: GPL-3.0-only
//! Legacy kovi -> surf migration against a synthetic legacy schema.
//!
//! The legacy tables are created from the repo's own `CREATE TABLE`
//! statements (extracted from `plugins/model/src` at test time, so drift there
//! breaks this test), filled with fake rows only, in a throwaway schema.
mod common;

use serde_json::Value;
use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_postgres::{PgPool, Postgres};
use surf::legacy::{self, AccessList, Options};
use uuid::Uuid;

const MODEL_SRC: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../model/src/");

const RELATION_NOTES_DDL: &str = r#"CREATE TABLE IF NOT EXISTS yunxi_relation_notes (
                scope_kind TEXT NOT NULL
                    CHECK (scope_kind IN ('global', 'person', 'conversation')),
                scope_id UUID,
                scope_key TEXT NOT NULL
                    CHECK (octet_length(scope_key) BETWEEN 1 AND 256
                       AND btrim(scope_key) <> ''),
                target_key TEXT NOT NULL
                    CHECK (octet_length(target_key) BETWEEN 1 AND 512
                       AND btrim(target_key) <> ''),
                target_label TEXT NOT NULL
                    CHECK (octet_length(target_label) BETWEEN 1 AND 512
                       AND btrim(target_label) <> ''),
                note TEXT NOT NULL
                    CHECK (octet_length(note) BETWEEN 1 AND 1024
                       AND btrim(note) <> ''),
                confidence_milli INTEGER NOT NULL
                    CHECK (confidence_milli BETWEEN 0 AND 200),
                source_event_id UUID,
                observed_at TIMESTAMPTZ NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (scope_key, target_key),
                CHECK (
                    (scope_kind = 'global' AND scope_id IS NULL)
                    OR (scope_kind <> 'global' AND scope_id IS NOT NULL)
                )
            )"#;

const GAG_ENTRIES_DDL: &str = r#"CREATE TABLE IF NOT EXISTS yunxi_gag_entries (
                id UUID PRIMARY KEY,
                scope_kind TEXT NOT NULL,
                scope_id TEXT,
                kind TEXT NOT NULL,
                text TEXT NOT NULL,
                state TEXT NOT NULL DEFAULT 'open',
                occurrence BIGINT NOT NULL DEFAULT 1,
                importance INTEGER NOT NULL DEFAULT 50,
                created_at TIMESTAMPTZ NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL,
                last_mentioned_at TIMESTAMPTZ
            )"#;

const STICKER_MEMORY_DDL: &str = r#"CREATE TABLE IF NOT EXISTS kovi_bot_sticker_memory (
            sticker_key TEXT NOT NULL,
            scope_type TEXT NOT NULL DEFAULT 'global',
            scope_id BIGINT NOT NULL DEFAULT 0,
            label TEXT NOT NULL,
            learned_by BIGINT NOT NULL,
            learned_in_group BIGINT,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            PRIMARY KEY (sticker_key, scope_type, scope_id)
        )"#;

const REMINDERS_DDL: &str = r#"CREATE TABLE IF NOT EXISTS kovi_bot_reminders (
        id BIGSERIAL PRIMARY KEY,
        scope_type TEXT NOT NULL CHECK (scope_type IN ('private', 'group')),
        scope_id BIGINT NOT NULL,
        creator_user_id BIGINT NOT NULL,
        kind TEXT NOT NULL DEFAULT 'message'
            CHECK (kind IN ('message', 'task', 'self_alarm')),
        message TEXT NOT NULL,
        payload JSONB NOT NULL DEFAULT '{}'::jsonb,
        due_at TIMESTAMPTZ NOT NULL,
        timezone TEXT NOT NULL,
        repeat_kind TEXT NOT NULL DEFAULT 'none'
            CHECK (repeat_kind IN ('none', 'daily', 'weekly')),
        status TEXT NOT NULL DEFAULT 'pending'
            CHECK (status IN ('pending', 'delivering', 'sending', 'sent', 'cancelled', 'failed')),
        attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
        lease_token TEXT,
        lease_until TIMESTAMPTZ,
        delivery_key TEXT,
        delivery_started_at TIMESTAMPTZ,
        delivery_message_id INTEGER,
        last_error TEXT,
        created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
        updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
        delivered_at TIMESTAMPTZ
    )"#;

/// `CREATE TABLE IF NOT EXISTS <name> ( ... )` out of a Rust source file.
fn extract_create(file: &str, table: &str) -> String {
    let text = std::fs::read_to_string(format!("{MODEL_SRC}{file}")).expect("model source");
    let head = format!("CREATE TABLE IF NOT EXISTS {table} (");
    let start = text
        .find(&head)
        .unwrap_or_else(|| panic!("{table} not found in {file}"));
    let mut depth = 0;
    for (i, ch) in text[start..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return text[start..start + i + 1].to_string();
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced CREATE TABLE {table}");
}

fn legacy_schema() -> Vec<String> {
    let memories = extract_create("yunxi/memory_store.rs", "yunxi_memories")
        .replace("{scope_kinds}", "'person', 'conversation', 'global'")
        .replace(
            "{kinds}",
            "'conversation', 'profile', 'event', 'preference', 'emotion', 'fact'",
        )
        .replace("{max_content}", "8192")
        .replace("{max_importance}", "100")
        .replace("{global}", "global");
    vec![
        extract_create("yunxi/identity_store.rs", "yunxi_persons"),
        extract_create("yunxi/identity_store.rs", "yunxi_external_identities"),
        extract_create("yunxi/identity_store.rs", "yunxi_conversations"),
        extract_create("yunxi/identity_store.rs", "yunxi_external_conversations"),
        memories,
        RELATION_NOTES_DDL.to_string(),
        GAG_ENTRIES_DDL.to_string(),
        STICKER_MEMORY_DDL.to_string(),
        REMINDERS_DDL.to_string(),
    ]
}

const LEGACY_TABLES: [&str; 9] = [
    "yunxi_persons",
    "yunxi_external_identities",
    "yunxi_conversations",
    "yunxi_external_conversations",
    "yunxi_memories",
    "yunxi_relation_notes",
    "yunxi_gag_entries",
    "kovi_bot_sticker_memory",
    "kovi_bot_reminders",
];

const SURF_TABLES: [&str; 6] = [
    "surf_memory_records",
    "surf_conversations",
    "surf_stickers",
    "surf_access_list",
    "surf_reminders",
    "surf_purpose_state",
];

struct Ids {
    owner: Uuid,
    other: Uuid,
    group: Uuid,
    gag_open: Uuid,
}

async fn exec(pool: &PgPool, sql: &str) {
    query::<Postgres>(sql)
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{e}: {sql}"));
}

async fn seed(pool: &PgPool) -> Ids {
    for stmt in legacy_schema() {
        exec(pool, &stmt).await;
    }
    let ids = Ids {
        owner: Uuid::new_v4(),
        other: Uuid::new_v4(),
        group: Uuid::new_v4(),
        gag_open: Uuid::new_v4(),
    };
    let direct = Uuid::new_v4();
    let long = "长".repeat(1500);
    let sql = format!(
        "INSERT INTO yunxi_persons (id) VALUES ('{o}'), ('{p}');
         INSERT INTO yunxi_external_identities (platform, external_id, person_id)
           VALUES ('qq', '10001', '{o}'), ('qq', '10002', '{p}');
         INSERT INTO yunxi_conversations (id, kind) VALUES ('{g}', 'group'), ('{d}', 'direct');
         INSERT INTO yunxi_external_conversations (platform, external_id, conversation_id)
           VALUES ('qq', 'group:20001', '{g}'), ('qq', 'direct:9999:10002', '{d}');
         INSERT INTO yunxi_memories (id, scope_kind, scope_id, kind, content, importance, tags, subject, occurred_at) VALUES
           ('{m1}', 'global', NULL, 'fact', '芸汐喜欢下雨天', 80, '[\"天气\"]', NULL, NOW() - INTERVAL '1 day'),
           ('{m2}', 'person', '{o}', 'preference', '甲不吃香菜', 40, '[]', NULL, NOW() - INTERVAL '100 days'),
           ('{m3}', 'person', '{p}', 'event', '乙上周搬家了', 30, '[]', '搬家', NOW() - INTERVAL '100 days'),
           ('{m4}', 'conversation', '{g}', 'conversation', '群里在聊期末考试', 55, '[]', NULL, NOW() - INTERVAL '100 days'),
           ('{m5}', 'global', NULL, 'fact', '没什么重要的', 0, '[]', NULL, NOW() - INTERVAL '2 days'),
           ('{m6}', 'global', NULL, 'fact', '{long}', 50, '[]', NULL, NOW() - INTERVAL '10 days');
         INSERT INTO yunxi_relation_notes (scope_kind, scope_id, scope_key, target_key, target_label, note, confidence_milli, observed_at) VALUES
           ('conversation', '{g}', 'conversation:{g}', 'qq:10002', '乙', '说话很快', 150, NOW()),
           ('person', '{p}', 'person:{p}', 'qq:10002', '乙', '喜欢猫', 100, NOW()),
           ('global', NULL, 'global', 'qq:10001', '甲', '主人', 200, NOW());
         INSERT INTO yunxi_gag_entries (id, scope_kind, scope_id, kind, text, state, created_at, updated_at) VALUES
           ('{go}', 'person', '{p}', 'gag', '乙的猫叫土豆', 'open', NOW(), NOW()),
           ('{gc}', 'person', '{p}', 'promise', '说好周末打游戏', 'closed', NOW(), NOW()),
           ('{gx}', 'person', 'not-a-uuid', 'gag', '无主梗', 'open', NOW(), NOW());
         INSERT INTO kovi_bot_sticker_memory (sticker_key, scope_type, scope_id, label, learned_by, learned_in_group) VALUES
           ('abc123', 'global', 0, '狗头', 10001, NULL),
           ('abc123', 'group', 20001, '群里的狗头', 10002, 20001),
           ('def456', 'global', 0, '哭哭', 10001, NULL);
         INSERT INTO kovi_bot_reminders (scope_type, scope_id, creator_user_id, message, due_at, timezone, status) VALUES
           ('group', 20001, 10001, '交作业', NOW() + INTERVAL '1 day', 'Asia/Shanghai', 'pending'),
           ('private', 10002, 10002, '喝水', NOW() + INTERVAL '1 hour', 'Asia/Shanghai', 'pending'),
           ('private', 10002, 10002, '旧提醒', NOW() - INTERVAL '1 day', 'Asia/Shanghai', 'sent'),
           ('group', 20001, 10001, '取消了', NOW() + INTERVAL '1 day', 'Asia/Shanghai', 'cancelled');",
        o = ids.owner,
        p = ids.other,
        g = ids.group,
        d = direct,
        m1 = Uuid::new_v4(),
        m2 = Uuid::new_v4(),
        m3 = Uuid::new_v4(),
        m4 = Uuid::new_v4(),
        m5 = Uuid::new_v4(),
        m6 = Uuid::new_v4(),
        go = ids.gag_open,
        gc = Uuid::new_v4(),
        gx = Uuid::new_v4(),
    );
    sqlx_core::raw_sql::raw_sql(&sql)
        .execute(pool)
        .await
        .expect("seed legacy rows");
    ids
}

fn options() -> Options {
    Options {
        character_id: "xiaojingyu".into(),
        owner_qq: Some(10001),
        access_list: Some(AccessList {
            friends: vec![10001],
            groups: vec![20001],
        }),
        now_ms: chrono::Utc::now().timestamp_millis() as f64,
    }
}

async fn count(pool: &PgPool, table: &str) -> i64 {
    query_scalar::<Postgres, i64>(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(pool)
        .await
        .expect("count")
}

async fn snapshot(pool: &PgPool, table: &str) -> Value {
    query_scalar::<Postgres, sqlx_core::types::Json<Value>>(&format!(
        "SELECT COALESCE(jsonb_agg(to_jsonb(t) - 'updated_at' ORDER BY to_jsonb(t)::text), '[]'::jsonb) FROM {table} t"
    ))
    .fetch_one(pool)
    .await
    .expect("snapshot")
    .0
}

async fn legacy_counts(pool: &PgPool) -> Vec<i64> {
    let mut out = Vec::new();
    for t in LEGACY_TABLES {
        out.push(count(pool, t).await);
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn migrates_synthetic_legacy_schema_idempotently() {
    let Some(db) = common::test_db("legacy").await else {
        return;
    };
    let ids = seed(&db.pool).await;
    let legacy_before = legacy_counts(&db.pool).await;

    // ---- dry run: plan only, nothing written ----
    let plan = legacy::plan(&db.pool, &options()).await.expect("plan");
    let none: bool =
        query_scalar::<Postgres, bool>("SELECT to_regclass('surf_memory_records') IS NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(none, "dry run must not create surf tables");
    let r = &plan.report;
    let t = |name: &str| r.tables.get(name).cloned().unwrap_or_default();
    assert_eq!(
        (t("yunxi_memories").read, t("yunxi_memories").written),
        (6, 6)
    );
    assert_eq!(
        (
            t("yunxi_relation_notes").read,
            t("yunxi_relation_notes").written,
            t("yunxi_relation_notes").skipped
        ),
        (3, 2, 1)
    );
    assert_eq!(
        (
            t("yunxi_gag_entries").read,
            t("yunxi_gag_entries").written,
            t("yunxi_gag_entries").skipped
        ),
        (3, 2, 1)
    );
    assert_eq!(
        (
            t("kovi_bot_sticker_memory").read,
            t("kovi_bot_sticker_memory").written
        ),
        (3, 2)
    );
    assert_eq!(
        (
            t("kovi_bot_reminders").read,
            t("kovi_bot_reminders").written,
            t("kovi_bot_reminders").skipped
        ),
        (4, 2, 2)
    );
    assert_eq!(t("kovi.plugin.toml[model.access_list]").written, 2);
    assert!(r.missing_tables.is_empty(), "{:?}", r.missing_tables);
    for key in [
        "yunxi_memories.importance: 0 raised to surf minimum 1",
        "yunxi_memories.content: truncated to 1200 UTF-16 units (normalizeRecord)",
        "kovi_bot_reminders: non-pending rows (history) not carried",
        "kovi_bot_sticker_memory: extra scoped labels folded into payload.scopedLabels",
    ] {
        assert!(
            r.lossy.contains_key(key),
            "missing lossy key {key}: {:?}",
            r.lossy
        );
    }

    // ---- apply ----
    legacy::apply(&db.pool, "xiaojingyu", &plan)
        .await
        .expect("apply");
    assert_eq!(count(&db.pool, "surf_memory_records").await, 6);
    let row = |sql: String| {
        let pool = db.pool.clone();
        async move {
            query_scalar::<Postgres, sqlx_core::types::Json<Value>>(&sql)
                .fetch_one(&pool)
                .await
                .unwrap_or_else(|e| panic!("{e}: {sql}"))
                .0
        }
    };
    let owner = row(
        "SELECT to_jsonb(r) FROM surf_memory_records r WHERE record->>'text' = '甲不吃香菜'".into(),
    )
    .await;
    assert_eq!(owner["owner_related"], true);
    assert!(owner["importance"].as_i64().unwrap() >= 65, "{owner}");
    assert_eq!(
        owner["clarity"], "fuzzy",
        "owner memories are protected from forgetting"
    );
    let other = row(
        "SELECT to_jsonb(r) FROM surf_memory_records r WHERE record->>'text' = '乙上周搬家了'"
            .into(),
    )
    .await;
    assert_eq!(other["owner_related"], false);
    assert_eq!(other["clarity"], "forgotten");
    assert_eq!(other["record"]["title"], "搬家");
    assert_eq!(other["record"]["speaker"], "10002");
    let group_mem = row(
        "SELECT to_jsonb(r) FROM surf_memory_records r WHERE record->>'text' = '群里在聊期末考试'"
            .into(),
    )
    .await;
    assert_eq!(group_mem["clarity"], "trace");
    assert_eq!(group_mem["record"]["groupId"], "20001");
    let fresh = row(
        "SELECT to_jsonb(r) FROM surf_memory_records r WHERE record->>'text' = '芸汐喜欢下雨天'"
            .into(),
    )
    .await;
    assert_eq!(fresh["clarity"], "vivid");
    let zero = row(
        "SELECT to_jsonb(r) FROM surf_memory_records r WHERE record->>'text' = '没什么重要的'"
            .into(),
    )
    .await;
    assert_eq!(zero["importance"], 1);
    assert_eq!(zero["clarity"], "clear");
    let long =
        row("SELECT to_jsonb(r) FROM surf_memory_records r WHERE length(text) > 1000".into()).await;
    assert_eq!(long["text"].as_str().unwrap().chars().count(), 1200);
    assert!(long["record"]["id"].as_str().unwrap().starts_with("kovi_"));
    assert_eq!(long["origin"], "kovi-legacy");

    let group =
        row("SELECT to_jsonb(c) FROM surf_conversations c WHERE key = 'group:20001'".into()).await;
    assert_eq!(
        group["member_impressions"]["qq:10002"]["impression"],
        "说话很快"
    );
    let private =
        row("SELECT to_jsonb(c) FROM surf_conversations c WHERE key = 'private:10002'".into())
            .await;
    assert_eq!(
        private["member_impressions"]["qq:10002"]["impression"],
        "喜欢猫"
    );
    let topics = private["active_topics"].as_array().unwrap();
    assert_eq!(topics.len(), 2);
    assert!(
        topics
            .iter()
            .any(|t| t["id"] == format!("kovi-gag:{}", ids.gag_open))
    );
    assert_eq!(count(&db.pool, "surf_conversations").await, 2);

    let sticker =
        row("SELECT to_jsonb(s) FROM surf_stickers s WHERE id = 'kovi:abc123'".into()).await;
    assert_eq!(sticker["remark"], "狗头");
    assert_eq!(
        sticker["payload"]["scopedLabels"].as_array().unwrap().len(),
        1
    );
    assert_eq!(count(&db.pool, "surf_stickers").await, 2);
    assert_eq!(count(&db.pool, "surf_access_list").await, 2);
    let keys = row("SELECT jsonb_agg(key ORDER BY key) FROM surf_reminders".into()).await;
    assert_eq!(keys, serde_json::json!(["group:20001", "private:10002"]));
    assert_eq!(count(&db.pool, "surf_migration_runs").await, 1);

    // ---- idempotent re-run ----
    let mut before = Vec::new();
    for t in SURF_TABLES {
        before.push(snapshot(&db.pool, t).await);
    }
    let plan2 = legacy::plan(&db.pool, &options()).await.expect("plan 2");
    legacy::apply(&db.pool, "xiaojingyu", &plan2)
        .await
        .expect("apply 2");
    for (t, snap) in SURF_TABLES.iter().zip(&before) {
        let mut a = snap.clone();
        let mut b = snapshot(&db.pool, t).await;
        // created_at/clarity ageing use `now`; both runs are within one test so
        // only the reference clock differs, which must not change any row.
        strip(&mut a);
        strip(&mut b);
        assert_eq!(a, b, "{t} changed on re-run");
    }
    assert_eq!(count(&db.pool, "surf_migration_runs").await, 2);
    assert_eq!(
        legacy_counts(&db.pool).await,
        legacy_before,
        "legacy tables untouched"
    );
    db.drop_schema().await;
}

fn strip(v: &mut Value) {
    if let Some(arr) = v.as_array_mut() {
        for row in arr {
            if let Some(o) = row.as_object_mut() {
                o.remove("updated_at");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plan_runs_on_a_read_only_source() {
    let Some(db) = common::test_db("legacy_ro").await else {
        return;
    };
    seed(&db.pool).await;
    let url = common::database_url().unwrap();
    let opts = <sqlx_postgres::PgConnectOptions as std::str::FromStr>::from_str(&url)
        .unwrap()
        .options([
            ("search_path", db.schema.as_str()),
            ("default_transaction_read_only", "on"),
        ]);
    let ro = sqlx_postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    let plan = legacy::plan(&ro, &options())
        .await
        .expect("plan on read-only source");
    assert_eq!(plan.memory_records.len(), 6);
    // And the source really refuses writes.
    assert!(
        query::<Postgres>("CREATE TABLE should_fail (x int)")
            .execute(&ro)
            .await
            .is_err()
    );
    // A missing legacy table is reported, not fatal.
    exec(&db.pool, "DROP TABLE kovi_bot_reminders").await;
    let plan = legacy::plan(&ro, &options())
        .await
        .expect("plan without reminders");
    assert_eq!(
        plan.report.missing_tables,
        vec!["kovi_bot_reminders".to_string()]
    );
    ro.close().await;
    db.drop_schema().await;
}

#[test]
fn legacy_create_statements_are_found() {
    let stmts = legacy_schema();
    assert_eq!(stmts.len(), LEGACY_TABLES.len());
    for (stmt, table) in stmts.iter().zip(LEGACY_TABLES) {
        assert!(stmt.contains(table));
        let placeholder = stmt.split('{').skip(1).any(|rest| {
            rest.split('}').next().is_some_and(|w| {
                !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c == '_')
            })
        });
        assert!(!placeholder, "unsubstituted format placeholder in {table}");
    }
}

#[test]
fn cli_help_and_missing_source() {
    let bin = env!("CARGO_BIN_EXE_surf-migrate-legacy");
    let out = std::process::Command::new(bin)
        .arg("--help")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("--dry-run"));
    let out = std::process::Command::new(bin)
        .env_remove("SURF_LEGACY_DATABASE_URL")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--source-url is required"));
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_dry_run_reports_and_writes_nothing() {
    let Some(db) = common::test_db("legacy_cli").await else {
        return;
    };
    seed(&db.pool).await;
    let url = common::database_url().unwrap();
    let sep = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{sep}options=-csearch_path%3D{}", db.schema);
    let bin = env!("CARGO_BIN_EXE_surf-migrate-legacy");
    let out = tokio::process::Command::new(bin)
        .args(["--source-url", &url, "--owner-qq", "10001"])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).expect("json report");
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["tables"]["yunxi_memories"]["read"], 6);
    let none: bool =
        query_scalar::<Postgres, bool>("SELECT to_regclass('surf_memory_records') IS NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(none);
    // --apply then writes.
    let out = tokio::process::Command::new(bin)
        .args(["--source-url", &url, "--apply"])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(count(&db.pool, "surf_memory_records").await, 6);
    db.drop_schema().await;
}
