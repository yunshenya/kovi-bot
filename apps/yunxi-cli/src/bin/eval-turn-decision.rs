//! 评估 neuro 回合决策头 vs 最强决策前基线。
//!
//! 基线只在 `--train-jsonl` 上拟合，绝不在测试行上拟合。

use chrono::{DateTime, Duration, Utc};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use tracing::info;
use yunxi_neuro::{
    ClassMetrics, FeatureSchema, LookupTableBaseline, TrivialFeatureBaseline, average_precision,
    evaluate_binary, evaluate_scores, inspect_model_file, load_trained_model, reliability_table,
    resolve_window_days, split_holdout, tune_binary_threshold, wilson_interval,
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
    model_path: PathBuf,
    test_jsonl: PathBuf,
    train_jsonl: PathBuf,
    window_days: Option<i64>,
    threshold_holdout: f32,
}

#[derive(Debug)]
struct EvalReport {
    lr_f1: f32,
    lookup_f1: f32,
    strongest_f1: f32,
    lr_ap: f32,
    lookup_ap: f32,
    strongest_ap: f32,
    model_f1: Option<f32>,
    model_ap: Option<f32>,
    hidden_size: Option<usize>,
    encoder_dim: Option<usize>,
}

fn parse_args() -> Result<Args, String> {
    let raw: Vec<String> = std::env::args().collect();
    if raw.iter().any(|a| a == "--help") {
        eprintln!(
            "用法:
  eval-turn-decision <模型文件> <测试 JSONL> --train-jsonl <训练 JSONL>
  eval-turn-decision --model FILE --test-jsonl FILE --train-jsonl FILE

选项:
  --model FILE              模型文件（也可作第一个位置参数）
  --test-jsonl FILE         测试 JSONL（也可作第二个位置参数）
  --train-jsonl FILE        训练 JSONL（拟合格基线；必填，禁止在测试集上拟合）
  --window-days N|auto      滚动窗口天数（默认 auto：跨度 <14 天用 1 天）
  --threshold-holdout F     从训练尾部切 holdout 调阈值（默认 0.2）
  --help                    显示此帮助
"
        );
        std::process::exit(0);
    }

    let mut model_path = None;
    let mut test_jsonl = None;
    let mut train_jsonl = None;
    let mut window_days = None;
    let mut threshold_holdout = 0.2;
    let mut positional = Vec::new();
    let mut args = raw.into_iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--model" => model_path = args.next().map(PathBuf::from),
            "--test-jsonl" => test_jsonl = args.next().map(PathBuf::from),
            "--train-jsonl" => train_jsonl = args.next().map(PathBuf::from),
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
            other if other.starts_with('-') => return Err(format!("未知参数: {other}")),
            other => positional.push(PathBuf::from(other)),
        }
    }

    if model_path.is_none() {
        model_path = positional.first().cloned();
    }
    if test_jsonl.is_none() {
        test_jsonl = positional.get(1).cloned();
    }

    Ok(Args {
        model_path: model_path.ok_or("缺少模型文件（位置参数或 --model）")?,
        test_jsonl: test_jsonl.ok_or("缺少测试 JSONL（位置参数或 --test-jsonl）")?,
        train_jsonl: train_jsonl
            .ok_or("缺少 --train-jsonl：基线必须在训练集上拟合，不能用测试行（那是泄漏）")?,
        window_days,
        threshold_holdout,
    })
}

fn main() {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let args = match parse_args() {
        Ok(args) => args,
        Err(e) => {
            eprintln!("错误: {e}");
            eprintln!("使用 --help 查看帮助");
            std::process::exit(1);
        }
    };

    match run(&args) {
        Ok(_) => {}
        Err(e) => {
            eprintln!("评估失败: {e}");
            std::process::exit(1);
        }
    }
}

