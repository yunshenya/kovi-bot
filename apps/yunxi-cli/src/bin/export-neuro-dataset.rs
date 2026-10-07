//! 导出 neuro 训练数据集：PostgreSQL (只读) → JSONL。
//!
//! 只读事务，决策前数值特征 + 规则标签，无文本/用户 ID。
//! 列名与类型对齐生产表 `yunxi_turn_replays`：`occurred_at`（不是
//! `replayed_at`），`salience` / `state_delta_lines` 为 SMALLINT。
//! `state_delta_lines` 仍写入 JSONL 便于审计，但 replay-v3 特征不再使用它
//! （落库值是整轮合计，含开口之后的迁移）。

use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use sqlx_core::{query::query, row::Row};
use std::io::Write;
use std::path::PathBuf;
use tracing::{info, warn};

#[derive(Debug)]
struct Args {
    database_url: String,
    train_start: DateTime<Utc>,
    train_end: DateTime<Utc>,
    val_start: DateTime<Utc>,
    val_end: DateTime<Utc>,
    output_dir: PathBuf,
    policy_prefix: Option<String>,
    limit: Option<usize>,
}

/// 导出行：决策前特征 + 规则标签，无 PII，无动作结果。
#[derive(Debug, Serialize, Deserialize)]
pub struct ExportRow {
    pub occurred_at: DateTime<Utc>,
    pub salience: i16,
    pub attention: String,
    pub priority: String,
    pub scope_kind: String,
    pub event_type: String,
    pub state_delta_lines: i16,
    pub hour_of_day: u8,
    pub label_speak: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut database_url = None;
    let mut train_start = None;
    let mut train_end = None;
    let mut val_start = None;
    let mut val_end = None;
    let mut output_dir = None;
    let mut policy_prefix = None;
    let mut limit = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--database-url" => database_url = args.next(),
            "--train-start" => train_start = args.next(),
            "--train-end" => train_end = args.next(),
            "--val-start" => val_start = args.next(),
            "--val-end" => val_end = args.next(),
            "--output-dir" => output_dir = args.next(),
            "--policy-prefix" => policy_prefix = args.next(),
            "--limit" => limit = args.next().and_then(|s| s.parse().ok()),
            "--help" => {
                eprintln!(
                    "用法: export-neuro-dataset [选项]

选项:
  --database-url URL          PostgreSQL 连接串（或环境变量 DATABASE_URL）
  --train-start DATETIME      训练集起始时间（ISO 8601）
  --train-end DATETIME        训练集结束时间
  --val-start DATETIME        验证集起始时间
  --val-end DATETIME          验证集结束时间
  --output-dir DIR            输出目录
  --policy-prefix PREFIX      只导出特定 policy_version 前缀（可选）
  --limit N                   最大行数限制（可选）
  --help                      显示此帮助
"
                );
                std::process::exit(0);
            }
            _ => return Err(format!("未知参数: {arg}")),
        }
    }

    let database_url = database_url
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .ok_or_else(|| "缺少 --database-url 或环境变量 DATABASE_URL".to_string())?;

    Ok(Args {
        database_url,
        train_start: train_start
            .ok_or("缺少 --train-start")?
            .parse()
            .map_err(|e| format!("解析 train-start 失败: {e}"))?,
        train_end: train_end
            .ok_or("缺少 --train-end")?
            .parse()
            .map_err(|e| format!("解析 train-end 失败: {e}"))?,
        val_start: val_start
            .ok_or("缺少 --val-start")?
            .parse()
            .map_err(|e| format!("解析 val-start 失败: {e}"))?,
        val_end: val_end
            .ok_or("缺少 --val-end")?
            .parse()
            .map_err(|e| format!("解析 val-end 失败: {e}"))?,
        output_dir: output_dir.ok_or("缺少 --output-dir")?.into(),
        policy_prefix,
        limit,
    })
}

fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    init_tracing();
    let args = match parse_args() {
        Ok(args) => args,
        Err(e) => {
            eprintln!("错误: {e}");
            eprintln!("使用 --help 查看帮助");
            std::process::exit(1);
        }
    };

    if let Err(e) = run(args).await {
        eprintln!("导出失败: {e}");
        std::process::exit(1);
    }
}

async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    info!("connecting to database (read-only)");
    let pool = sqlx_postgres::PgPool::connect(&args.database_url).await?;

    std::fs::create_dir_all(&args.output_dir)?;

    let train_path = args.output_dir.join("train.jsonl");
    info!(path = %train_path.display(), "exporting train split");
    let train_file = std::fs::File::create(&train_path)?;
    let train_count = export_to_jsonl(
        &pool,
        args.train_start,
        args.train_end,
        args.policy_prefix.as_deref(),
        args.limit,
        train_file,
    )
    .await?;
    info!(rows = train_count, "train split written");

    let val_path = args.output_dir.join("val.jsonl");
    info!(path = %val_path.display(), "exporting val split");
    let val_file = std::fs::File::create(&val_path)?;
    let val_count = export_to_jsonl(
        &pool,
        args.val_start,
        args.val_end,
        args.policy_prefix.as_deref(),
        args.limit,
        val_file,
    )
    .await?;
    info!(rows = val_count, "val split written");

    if val_count == 0 {
        warn!("validation split is empty");
    }

    eprintln!("[SUCCESS] 导出完成");
    eprintln!("  训练集: {:?} ({} 行)", train_path, train_count);
    eprintln!("  验证集: {:?} ({} 行)", val_path, val_count);

    Ok(())
}

async fn export_to_jsonl(
    pool: &sqlx_postgres::PgPool,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    policy_prefix: Option<&str>,
    limit: Option<usize>,
    mut writer: impl Write,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut tx = pool.begin().await?;
    query("SET TRANSACTION READ ONLY").execute(&mut *tx).await?;

    // Production columns only. `replayed_at` does not exist; SMALLINT
    // columns must be decoded as i16.
    let mut sql = String::from(
        "SELECT 
            occurred_at, salience, attention, priority, scope_kind, event_type,
            state_delta_lines, chosen_action
        FROM yunxi_turn_replays
        WHERE occurred_at >= $1 AND occurred_at < $2",
    );

    if policy_prefix.is_some() {
        sql.push_str(" AND policy_version LIKE $3");
    }
    sql.push_str(" ORDER BY occurred_at");
    if let Some(n) = limit {
        sql.push_str(&format!(" LIMIT {n}"));
    }

    let rows = if let Some(prefix) = policy_prefix {
        let pattern = format!("{prefix}%");
        query(&sql)
            .bind(start)
            .bind(end)
            .bind(pattern)
            .fetch_all(&mut *tx)
            .await?
    } else {
        query(&sql)
            .bind(start)
            .bind(end)
            .fetch_all(&mut *tx)
            .await?
    };

    tx.commit().await?;

    let mut count = 0;
    for row in rows {
        let occurred_at: DateTime<Utc> = row.try_get("occurred_at")?;
        let salience: i16 = row.try_get("salience")?;
        let attention: String = row.try_get("attention")?;
        let priority: String = row.try_get("priority")?;
        let scope_kind: String = row.try_get("scope_kind")?;
        let event_type: String = row.try_get("event_type")?;
        let state_delta_lines: i16 = row.try_get("state_delta_lines")?;
        let chosen_action: String = row.try_get("chosen_action")?;

        let export_row = ExportRow {
            occurred_at,
            salience,
            attention,
            priority,
            scope_kind,
            event_type,
            state_delta_lines,
            hour_of_day: u8::try_from(occurred_at.hour()).unwrap_or(0),
            label_speak: chosen_action == "speak",
        };

        serde_json::to_writer(&mut writer, &export_row)?;
        writeln!(&mut writer)?;
        count += 1;
    }

    Ok(count)
}
