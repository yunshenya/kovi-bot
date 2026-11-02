-- SPDX-License-Identifier: GPL-3.0-only
-- surf P3: Postgres mirror of surfcore's state files (spec §E / storage table).
-- Owned by plugins/surf only; applied through sqlx migrations (`_sqlx_migrations`),
-- never by ad-hoc ensure_schema. Legacy yunxi_*/kovi_bot_* tables are untouched.
-- Volatile surfcore shapes live in JSONB so the port can keep JS object shapes 1:1.

-- Memory card artifacts (`<character>/memory/*`), addressed exactly like the
-- files `MemoryCardStore` reads/writes (memory-card.json, prompt blocks,
-- memory-inbox.jsonl, memory-card-full.jsonl, stats ...).
CREATE TABLE surf_memory_files (
    character_id TEXT NOT NULL CHECK (btrim(character_id) <> ''),
    file TEXT NOT NULL CHECK (btrim(file) <> ''),
    content TEXT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (character_id, file)
);

-- Normalized memory records (`memory-card.js normalizeRecord` shape) staged by
-- the legacy migration CLI. `record` is the full surfcore object; the scalar
-- columns are copies for SQL auditing.
CREATE TABLE surf_memory_records (
    character_id TEXT NOT NULL CHECK (btrim(character_id) <> ''),
    id TEXT NOT NULL CHECK (btrim(id) <> ''),
    scope TEXT NOT NULL CHECK (scope IN ('qq', 'bili', 'pet', 'shared')),
    text TEXT NOT NULL,
    importance SMALLINT NOT NULL CHECK (importance BETWEEN 1 AND 100),
    clarity TEXT NOT NULL,
    pinned BOOLEAN NOT NULL DEFAULT FALSE,
    owner_related BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL,
    last_recalled_at TIMESTAMPTZ,
    record JSONB NOT NULL,
    origin TEXT NOT NULL DEFAULT 'surf',
    origin_id TEXT,
    PRIMARY KEY (character_id, id)
);
CREATE UNIQUE INDEX surf_memory_records_origin_idx
    ON surf_memory_records (character_id, origin, origin_id) WHERE origin_id IS NOT NULL;