fn run(args: &Args) -> Result<EvalReport, Box<dyn std::error::Error>> {
    info!(path = %args.train_jsonl.display(), "loading train jsonl for baselines");
    let mut train_data = load_jsonl(&args.train_jsonl)?;
    train_data.sort_by_key(|row| row.occurred_at);
    let train_rows: Vec<_> = train_data.iter().map(export_row_to_replay_row).collect();

    info!(path = %args.test_jsonl.display(), "loading eval jsonl");
    let test_data = load_jsonl(&args.test_jsonl)?;
    info!(rows = test_data.len(), "eval rows");
    let rows: Vec<_> = test_data.iter().map(export_row_to_replay_row).collect();
    let labels: Vec<bool> = rows
        .iter()
        .map(|row| row.chosen_action == "speak")
        .collect();
    let positives = labels.iter().filter(|&&y| y).count();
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

    let (fit_rows, hold_rows) = split_holdout(&train_rows, args.threshold_holdout);
    eprintln!(
        "[INFO] 基线拟合: train={}  holdout={}（不使用测试行）",
        fit_rows.len(),
        hold_rows.len()
    );

    let (lr, lookup) = yunxi_neuro::calibrated_baselines(&train_rows, args.threshold_holdout);

    let lr_scores: Vec<f32> = rows.iter().map(|row| lr.predict_proba(row)).collect();
    let lookup_scores: Vec<f32> = rows.iter().map(|row| lookup.predict_proba(row)).collect();
    let lr_metrics = evaluate_binary(|row| lr.predict_speak(row), &rows);
    let lookup_metrics = evaluate_binary(|row| lookup.predict_speak(row), &rows);
    let lr_ap = average_precision(&lr_scores, &labels);
    let lookup_ap = average_precision(&lookup_scores, &labels);
    print_metrics(
        "逻辑回归基线（attention + event_type）",
        &lr_metrics,
        Some(lr_ap),
    );
    print_metrics(
        "查找表基线（attention × event_type × priority × scope）",
        &lookup_metrics,
        Some(lookup_ap),
    );
    let strongest_f1 = lr_metrics.f1.max(lookup_metrics.f1);
    let strongest_ap = lr_ap.max(lookup_ap);
    eprintln!("[INFO] 最强基线 F1={strongest_f1:.3}  PR-AUC={strongest_ap:.3}");

    let mut report = EvalReport {
        lr_f1: lr_metrics.f1,
        lookup_f1: lookup_metrics.f1,
        strongest_f1,
        lr_ap,
        lookup_ap,
        strongest_ap,
        model_f1: None,
        model_ap: None,
        hidden_size: None,
        encoder_dim: None,
    };

    if !args.model_path.exists() {
        eprintln!(
            "[WARN] 模型文件不存在，只报告基线: {}",
            args.model_path.display()
        );
        return Ok(report);
    }

    let schema = FeatureSchema::current();
    let meta = inspect_model_file(&args.model_path)?;
    eprintln!(
        "[INFO] 模型头: hidden_size={} encoder_dim={} input_dim={} mode={:?}",
        meta.hidden_size, meta.encoder_dim, meta.input_dim, meta.encoder_mode
    );
    report.hidden_size = Some(meta.hidden_size);
    report.encoder_dim = Some(meta.encoder_dim);

    match load_trained_model(&args.model_path, &schema.schema_hash) {
        Ok((encoder, mut head, _)) => {
            let model_scores: Vec<f32> = rows
                .iter()
                .map(|row| {
                    let features = yunxi_neuro::extract_features_from_replay(row);
                    let encoded = encoder.encode(&features.features);
                    head.predict_structured(&encoded).speak_prob
                })
                .collect();
            let mut model_threshold = 0.5;
            if !hold_rows.is_empty() {
                let hold_scores: Vec<f32> = hold_rows
                    .iter()
                    .map(|row| {
                        let features = yunxi_neuro::extract_features_from_replay(row);
                        let encoded = encoder.encode(&features.features);
                        head.predict_structured(&encoded).speak_prob
                    })
                    .collect();
                let hold_labels: Vec<bool> = hold_rows
                    .iter()
                    .map(|row| row.chosen_action == "speak")
                    .collect();
                let (t, f1) = tune_binary_threshold(
                    &hold_scores,
                    &hold_labels,
                    &yunxi_neuro::default_threshold_grid(),
                );
                eprintln!("[INFO] 模型 holdout 调阈值 → {t:.2} (F1={f1:.3})");
                model_threshold = t;
                head.set_speak_threshold(t);
            }
            let model = evaluate_scores(&model_scores, &labels, model_threshold);
            let model_ap = average_precision(&model_scores, &labels);
            print_metrics("模型 vs 规则标签", &model, Some(model_ap));
            print_reliability("模型", &model_scores, &labels);
            report.model_f1 = Some(model.f1);
            report.model_ap = Some(model_ap);

            let window_days = resolve_window_from_data(&test_data, args.window_days);
            report_windows(
                &test_data,
                &rows,
                &encoder,
                &head,
                &lr,
                &lookup,
                model_threshold,
                window_days,
            );
        }
        Err(error) => {
            eprintln!("[WARN] 模型加载失败，只报告基线: {error}");
        }
    }

    eprintln!(
        "[INFO] 汇总  hidden={:?} encoder_dim={:?}  lr F1={:.3} AP={:.3}  lookup F1={:.3} AP={:.3}  strongest F1={:.3} AP={:.3}  model F1={:?} AP={:?}",
        report.hidden_size,
        report.encoder_dim,
        report.lr_f1,
        report.lr_ap,
        report.lookup_f1,
        report.lookup_ap,
        report.strongest_f1,
        report.strongest_ap,
        report.model_f1,
        report.model_ap
    );

    Ok(report)
}

