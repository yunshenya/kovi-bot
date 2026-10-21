//! 训练 neuro 回合决策头。
//!
//! 从 JSONL 读取 → 训练（编码器可端到端）→ 与最强基线对比 → 写入权重。
//!
//! 标签是规则自己的 speak/silent 决策。闸门要求：
//! 1. 验证集 speak 正例不少于阈值（默认 50），否则拒绝（除非 --force）
//! 2. 模型 speak F1 严格超过最强基线（查找表 / 逻辑回归）
//! 3. 模型 PR-AUC 不低于最强基线的 PR-AUC
//!
//! 查找表与模型的决策阈值在训练集的 holdout 切片上调，不看验证集。

use chrono::{DateTime, Duration, Utc};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use tracing::{info, warn};
use yunxi_neuro::{
    ClassMetrics, LookupTableBaseline, TrivialFeatureBaseline, average_precision, evaluate_binary,
    evaluate_scores, reliability_table, resolve_window_days, split_holdout,
    train_lookup_table_baseline, train_trivial_feature_baseline, tune_binary_threshold,
    wilson_interval,
};

/// 导出行（与 export-neuro-dataset 产出格式匹配）。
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
    class_weight_positive: Option<f32>,
    min_val_positives: usize,
    window_days: Option<i64>,
    threshold_holdout: f32,
    no_encoder: bool,
    refit_full_train: bool,
    force: bool,
}

fn validate_encoder_dims(
    hidden_size: usize,
    encoder_dim: usize,
    no_encoder: bool,
) -> Result<(), String> {
    if !no_encoder && encoder_dim > hidden_size {
        return Err(format!(
            "--encoder-dim ({encoder_dim}) 不能大于 --hidden-size ({hidden_size})"
        ));
    }
    Ok(())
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
    let mut class_weight_positive = None;
    let mut min_val_positives = 50;
    let mut window_days = None;
    let mut threshold_holdout = 0.2;
    let mut no_encoder = false;
    let mut refit_full_train = true;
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
            "--class-weight-positive" => {
                let raw = args.next().ok_or("缺少 --class-weight-positive 值")?;
                if raw == "auto" {
                    class_weight_positive = None;
                } else {
                    class_weight_positive = Some(
                        raw.parse()
                            .map_err(|e| format!("解析 --class-weight-positive 失败: {e}"))?,
                    );
                }
            }
            "--min-val-positives" => {
                min_val_positives = args.next().and_then(|s| s.parse().ok()).unwrap_or(50)
            }
            "--window-days" => {
                let raw = args.next().ok_or("缺少 --window-days 值")?;
                if raw == "auto" {
                    window_days = None;
                } else {
                    window_days = Some(
                        raw.parse()
                            .map_err(|e| format!("解析 --window-days 失败: {e}"))?,
                    );
                }
            }
            "--threshold-holdout" => {
                threshold_holdout = args
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0.2f32)
                    .clamp(0.0, 0.5);
            }
            "--no-encoder" => no_encoder = true,
            "--no-refit" => refit_full_train = false,
            "--force" => force = true,
            "--help" => {
                eprintln!(
                    "用法: train-turn-decision [选项]

选项:
  --train-jsonl FILE              训练集 JSONL 文件
  --val-jsonl FILE                验证集 JSONL 文件
  --output FILE                   输出权重文件
  --seed N                        随机种子（默认 42）
  --epochs N                      训练轮数（默认 100）
  --learning-rate F               学习率（默认 0.01）
  --hidden-size N                 隐藏层大小（默认 16）
  --encoder-dim N                 编码器输出维度（默认 16；--no-encoder 时忽略）
  --no-encoder                    跳过编码器，头直接吃原始特征
  --class-weight-positive F|auto  speak 类别权重（默认 auto = 1/speak_rate）
  --min-val-positives N           验证集最少正例（默认 50）；不足则拒绝闸门
  --window-days N|auto            滚动窗口天数（默认 auto：跨度 <14 天用 1 天）
  --threshold-holdout F           从训练集尾部切 holdout 调阈值（默认 0.2）
  --no-refit                      只在 fit 切片上训练，不在全量 train 上重训
  --force                         强制写入（跳过基线与正例门槛）
  --help                          显示此帮助
"
                );
                std::process::exit(0);
            }
            _ => return Err(format!("未知参数: {arg}")),
        }
    }

    let args = Args {
        train_jsonl: train_jsonl.ok_or("缺少 --train-jsonl")?,
        val_jsonl: val_jsonl.ok_or("缺少 --val-jsonl")?,
        output: output.ok_or("缺少 --output")?,
        seed,
        epochs,
        learning_rate,
        hidden_size,
        encoder_dim,
        class_weight_positive,
        min_val_positives,
        window_days,
        threshold_holdout,
        no_encoder,
        refit_full_train,
        force,
    };
    validate_encoder_dims(args.hidden_size, args.encoder_dim, args.no_encoder)?;
    Ok(args)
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

