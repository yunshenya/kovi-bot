//! 离线回放评估：读取 JSONL 数据集，重放决策路径并生成评估报告。

use std::collections::HashMap;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader, Write as _};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, Clone)]
struct DialogueSample {
    id: String,
    occurred_at: DateTime<Utc>,
    turn_id: String,
    purpose: String,
    policy_version: String,
    context: String,
    reply: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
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
    #[serde(default)]
    #[allow(dead_code)]
    state_delta_lines: i16,
    delivered: bool,
    model_consulted: Option<bool>,
    shadow_decision: Option<String>,
    shadow_rule: Option<String>,
    recall_hits: Option<i32>,
    expression_disposition: Option<String>,
    event_id: Option<String>,
}

#[derive(Debug, Serialize, Default)]
struct ConfusionMatrix {
    speak_speak: usize,
    speak_silent: usize,
    silent_speak: usize,
    silent_silent: usize,
}

impl ConfusionMatrix {
    fn total(&self) -> usize {
        self.speak_speak + self.speak_silent + self.silent_speak + self.silent_silent
    }

    fn accuracy(&self) -> f64 {
        let total = self.total();
        if total == 0 {
            return 0.0;
        }
        (self.speak_speak + self.silent_silent) as f64 / total as f64
    }

    fn precision_speak(&self) -> f64 {
        let denom = self.speak_speak + self.silent_speak;
        if denom == 0 {
            return 0.0;
        }
        self.speak_speak as f64 / denom as f64
    }

    fn recall_speak(&self) -> f64 {
        let denom = self.speak_speak + self.speak_silent;
        if denom == 0 {
            return 0.0;
        }
        self.speak_speak as f64 / denom as f64
    }

    fn f1_speak(&self) -> f64 {
        let p = self.precision_speak();
        let r = self.recall_speak();
        if p + r == 0.0 {
            return 0.0;
        }
        2.0 * p * r / (p + r)
    }
}

#[derive(Debug, Serialize)]
struct PromptStats {
    min_tokens: usize,
    max_tokens: usize,
    mean_tokens: f64,
    median_tokens: usize,
    p95_tokens: usize,
}

#[derive(Debug, Serialize)]
struct ReplyStats {
    min_length: usize,
    max_length: usize,
    mean_length: f64,
    control_text_leaks: Vec<String>,
}

#[derive(Debug, Serialize)]
struct EvalReport {
    generated_at: DateTime<Utc>,
    dataset_info: DatasetInfo,
    decision_metrics: DecisionMetrics,
    prompt_stats: PromptStats,
    reply_stats: ReplyStats,
}

#[derive(Debug, Serialize)]
struct DatasetInfo {
    dialogue_samples: usize,
    turn_replays: usize,
    time_range: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

#[derive(Debug, Serialize)]
struct DecisionMetrics {
    confusion_matrix: ConfusionMatrix,
    propensity_weighted_accuracy: Option<f64>,
    speak_rate: f64,
    silent_rate: f64,
    expression_disposition_dist: HashMap<String, usize>,
}

fn estimate_token_count(text: &str) -> usize {
    // 粗略估算：中文每字约 1.5 token，英文每词约 1.3 token
    let chinese_chars = text
        .chars()
        .filter(|c| {
            // CJK Unified Ideographs range: U+4E00 - U+9FFF
            matches!(*c, '\u{4E00}'..='\u{9FFF}')
        })
        .count();
    let total_chars = text.chars().count();
    let non_chinese = total_chars.saturating_sub(chinese_chars);

    (chinese_chars as f64 * 1.5 + non_chinese as f64 * 0.3) as usize
}

fn detect_control_text_leak(reply: &str) -> bool {
    let control_patterns = ["留空", "保持安静", "不接话", "（空）", "silence", "skip"];
    control_patterns.iter().any(|pat| reply.contains(pat))
}

fn load_dataset(
    path: &PathBuf,
) -> Result<(Vec<DialogueSample>, Vec<TurnReplay>), Box<dyn std::error::Error>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);

    let mut samples = Vec::new();
    let mut replays = Vec::new();

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }

        // 尝试解析为 DialogueSample
        if let Ok(sample) = serde_json::from_str::<DialogueSample>(&line) {
            samples.push(sample);
            continue;
        }

        // 尝试解析为 TurnReplay
        if let Ok(replay) = serde_json::from_str::<TurnReplay>(&line) {
            replays.push(replay);
        }
    }

    Ok((samples, replays))
}

fn compute_confusion_matrix(replays: &[TurnReplay]) -> ConfusionMatrix {
    let mut matrix = ConfusionMatrix::default();

    for replay in replays {
        // 实际决策
        let actual_spoke = replay.chosen_action == "speak";

        // 对照决策：如果有 shadow_decision，使用它；否则使用 expression_disposition
        let expected_spoke = if let Some(ref shadow) = replay.shadow_decision {
            shadow == "spoke" || shadow == "would_speak"
        } else if let Some(ref disp) = replay.expression_disposition {
            disp == "impulse_spoken"
        } else {
            // 无对照数据，跳过
            continue;
        };

        match (expected_spoke, actual_spoke) {
            (true, true) => matrix.speak_speak += 1,
            (true, false) => matrix.speak_silent += 1,
            (false, true) => matrix.silent_speak += 1,
            (false, false) => matrix.silent_silent += 1,
        }
    }

    matrix
}

