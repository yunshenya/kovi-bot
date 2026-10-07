//! 训练 neuro 回合决策头。
//!
//! 从 JSONL 读取 → 训练 → 评估 vs 基线 → 写入权重（拒绝不达标模型）。

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

/// 导出行（与 export-neuro-dataset 产出格式匹配）。
#[derive(Debug, serde::Deserialize)]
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

#[derive(Debug)]
struct Args {
    train_jsonl: PathBuf,
    val_jsonl: PathBuf,
    output: PathBuf,
    seed: u64,
    epochs: usize,
    learning_rate: f32,
    hidden_size: usize,
    encoder_dim: usize,
    force: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut train_jsonl = None;
    let mut val_jsonl = None;
    let mut output = None;
    let mut seed = 42;
    let mut epochs = 100;
    let mut learning_rate = 0.01;
    let mut hidden_size = 16;
    let mut encoder_dim = 16;
    let mut force = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--train-jsonl" => train_jsonl = args.next().map(PathBuf::from),
            "--val-jsonl" => val_jsonl = args.next().map(PathBuf::from),
            "--output" => output = args.next().map(PathBuf::from),
            "--seed" => seed = args.next().and_then(|s| s.parse().ok()).unwrap_or(42),
            "--epochs" => epochs = args.next().and_then(|s| s.parse().ok()).unwrap_or(100),
            "--learning-rate" => {
                learning_rate = args.next().and_then(|s| s.parse().ok()).unwrap_or(0.01)
            }
            "--hidden-size" => hidden_size = args.next().and_then(|s| s.parse().ok()).unwrap_or(16),
            "--encoder-dim" => encoder_dim = args.next().and_then(|s| s.parse().ok()).unwrap_or(16),
            "--force" => force = true,
            "--help" => {
                eprintln!(
                    "用法: train-turn-decision [选项]

选项:
  --train-jsonl FILE          训练集 JSONL 文件
  --val-jsonl FILE            验证集 JSONL 文件
  --output FILE               输出权重文件
  --seed N                    随机种子（默认 42）
  --epochs N                  训练轮数（默认 100）
  --learning-rate F           学习率（默认 0.01）
  --hidden-size N             隐藏层大小（默认 16）
  --encoder-dim N             编码器输出维度（默认 16）
  --force                     强制写入，即使未超过基线
  --help                      显示此帮助
"
                );
                std::process::exit(0);
            }
            _ => return Err(format!("未知参数: {arg}")),
        }
    }

    Ok(Args {
        train_jsonl: train_jsonl.ok_or("缺少 --train-jsonl")?,
        val_jsonl: val_jsonl.ok_or("缺少 --val-jsonl")?,
        output: output.ok_or("缺少 --output")?,
        seed,
        epochs,
        learning_rate,
        hidden_size,
        encoder_dim,
        force,
    })
}

fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(e) => {
            eprintln!("错误: {e}");
            eprintln!("使用 --help 查看帮助");
            std::process::exit(1);
        }
    };

    if let Err(e) = run(args) {
        eprintln!("训练失败: {e}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    use yunxi_neuro::{
        EncoderConfig, FeatureSchema, FocalLossConfig, SharedEncoder, TrainingConfig,
        TurnDecisionConfig, TurnDecisionHead, TurnFeatures, extract_features_from_replay,
    };

    eprintln!("[INFO] 加载训练数据: {:?}", args.train_jsonl);
    let train_data = load_jsonl(&args.train_jsonl)?;
    eprintln!("[INFO] 训练集: {} 行", train_data.len());

    eprintln!("[INFO] 加载验证数据: {:?}", args.val_jsonl);
    let val_data = load_jsonl(&args.val_jsonl)?;
    eprintln!("[INFO] 验证集: {} 行", val_data.len());

    // 提取特征
    eprintln!("[INFO] 提取特征...");
    let train_features: Vec<TurnFeatures> = train_data
        .iter()
        .map(export_row_to_replay_row)
        .map(|row| extract_features_from_replay(&row))
        .collect();

    let val_features: Vec<TurnFeatures> = val_data
        .iter()
        .map(export_row_to_replay_row)
        .map(|row| extract_features_from_replay(&row))
        .collect();

    let schema = FeatureSchema::current();
    eprintln!("[INFO] 特征维度: {}", schema.feature_count());
    eprintln!("[INFO] 特征版本: {}", schema.version);
    eprintln!("[INFO] Schema hash: {}", schema.schema_hash);

    // 统计类别分布
    let train_speak_count = train_features.iter().filter(|f| f.label > 0.5).count();
    let train_speak_rate = train_speak_count as f32 / train_features.len() as f32;
    eprintln!(
        "[INFO] 训练集 speak 比例: {:.2}% ({} / {})",
        train_speak_rate * 100.0,
        train_speak_count,
        train_features.len()
    );

    // 创建编码器和头
    eprintln!("[INFO] 初始化模型 (seed={})", args.seed);
    let encoder_config = EncoderConfig {
        hidden_size: args.hidden_size,
        output_dim: args.encoder_dim,
    };
    let encoder = SharedEncoder::new(schema.feature_count(), encoder_config, args.seed);

    let turn_config = TurnDecisionConfig {
        hidden_size: args.hidden_size,
        speak_threshold: 0.5,
        proactive_threshold: 0.6,
    };
    let mut head = TurnDecisionHead::new(args.encoder_dim, turn_config, args.seed + 1);

    // 训练配置（类别权重 = 1/speak_rate）
    let class_weight = 1.0 / train_speak_rate.max(0.01);
    let training_config = TrainingConfig {
        learning_rate: args.learning_rate,
        l2_lambda: 0.0001,
        epochs: args.epochs,
        batch_size: 32,
        class_weight_positive: class_weight,
        focal_loss: Some(FocalLossConfig::default()),
    };

    eprintln!("[INFO] 训练配置:");
    eprintln!("  epochs: {}", training_config.epochs);
    eprintln!("  learning_rate: {}", training_config.learning_rate);
    eprintln!("  class_weight: {:.1}", class_weight);
    eprintln!(
        "  focal_loss: gamma={}, alpha={}",
        training_config.focal_loss.as_ref().unwrap().gamma,
        training_config.focal_loss.as_ref().unwrap().alpha
    );

    // 简化训练：只训练 speak 任务（其他任务需要额外标注）
    eprintln!("[INFO] 训练中...");
    let mut rng = yunxi_neuro::Rng::new(args.seed);

    // 先编码所有训练数据
    let x_train: Vec<Vec<f32>> = train_features
        .iter()
        .map(|f| encoder.encode(&f.features))
        .collect();
    let y_train: Vec<f32> = train_features.iter().map(|f| f.label).collect();

    for epoch in 0..training_config.epochs {
        let (loss, acc) = head.train_subtask(
            yunxi_neuro::TurnSubtask::Speak,
            &x_train,
            &y_train,
            &training_config,
            &mut rng,
        );

        if epoch % 10 == 0 || epoch == training_config.epochs - 1 {
            eprintln!(
                "  epoch {}/{}: loss={:.4}, acc={:.3}",
                epoch + 1,
                training_config.epochs,
                loss,
                acc
            );
        }
    }

    // 评估
    eprintln!("[INFO] 评估验证集...");
    let x_val: Vec<Vec<f32>> = val_features
        .iter()
        .map(|f| encoder.encode(&f.features))
        .collect();
    let y_val: Vec<f32> = val_features.iter().map(|f| f.label).collect();

    let metrics = evaluate_speak(&head, &x_val, &y_val);
    eprintln!("[INFO] 验证集指标:");
    eprintln!("  Speak Precision: {:.3}", metrics.precision);
    eprintln!("  Speak Recall: {:.3}", metrics.recall);
    eprintln!("  Speak F1: {:.3}", metrics.f1);
    eprintln!("  Accuracy: {:.3}", metrics.accuracy);

    // 基线对比（propensity 阈值）
    eprintln!("[INFO] 计算基线（propensity >= 0.5）...");
    let baseline_metrics = evaluate_baseline(&val_data);
    eprintln!("[INFO] 基线指标:");
    eprintln!("  Speak Precision: {:.3}", baseline_metrics.precision);
    eprintln!("  Speak Recall: {:.3}", baseline_metrics.recall);
    eprintln!("  Speak F1: {:.3}", baseline_metrics.f1);

    // 判断是否超过基线
    if !commit_allowed(metrics.f1, baseline_metrics.f1, args.force) {
        eprintln!(
            "[ERROR] 模型 F1 ({:.3}) 未超过基线 ({:.3})",
            metrics.f1, baseline_metrics.f1
        );
        eprintln!("[ERROR] 拒绝写入模型。使用 --force 强制覆盖。");
        return Err("模型未达到基线要求".into());
    }

    if metrics.f1 <= baseline_metrics.f1 {
        eprintln!("[WARN] 模型未超过基线，但使用 --force 强制写入");
    }

    // 写入权重（完整模型：encoder + head + metadata）
    eprintln!("[INFO] 写入权重: {:?}", args.output);
    if let Some(parent) = args.output.parent() {
        std::fs::create_dir_all(parent)?;
    }

    yunxi_neuro::save_complete_model(&encoder, &head, &schema.schema_hash, &args.output)?;

    let file_size = std::fs::metadata(&args.output)?.len();

    eprintln!("[SUCCESS] 训练完成");
    eprintln!("  模型文件: {:?}", args.output);
    eprintln!("  权重大小: {} bytes", file_size);
    eprintln!(
        "  Speak F1: {:.3} (基线: {:.3})",
        metrics.f1, baseline_metrics.f1
    );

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

fn export_row_to_replay_row(row: &ExportRow) -> yunxi_neuro::TurnReplayRow {
    yunxi_neuro::TurnReplayRow {
        propensity: row.propensity,
        salience: row.salience as i16,
        attention: row.attention.clone(),
        priority: row.priority.clone(),
        scope_kind: row.scope_kind.clone(),
        event_type: row.event_type.clone(),
        state_delta_lines: row.state_delta_lines as i16,
        action_results: row.action_results,
        chosen_action: if row.label_speak {
            "speak".to_string()
        } else {
            "silent".to_string()
        },
        delivered: row.label_delivered,
        mentioned_bot: row.mentioned_bot,
        reply_to_bot: row.reply_to_bot,
        is_private: row.is_private,
        secs_since_bot_spoke: row.secs_since_bot_spoke,
        secs_since_last_inbound: row.secs_since_last_inbound,
        burst_len: row.burst_len,
        group_activity_1m: row.group_activity_1m,
        msg_chars: row.msg_chars,
        has_question: row.has_question,
        pre_state_delta_lines: row.pre_state_delta_lines,
        turngate_score: row.turngate_score,
    }
}

struct Metrics {
    precision: f32,
    recall: f32,
    f1: f32,
    accuracy: f32,
}

fn evaluate_speak(
    head: &yunxi_neuro::TurnDecisionHead,
    x_val: &[Vec<f32>],
    y_val: &[f32],
) -> Metrics {
    let mut tp = 0;
    let mut fp = 0;
    let mut tn = 0;
    let mut fn_count = 0;

    for (x, &y) in x_val.iter().zip(y_val) {
        let output = head.predict_structured(x);
        let pred = if output.speak_prob >= 0.5 { 1.0 } else { 0.0 };
        let truth = if y > 0.5 { 1.0 } else { 0.0 };

        match (pred > 0.5, truth > 0.5) {
            (true, true) => tp += 1,
            (true, false) => fp += 1,
            (false, false) => tn += 1,
            (false, true) => fn_count += 1,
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
    let accuracy = (tp + tn) as f32 / (tp + fp + tn + fn_count) as f32;

    Metrics {
        precision,
        recall,
        f1,
        accuracy,
    }
}

fn evaluate_baseline(data: &[ExportRow]) -> Metrics {
    let mut tp = 0;
    let mut fp = 0;
    let mut tn = 0;
    let mut fn_count = 0;

    for row in data {
        let pred = row.propensity >= 0.5;
        let truth = row.label_speak;

        match (pred, truth) {
            (true, true) => tp += 1,
            (true, false) => fp += 1,
            (false, false) => tn += 1,
            (false, true) => fn_count += 1,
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
    let accuracy = (tp + tn) as f32 / (tp + fp + tn + fn_count) as f32;

    Metrics {
        precision,
        recall,
        f1,
        accuracy,
    }
}

/// Write only when the model strictly beats the propensity baseline, unless `--force`.
fn commit_allowed(model_f1: f32, baseline_f1: f32, force: bool) -> bool {
    model_f1 > baseline_f1 || force
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use yunxi_neuro::generate_noisy_turn_rows;

    #[test]
    fn commit_gate_refuses_model_that_does_not_beat_baseline() {
        assert!(!commit_allowed(0.40, 0.50, false));
        assert!(!commit_allowed(0.50, 0.50, false));
        assert!(commit_allowed(0.51, 0.50, false));
        assert!(commit_allowed(0.10, 0.90, true));
    }

    fn unique_path(label: &str, ext: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "yunxi-train-{label}-{}-{nanos}.{ext}",
            std::process::id()
        ))
    }

    fn write_jsonl(path: &std::path::Path, rows: &[serde_json::Value]) {
        let mut file = File::create(path).expect("create jsonl");
        for row in rows {
            writeln!(file, "{row}").expect("write jsonl");
        }
    }

    fn perfect_propensity_rows(count: usize) -> Vec<serde_json::Value> {
        (0..count)
            .map(|i| {
                let speak = i % 2 == 0;
                serde_json::json!({
                    "propensity": if speak { 0.9 } else { 0.1 },
                    "salience": 50.0,
                    "attention": "attend",
                    "priority": "normal",
                    "scope_kind": "conversation",
                    "event_type": "message_received",
                    "state_delta_lines": 0,
                    "action_results": 0,
                    "label_speak": speak,
                    "label_delivered": speak,
                })
            })
            .collect()
    }

    fn uncorrelated_train_rows(count: usize) -> Vec<serde_json::Value> {
        (0..count)
            .map(|i| {
                serde_json::json!({
                    "propensity": (i % 10) as f32 / 10.0,
                    "salience": (i % 80) as f32,
                    "attention": if i % 2 == 0 { "attend" } else { "ignore" },
                    "priority": "normal",
                    "scope_kind": "conversation",
                    "event_type": "message_received",
                    "state_delta_lines": i % 3,
                    "action_results": i % 2,
                    "label_speak": i % 3 == 0,
                    "label_delivered": i % 3 == 0,
                })
            })
            .collect()
    }

    fn noisy_jsonl_rows(count: usize, seed: u64) -> Vec<serde_json::Value> {
        generate_noisy_turn_rows(count, seed)
            .into_iter()
            .map(|row| {
                let speak = row.delivered && row.chosen_action.contains("speak");
                serde_json::json!({
                    "propensity": row.propensity,
                    "salience": row.salience as f32,
                    "attention": row.attention,
                    "priority": row.priority,
                    "scope_kind": row.scope_kind,
                    "event_type": row.event_type,
                    "state_delta_lines": row.state_delta_lines,
                    "action_results": row.action_results,
                    "label_speak": speak,
                    "label_delivered": row.delivered,
                })
            })
            .collect()
    }

    #[test]
    fn train_refuses_to_write_when_model_does_not_beat_baseline() {
        let train_path = unique_path("gate-train", "jsonl");
        let val_path = unique_path("gate-val", "jsonl");
        let output_path = unique_path("gate-model", "bin");
        write_jsonl(&train_path, &uncorrelated_train_rows(80));
        // Val labels are a perfect function of propensity, so baseline F1 = 1.0
        // and a trained model cannot strictly beat it.
        write_jsonl(&val_path, &perfect_propensity_rows(40));

        let err = run(Args {
            train_jsonl: train_path.clone(),
            val_jsonl: val_path.clone(),
            output: output_path.clone(),
            seed: 42,
            epochs: 3,
            learning_rate: 0.01,
            hidden_size: 8,
            encoder_dim: 8,
            force: false,
        });
        let _ = std::fs::remove_file(&train_path);
        let _ = std::fs::remove_file(&val_path);
        let existed = output_path.exists();
        let _ = std::fs::remove_file(&output_path);

        assert!(
            err.is_err(),
            "gate must refuse a non-beating model: {err:?}"
        );
        assert!(
            !existed,
            "model file must not be written without --force when below baseline"
        );
    }

    #[test]
    fn train_writes_below_baseline_with_force() {
        let train_path = unique_path("force-train", "jsonl");
        let val_path = unique_path("force-val", "jsonl");
        let output_path = unique_path("force-model", "bin");
        write_jsonl(&train_path, &uncorrelated_train_rows(80));
        write_jsonl(&val_path, &perfect_propensity_rows(40));

        let result = run(Args {
            train_jsonl: train_path.clone(),
            val_jsonl: val_path.clone(),
            output: output_path.clone(),
            seed: 42,
            epochs: 3,
            learning_rate: 0.01,
            hidden_size: 8,
            encoder_dim: 8,
            force: true,
        });
        let existed = output_path.exists();
        let _ = std::fs::remove_file(&train_path);
        let _ = std::fs::remove_file(&val_path);
        let _ = std::fs::remove_file(&output_path);

        assert!(
            result.is_ok(),
            "--force must write even below baseline: {result:?}"
        );
        assert!(existed, "model file should exist after --force");
    }

    #[test]
    fn noisy_synthetic_baseline_is_not_perfect() {
        let rows = noisy_jsonl_rows(200, 42);
        let parsed: Vec<ExportRow> = rows
            .iter()
            .map(|row| serde_json::from_value(row.clone()).expect("export row"))
            .collect();
        let baseline = evaluate_baseline(&parsed);
        assert!(
            baseline.f1 < 0.95,
            "noisy synthetic data must not be trivially separable by propensity, F1={:.3}",
            baseline.f1
        );
    }
}