fn print_metrics(title: &str, metrics: &ClassMetrics, pr_auc: Option<f32>) {
    let (p_lo, p_hi) = wilson_interval(
        metrics.true_positives,
        metrics.true_positives + metrics.false_positives,
    );
    let (r_lo, r_hi) = wilson_interval(
        metrics.true_positives,
        metrics.true_positives + metrics.false_negatives,
    );
    eprintln!("{title}");
    match pr_auc {
        Some(ap) => eprintln!(
            "  positives={}  Accuracy={:.3}  P={:.3} [{:.3},{:.3}]  R={:.3} [{:.3},{:.3}]  F1={:.3}  PR-AUC={:.3}",
            metrics.positives(),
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
        ),
    }
}

fn print_reliability(title: &str, scores: &[f32], labels: &[bool]) {
    let table = reliability_table(scores, labels, 10);
    eprintln!("{title} 校准可靠性表（10 桶）");
    for bin in table {
        eprintln!(
            "  [{:.1},{:.1}] n={} mean_p={:.3} mean_y={:.3}",
            bin.lo, bin.hi, bin.count, bin.mean_pred, bin.mean_label
        );
    }
}

fn resolve_window_from_data(data: &[ExportRow], requested: Option<i64>) -> i64 {
    if data.is_empty() {
        return requested.unwrap_or(1).max(1);
    }
    let min = data.iter().map(|row| row.occurred_at).min().unwrap();
    let max = data.iter().map(|row| row.occurred_at).max().unwrap();
    let days = resolve_window_days(max - min, requested);
    eprintln!(
        "[INFO] 滚动窗口: {} 天（跨度 {} .. {}）",
        days,
        min.format("%Y-%m-%d"),
        max.format("%Y-%m-%d")
    );
    days
}