fn compute_propensity_weighted_accuracy(replays: &[TurnReplay]) -> Option<f64> {
    let mut weighted_sum = 0.0f64;
    let mut weight_sum = 0.0f64;

    for replay in replays {
        if replay.propensity <= 0.0 {
            continue;
        }

        let actual_spoke = replay.chosen_action == "speak";
        let expected_spoke = if let Some(ref shadow) = replay.shadow_decision {
            shadow == "spoke" || shadow == "would_speak"
        } else {
            continue;
        };

        let agree = actual_spoke == expected_spoke;
        let weight = 1.0 / replay.propensity as f64;

        if agree {
            weighted_sum += weight;
        }
        weight_sum += weight;
    }

    if weight_sum > 0.0 {
        Some(weighted_sum / weight_sum)
    } else {
        None
    }
}

fn compute_prompt_stats(samples: &[DialogueSample]) -> PromptStats {
    let mut token_counts: Vec<usize> = samples
        .iter()
        .map(|s| estimate_token_count(&s.context))
        .collect();

    token_counts.sort_unstable();

    let min = token_counts.first().copied().unwrap_or(0);
    let max = token_counts.last().copied().unwrap_or(0);
    let mean = if token_counts.is_empty() {
        0.0
    } else {
        token_counts.iter().sum::<usize>() as f64 / token_counts.len() as f64
    };
    let median = if token_counts.is_empty() {
        0
    } else {
        token_counts[token_counts.len() / 2]
    };
    let p95 = if token_counts.is_empty() {
        0
    } else {
        let idx = (token_counts.len() as f64 * 0.95) as usize;
        token_counts.get(idx).copied().unwrap_or(max)
    };

    PromptStats {
        min_tokens: min,
        max_tokens: max,
        mean_tokens: mean,
        median_tokens: median,
        p95_tokens: p95,
    }
}

fn compute_reply_stats(samples: &[DialogueSample]) -> ReplyStats {
    let lengths: Vec<usize> = samples.iter().map(|s| s.reply.len()).collect();

    let min = lengths.iter().min().copied().unwrap_or(0);
    let max = lengths.iter().max().copied().unwrap_or(0);
    let mean = if lengths.is_empty() {
        0.0
    } else {
        lengths.iter().sum::<usize>() as f64 / lengths.len() as f64
    };

    let mut leaks = Vec::new();
    for sample in samples {
        if detect_control_text_leak(&sample.reply) {
            leaks.push(format!("{}: {}", sample.turn_id, sample.reply));
        }
    }

    ReplyStats {
        min_length: min,
        max_length: max,
        mean_length: mean,
        control_text_leaks: leaks,
    }
}

