// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use yunxi_lab::study::adaptation::Outcome;

#[test]
fn validates_bytes_and_schema_before_reading_weights() {
    let raw = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../training/adapt/v1/model.json"
    ));
    let model = Model::load().unwrap();
    assert!(Model::decode(raw, &model.dataset).is_err());
    for (path, value) in [
        ("/domain", serde_json::json!("live")),
        ("/format", serde_json::json!("yunxi-adapt/2")),
        ("/temperature", serde_json::json!(0.1)),
        ("/dataset", serde_json::json!("g".repeat(64))),
        ("/value/weight/0", serde_json::json!([])),
    ] {
        let mut json: serde_json::Value = serde_json::from_slice(raw).unwrap();
        *json.pointer_mut(path).unwrap() = value;
        let bytes = serde_json::to_vec(&json).unwrap();
        let checksum = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        assert!(Model::decode(&bytes, &checksum).is_err(), "{path}");
    }
}

#[test]
fn empty_history_keeps_the_exact_bayesian_prior() {
    let model = Model::load().unwrap();
    let p = [0.1, 0.2, 0.3, 0.4];
    let now = Signal {
        value: 2,
        quality: 0.65,
    };
    assert_eq!(model.estimate(p, now, &[], 2), p);
}

#[test]
fn attention_uses_elapsed_steps_including_pending_feedback() {
    // Isolate one path. Matching observations score 1; only their ages carry values.
    fn pick<const I: usize, const O: usize>(axis: usize) -> Linear<I, O> {
        let mut weight = [[0.; I]; O];
        weight[0][axis] = 1.;
        Linear {
            weight,
            bias: [0.; O],
        }
    }
    let mut model = Model::load().unwrap();
    model.query = pick(0);
    model.query.bias[0] = 8_f64.sqrt() - 0.25;
    model.key = pick(0);
    model.value = pick(6);
    model.hidden = pick(4);
    model.delta = pick(0);
    model.temperature = 1.;
    let history = [0, 1].map(|value| Experience {
        signal: Signal {
            value,
            quality: 0.65,
        },
        sense: None,
        outcome: Outcome {
            relay: 1,
            passed: false,
        },
    });
    for lag in [0, 2] {
        let p = model.estimate([0.25; 4], history[1].signal, &history, lag);
        let age = |n: usize| ((n + lag) as f64 / 6.).tanh();
        let e = 1_f64.exp();
        let old = ((e * age(2) + age(1)) / (e + 1.)).tanh();
        let recent = ((age(2) + e * age(1)) / (e + 1.)).tanh();
        assert!(((p[0] / p[1]).ln() - (old - recent)).abs() < 1e-12);
    }
}
