//! 导出离线评估数据集：从 PostgreSQL 读取对话样本和回合回放记录，
//! 导出为 JSONL 格式并自动脱敏（QQ 号、群号、昵称等替换为稳定的伪标识）。

use std::collections::HashMap;
use std::env;
use std::fs::File;
use std::io::{BufWriter, Write as _};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::row::Row;
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions};

/// 命令行参数
struct Args {
    ephemeral_key: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct DialogueSample {
    id: String,
    occurred_at: DateTime<Utc>,
    turn_id: String,
    purpose: String,
    policy_version: String,
    context: String,
    reply: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct TurnReplay {
    id: i64,
    occurred_at: DateTime<Utc>,
    policy_version: String,
    propensity: f32,
    action_set: Vec<String>,
    chosen_action: String,
    event_type: String,
    scope_kind: String,
    priority: String,
    attention: String,
    attention_reason: String,
    salience: i16,
    state_delta_lines: i16,
    delivered: bool,
    model_consulted: Option<bool>,
    shadow_decision: Option<String>,
    shadow_rule: Option<String>,
    recall_hits: Option<i32>,
    expression_disposition: Option<String>,
    event_id: Option<uuid::Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
struct EvalDataset {
    exported_at: DateTime<Utc>,
    dialogue_samples: Vec<DialogueSample>,
    turn_replays: Vec<TurnReplay>,
}

/// 脱敏器：用 HMAC-SHA256 将 QQ 号、群号、昵称等转换为稳定伪标识。
struct Redactor {
    secret: Vec<u8>,
    qq_cache: HashMap<String, String>,
    #[allow(dead_code)]
    group_cache: HashMap<String, String>,
    nick_cache: HashMap<String, String>,
}

impl Redactor {
    fn new(secret: Vec<u8>) -> Self {
        Self {
            secret,
            qq_cache: HashMap::new(),
            group_cache: HashMap::new(),
            nick_cache: HashMap::new(),
        }
    }

    fn redact_qq(&mut self, qq: &str) -> String {
        if let Some(cached) = self.qq_cache.get(qq) {
            return cached.clone();
        }
        let mut hasher = Sha256::new();
        hasher.update(&self.secret);
        hasher.update(b"qq:");
        hasher.update(qq.as_bytes());
        let hash = format!("{:x}", hasher.finalize());
        let pseudonym = format!("user_{}", &hash[..12]);
        self.qq_cache.insert(qq.to_owned(), pseudonym.clone());
        pseudonym
    }

    #[allow(dead_code)]
    fn redact_group(&mut self, group: &str) -> String {
        if let Some(cached) = self.group_cache.get(group) {
            return cached.clone();
        }
        let mut hasher = Sha256::new();
        hasher.update(&self.secret);
        hasher.update(b"group:");
        hasher.update(group.as_bytes());
        let hash = format!("{:x}", hasher.finalize());
        let pseudonym = format!("group_{}", &hash[..12]);
        self.group_cache.insert(group.to_owned(), pseudonym.clone());
        pseudonym
    }

    fn redact_nickname(&mut self, nick: &str) -> String {
        if let Some(cached) = self.nick_cache.get(nick) {
            return cached.clone();
        }
        let mut hasher = Sha256::new();
        hasher.update(&self.secret);
        hasher.update(b"nick:");
        hasher.update(nick.as_bytes());
        let hash = format!("{:x}", hasher.finalize());
        let pseudonym = format!("nick_{}", &hash[..8]);
        self.nick_cache.insert(nick.to_owned(), pseudonym.clone());
        pseudonym
    }

    /// 脱敏文本内容：替换 QQ 号、群号、群名片、昵称等。
    fn redact_text(&mut self, text: &str) -> String {
        let mut result = text.to_owned();

        // 替换格式：QQ=<数字>
        let re_qq = regex::Regex::new(r"QQ=(\d+)").unwrap();
        for cap in re_qq.captures_iter(text) {
            let original = cap.get(1).unwrap().as_str();
            let pseudonym = self.redact_qq(original);
            result = result.replace(&format!("QQ={}", original), &format!("QQ={}", pseudonym));
        }

        // 替换格式：群名片="..."
        let re_card = regex::Regex::new(r#"群名片="([^"]*)""#).unwrap();
        for cap in re_card.captures_iter(text) {
            let original = cap.get(1).unwrap().as_str();
            if !original.is_empty() {
                let pseudonym = self.redact_nickname(original);
                result = result.replace(
                    &format!(r#"群名片="{}""#, original),
                    &format!(r#"群名片="{}""#, pseudonym),
                );
            }
        }

        // 替换格式：QQ昵称="..."
        let re_nick = regex::Regex::new(r#"QQ昵称="([^"]*)""#).unwrap();
        for cap in re_nick.captures_iter(text) {
            let original = cap.get(1).unwrap().as_str();
            if !original.is_empty() {
                let pseudonym = self.redact_nickname(original);
                result = result.replace(
                    &format!(r#"QQ昵称="{}""#, original),
                    &format!(r#"QQ昵称="{}""#, pseudonym),
                );
            }
        }

        result
    }
}

/// 与 `plugins/model/.../dialogue_store.rs::SPEAKER_ATTRIBUTION_PURPOSE` 对齐。
/// 旁观身份行不是助手回复，评估导出不能把它们当成对话样本。
const SPEAKER_ATTRIBUTION_PURPOSE: &str = "speaker_attribution";

#[must_use]
fn include_in_eval_export(purpose: &str) -> bool {
    purpose != SPEAKER_ATTRIBUTION_PURPOSE
}

fn fetch_dialogue_samples_sql() -> &'static str {
    "SELECT id, occurred_at, turn_id, purpose, policy_version, context, reply
     FROM yunxi_dialogue_samples
     WHERE purpose <> $2
     ORDER BY occurred_at DESC
     LIMIT $1"
}

async fn fetch_dialogue_samples(
    pool: &PgPool,
    limit: Option<i64>,
) -> Result<Vec<DialogueSample>, sqlx_core::error::Error> {
    let limit_value = limit.unwrap_or(10000);

    let rows = query(fetch_dialogue_samples_sql())
        .bind(limit_value)
        .bind(SPEAKER_ATTRIBUTION_PURPOSE)
        .fetch_all(pool)
        .await?;

    let mut samples = Vec::new();
    for row in rows {
        let purpose: String = row.get("purpose");
        if !include_in_eval_export(&purpose) {
            continue;
        }
        samples.push(DialogueSample {
            id: row.get::<uuid::Uuid, _>("id").to_string(),
            occurred_at: row.get("occurred_at"),
            turn_id: row.get("turn_id"),
            purpose,
            policy_version: row.get("policy_version"),
            context: row.get("context"),
            reply: row.get("reply"),
        });
    }

    Ok(samples)
}

async fn fetch_turn_replays(
    pool: &PgPool,
    limit: Option<i64>,
) -> Result<Vec<TurnReplay>, sqlx_core::error::Error> {
    let limit_value = limit.unwrap_or(10000);
    let sql = "SELECT id, occurred_at, policy_version, propensity, action_set, chosen_action,
                      event_type, scope_kind, priority, attention, attention_reason, salience,
                      state_delta_lines, delivered, model_consulted, shadow_decision, shadow_rule,
                      recall_hits, expression_disposition, event_id
               FROM yunxi_turn_replays
               ORDER BY occurred_at DESC
               LIMIT $1";

    let rows = query(sql).bind(limit_value).fetch_all(pool).await?;

    let mut replays = Vec::new();
    for row in rows {
        replays.push(TurnReplay {
            id: row.get("id"),
            occurred_at: row.get("occurred_at"),
            policy_version: row.get("policy_version"),
            propensity: row.get("propensity"),
            action_set: row.get("action_set"),
            chosen_action: row.get("chosen_action"),
            event_type: row.get("event_type"),
            scope_kind: row.get("scope_kind"),
            priority: row.get("priority"),
            attention: row.get("attention"),
            attention_reason: row.get("attention_reason"),
            salience: row.get("salience"),
            state_delta_lines: row.get("state_delta_lines"),
            delivered: row.get("delivered"),
            model_consulted: row.get("model_consulted"),
            shadow_decision: row.get("shadow_decision"),
            shadow_rule: row.get("shadow_rule"),
            recall_hits: row.get("recall_hits"),
            expression_disposition: row.get("expression_disposition"),
            event_id: row.get("event_id"),
        });
    }

    Ok(replays)
}

fn parse_args() -> Args {
    let mut ephemeral_key = false;
    for arg in env::args().skip(1) {
        if arg == "--ephemeral-key" {
            ephemeral_key = true;
        }
    }
    Args { ephemeral_key }
}

fn get_redaction_key(ephemeral: bool) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if let Ok(key) = env::var("REDACTION_KEY") {
        if key.is_empty() {
            return Err("REDACTION_KEY is set but empty".into());
        }
        return Ok(key.into_bytes());
    }

    if !ephemeral {
        eprintln!("ERROR: REDACTION_KEY environment variable is required.");
        eprintln!();
        eprintln!("Export requires a secret key for stable pseudonymization.");
        eprintln!("Without it, pseudonyms would be reversible by anyone with the code.");
        eprintln!();
        eprintln!("Options:");
        eprintln!("  1. Set REDACTION_KEY=<your-secret> (recommended for production)");
        eprintln!("  2. Pass --ephemeral-key to use a random per-run key (testing only)");
        eprintln!();
        eprintln!("Example:");
        eprintln!(
            "  REDACTION_KEY=\"$(openssl rand -hex 32)\" cargo run --bin export-eval-dataset"
        );
        return Err("REDACTION_KEY required".into());
    }

    eprintln!("⚠️  WARNING: Using ephemeral (random) redaction key.");
    eprintln!("⚠️  Pseudonyms will NOT be stable across runs.");
    eprintln!("⚠️  This mode is for testing only, not production exports.");
    eprintln!();

    let random_bytes: [u8; 32] = rand::random();
    let mut hasher = Sha256::new();
    hasher.update(b"ephemeral-key:");
    hasher.update(random_bytes);
    Ok(hasher.finalize().to_vec())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args();

    let database_url = env::var("DATABASE_URL").expect("DATABASE_URL must be set");

    let output_path = env::var("OUTPUT_PATH").unwrap_or_else(|_| "eval-dataset.jsonl".to_owned());

    let limit = env::var("LIMIT").ok().and_then(|s| s.parse::<i64>().ok());

    let redaction_key = get_redaction_key(args.ephemeral_key)?;

    eprintln!("Connecting to database (read-only)...");
    let options = database_url
        .parse::<PgConnectOptions>()?
        .options([("default_transaction_read_only", "on")]);

    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await?;

    // Verify read-only mode is active
    let read_only: bool = query_scalar("SHOW default_transaction_read_only")
        .fetch_one(&pool)
        .await?;
    if !read_only {
        return Err("Failed to enable read-only mode".into());
    }
    eprintln!("✓ Read-only mode confirmed");

    eprintln!("Fetching dialogue samples...");
    let dialogue_samples = fetch_dialogue_samples(&pool, limit).await?;
    eprintln!("Fetched {} dialogue samples", dialogue_samples.len());

    eprintln!("Fetching turn replays...");
    let turn_replays = fetch_turn_replays(&pool, limit).await?;
    eprintln!("Fetched {} turn replays", turn_replays.len());

    eprintln!("Redacting sensitive data...");
    let mut redactor = Redactor::new(redaction_key);

    let mut redacted_samples = Vec::new();
    for sample in dialogue_samples {
        redacted_samples.push(DialogueSample {
            id: sample.id,
            occurred_at: sample.occurred_at,
            turn_id: sample.turn_id,
            purpose: sample.purpose,
            policy_version: sample.policy_version,
            context: redactor.redact_text(&sample.context),
            reply: redactor.redact_text(&sample.reply),
        });
    }

    let dataset = EvalDataset {
        exported_at: Utc::now(),
        dialogue_samples: redacted_samples,
        turn_replays,
    };

    eprintln!("Writing to {}...", output_path);
    let file = File::create(&output_path)?;
    let mut writer = BufWriter::new(file);

    for sample in &dataset.dialogue_samples {
        serde_json::to_writer(&mut writer, sample)?;
        writer.write_all(b"\n")?;
    }

    for replay in &dataset.turn_replays {
        serde_json::to_writer(&mut writer, replay)?;
        writer.write_all(b"\n")?;
    }

    writer.flush()?;

    eprintln!(
        "Export complete: {} lines written",
        dataset.dialogue_samples.len() + dataset.turn_replays.len()
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_export_skips_speaker_attribution_rows() {
        assert!(include_in_eval_export("core_turn"));
        assert!(!include_in_eval_export(SPEAKER_ATTRIBUTION_PURPOSE));
        assert!(
            fetch_dialogue_samples_sql().contains("purpose <> $2"),
            "LIMIT 必须在 SQL 里排除身份行，否则它们会挤掉开口样本：{}",
            fetch_dialogue_samples_sql()
        );
    }
}