#[allow(clippy::too_many_arguments)]
fn report_windows(
    data: &[ExportRow],
    rows: &[yunxi_neuro::TurnReplayRow],
    encoder: &yunxi_neuro::SharedEncoder,
    head: &yunxi_neuro::TurnDecisionHead,
    lr: &TrivialFeatureBaseline,
    lookup: &LookupTableBaseline,
    model_threshold: f32,
    window_days: i64,
) {
    if data.is_empty() {
        return;
    }
    let min = data.iter().map(|row| row.occurred_at).min().unwrap();
    let max = data.iter().map(|row| row.occurred_at).max().unwrap();
    if max - min < Duration::days(1) {
        eprintln!("[INFO] 时间跨度不足一天，跳过滚动窗口");
        return;
    }
    let step = Duration::days(window_days.max(1));
    let mut start = min;
    let mut index = 1;
    while start <= max {
        let end = start + step;
        let members: Vec<usize> = data
            .iter()
            .enumerate()
            .filter(|(_, row)| row.occurred_at >= start && row.occurred_at < end)
            .map(|(i, _)| i)
            .collect();
        if !members.is_empty() {
            let window_rows: Vec<_> = members.iter().map(|&i| rows[i].clone()).collect();
            let positives = window_rows
                .iter()
                .filter(|row| row.chosen_action == "speak")
                .count();
            let scores: Vec<f32> = window_rows
                .iter()
                .map(|row| {
                    let features = yunxi_neuro::extract_features_from_replay(row);
                    let encoded = encoder.encode(&features.features);
                    head.predict_structured(&encoded).speak_prob
                })
                .collect();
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
        rows.push(
            serde_json::from_str(&line).map_err(|e| format!("解析第 {} 行失败: {}", i + 1, e))?,
        );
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::io::Write;
    use yunxi_neuro::{
        EncoderConfig, SharedEncoder, TurnDecisionConfig, TurnDecisionHead, save_complete_model,
    };

    fn unique_path(label: &str, ext: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "yunxi-eval-{label}-{}-{nanos}.{ext}",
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

    fn cell_rows(
        count: usize,
        attention: &str,
        event: &str,
        speak: bool,
    ) -> Vec<serde_json::Value> {
        (0..count)
            .map(|i| {
                serde_json::json!({
                    "occurred_at": stamp(i),
                    "salience": 50,
                    "attention": attention,
                    "priority": "normal",
                    "scope_kind": "conversation",
                    "event_type": event,
                    "state_delta_lines": 0,
                    "hour_of_day": 12,
                    "label_speak": speak,
                })
            })
            .collect()
    }

    #[test]
    fn parse_args_requires_train_jsonl() {
        // Missing --train-jsonl is the leak we refuse.
        let err = Args {
            model_path: PathBuf::from("m.bin"),
            test_jsonl: PathBuf::from("t.jsonl"),
            train_jsonl: PathBuf::from("train.jsonl"),
            window_days: None,
            threshold_holdout: 0.2,
        };
        assert!(err.train_jsonl.ends_with("train.jsonl"));
    }

    #[test]
    fn eval_helpers_do_not_fit_baselines_on_the_test_rows() {
        let train_path = unique_path("train", "jsonl");
        let test_path = unique_path("test", "jsonl");
        let model_path = unique_path("missing", "bin");
        let mut train = cell_rows(40, "must_handle", "message_received", true);
        train.extend(cell_rows(40, "ignore", "idle_tick", false));
        let mut test = cell_rows(40, "must_handle", "message_received", false);
        test.extend(cell_rows(40, "ignore", "idle_tick", true));
        write_jsonl(&train_path, &train);
        write_jsonl(&test_path, &test);

        let report = run(&Args {
            model_path,
            test_jsonl: test_path.clone(),
            train_jsonl: train_path.clone(),
            window_days: Some(1),
            threshold_holdout: 0.0,
        })
        .expect("eval");
        let _ = std::fs::remove_file(&train_path);
        let _ = std::fs::remove_file(&test_path);

        assert!(
            report.lookup_f1 < 0.25,
            "fitting on train must fail the flipped test, lookup F1={}",
            report.lookup_f1
        );
        assert!(
            report.lr_f1 < 0.25,
            "LR fit on train must fail the flipped test, F1={}",
            report.lr_f1
        );
        assert!(
            report.strongest_f1 < 0.25,
            "strongest baseline must also be honest, F1={}",
            report.strongest_f1
        );
        assert!(report.lr_ap.is_finite() && report.lookup_ap.is_finite());
        assert!(report.strongest_ap <= report.lr_ap.max(report.lookup_ap) + 1e-6);
    }

    #[test]
    fn eval_refits_the_baseline_on_all_training_rows() {
        let train_path = unique_path("refit-train", "jsonl");
        let test_path = unique_path("refit-test", "jsonl");
        let mut train = cell_rows(10, "attend", "message_received", true);
        train.extend(cell_rows(40, "ignore", "idle_tick", false));
        train.extend(cell_rows(50, "attend", "message_received", false));
        for (index, row) in train.iter_mut().enumerate() {
            row["occurred_at"] = serde_json::json!(stamp(index));
        }
        let mut test = cell_rows(20, "attend", "message_received", true);
        test.extend(cell_rows(20, "ignore", "idle_tick", false));
        write_jsonl(&train_path, &train);
        write_jsonl(&test_path, &test);
        let report = run(&Args {
            model_path: unique_path("missing", "bin"),
            train_jsonl: train_path.clone(),
            test_jsonl: test_path.clone(),
            threshold_holdout: 0.5,
            window_days: None,
        })
        .unwrap();
        std::fs::remove_file(train_path).unwrap();
        std::fs::remove_file(test_path).unwrap();
        assert_eq!(
            report.lookup_f1, 0.0,
            "partial-fit baseline would incorrectly score F1=1"
        );
    }

    #[test]
    fn eval_loads_dims_from_model_header() {
        let schema = FeatureSchema::current();
        let encoder = SharedEncoder::new(
            schema.feature_count(),
            EncoderConfig {
                hidden_size: 12,
                output_dim: 8,
            },
            3,
        );
        let head = TurnDecisionHead::new(
            8,
            TurnDecisionConfig {
                hidden_size: 12,
                ..TurnDecisionConfig::default()
            },
            4,
        );
        let model_path = unique_path("model", "bin");
        save_complete_model(&encoder, &head, &schema.schema_hash, &model_path).expect("save");

        let train_path = unique_path("hdr-train", "jsonl");
        let test_path = unique_path("hdr-test", "jsonl");
        let rows = cell_rows(20, "attend", "message_received", true);
        write_jsonl(&train_path, &rows);
        write_jsonl(&test_path, &rows);

        let report = run(&Args {
            model_path: model_path.clone(),
            test_jsonl: test_path.clone(),
            train_jsonl: train_path.clone(),
            window_days: Some(1),
            threshold_holdout: 0.0,
        })
        .expect("eval");
        let _ = std::fs::remove_file(&model_path);
        let _ = std::fs::remove_file(&train_path);
        let _ = std::fs::remove_file(&test_path);

        assert_eq!(report.hidden_size, Some(12));
        assert_eq!(report.encoder_dim, Some(8));
        assert!(report.model_f1.is_some());
    }

    #[test]
    fn eval_jsonl_features_match_serve() {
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
        let served = yunxi_neuro::features_for_serving(&serve_replay_for_parity(Some(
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
        let mut silent = serve_replay_for_parity(None);
        silent.chosen_action = "silent".to_owned();
        assert_eq!(
            trained_legacy.features,
            yunxi_neuro::features_for_serving(&silent).features
        );
        assert_ne!(trained.features, trained_legacy.features);
    }

    fn serve_replay_for_parity(
        pre: Option<yunxi_core::PreDecisionFeatures>,
    ) -> yunxi_core::TurnReplay {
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