fn main() {
    init_tracing();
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
        FeatureSchema, FocalLossConfig, TrainingConfig, TurnFeatures, extract_features_from_replay,
    };

    info!(path = %args.train_jsonl.display(), "loading train jsonl");
    let mut train_data = load_jsonl(&args.train_jsonl)?;
    train_data.sort_by_key(|row| row.occurred_at);
    info!(rows = train_data.len(), "train rows");

    info!(path = %args.val_jsonl.display(), "loading val jsonl");
    let val_data = load_jsonl(&args.val_jsonl)?;
    info!(rows = val_data.len(), "val rows");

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
    let train_rows: Vec<_> = train_data.iter().map(export_row_to_replay_row).collect();
    let val_rows: Vec<_> = val_data.iter().map(export_row_to_replay_row).collect();

    let schema = FeatureSchema::current();
    info!(
        dim = schema.feature_count(),
        version = %schema.version,
        hash = %schema.schema_hash,
        "feature schema"
    );

    let train_speak_count = train_features.iter().filter(|f| f.label > 0.5).count();
    let train_speak_rate = train_speak_count as f32 / train_features.len().max(1) as f32;
    info!(
        speak = train_speak_count,
        total = train_features.len(),
        rate = train_speak_rate,
        "train speak rate"
    );

    let val_speak_count = val_features.iter().filter(|f| f.label > 0.5).count();
    eprintln!(
        "[INFO] 验证集正例: {val_speak_count} / {} (门槛 {})",
        val_features.len(),
        args.min_val_positives
    );

    let (fit_rows, hold_rows) = split_holdout(&train_rows, args.threshold_holdout);
    let (fit_features, _hold_features) = split_holdout(&train_features, args.threshold_holdout);
    eprintln!(
        "[INFO] 阈值 holdout: fit={} holdout={} (frac={})",
        fit_rows.len(),
        hold_rows.len(),
        args.threshold_holdout
    );
    if args.no_encoder {
        eprintln!(
            "[INFO] 编码器: identity（--no-encoder，原始 {} 维特征）",
            schema.feature_count()
        );
    } else {
        eprintln!(
            "[INFO] 编码器: MLP 端到端训练 hidden={} encoder_dim={}",
            args.hidden_size, args.encoder_dim
        );
    }

    let class_weight = args
        .class_weight_positive
        .unwrap_or_else(|| 1.0 / train_speak_rate.max(0.01));
    let training_config = TrainingConfig {
        learning_rate: args.learning_rate,
        l2_lambda: 0.0001,
        epochs: args.epochs,
        batch_size: 32,
        class_weight_positive: class_weight,
        focal_loss: Some(FocalLossConfig::default()),
    };
    info!(
        epochs = training_config.epochs,
        learning_rate = training_config.learning_rate,
        class_weight,
        no_encoder = args.no_encoder,
        "training config"
    );

    let mut encoder = make_encoder(&args, schema.feature_count());
    let mut head = make_head(&args, encoder.output_dim());
    train_epochs(
        &mut encoder,
        &mut head,
        fit_features,
        &training_config,
        args.seed,
    );

    let mut lr = train_trivial_feature_baseline(fit_rows, 80);
    let mut lookup = train_lookup_table_baseline(fit_rows, 1.0);
    let model_threshold = tune_model_threshold(&encoder, &head, hold_rows);
    let lookup_threshold = tune_lookup_threshold(&lookup, hold_rows);
    let lr_threshold = tune_lr_threshold(&lr, hold_rows);
    lookup = lookup.with_threshold(lookup_threshold);
    lr = lr.with_threshold(lr_threshold);
    head.set_speak_threshold(model_threshold);

    if args.refit_full_train && !hold_rows.is_empty() {
        eprintln!("[INFO] 用调好的阈值在全量 train 上重训（基线同样重拟合）");
        encoder = make_encoder(&args, schema.feature_count());
        head = make_head(&args, encoder.output_dim());
        train_epochs(
            &mut encoder,
            &mut head,
            &train_features,
            &training_config,
            args.seed,
        );
        head.set_speak_threshold(model_threshold);
        lr = train_trivial_feature_baseline(&train_rows, 80).with_threshold(lr_threshold);
        lookup = train_lookup_table_baseline(&train_rows, 1.0).with_threshold(lookup_threshold);
    }

    eprintln!("[INFO] holdout 阈值: model={model_threshold:.2}  lookup={lookup_threshold:.2}");

    let val_model_scores = score_model(&encoder, &head, &val_rows);
    let val_labels: Vec<bool> = val_rows
        .iter()
        .map(|row| row.chosen_action == "speak")
        .collect();
    let metrics = evaluate_scores(&val_model_scores, &val_labels, model_threshold);
    let model_ap = average_precision(&val_model_scores, &val_labels);
    report_metrics("模型 vs 规则标签（模仿）", &metrics, Some(model_ap));

    let lr_scores: Vec<f32> = val_rows.iter().map(|row| lr.predict_proba(row)).collect();
    let lookup_scores: Vec<f32> = val_rows
        .iter()
        .map(|row| lookup.predict_proba(row))
        .collect();
    let lr_metrics = evaluate_binary(|row| lr.predict_speak(row), &val_rows);
    let lookup_metrics = evaluate_binary(|row| lookup.predict_speak(row), &val_rows);
    let lr_ap = average_precision(&lr_scores, &val_labels);
    let lookup_ap = average_precision(&lookup_scores, &val_labels);
    report_metrics(
        "逻辑回归基线（attention + event_type）",
        &lr_metrics,
        Some(lr_ap),
    );
    report_metrics(
        "查找表基线（attention × event_type × priority × scope，Laplace）",
        &lookup_metrics,
        Some(lookup_ap),
    );

    let strongest_f1 = lr_metrics.f1.max(lookup_metrics.f1);
    let strongest_ap = lr_ap.max(lookup_ap);
    let strongest_name = if lookup_metrics.f1 >= lr_metrics.f1 {
        "查找表"
    } else {
        "逻辑回归"
    };
    eprintln!("[INFO] 最强基线: {strongest_name}  F1={strongest_f1:.3}  PR-AUC={strongest_ap:.3}");

    print_reliability("模型", &val_model_scores, &val_labels);

    let window_days = resolve_window_from_val(&val_data, args.window_days);
    report_windows(
        &val_data,
        &val_rows,
        &head,
        &encoder,
        &lr,
        &lookup,
        model_threshold,
        window_days,
    );

    let gate = gate_decision(
        metrics.f1,
        strongest_f1,
        model_ap,
        strongest_ap,
        metrics.positives(),
        args.min_val_positives,
        args.force,
    );
    match gate {
        GateDecision::Allow => {}
        GateDecision::RefuseFewPositives { positives, minimum } => {
            warn!(positives, minimum, "validation positives below threshold");
            eprintln!(
                "[ERROR] 验证集正例 {positives} < {minimum}，闸门拒绝。时间切分在 2026-10-02 之后 speak 率骤降时尤其危险。使用 --force 强制覆盖。"
            );
            return Err("验证集正例不足，拒绝写入".into());
        }
        GateDecision::RefuseBelowBaseline {
            model_f1,
            baseline_f1,
        } => {
            eprintln!("[ERROR] 模型 F1 ({model_f1:.3}) 未超过最强基线 ({baseline_f1:.3})");
            eprintln!("[ERROR] 拒绝写入模型。使用 --force 强制覆盖。");
            return Err("模型未达到基线要求".into());
        }
        GateDecision::RefuseBelowPrAuc {
            model_ap,
            baseline_ap,
        } => {
            eprintln!("[ERROR] 模型 PR-AUC ({model_ap:.3}) 低于最强基线 ({baseline_ap:.3})");
            eprintln!("[ERROR] 拒绝写入模型。使用 --force 强制覆盖。");
            return Err("模型 PR-AUC 未达到基线要求".into());
        }
    }

    if args.force
        && (metrics.f1 <= strongest_f1
            || model_ap < strongest_ap
            || val_speak_count < args.min_val_positives)
    {
        warn!("--force writing a model that failed the training gate");
        eprintln!("[WARN] 未通过闸门，但使用 --force 强制写入");
    }

    if let Some(parent) = args.output.parent() {
        std::fs::create_dir_all(parent)?;
    }
    yunxi_neuro::save_complete_model(&encoder, &head, &schema.schema_hash, &args.output)?;
    let file_size = std::fs::metadata(&args.output)?.len();
    eprintln!("[SUCCESS] 训练完成");
    eprintln!("  模型文件: {:?}", args.output);
    eprintln!("  权重大小: {file_size} bytes");
    eprintln!(
        "  Speak F1: {:.3}  PR-AUC: {:.3}  (最强基线 F1: {:.3}  PR-AUC: {:.3})",
        metrics.f1, model_ap, strongest_f1, strongest_ap
    );

    Ok(())
}

