//! Benchmark neuro turn_decision inference latency.

use std::time::Instant;
use yunxi_neuro::{
    HeadConfig, HeadMode, NeuroConfig, NeuroRuntime, TurnReplayRow, extract_features_from_replay,
};

fn main() {
    // Create runtime with default config
    let mut heads = std::collections::HashMap::new();
    heads.insert(
        "turn_decision".to_string(),
        HeadConfig {
            mode: HeadMode::Active,
            model_file: "turn_decision.neuro.bin".to_string(),
            config: serde_json::json!({
                "speak_threshold": 0.5,
                "proactive_threshold": 0.6,
            }),
        },
    );

    let config = NeuroConfig {
        enabled: true,
        model_dir: "/tmp/neuro-synthetic".to_string(),
        heads,
    };

    let runtime = NeuroRuntime::new(config);

    // Sample input
    let row = TurnReplayRow {
        propensity: 0.8,
        salience: 70,
        attention: "attend".to_string(),
        priority: "normal".to_string(),
        scope_kind: "conversation".to_string(),
        event_type: "message_received".to_string(),
        state_delta_lines: 3,
        action_results: 1,
        chosen_action: "speak".to_string(),
        delivered: true,
        ..TurnReplayRow::default()
    };

    let features = extract_features_from_replay(&row);

    // Warmup
    for _ in 0..100 {
        runtime.predict_turn_decision(&features.features);
    }

    // Measure
    let iterations = 10_000;
    let start = Instant::now();
    for _ in 0..iterations {
        runtime.predict_turn_decision(&features.features);
    }
    let elapsed = start.elapsed();

    let avg_micros = elapsed.as_micros() / iterations;
    let avg_nanos = elapsed.as_nanos() / iterations;

    println!("Neuro turn_decision inference latency:");
    println!("  Iterations: {}", iterations);
    println!("  Total time: {:?}", elapsed);
    println!("  Average: {} µs ({} ns)", avg_micros, avg_nanos);
    println!(
        "  Per-second throughput: {:.0} predictions/sec",
        iterations as f64 / elapsed.as_secs_f64()
    );
}
