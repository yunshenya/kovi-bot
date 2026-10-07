//! 评估 neuro 回合决策头 vs 基线。

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

/// 导出行（与 export-neuro-dataset 产出格式匹配）。
#[derive(Debug, serde::Deserialize)]
#[allow(dead_code)] // Not all fields used in simple eval
struct ExportRow {
    propensity: f32,
    salience: f32,
    attention: String,
    priority: String,
    scope_kind: String,
    event_type: String,
    state_delta_lines: i32,
    action_results: i32,
    label_speak: bool,
    label_delivered: bool,
    #[serde(default)]
    mentioned_bot: Option<bool>,
    #[serde(default)]
    reply_to_bot: Option<bool>,
    #[serde(default)]
    is_private: Option<bool>,
    #[serde(default)]
    secs_since_bot_spoke: Option<i32>,
    #[serde(default)]
    secs_since_last_inbound: Option<i32>,
    #[serde(default)]
    burst_len: Option<i16>,
    #[serde(default)]
    group_activity_1m: Option<i16>,
    #[serde(default)]
    msg_chars: Option<i16>,
    #[serde(default)]
    has_question: Option<bool>,
    #[serde(default)]
    pre_state_delta_lines: Option<i16>,
    #[serde(default)]
    turngate_score: Option<f32>,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 || args.contains(&"--help".to_string()) {
        eprintln!(
            "用法: {} <模型文件> <测试 JSONL>

评估模型并与 propensity 基线对比。
",
            args.first()
                .map(|s| s.as_str())
                .unwrap_or("eval-turn-decision")
        );
        std::process::exit(if args.contains(&"--help".to_string()) {
            0
        } else {
            1
        });
    }

    let model_path = PathBuf::from(&args[1]);
    let test_jsonl = PathBuf::from(&args[2]);

    if let Err(e) = run(&model_path, &test_jsonl) {
        eprintln!("评估失败: {e}");
        std::process::exit(1);
    }
}

fn run(
    _model_path: &std::path::Path,
    test_jsonl: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    eprintln!("[INFO] 加载测试数据: {:?}", test_jsonl);
    let test_data = load_jsonl(test_jsonl)?;
    eprintln!("[INFO] 测试集: {} 行", test_data.len());

    // TODO: 实现完整的模型加载（当前简化版只有head权重）
    eprintln!("[WARN] 模型加载未完整实现，使用占位评估");

    // 基线评估
    eprintln!("[INFO] 评估基线（propensity >= 0.5）...");
    let baseline = evaluate_baseline(&test_data);

    eprintln!("\n基线指标:");
    eprintln!("  Precision: {:.3}", baseline.0);
    eprintln!("  Recall: {:.3}", baseline.1);
    eprintln!("  F1: {:.3}", baseline.2);

    Ok(())
}

fn load_jsonl(path: &std::path::Path) -> Result<Vec<ExportRow>, Box<dyn std::error::Error>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut rows = Vec::new();

    for (i, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let row: ExportRow =
            serde_json::from_str(&line).map_err(|e| format!("解析第 {} 行失败: {}", i + 1, e))?;
        rows.push(row);
    }

    Ok(rows)
}

fn evaluate_baseline(data: &[ExportRow]) -> (f32, f32, f32) {
    let mut tp = 0;
    let mut fp = 0;
    let mut fn_count = 0;

    for row in data {
        let pred = row.propensity >= 0.5;
        let truth = row.label_speak;

        match (pred, truth) {
            (true, true) => tp += 1,
            (true, false) => fp += 1,
            (false, true) => fn_count += 1,
            _ => {}
        }
    }

    let precision = if tp + fp > 0 {
        tp as f32 / (tp + fp) as f32
    } else {
        0.0
    };
    let recall = if tp + fn_count > 0 {
        tp as f32 / (tp + fn_count) as f32
    } else {
        0.0
    };
    let f1 = if precision + recall > 0.0 {
        2.0 * precision * recall / (precision + recall)
    } else {
        0.0
    };

    (precision, recall, f1)
}
