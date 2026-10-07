//! 评估 neuro 回合决策头 vs 平凡特征基线。

use chrono::{DateTime, Utc};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use tracing::info;
use yunxi_neuro::{
    ClassMetrics, evaluate_binary, extract_features_from_replay, train_trivial_feature_baseline,
    wilson_interval,
};

#[derive(Debug, serde::Deserialize)]
struct ExportRow {
    occurred_at: DateTime<Utc>,
    salience: i16,
    attention: String,
    priority: String,
    scope_kind: String,
    event_type: String,
    state_delta_lines: i16,
    hour_of_day: u8,
    label_speak: bool,
}

fn main() {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 || args.contains(&"--help".to_string()) {
        eprintln!(
            "用法: {} <模型文件> <测试 JSONL>

评估模型并与 attention+event_type 平凡特征基线对比。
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
    model_path: &std::path::Path,
    test_jsonl: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    info!(path = %test_jsonl.display(), "loading eval jsonl");
    let test_data = load_jsonl(test_jsonl)?;
    info!(rows = test_data.len(), "eval rows");

    let rows: Vec<_> = test_data.iter().map(export_row_to_replay_row).collect();
    let positives = rows
        .iter()
        .filter(|row| row.chosen_action == "speak")
        .count();
    let time_range = test_data
        .iter()
        .map(|row| row.occurred_at)
        .min()
        .zip(test_data.iter().map(|row| row.occurred_at).max());
    eprintln!("[INFO] 正例: {positives} / {}", rows.len());
    if let Some((start, end)) = time_range {
        eprintln!(
            "[INFO] 时间范围: {} .. {}",
            start.format("%Y-%m-%d"),
            end.format("%Y-%m-%d")
        );
    }

    let baseline = train_trivial_feature_baseline(&rows, 80);
    let baseline_metrics = evaluate_binary(|row| baseline.predict_speak(row), &rows);
    print_metrics("平凡特征基线（attention + event_type）", &baseline_metrics);

    if !model_path.exists() {
        eprintln!(
            "[WARN] 模型文件不存在，只报告基线: {}",
            model_path.display()
        );
        return Ok(());
    }

    let schema = yunxi_neuro::FeatureSchema::current();
    let encoder_config = yunxi_neuro::EncoderConfig {
        hidden_size: 16,
        output_dim: 16,
    };
    let turn_config = yunxi_neuro::TurnDecisionConfig {
        hidden_size: 16,
        speak_threshold: 0.5,
        proactive_threshold: 0.6,
    };
    match yunxi_neuro::load_complete_model(
        model_path,
        &schema.schema_hash,
        schema.feature_count(),
        encoder_config,
        turn_config,
    ) {
        Ok((encoder, head)) => {
            let mut tp = 0;
            let mut fp = 0;
            let mut tn = 0;
            let mut fn_count = 0;
            for row in &rows {
                let features = extract_features_from_replay(row);
                let encoded = encoder.encode(&features.features);
                let pred = head.predict_structured(&encoded).speak_prob >= 0.5;
                let truth = row.chosen_action == "speak";
                match (pred, truth) {
                    (true, true) => tp += 1,
                    (true, false) => fp += 1,
                    (false, false) => tn += 1,
                    (false, true) => fn_count += 1,
                }
            }
            let model = ClassMetrics::from_counts(tp, fp, tn, fn_count);
            print_metrics("模型 vs 规则标签", &model);
        }
        Err(error) => {
            eprintln!("[WARN] 模型加载失败，只报告基线: {error}");
        }
    }

    Ok(())
}

fn print_metrics(title: &str, metrics: &ClassMetrics) {
    let (p_lo, p_hi) = wilson_interval(
        metrics.true_positives,
        metrics.true_positives + metrics.false_positives,
    );
    let (r_lo, r_hi) = wilson_interval(
        metrics.true_positives,
        metrics.true_positives + metrics.false_negatives,
    );
    eprintln!("{title}");
    eprintln!(
        "  positives={}  Accuracy={:.3}  P={:.3} [{:.3},{:.3}]  R={:.3} [{:.3},{:.3}]  F1={:.3}",
        metrics.positives(),
        metrics.accuracy,
        metrics.precision,
        p_lo,
        p_hi,
        metrics.recall,
        r_lo,
        r_hi,
        metrics.f1
    );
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
        rows.push(
            serde_json::from_str(&line).map_err(|e| format!("解析第 {} 行失败: {}", i + 1, e))?,
        );
    }
    Ok(rows)
}

fn export_row_to_replay_row(row: &ExportRow) -> yunxi_neuro::TurnReplayRow {
    yunxi_neuro::TurnReplayRow {
        salience: row.salience,
        attention: row.attention.clone(),
        priority: row.priority.clone(),
        scope_kind: row.scope_kind.clone(),
        event_type: row.event_type.clone(),
        state_delta_lines: row.state_delta_lines,
        chosen_action: if row.label_speak {
            "speak".to_string()
        } else {
            "silent".to_string()
        },
        hour_of_day: Some(row.hour_of_day),
    }
}
