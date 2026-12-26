//! A new process and an empty current directory for every independent run.
use serde_json::Value;
use std::process::Command;

#[test]
fn loop_benchmark_runs_cleanly_in_standalone_process() {
    let output = Command::new(env!("CARGO_BIN_EXE_yunxi-agent"))
        .env_clear()
        .args(["loop", "--benchmark"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["total"], 60);
    assert_eq!(report["passed"], 60);
    assert_eq!(report["failed"], 0);
}

#[test]
fn loop_shadow_comparison_runs_cleanly_in_standalone_process() {
    let output = Command::new(env!("CARGO_BIN_EXE_yunxi-agent"))
        .env_clear()
        .args(["loop", "--shadow"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["llm_call_reduction_ratio"].as_f64().unwrap_or(0.0) >= 0.65);
    assert!(report["layer1_offload_rate"].as_f64().unwrap_or(0.0) >= 0.70);
    assert!(
        report["distillation_samples_recorded"]
            .as_u64()
            .unwrap_or(0)
            >= 10
    );
    assert!(report["direct_reflex_p95_ms"].as_i64().unwrap_or(9_999) <= 1_000);
}

#[test]
fn loop_train_habit_keeps_synthetic_candidate_for_comparison() {
    let output = Command::new(env!("CARGO_BIN_EXE_yunxi-agent"))
        .env_clear()
        .args(["loop", "--train-habit"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["architecture"],
        "causal-multi-head-self-attention-v2"
    );
    assert_eq!(report["num_heads"], 4);
    assert_eq!(report["neural_promoted"], false);
    assert_eq!(report["verdict"], "comparison_only");
    assert_eq!(report["train_samples"], 144);
    assert_eq!(report["calibration_samples"], 36);
    assert_eq!(report["val_samples"], 60);
    assert_eq!(report["group_counts"], serde_json::json!([4, 2, 2]));
    assert!(report["param_count"].as_u64().unwrap_or(0) >= 2_500);
    assert!(report["relative_brier_gain"].as_f64().unwrap_or(0.0) >= 0.05);
    assert!(report["inference_p99_us"].as_u64().unwrap_or(9_999) < 2_000);
}

#[test]
fn loop_train_jepa_runs_cleanly_in_standalone_process() {
    let output = Command::new(env!("CARGO_BIN_EXE_yunxi-agent"))
        .env_clear()
        .args(["loop", "--train-jepa"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["architecture"], "intact-jepa-search-free-v1");
    assert_eq!(report["param_count"], 4134);
    assert!(report["val_direct_intent_accuracy"].as_f64().unwrap_or(0.0) >= 0.85);
    assert!(report["val_goal_direct_accuracy"].as_f64().unwrap_or(0.0) >= 0.80);
    assert!(report["latent_min_std"].as_f64().unwrap_or(0.0) >= 0.35);
    assert!(report["surprise_separation_ratio"].as_f64().unwrap_or(0.0) >= 2.0);
    assert!(report["direct_inference_p99_us"].as_u64().unwrap_or(9_999) < 1_000);
}
