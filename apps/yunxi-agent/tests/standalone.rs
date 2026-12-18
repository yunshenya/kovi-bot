//! A new process and an empty current directory for every independent run.
use serde_json::Value;
use std::{fs, process::Command};

#[test]
fn resume_an_in_flight_action_in_a_new_process() {
    let path = std::env::temp_dir().join(format!(
        "yunxi-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&path).unwrap();
    let invoke = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_yunxi-agent"))
            .current_dir(&path)
            .env_clear()
            .arg("lab")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let first = invoke(&["--state", "one", "--steps", "9"]);
    assert_eq!(first["run"]["paused"], true);
    assert_eq!(first["run"]["reserved_or_unsettled"]["id"], 9);
    assert_eq!(invoke(&["--inspect", "one"]), first["run"]);
    let resumed = invoke(&["--resume", "one", "--export", "exp"]);
    assert_eq!(resumed["run"], invoke(&["--scenario", "discovery"])["run"]);
    let next = invoke(&["--scenario", "transfer", "--from", "one", "--seed", "77"]);
    assert_eq!(next["run"]["prior"]["seed"], 42);
    assert_eq!(next["run"]["actions"], 1);
    assert_eq!(next["without_memory"]["actions"], 2);
    let rows = fs::read_to_string(path.join("target/yunxi-lab/exp.jsonl")).unwrap();
    assert_eq!(rows.lines().count(), 11);
    invoke(&["--state", "two", "--steps", "9"]);
    invoke(&["--cancel", "two"]);
    let stopped = invoke(&["--resume", "two"]);
    assert_eq!(stopped["run"]["state"], "Cancelled");
    assert_eq!(stopped["run"]["actions"], 1);
    fs::remove_dir_all(path).unwrap();
}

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
    assert_eq!(report["total"], 36);
    assert_eq!(report["passed"], 36);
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
fn loop_train_habit_promotes_neural_net_in_standalone_process() {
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
    assert_eq!(report["neural_promoted"], true);
    assert_eq!(report["verdict"], "promoted");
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
