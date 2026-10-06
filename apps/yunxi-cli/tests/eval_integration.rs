//! 离线评估工具集成测试：验证导出和回放功能在合成数据上正常工作。

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("synthetic-eval-dataset.jsonl")
}

#[test]
fn test_replay_eval_with_synthetic_data() {
    let fixture = fixture_path();
    assert!(
        fixture.exists(),
        "Synthetic fixture not found at {:?}",
        fixture
    );

    let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
    let output_json = temp_dir.path().join("test-report.json");
    let output_md = temp_dir.path().join("test-report.md");

    let status = Command::new("cargo")
        .args([
            "run",
            "--bin",
            "replay-eval",
            "--",
            fixture.to_str().unwrap(),
        ])
        .env("OUTPUT_JSON", output_json.to_str().unwrap())
        .env("OUTPUT_MD", output_md.to_str().unwrap())
        .status()
        .expect("Failed to run replay-eval");

    assert!(status.success(), "replay-eval exited with error");

    // 验证输出文件存在
    assert!(output_json.exists(), "JSON report not created");
    assert!(output_md.exists(), "Markdown report not created");

    // 验证 JSON 格式正确
    let json_content = fs::read_to_string(&output_json).expect("Failed to read JSON report");
    let report: serde_json::Value =
        serde_json::from_str(&json_content).expect("Invalid JSON format");

    // 验证关键字段存在
    assert!(report.get("generated_at").is_some());
    assert!(report.get("dataset_info").is_some());
    assert!(report.get("decision_metrics").is_some());
    assert!(report.get("prompt_stats").is_some());
    assert!(report.get("reply_stats").is_some());

    // 验证数据集统计
    let dataset_info = report.get("dataset_info").unwrap();
    assert_eq!(
        dataset_info.get("dialogue_samples").unwrap().as_u64(),
        Some(3)
    );
    assert_eq!(dataset_info.get("turn_replays").unwrap().as_u64(), Some(3));

    // 验证决策指标存在
    let decision_metrics = report.get("decision_metrics").unwrap();
    assert!(decision_metrics.get("confusion_matrix").is_some());
    assert!(decision_metrics.get("speak_rate").is_some());

    // 验证 Markdown 包含关键部分
    let md_content = fs::read_to_string(&output_md).expect("Failed to read Markdown report");
    assert!(md_content.contains("云汐离线评估报告"));
    assert!(md_content.contains("混淆矩阵"));
    assert!(md_content.contains("评估指标"));
    assert!(md_content.contains("提示词统计"));
    assert!(md_content.contains("回复统计"));
}

#[test]
fn test_synthetic_fixture_is_valid_jsonl() {
    let fixture = fixture_path();
    let content = fs::read_to_string(&fixture).expect("Failed to read fixture");

    let mut dialogue_samples = 0;
    let mut turn_replays = 0;

    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }

        let value: serde_json::Value =
            serde_json::from_str(line).expect("Invalid JSON line in fixture");

        if value.get("context").is_some() && value.get("reply").is_some() {
            dialogue_samples += 1;
        } else if value.get("propensity").is_some() && value.get("chosen_action").is_some() {
            turn_replays += 1;
        }
    }

    assert_eq!(
        dialogue_samples, 3,
        "Expected 3 dialogue samples in fixture"
    );
    assert_eq!(turn_replays, 3, "Expected 3 turn replays in fixture");
}
