//! 导出 neuro 训练数据集：PostgreSQL (只读) → JSONL。
//!
//! 只读事务，数值特征 + 标签，无文本/用户 ID。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx_core::row::Row;
use sqlx_postgres::PgPool;
use std::io::Write;
use std::path::PathBuf;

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

/// 导出行：纯数值特征 + 标签，无 PII。
#[derive(Debug, Serialize, Deserialize)]
pub struct ExportRow {
    pub propensity: f32,
    pub salience: f32,
    pub attention: String,
    pub priority: String,
    pub scope_kind: String,
    pub event_type: String,
    pub state_delta_lines: i32,
    pub action_results: i32,
    pub label_speak: bool,
    pub label_delivered: bool,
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

#[tokio::main]
async fn main() {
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
    use sqlx_core::executor::Executor;
    use sqlx_postgres::PgPoolOptions;

    eprintln!("[INFO] 连接数据库...");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&args.database_url)
        .await?;

    std::fs::create_dir_all(&args.output_dir)?;

    // 导出训练集
    let train_path = args.output_dir.join("train.jsonl");
    eprintln!("[INFO] 导出训练集 → {:?}", train_path);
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
    eprintln!("[INFO] 训练集: {} 行", train_count);

    // 导出验证集
    let val_path = args.output_dir.join("val.jsonl");
    eprintln!("[INFO] 导出验证集 → {:?}", val_path);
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
    eprintln!("[INFO] 验证集: {} 行", val_count);

    eprintln!("[SUCCESS] 导出完成");
    eprintln!("  训练集: {:?} ({} 行)", train_path, train_count);
    eprintln!("  验证集: {:?} ({} 行)", val_path, val_count);

    Ok(())
}

async fn export_to_jsonl(
    pool: &PgPool,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    policy_prefix: Option<&str>,
    limit: Option<usize>,
    mut writer: impl Write,
) -> Result<usize, Box<dyn std::error::Error>> {
    // 设置只读事务
    let mut tx = pool.begin().await?;
    tx.execute("SET TRANSACTION READ ONLY").await?;

    let mut query = String::from(
        "SELECT 
            propensity, salience, attention, priority, scope_kind, event_type,
            state_delta_lines, action_results, chosen_action, delivered
        FROM yunxi_turn_replays
        WHERE replayed_at >= $1 AND replayed_at < $2",
    );

    if policy_prefix.is_some() {
        query.push_str(" AND policy_version LIKE $3");
    }
    query.push_str(" ORDER BY replayed_at");
    if let Some(n) = limit {
        query.push_str(&format!(" LIMIT {n}"));
    }

    let rows = if let Some(prefix) = policy_prefix {
        let pattern = format!("{prefix}%");
        tx.fetch_all(
            sqlx_core::query::query(&query)
                .bind(start)
                .bind(end)
                .bind(pattern),
        )
        .await?
    } else {
        tx.fetch_all(sqlx_core::query::query(&query).bind(start).bind(end))
            .await?
    };

    tx.commit().await?;

    let mut count = 0;
    for row in rows {
        let propensity: f32 = row.try_get("propensity")?;
        let salience: f32 = row.try_get("salience")?;
        let attention: String = row.try_get("attention")?;
        let priority: String = row.try_get("priority")?;
        let scope_kind: String = row.try_get("scope_kind")?;
        let event_type: String = row.try_get("event_type")?;
        let state_delta_lines: i32 = row.try_get("state_delta_lines")?;
        let action_results: i32 = row.try_get("action_results")?;
        let chosen_action: String = row.try_get("chosen_action")?;
        let delivered: bool = row.try_get("delivered")?;

        let export_row = ExportRow {
            propensity,
            salience,
            attention,
            priority,
            scope_kind,
            event_type,
            state_delta_lines,
            action_results,
            label_speak: chosen_action == "speak",
            label_delivered: delivered,
        };

        serde_json::to_writer(&mut writer, &export_row)?;
        writeln!(&mut writer)?;
        count += 1;
    }

    Ok(count)
}
