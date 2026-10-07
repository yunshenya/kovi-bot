//! Benchmark neuro turn_decision inference latency with loaded model.

use std::time::Instant;
use yunxi_neuro::{
    EncoderConfig, FeatureSchema, SharedEncoder, TurnDecisionConfig, TurnDecisionHead,
    TurnReplayRow, extract_features_from_replay, load_complete_model,
};

fn main() {
    let model_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/neuro-realistic/model.neuro.bin".to_string());

    // Skip if model file doesn't exist (e.g. in CI)
    if !std::path::Path::new(&model_path).exists() {
        eprintln!("[SKIP] Model file not found: {}", model_path);
        eprintln!("[SKIP] This benchmark requires a trained model file.");
        return;
    }

    eprintln!("[INFO] Loading model from: {}", model_path);

    // Load the trained model
    let schema = FeatureSchema::current();
    let schema_hash = &schema.schema_hash;
    let encoder_config = EncoderConfig {
        hidden_size: 16,
        output_dim: 16,
    };
    let turn_config = TurnDecisionConfig {
        hidden_size: 16,
        speak_threshold: 0.5,
        proactive_threshold: 0.6,
    };

    let (encoder, head): (SharedEncoder, TurnDecisionHead) = load_complete_model(
        &model_path,
        schema_hash,
        14, // input_dim
        encoder_config,
        turn_config,
    )
    .expect("Failed to load model");

    eprintln!("[INFO] Model loaded successfully");
    eprintln!("[INFO] Schema hash: {}", schema_hash);

    // Sample inputs
    let samples = vec![
        TurnReplayRow {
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
        },
        TurnReplayRow {
            propensity: 0.1,
            salience: 15,
            attention: "observe_only".to_string(),
            priority: "low".to_string(),
            scope_kind: "group".to_string(),
            event_type: "heartbeat".to_string(),
            state_delta_lines: 0,
            action_results: 0,
            chosen_action: "silent".to_string(),
            delivered: false,
            ..TurnReplayRow::default()
        },
    ];

    let features_vec: Vec<Vec<f32>> = samples
        .iter()
        .map(|row| {
            let features = extract_features_from_replay(row).features;
            encoder.encode(&features)
        })
        .collect();

    // Warmup
    eprintln!("[INFO] Warming up...");
    for _ in 0..1000 {
        for encoded in &features_vec {
            let _ = head.predict_structured(encoded);
        }
    }

    // Measure
    let iterations = 10_000;
    eprintln!("[INFO] Benchmarking {} iterations...", iterations);

    let mut latencies = Vec::with_capacity(iterations * samples.len());
    for _ in 0..iterations {
        for row in &samples {
            let features = extract_features_from_replay(row).features;
            let start = Instant::now();
            let encoded = encoder.encode(&features);
            let _ = head.predict_structured(&encoded);
            latencies.push(start.elapsed());
        }
    }

    latencies.sort();
    let median_ns = latencies[latencies.len() / 2].as_nanos();
    let p95_ns = latencies[(latencies.len() * 95) / 100].as_nanos();
    let total: u128 = latencies.iter().map(|d| d.as_nanos()).sum();
    let mean_ns = total / (latencies.len() as u128);

    println!("\nNeuro turn_decision inference latency (loaded model):");
    println!("  Iterations: {} (x{} samples)", iterations, samples.len());
    println!("  Total predictions: {}", latencies.len());
    println!(
        "  Median: {} ns ({:.3} µs)",
        median_ns,
        median_ns as f64 / 1000.0
    );
    println!("  Mean: {} ns ({:.3} µs)", mean_ns, mean_ns as f64 / 1000.0);
    println!("  P95: {} ns ({:.3} µs)", p95_ns, p95_ns as f64 / 1000.0);
    println!(
        "  Throughput: {:.0} predictions/sec",
        latencies.len() as f64 / (total as f64 / 1_000_000_000.0)
    );
}
