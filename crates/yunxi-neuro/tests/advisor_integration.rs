//! Integration tests for TurnDecisionAdvisor implementation.
//!
//! Tests the wiring between NeuroRuntime and yunxi-core's decision flow.

use yunxi_core::{TurnAdvice, TurnDecisionAdvisor};
use yunxi_neuro::{NeuroConfig, NeuroRuntime};

/// Fake advisor that always returns None (unavailable/disabled).
struct DisabledAdvisor;
impl TurnDecisionAdvisor for DisabledAdvisor {
    fn advise(&self, _replay: &yunxi_core::TurnReplay) -> Option<TurnAdvice> {
        None
    }
}

/// Fake advisor that always recommends speaking.
struct AlwaysSpeakAdvisor;
impl TurnDecisionAdvisor for AlwaysSpeakAdvisor {
    fn advise(&self, _replay: &yunxi_core::TurnReplay) -> Option<TurnAdvice> {
        Some(TurnAdvice {
            speak_probability: 0.9,
            should_speak: true,
        })
    }
}

/// Fake advisor that always recommends silence.
struct AlwaysSilentAdvisor;
impl TurnDecisionAdvisor for AlwaysSilentAdvisor {
    fn advise(&self, _replay: &yunxi_core::TurnReplay) -> Option<TurnAdvice> {
        Some(TurnAdvice {
            speak_probability: 0.1,
            should_speak: false,
        })
    }
}

#[test]
fn disabled_advisor_returns_none() {
    let advisor = DisabledAdvisor;
    let replay = create_test_replay("silent");

    assert!(advisor.advise(&replay).is_none());
}

#[test]
fn always_speak_advisor_recommends_speak() {
    let advisor = AlwaysSpeakAdvisor;
    let replay = create_test_replay("silent");

    let advice = advisor
        .advise(&replay)
        .expect("Advisor should return advice");
    assert!(advice.should_speak);
    assert!(advice.speak_probability > 0.5);
}

#[test]
fn always_silent_advisor_recommends_silent() {
    let advisor = AlwaysSilentAdvisor;
    let replay = create_test_replay("speak");

    let advice = advisor
        .advise(&replay)
        .expect("Advisor should return advice");
    assert!(!advice.should_speak);
    assert!(advice.speak_probability < 0.5);
}

#[test]
fn neuro_runtime_without_model_returns_none() {
    // NeuroRuntime with enabled=false should return None
    let config = NeuroConfig {
        enabled: false,
        model_dir: "/nonexistent".to_string(),
        heads: std::collections::HashMap::new(),
    };
    let runtime = NeuroRuntime::new(config);
    let replay = create_test_replay("silent");

    assert!(
        runtime.advise(&replay).is_none(),
        "Disabled runtime should return None"
    );
}

#[test]
fn neuro_runtime_implements_turn_decision_advisor() {
    // This test verifies that NeuroRuntime properly implements the trait
    // Even without a loaded model, it should not panic
    let config = NeuroConfig {
        enabled: false,
        model_dir: "/nonexistent".to_string(),
        heads: std::collections::HashMap::new(),
    };
    let runtime: Box<dyn TurnDecisionAdvisor> = Box::new(NeuroRuntime::new(config));
    let replay = create_test_replay("silent");

    // Should return None when disabled, not panic
    assert!(runtime.advise(&replay).is_none());
}

/// Helper to create a minimal TurnReplay for testing.
fn create_test_replay(chosen_action: &str) -> yunxi_core::TurnReplay {
    use yunxi_core::replay::{DETERMINISTIC_PROPENSITY, REPLAY_POLICY_VERSION, TurnReplay};

    TurnReplay {
        policy_version: REPLAY_POLICY_VERSION.to_owned(),
        propensity: DETERMINISTIC_PROPENSITY,
        action_set: vec![chosen_action.to_owned()],
        chosen_action: chosen_action.to_owned(),
        event_type: "message_received".to_owned(),
        scope_kind: "conversation".to_owned(),
        priority: "normal".to_owned(),
        attention: "attend".to_owned(),
        attention_reason: "direct_conversation".to_owned(),
        salience: 50,
        state_delta: "test_delta".to_owned(),
        delivered: false,
        action_results: 0,
        expression_disposition: None,
        decision_source: None,
        decision_reason: None,
        hour_of_day: Some(12),
        pre_decision: None,
    }
}