fn make_encoder(args: &Args, feature_count: usize) -> yunxi_neuro::SharedEncoder {
    if args.no_encoder {
        yunxi_neuro::SharedEncoder::identity(feature_count)
    } else {
        yunxi_neuro::SharedEncoder::new(
            feature_count,
            yunxi_neuro::EncoderConfig {
                hidden_size: args.hidden_size,
                output_dim: args.encoder_dim,
            },
            args.seed,
        )
    }
}

fn make_head(args: &Args, input_dim: usize) -> yunxi_neuro::TurnDecisionHead {
    yunxi_neuro::TurnDecisionHead::new(
        input_dim,
        yunxi_neuro::TurnDecisionConfig {
            hidden_size: args.hidden_size,
            speak_threshold: 0.5,
            proactive_threshold: 0.6,
        },
        args.seed + 1,
    )
}

fn train_epochs(
    encoder: &mut yunxi_neuro::SharedEncoder,
    head: &mut yunxi_neuro::TurnDecisionHead,
    features: &[yunxi_neuro::TurnFeatures],
    training_config: &yunxi_neuro::TrainingConfig,
    seed: u64,
) {
    let x: Vec<Vec<f32>> = features.iter().map(|f| f.features.clone()).collect();
    let y: Vec<f32> = features.iter().map(|f| f.label).collect();
    let mut rng = yunxi_neuro::Rng::new(seed);
    for epoch in 0..training_config.epochs {
        let (loss, acc) =
            yunxi_neuro::train_speak_epoch(encoder, head, &x, &y, training_config, &mut rng);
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
}

fn score_model(
    encoder: &yunxi_neuro::SharedEncoder,
    head: &yunxi_neuro::TurnDecisionHead,
    rows: &[yunxi_neuro::TurnReplayRow],
) -> Vec<f32> {
    rows.iter()
        .map(|row| {
            let features = yunxi_neuro::extract_features_from_replay(row);
            let encoded = encoder.encode(&features.features);
            head.predict_structured(&encoded).speak_prob
        })
        .collect()
}

fn tune_model_threshold(
    encoder: &yunxi_neuro::SharedEncoder,
    head: &yunxi_neuro::TurnDecisionHead,
    hold_rows: &[yunxi_neuro::TurnReplayRow],
) -> f32 {
    if hold_rows.is_empty() {
        return 0.5;
    }
    let scores = score_model(encoder, head, hold_rows);
    let labels: Vec<bool> = hold_rows
        .iter()
        .map(|row| row.chosen_action == "speak")
        .collect();
    let (threshold, f1) =
        tune_binary_threshold(&scores, &labels, &yunxi_neuro::default_threshold_grid());
    eprintln!("[INFO] 模型 holdout 调阈值 → {threshold:.2} (F1={f1:.3})");
    threshold
}

fn tune_lr_threshold(lr: &TrivialFeatureBaseline, hold_rows: &[yunxi_neuro::TurnReplayRow]) -> f32 {
    if hold_rows.is_empty() {
        return lr.threshold();
    }
    let scores: Vec<f32> = hold_rows.iter().map(|row| lr.predict_proba(row)).collect();
    let labels: Vec<bool> = hold_rows
        .iter()
        .map(|row| row.chosen_action == "speak")
        .collect();
    let (threshold, f1) =
        tune_binary_threshold(&scores, &labels, &yunxi_neuro::default_threshold_grid());
    eprintln!("[INFO] 逻辑回归 holdout 调阈值 → {threshold:.2} (F1={f1:.3})");
    threshold
}

fn tune_lookup_threshold(
    lookup: &LookupTableBaseline,
    hold_rows: &[yunxi_neuro::TurnReplayRow],
) -> f32 {
    if hold_rows.is_empty() {
        return lookup.threshold();
    }
    let scores: Vec<f32> = hold_rows
        .iter()
        .map(|row| lookup.predict_proba(row))
        .collect();
    let labels: Vec<bool> = hold_rows
        .iter()
        .map(|row| row.chosen_action == "speak")
        .collect();
    let (threshold, f1) =
        tune_binary_threshold(&scores, &labels, &yunxi_neuro::default_threshold_grid());
    eprintln!("[INFO] 查找表 holdout 调阈值 → {threshold:.2} (F1={f1:.3})");
    threshold
}

fn report_metrics(title: &str, metrics: &ClassMetrics, pr_auc: Option<f32>) {
    let (p_lo, p_hi) = wilson_interval(
        metrics.true_positives,
        metrics.true_positives + metrics.false_positives,
    );
    let (r_lo, r_hi) = wilson_interval(
        metrics.true_positives,
        metrics.true_positives + metrics.false_negatives,
    );
    eprintln!("[INFO] {title}");
    eprintln!(
        "  positives={}  TP={} FP={} TN={} FN={}",
        metrics.positives(),
        metrics.true_positives,
        metrics.false_positives,
        metrics.true_negatives,
        metrics.false_negatives
    );
    match pr_auc {
        Some(ap) => eprintln!(
            "  Accuracy: {:.3}  Speak P: {:.3} [{:.3}, {:.3}]  R: {:.3} [{:.3}, {:.3}]  F1: {:.3}  PR-AUC: {:.3}",
            metrics.accuracy,
            metrics.precision,
            p_lo,
            p_hi,
            metrics.recall,
            r_lo,
            r_hi,
            metrics.f1,
            ap
        ),
        None => eprintln!(
            "  Accuracy: {:.3}  Speak P: {:.3} [{:.3}, {:.3}]  R: {:.3} [{:.3}, {:.3}]  F1: {:.3}",
            metrics.accuracy, metrics.precision, p_lo, p_hi, metrics.recall, r_lo, r_hi, metrics.f1
        ),
    }
}

fn print_reliability(title: &str, scores: &[f32], labels: &[bool]) {
    let table = reliability_table(scores, labels, 10);
    eprintln!("[INFO] {title} 校准可靠性表（10 桶）");
    for bin in table {
        eprintln!(
            "  [{:.1},{:.1}] n={} mean_p={:.3} mean_y={:.3}",
            bin.lo, bin.hi, bin.count, bin.mean_pred, bin.mean_label
        );
    }
}

fn resolve_window_from_val(val_data: &[ExportRow], requested: Option<i64>) -> i64 {
    if val_data.is_empty() {
        return requested.unwrap_or(1).max(1);
    }
    let min = val_data.iter().map(|row| row.occurred_at).min().unwrap();
    let max = val_data.iter().map(|row| row.occurred_at).max().unwrap();
    let days = resolve_window_days(max - min, requested);
    eprintln!(
        "[INFO] 滚动窗口: {} 天（验证跨度 {} .. {}）",
        days,
        min.format("%Y-%m-%d"),
        max.format("%Y-%m-%d")
    );
    days
}

#[allow(clippy::too_many_arguments)]
fn report_windows(
    val_data: &[ExportRow],
    val_rows: &[yunxi_neuro::TurnReplayRow],
    head: &yunxi_neuro::TurnDecisionHead,
    encoder: &yunxi_neuro::SharedEncoder,
    lr: &TrivialFeatureBaseline,
    lookup: &LookupTableBaseline,
    model_threshold: f32,
    window_days: i64,
) {
    if val_data.is_empty() {
        return;
    }
    let min = val_data.iter().map(|row| row.occurred_at).min().unwrap();
    let max = val_data.iter().map(|row| row.occurred_at).max().unwrap();
    let span = max - min;
    if span < Duration::days(1) {
        eprintln!("[INFO] 验证集时间跨度不足一天，跳过滚动窗口");
        return;
    }
    let step = Duration::days(window_days.max(1));
    let mut start = min;
    let mut index = 1;
    while start <= max {
        let end = start + step;
        let members: Vec<usize> = val_data
            .iter()
            .enumerate()
            .filter(|(_, row)| row.occurred_at >= start && row.occurred_at < end)
            .map(|(i, _)| i)
            .collect();
        if !members.is_empty() {
            let window_rows: Vec<_> = members.iter().map(|&i| val_rows[i].clone()).collect();
            let positives = window_rows
                .iter()
                .filter(|row| row.chosen_action == "speak")
                .count();
            let scores = score_model(encoder, head, &window_rows);
            let labels: Vec<bool> = window_rows
                .iter()
                .map(|row| row.chosen_action == "speak")
                .collect();
            let model = evaluate_scores(&scores, &labels, model_threshold);
            let lr_m = evaluate_binary(|row| lr.predict_speak(row), &window_rows);
            let lookup_m = evaluate_binary(|row| lookup.predict_speak(row), &window_rows);
            eprintln!(
                "[INFO] 窗口 {index} {} .. {}  n={} positives={}  model F1={:.3}  lr F1={:.3}  lookup F1={:.3}",
                start.format("%Y-%m-%d"),
                end.format("%Y-%m-%d"),
                members.len(),
                positives,
                model.f1,
                lr_m.f1,
                lookup_m.f1
            );
            if positives < 50 {
                warn!(
                    window = index,
                    positives, "rolling window has few speak positives"
                );
            }
        }
        start = end;
        index += 1;
    }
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
    export_columns(row).to_replay_row()
}

fn export_columns(row: &ExportRow) -> yunxi_neuro::ExportedTurnColumns {
    yunxi_neuro::ExportedTurnColumns {
        salience: row.salience,
        attention: row.attention.clone(),
        priority: row.priority.clone(),
        scope_kind: row.scope_kind.clone(),
        event_type: row.event_type.clone(),
        state_delta_lines: row.state_delta_lines,
        hour_of_day: row.hour_of_day,
        label_speak: row.label_speak,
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

#[derive(Debug, PartialEq)]
enum GateDecision {
    Allow,
    RefuseFewPositives { positives: usize, minimum: usize },
    RefuseBelowBaseline { model_f1: f32, baseline_f1: f32 },
    RefuseBelowPrAuc { model_ap: f32, baseline_ap: f32 },
}

fn gate_decision(
    model_f1: f32,
    baseline_f1: f32,
    model_ap: f32,
    baseline_ap: f32,
    val_positives: usize,
    min_val_positives: usize,
    force: bool,
) -> GateDecision {
    if force {
        return GateDecision::Allow;
    }
    if val_positives < min_val_positives {
        return GateDecision::RefuseFewPositives {
            positives: val_positives,
            minimum: min_val_positives,
        };
    }
    if model_f1 <= baseline_f1 {
        return GateDecision::RefuseBelowBaseline {
            model_f1,
            baseline_f1,
        };
    }
    if model_ap < baseline_ap {
        return GateDecision::RefuseBelowPrAuc {
            model_ap,
            baseline_ap,
        };
    }
    GateDecision::Allow
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::io::Write;
    use yunxi_neuro::generate_noisy_turn_rows;

    #[test]
    fn gate_requires_strongest_baseline_f1_and_pr_auc() {
        assert_eq!(
            gate_decision(0.40, 0.50, 0.80, 0.40, 80, 50, false),
            GateDecision::RefuseBelowBaseline {
                model_f1: 0.40,
                baseline_f1: 0.50,
            }
        );
        assert_eq!(
            gate_decision(0.50, 0.50, 0.80, 0.40, 80, 50, false),
            GateDecision::RefuseBelowBaseline {
                model_f1: 0.50,
                baseline_f1: 0.50,
            }
        );
        assert_eq!(
            gate_decision(0.51, 0.50, 0.40, 0.41, 80, 50, false),
            GateDecision::RefuseBelowPrAuc {
                model_ap: 0.40,
                baseline_ap: 0.41,
            }
        );
        assert_eq!(
            gate_decision(0.51, 0.50, 0.41, 0.41, 80, 50, false),
            GateDecision::Allow
        );
        assert_eq!(
            gate_decision(0.90, 0.10, 0.90, 0.10, 24, 50, false),
            GateDecision::RefuseFewPositives {
                positives: 24,
                minimum: 50,
            }
        );
        assert_eq!(
            gate_decision(0.10, 0.90, 0.10, 0.90, 10, 50, true),
            GateDecision::Allow
        );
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

    fn stamp(i: usize) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 20, 0, 0, 0).unwrap() + Duration::hours(i as i64)
    }

    fn attention_separable_rows(count: usize) -> Vec<serde_json::Value> {
        (0..count)
            .map(|i| {
                let speak = i % 2 == 0;
                serde_json::json!({
                    "occurred_at": stamp(i),
                    "salience": 50,
                    "attention": if speak { "must_handle" } else { "ignore" },
                    "priority": "normal",
                    "scope_kind": "conversation",
                    "event_type": if speak { "message_received" } else { "idle_tick" },
                    "state_delta_lines": 0,
                    "hour_of_day": 12,
                    "label_speak": speak,
                })
            })
            .collect()
    }

    fn uncorrelated_train_rows(count: usize) -> Vec<serde_json::Value> {
        (0..count)
            .map(|i| {
                serde_json::json!({
                    "occurred_at": stamp(i),
                    "salience": (i % 80) as i16,
                    "attention": if i % 2 == 0 { "attend" } else { "ignore" },
                    "priority": "normal",
                    "scope_kind": "conversation",
                    "event_type": "message_received",
                    "state_delta_lines": i % 3,
                    "hour_of_day": i % 24,
                    "label_speak": i % 3 == 0,
                })
            })
            .collect()
    }

    fn few_positive_rows(count: usize, positives: usize) -> Vec<serde_json::Value> {
        (0..count)
            .map(|i| {
                let speak = i < positives;
                serde_json::json!({
                    "occurred_at": stamp(i),
                    "salience": if speak { 90 } else { 10 },
                    "attention": if speak { "must_handle" } else { "ignore" },
                    "priority": "high",
                    "scope_kind": "conversation",
                    "event_type": "message_received",
                    "state_delta_lines": 1,
                    "hour_of_day": 10,
                    "label_speak": speak,
                })
            })
            .collect()
    }

    fn noisy_jsonl_rows(count: usize, seed: u64) -> Vec<serde_json::Value> {
        generate_noisy_turn_rows(count, seed)
            .into_iter()
            .enumerate()
            .map(|(i, row)| {
                serde_json::json!({
                    "occurred_at": stamp(i),
                    "salience": row.salience,
                    "attention": row.attention,
                    "priority": row.priority,
                    "scope_kind": row.scope_kind,
                    "event_type": row.event_type,
                    "state_delta_lines": row.state_delta_lines,
                    "hour_of_day": row.hour_of_day.unwrap_or(0),
                    "label_speak": row.chosen_action == "speak",
                })
            })
            .collect()
    }

    fn default_args(train: PathBuf, val: PathBuf, output: PathBuf, force: bool) -> Args {
        Args {
            train_jsonl: train,
            val_jsonl: val,
            output,
            seed: 42,
            epochs: 3,
            learning_rate: 0.01,
            hidden_size: 8,
            encoder_dim: 8,
            class_weight_positive: Some(1.0),
            min_val_positives: 50,
            window_days: Some(7),
            threshold_holdout: 0.2,
            no_encoder: false,
            refit_full_train: true,
            force,
        }
    }

    #[test]
    fn encoder_dim_greater_than_hidden_is_rejected() {
        let err = validate_encoder_dims(8, 16, false).expect_err("must reject");
        assert!(err.contains("encoder-dim"));
        assert!(validate_encoder_dims(16, 16, false).is_ok());
        assert!(validate_encoder_dims(8, 16, true).is_ok());
    }

    #[test]
    fn train_refuses_to_write_when_model_does_not_beat_baseline() {
        let train_path = unique_path("gate-train", "jsonl");
        let val_path = unique_path("gate-val", "jsonl");
        let output_path = unique_path("gate-model", "bin");
        write_jsonl(&train_path, &uncorrelated_train_rows(80));
        write_jsonl(&val_path, &attention_separable_rows(100));

        let err = run(default_args(
            train_path.clone(),
            val_path.clone(),
            output_path.clone(),
            false,
        ));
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
        write_jsonl(&val_path, &attention_separable_rows(100));

        let result = run(default_args(
            train_path.clone(),
            val_path.clone(),
            output_path.clone(),
            true,
        ));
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
    fn train_refuses_when_val_positives_below_threshold() {
        let train_path = unique_path("pos-train", "jsonl");
        let val_path = unique_path("pos-val", "jsonl");
        let output_path = unique_path("pos-model", "bin");
        write_jsonl(&train_path, &few_positive_rows(80, 40));
        write_jsonl(&val_path, &few_positive_rows(40, 10));

        let err = run(default_args(
            train_path.clone(),
            val_path.clone(),
            output_path.clone(),
            false,
        ));
        let existed = output_path.exists();
        let _ = std::fs::remove_file(&train_path);
        let _ = std::fs::remove_file(&val_path);
        let _ = std::fs::remove_file(&output_path);

        assert!(err.is_err(), "few val positives must refuse: {err:?}");
        assert!(!existed, "model must not be written with too few positives");
    }

    #[test]
    fn noisy_synthetic_trivial_baseline_is_not_perfect() {
        let rows = noisy_jsonl_rows(200, 42);
        let parsed: Vec<ExportRow> = rows
            .iter()
            .map(|row| serde_json::from_value(row.clone()).expect("export row"))
            .collect();
        let replay_rows: Vec<_> = parsed.iter().map(export_row_to_replay_row).collect();
        let baseline = train_trivial_feature_baseline(&replay_rows, 60);
        let metrics = evaluate_binary(|row| baseline.predict_speak(row), &replay_rows);
        assert!(
            metrics.f1 < 0.95,
            "noisy synthetic data must not be trivially separable, F1={:.3}",
            metrics.f1
        );
    }

    #[test]
    fn train_jsonl_features_match_serve() {
        assert_train_serve_parity();
    }

    fn assert_train_serve_parity() {
        let json = r#"{
        "occurred_at": "2026-10-08T07:00:00Z",
        "salience": 70,
        "attention": "attend",
        "priority": "normal",
        "scope_kind": "conversation",
        "event_type": "message_received",
        "state_delta_lines": 99,
        "hour_of_day": 15,
        "label_speak": true,
        "mentioned_bot": true,
        "reply_to_bot": false,
        "is_private": true,
        "secs_since_bot_spoke": 90,
        "secs_since_last_inbound": null,
        "burst_len": 3,
        "group_activity_1m": 5,
        "msg_chars": 40,
        "has_question": true,
        "pre_state_delta_lines": 2,
        "turngate_score": 0.25
    }"#;
        let row: ExportRow = serde_json::from_str(json).expect("export row");
        let trained = yunxi_neuro::extract_features_from_replay(&export_row_to_replay_row(&row));
        let served = yunxi_neuro::features_for_serving(&serve_replay(Some(
            yunxi_core::PreDecisionFeatures {
                mentioned_bot: true,
                reply_to_bot: false,
                is_private: true,
                secs_since_bot_spoke: Some(90),
                secs_since_last_inbound: None,
                burst_len: 3,
                group_activity_1m: 5,
                msg_chars: 40,
                has_question: true,
                pre_state_delta_lines: 2,
                turngate_score: Some(0.25),
            },
        )));
        assert_eq!(trained.features.len(), yunxi_neuro::FEATURE_DIM);
        assert_eq!(yunxi_neuro::FEATURE_SCHEMA_VERSION, "replay-v4");
        assert_eq!(trained.features, served.features);
        assert_eq!(trained.label, served.label);

        let legacy = r#"{
        "occurred_at": "2026-09-20T12:00:00Z",
        "salience": 70,
        "attention": "attend",
        "priority": "normal",
        "scope_kind": "conversation",
        "event_type": "message_received",
        "state_delta_lines": 6,
        "hour_of_day": 15,
        "label_speak": false
    }"#;
        let legacy_row: ExportRow = serde_json::from_str(legacy).expect("legacy export row");
        let trained_legacy =
            yunxi_neuro::extract_features_from_replay(&export_row_to_replay_row(&legacy_row));
        let mut silent = serve_replay(None);
        silent.chosen_action = "silent".to_owned();
        let served_legacy = yunxi_neuro::features_for_serving(&silent);
        assert_eq!(trained_legacy.features, served_legacy.features);
        assert_eq!(trained_legacy.label, 0.0);
        assert_ne!(trained.features, trained_legacy.features);
    }

    fn serve_replay(pre: Option<yunxi_core::PreDecisionFeatures>) -> yunxi_core::TurnReplay {
        yunxi_core::TurnReplay {
            policy_version: yunxi_core::REPLAY_POLICY_VERSION.to_owned(),
            propensity: yunxi_core::DETERMINISTIC_PROPENSITY,
            action_set: vec!["speak".to_owned()],
            chosen_action: "speak".to_owned(),
            event_type: "message_received".to_owned(),
            scope_kind: "conversation".to_owned(),
            priority: "normal".to_owned(),
            attention: "attend".to_owned(),
            attention_reason: "direct_conversation".to_owned(),
            salience: 70,
            state_delta: "after；the；decision".to_owned(),
            delivered: true,
            action_results: 7,
            expression_disposition: None,
            decision_source: Some("rules".to_owned()),
            decision_reason: Some("rules_only".to_owned()),
            hour_of_day: Some(15),
            pre_decision: pre,
        }
    }
}
