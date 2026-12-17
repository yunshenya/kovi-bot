// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use std::cell::Cell;
use yunxi_lab::study::adaptation::Receipt;

fn receipt(action: u8) -> Receipt {
    Receipt {
        action,
        relay: action,
        quality: 1.,
        age: 4,
    }
}

fn known_wiring() -> Belief {
    Belief::new(&[0, 1, 2, 3].map(receipt))
}

fn close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-12, "{a} vs {b}");
}

#[test]
fn sense_can_correct_a_committed_answer_without_rewriting_it() {
    let mut memory = Memory::new(known_wiring());
    let queried = Cell::new(false);
    let (step, raw, experience) = memory.act(
        Signal {
            value: 3,
            quality: 0.65,
        },
        &Agent::baseline(),
        |probe| {
            assert_eq!(probe, Probe::Sense);
            queried.set(true);
            1
        },
        |action| {
            assert!(queried.get());
            Outcome {
                relay: action,
                passed: action == 1,
            }
        },
    );
    assert_eq!(step.initial.initial, 3);
    assert_eq!(step.initial.state, raw);
    close(step.initial.confidence, 0.65);
    assert_eq!(step.initial.review, 1);
    assert_eq!(experience.sense, Some(1));
    assert_eq!(step.action, 1);
    assert!(step.passed);
}

#[test]
fn review_requires_more_than_its_cost_even_when_it_would_improve_accuracy() {
    // With known wiring a second sensor is worth exactly 0.94 here.
    // At 0.86 initial accuracy its gain only pays for itself.
    for (quality, expected) in [(0.85, 1), (0.86, 0), (0.87, 0)] {
        let mut b = known_wiring();
        b.observe(Signal { value: 2, quality });
        assert_eq!(Initial::commit(&b, Review::Value).review, expected);
        assert_eq!(Initial::commit(&b, Review::Never).review, 0);
        assert_eq!(Initial::commit(&b, Review::Sense).review, 1);
        assert_eq!(Initial::commit(&b, Review::Test).review, 2);
    }
    assert_eq!(best(&[0.25, 0.25 + 5e-13]), 0);
}

#[test]
fn test_uncertain_command_once_and_keep_it_out_of_sensor_history() {
    // Command 0 is already known. Among three equally good unknown
    // commands, test 1 and discover that it emits 2 instead of 3.
    let mut memory = Memory::new(Belief::new(&[receipt(0)]));
    let (step, _, experience) = memory.act(
        Signal {
            value: 3,
            quality: 0.9,
        },
        &Agent::baseline(),
        |probe| {
            assert_eq!(probe, Probe::Test(1));
            2
        },
        |action| {
            let relay = [0, 2, 3, 1][usize::from(action)];
            Outcome {
                relay,
                passed: relay == 3,
            }
        },
    );
    assert_eq!((step.initial.initial, step.initial.review), (1, 3));
    close(step.initial.confidence, (1. - 0.1 / 3.) / 3.);
    assert_eq!(experience.sense, None);
    assert_eq!(step.action, 2);
    assert!(step.passed);
}

#[test]
fn neural_correction_does_not_feed_back_into_the_statistical_prior() {
    let correction = [0., 0., 1., 0.];
    let estimate = |_: [f64; 4], _: Signal, _: &[Experience], _: usize| correction;
    let agent = Agent {
        estimator: Some(&estimate),
        mode: Review::Never,
        memory: Feedback::Hidden,
        window: WINDOW,
    };
    let mut memory = Memory::new(known_wiring());
    let first = Signal {
        value: 3,
        quality: 0.9,
    };
    let (step, raw, _) = memory.act(
        first,
        &agent,
        |_| panic!("disabled review"),
        |a| Outcome {
            relay: a,
            passed: true,
        },
    );
    assert_eq!(step.initial.state, correction);
    assert_eq!(step.action, 2);
    close(raw[3], 0.9);
    let neutral = Signal {
        value: 1,
        quality: 0.25,
    };
    let (_, next) = memory.start(neutral, &agent);
    close(next[3], 0.9 * 0.92 + 0.1 * 0.08 / 3.);
}

#[test]
fn feedback_visibility_and_history_age_follow_the_original_clock() {
    // Reconstruct every prefix from its observations. The estimator sees
    // only completed transitions still inside the window, in time order.
    for (feedback, delay) in [
        (Feedback::Immediate, 0),
        (Feedback::Delayed, 2),
        (Feedback::Hidden, usize::MAX),
    ] {
        for window in [0, 1, 2, WINDOW] {
            let mut memory = Memory::new(Belief::new(&[]));
            let mut log: Vec<(Signal, u8, u8, Outcome)> = Vec::new();
            for now in 0..10usize {
                let visible = now.saturating_sub(delay);
                let mut expected = Belief::new(&[]);
                for (i, &(signal, answer, action, outcome)) in log.iter().enumerate() {
                    expected.observe(signal);
                    expected.review(Probe::Sense, answer);
                    if i < visible {
                        expected.feedback(action, outcome);
                    }
                    expected.advance();
                }
                let signal = Signal {
                    value: (now % 4) as u8,
                    quality: 0.65,
                };
                expected.observe(signal);
                let inspected = Cell::new(false);
                let inspect = |raw: [f64; 4], seen: Signal, history: &[Experience], lag: usize| {
                    inspected.set(true);
                    assert_eq!(raw, expected.state());
                    assert_eq!(signal, seen);
                    assert_eq!(lag, if delay == 2 { now.min(2) } else { 0 });
                    let start = now.saturating_sub(window).min(visible);
                    let rows = &log[start..visible];
                    assert_eq!(history.len(), rows.len());
                    for (e, &(s, answer, _, out)) in history.iter().zip(rows) {
                        assert_eq!((e.signal, e.sense, e.outcome), (s, Some(answer), out));
                    }
                    raw
                };
                let agent = Agent {
                    estimator: Some(&inspect),
                    mode: Review::Sense,
                    memory: feedback,
                    window,
                };
                let (before, _) = memory.start(signal, &agent);
                assert!(inspected.replace(false));
                assert_eq!(before.actions(), expected.actions());
                let answer = ((now + 1) % 4) as u8;
                let (step, _, exp) = memory.act(
                    signal,
                    &agent,
                    |_| answer,
                    |a| Outcome {
                        relay: a,
                        passed: a == 1,
                    },
                );
                assert!(inspected.get());
                log.push((signal, answer, step.action, exp.outcome));
            }
        }
    }
}
