-- 深记忆：稳定事实、表达卡、蒸馏进度。
--
-- 与记忆卡（surf_memory_files / surf_memory_records）的分工：
-- 记忆卡是叙事记忆，按日衰减；这里的行是稳定知识，按 last_seen_at 与
-- mentions 强化。两者都只属于一个 character，作用域用 group:/private: 隔离。

CREATE TABLE surf_memory_facts (
    character_id TEXT NOT NULL CHECK (btrim(character_id) <> ''),
    id TEXT NOT NULL CHECK (btrim(id) <> ''),
    scope_key TEXT NOT NULL CHECK (scope_key ~ '^(group|private):[0-9]+$'),
    subject_kind TEXT NOT NULL CHECK (subject_kind IN ('person', 'group', 'self')),
    subject_id TEXT NOT NULL DEFAULT '',
    kind TEXT NOT NULL CHECK (kind IN ('preference', 'event', 'plan', 'relation', 'identity')),
    text TEXT NOT NULL CHECK (octet_length(text) BETWEEN 1 AND 2048),
    importance SMALLINT NOT NULL CHECK (importance BETWEEN 1 AND 5),
    confidence SMALLINT NOT NULL CHECK (confidence BETWEEN 1 AND 5),
    evidence JSONB NOT NULL DEFAULT '[]'::jsonb,
    first_seen_at TIMESTAMPTZ NOT NULL,
    last_seen_at TIMESTAMPTZ NOT NULL,
    mentions INTEGER NOT NULL DEFAULT 1 CHECK (mentions > 0),
    dedupe_key TEXT NOT NULL CHECK (btrim(dedupe_key) <> ''),
    PRIMARY KEY (character_id, id)
);

-- 同一条事实只留一行：精确重复走唯一键，语义重复在写入前按 Jaccard 合并。
CREATE UNIQUE INDEX surf_memory_facts_dedupe_idx
    ON surf_memory_facts (character_id, scope_key, dedupe_key);

CREATE INDEX surf_memory_facts_scope_idx
    ON surf_memory_facts (character_id, scope_key, last_seen_at DESC);

CREATE TABLE surf_style_cards (
    character_id TEXT NOT NULL CHECK (btrim(character_id) <> ''),
    id TEXT NOT NULL CHECK (btrim(id) <> ''),
    scope_key TEXT NOT NULL CHECK (scope_key ~ '^(group|private):[0-9]+$'),
    situation TEXT NOT NULL CHECK (octet_length(situation) BETWEEN 1 AND 512),
    style TEXT NOT NULL CHECK (octet_length(style) BETWEEN 1 AND 512),
    evidence JSONB NOT NULL DEFAULT '[]'::jsonb,
    mentions INTEGER NOT NULL DEFAULT 1 CHECK (mentions > 0),
    last_seen_at TIMESTAMPTZ NOT NULL,
    dedupe_key TEXT NOT NULL CHECK (btrim(dedupe_key) <> ''),
    PRIMARY KEY (character_id, id)
);

CREATE UNIQUE INDEX surf_style_cards_dedupe_idx
    ON surf_style_cards (character_id, scope_key, dedupe_key);

CREATE TABLE surf_distill_checkpoints (
    character_id TEXT NOT NULL CHECK (btrim(character_id) <> ''),
    scope_key TEXT NOT NULL CHECK (scope_key ~ '^(group|private):[0-9]+$'),
    through_seq BIGINT NOT NULL CHECK (through_seq >= 0),
    updated_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (character_id, scope_key)
);