-- `purpose-outreach.json` (singleton per character).
CREATE TABLE surf_purpose_state (
    character_id TEXT PRIMARY KEY CHECK (btrim(character_id) <> ''),
    state JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- `social-v2.json` per-session entries. key = 'group:<id>' / 'private:<id>'.
CREATE TABLE surf_conversations (
    key TEXT PRIMARY KEY CHECK (key ~ '^(group|private):[0-9]+$'),
    wake_config JSONB NOT NULL DEFAULT '{}'::jsonb,
    closure JSONB NOT NULL DEFAULT '{}'::jsonb,
    bootstrap_sent BOOLEAN NOT NULL DEFAULT FALSE,
    last_wake_reason TEXT,
    last_ai_reply_at TIMESTAMPTZ,
    last_action_at TIMESTAMPTZ,
    last_incoming_at TIMESTAMPTZ,
    wake_suspended_until TIMESTAMPTZ,
    send_failure_streak INTEGER NOT NULL DEFAULT 0,
    last_unread_seq BIGINT NOT NULL DEFAULT 0,
    last_read_through_seq BIGINT NOT NULL DEFAULT 0,
    active_topics JSONB NOT NULL DEFAULT '[]'::jsonb,
    pending_thoughts JSONB NOT NULL DEFAULT '[]'::jsonb,
    member_impressions JSONB NOT NULL DEFAULT '{}'::jsonb,
    fish_guard_bypass JSONB NOT NULL DEFAULT '{}'::jsonb,
    -- Remaining social-v2 fields (recentMessages, unread, wakeTimes, sendTimes,
    -- fishGuardLog, seenForwardIds, preSleepWait*, agentToken ...).
    runtime JSONB NOT NULL DEFAULT '{}'::jsonb,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- `sessions.json`: QQ session key -> DSH session id + policy signature.
CREATE TABLE surf_sessions (
    key TEXT PRIMARY KEY CHECK (key ~ '^(group|private):[0-9]+$'),
    dsh_session_id TEXT NOT NULL,
    policy_signature TEXT,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- `initial-prompts.json`.
CREATE TABLE surf_initial_prompts (
    key TEXT PRIMARY KEY CHECK (key ~ '^(group|private):[0-9]+$'),
    text TEXT NOT NULL CHECK (char_length(text) <= 2000),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- `mode.json` (singleton).
CREATE TABLE surf_mode (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    mode TEXT NOT NULL DEFAULT 'active' CHECK (mode IN ('active', 'silent')),
    role TEXT,
    payload JSONB NOT NULL DEFAULT '{}'::jsonb,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- `stickers.json`.
CREATE TABLE surf_stickers (
    id TEXT PRIMARY KEY CHECK (btrim(id) <> ''),
    number INTEGER UNIQUE,
    remark TEXT NOT NULL DEFAULT '',
    emotions JSONB NOT NULL DEFAULT '[]'::jsonb,
    payload JSONB NOT NULL DEFAULT '{}'::jsonb,
    origin TEXT NOT NULL DEFAULT 'surf',
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- `slang.json` (SLANG_MAX_ENTRIES = 2000 is enforced by the engine).
CREATE TABLE surf_slang (
    term TEXT PRIMARY KEY CHECK (btrim(term) <> ''),
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'confirmed', 'rejected')),
    payload JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- `greetings.json`, `self-identity.json`, `feedback.json` and other small
-- whole-file JSON documents.
CREATE TABLE surf_documents (
    name TEXT PRIMARY KEY CHECK (name IN ('greetings', 'self-identity', 'feedback', 'config-stamps')),
    value JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- `token-usage.jsonl` (append-only ledger) and `token-usage-daily.json`.
CREATE TABLE surf_token_ledger (
    id BIGSERIAL PRIMARY KEY,
    at TIMESTAMPTZ NOT NULL,
    bucket TEXT NOT NULL CHECK (bucket IN ('qq', 'bili', 'other')),
    model TEXT NOT NULL DEFAULT '',
    input_tokens BIGINT NOT NULL DEFAULT 0,
    output_tokens BIGINT NOT NULL DEFAULT 0,
    cny NUMERIC(14, 6) NOT NULL DEFAULT 0,
    payload JSONB NOT NULL DEFAULT '{}'::jsonb
);
CREATE INDEX surf_token_ledger_at_idx ON surf_token_ledger (at);
CREATE TABLE surf_token_daily (
    day DATE NOT NULL,
    bucket TEXT NOT NULL CHECK (bucket IN ('qq', 'bili', 'other', 'total')),
    payload JSONB NOT NULL DEFAULT '{}'::jsonb,
    PRIMARY KEY (day, bucket)
);

-- Append-only audit streams: tool-calls.jsonl, owner-audit.jsonl,
-- gate-events.jsonl, qq-public-feed.jsonl.
CREATE TABLE surf_audit_events (
    id BIGSERIAL PRIMARY KEY,
    stream TEXT NOT NULL CHECK (stream IN ('tool-calls', 'owner-audit', 'gate-events', 'qq-public-feed')),
    at TIMESTAMPTZ NOT NULL,
    payload JSONB NOT NULL
);
CREATE INDEX surf_audit_events_stream_at_idx ON surf_audit_events (stream, at);

-- Send whitelist (config.qq allow lists; kovi kept it in kovi.plugin.toml).
CREATE TABLE surf_access_list (
    kind TEXT NOT NULL CHECK (kind IN ('friend', 'group')),
    target_id BIGINT NOT NULL CHECK (target_id > 0),
    origin TEXT NOT NULL DEFAULT 'surf',
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (kind, target_id)
);

-- Reminders carried over from kovi_bot_reminders (surfcore has no reminder
-- file; kept so the surf engine does not lose pending user reminders).
CREATE TABLE surf_reminders (
    id TEXT PRIMARY KEY,
    key TEXT NOT NULL CHECK (key ~ '^(group|private):[0-9]+$'),
    creator_user_id BIGINT NOT NULL,
    kind TEXT NOT NULL,
    message TEXT NOT NULL,
    payload JSONB NOT NULL DEFAULT '{}'::jsonb,
    due_at TIMESTAMPTZ NOT NULL,
    timezone TEXT NOT NULL,
    repeat_kind TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL
);

-- One row per non-dry-run of the legacy migration CLI.
CREATE TABLE surf_migration_runs (
    id BIGSERIAL PRIMARY KEY,
    started_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    report JSONB NOT NULL
);
