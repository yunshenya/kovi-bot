// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use yunxi_lab::study::adaptation::{Outcome, Signal};

fn close(x: f64, y: f64) {
    assert!((x - y).abs() < 1e-12, "{x} != {y}");
}

#[test]
fn receipt_excludes_only_one_lamp_and_review_scores_the_survivors() {
    let p = [0.1, 0.2, 0.3, 0.4];
    let mut e = Experience {
        signal: Signal {
            value: 1,
            quality: 0.9,
        },
        sense: None,
        outcome: Outcome {
            relay: 2,
            passed: false,
        },
    };
    close(likelihood(p, e), 0.7);
    e.sense = Some(3);
    close(likelihood(p, e), 0.4 * 0.94 + 0.3 * 0.02);
    e.outcome.passed = true;
    close(likelihood(p, e), 0.3 * 0.02);
    let unsupported = [1., 0., 0., 0.];
    close(next(0.9, unsupported, p, e), 0.05);
    close(next(0.1, p, unsupported, e), 0.95);
}

#[test]
fn decisions_use_only_previously_completed_updates() {
    let world = World::new(75, true);
    let agent = Agent::baseline();
    for mode in [Mode::Online, Mode::Fixed, Mode::Sensor] {
        let (steps, log) = compare(&world, &agent, mode);
        let mut expected = if mode == Mode::Sensor { 0. } else { 0.5 };
        assert_eq!(steps.len(), STEPS);
        for (i, step) in steps.iter().enumerate() {
            close(log.trust[i], expected);
            let s = world.observe(i);
            let mut raw = [(1. - s.quality) / 3.; 4];
            raw[usize::from(s.value)] = s.quality;
            for (k, p) in raw.into_iter().enumerate() {
                close(step.initial.state[k], p + expected * (log.state[i][k] - p));
            }
            if mode == Mode::Online {
                let a = expected * likelihood(log.state[i], log.history[i]);
                let b = (1. - expected) * likelihood(raw, log.history[i]);
                expected = 0.05 + 0.9 * a / (a + b);
            }
        }
        if mode == Mode::Online {
            assert!(log.trust.iter().any(|&v| (v - 0.5).abs() > 0.01));
        }
    }
}