fn compute_expression_disposition_dist(replays: &[TurnReplay]) -> HashMap<String, usize> {
    let mut dist = HashMap::new();
    for replay in replays {
        if let Some(ref disp) = replay.expression_disposition {
            *dist.entry(disp.clone()).or_insert(0) += 1;
        }
    }
    dist
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input_path = env::args()
        .nth(1)
        .unwrap_or_else(|| "eval-dataset.jsonl".to_owned());
    let output_json = env::var("OUTPUT_JSON").unwrap_or_else(|_| "eval-report.json".to_owned());
    let output_md = env::var("OUTPUT_MD").unwrap_or_else(|_| "eval-report.md".to_owned());

    eprintln!("Loading dataset from {}...", input_path);
    let (samples, replays) = load_dataset(&PathBuf::from(&input_path))?;
    eprintln!(
        "Loaded {} dialogue samples, {} turn replays",
        samples.len(),
        replays.len()
    );

    eprintln!("Computing metrics...");

    let time_range = if !samples.is_empty() {
        let min = samples.iter().map(|s| s.occurred_at).min();
        let max = samples.iter().map(|s| s.occurred_at).max();
        min.zip(max)
    } else {
        None
    };

    let confusion_matrix = compute_confusion_matrix(&replays);
    let propensity_weighted = compute_propensity_weighted_accuracy(&replays);

    let speak_count = replays
        .iter()
        .filter(|r| r.chosen_action == "speak")
        .count();
    let total_count = replays.len();
    let speak_rate = if total_count > 0 {
        speak_count as f64 / total_count as f64
    } else {
        0.0
    };

    let expression_dist = compute_expression_disposition_dist(&replays);

    let report = EvalReport {
        generated_at: Utc::now(),
        dataset_info: DatasetInfo {
            dialogue_samples: samples.len(),
            turn_replays: replays.len(),
            time_range,
        },
        decision_metrics: DecisionMetrics {
            confusion_matrix,
            propensity_weighted_accuracy: propensity_weighted,
            speak_rate,
            silent_rate: 1.0 - speak_rate,
            expression_disposition_dist: expression_dist,
        },
        prompt_stats: compute_prompt_stats(&samples),
        reply_stats: compute_reply_stats(&samples),
    };

    // 写入 JSON
    {
        let mut file = File::create(&output_json)?;
        serde_json::to_writer_pretty(&mut file, &report)?;
        eprintln!("Written JSON report to {}", output_json);
    }

    // 写入 Markdown
    {
        let mut file = File::create(&output_md)?;
        writeln!(file, "# 云汐离线评估报告\n")?;
        writeln!(
            file,
            "生成时间：{}\n",
            report.generated_at.format("%Y-%m-%d %H:%M:%S UTC")
        )?;

        writeln!(file, "## 数据集信息\n")?;
        writeln!(
            file,
            "- 对话样本数：{}",
            report.dataset_info.dialogue_samples
        )?;
        writeln!(file, "- 回合回放数：{}", report.dataset_info.turn_replays)?;
        if let Some((start, end)) = report.dataset_info.time_range {
            writeln!(
                file,
                "- 时间范围：{} 至 {}",
                start.format("%Y-%m-%d"),
                end.format("%Y-%m-%d")
            )?;
        }

        writeln!(file, "\n## 决策评估\n")?;
        writeln!(file, "### 混淆矩阵\n")?;
        writeln!(file, "|        | 预测:发言 | 预测:沉默 |")?;
        writeln!(file, "|--------|----------|----------|")?;
        writeln!(
            file,
            "| 实际:发言 | {} | {} |",
            report.decision_metrics.confusion_matrix.speak_speak,
            report.decision_metrics.confusion_matrix.speak_silent
        )?;
        writeln!(
            file,
            "| 实际:沉默 | {} | {} |",
            report.decision_metrics.confusion_matrix.silent_speak,
            report.decision_metrics.confusion_matrix.silent_silent
        )?;

        writeln!(file, "\n### 评估指标\n")?;
        writeln!(
            file,
            "- 准确率：{:.2}%",
            report.decision_metrics.confusion_matrix.accuracy() * 100.0
        )?;
        writeln!(
            file,
            "- 精确率（发言）：{:.2}%",
            report.decision_metrics.confusion_matrix.precision_speak() * 100.0
        )?;
        writeln!(
            file,
            "- 召回率（发言）：{:.2}%",
            report.decision_metrics.confusion_matrix.recall_speak() * 100.0
        )?;
        writeln!(
            file,
            "- F1 分数（发言）：{:.2}%",
            report.decision_metrics.confusion_matrix.f1_speak() * 100.0
        )?;

        if let Some(pw_acc) = report.decision_metrics.propensity_weighted_accuracy {
            writeln!(file, "- 倾向性加权准确率：{:.2}%", pw_acc * 100.0)?;
        }

        writeln!(
            file,
            "- 发言率：{:.2}%",
            report.decision_metrics.speak_rate * 100.0
        )?;
        writeln!(
            file,
            "- 沉默率：{:.2}%",
            report.decision_metrics.silent_rate * 100.0
        )?;

        if !report
            .decision_metrics
            .expression_disposition_dist
            .is_empty()
        {
            writeln!(file, "\n### 表达处置分布\n")?;
            let mut items: Vec<_> = report
                .decision_metrics
                .expression_disposition_dist
                .iter()
                .collect();
            items.sort_by_key(|(k, _)| *k);
            for (disp, count) in items {
                writeln!(file, "- {}: {}", disp, count)?;
            }
        }

        writeln!(file, "\n## 提示词统计\n")?;
        writeln!(file, "- 最小 token 数：{}", report.prompt_stats.min_tokens)?;
        writeln!(file, "- 最大 token 数：{}", report.prompt_stats.max_tokens)?;
        writeln!(
            file,
            "- 平均 token 数：{:.0}",
            report.prompt_stats.mean_tokens
        )?;
        writeln!(
            file,
            "- 中位 token 数：{}",
            report.prompt_stats.median_tokens
        )?;
        writeln!(file, "- P95 token 数：{}", report.prompt_stats.p95_tokens)?;

        writeln!(file, "\n## 回复统计\n")?;
        writeln!(file, "- 最小长度：{}", report.reply_stats.min_length)?;
        writeln!(file, "- 最大长度：{}", report.reply_stats.max_length)?;
        writeln!(file, "- 平均长度：{:.1}", report.reply_stats.mean_length)?;

        if !report.reply_stats.control_text_leaks.is_empty() {
            writeln!(file, "\n### ⚠️ 控制文本泄漏\n")?;
            writeln!(
                file,
                "发现 {} 条控制文本泄漏：\n",
                report.reply_stats.control_text_leaks.len()
            )?;
            for leak in &report.reply_stats.control_text_leaks {
                writeln!(file, "- {}", leak)?;
            }
        }

        eprintln!("Written Markdown report to {}", output_md);
    }

    Ok(())
}
