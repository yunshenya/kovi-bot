//! Neural turn decision advisor trait.
//!
//! Provides ML-based speak/silent advice to complement or override rule-based
//! turn classification. Injected as `Option<Arc<dyn TurnDecisionAdvisor>>` 
//! into Core runtime, allowing pure-rule operation when None.

use crate::replay::TurnReplay;

/// Advice from a neural turn decision model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnAdvice {
    /// Probability that this turn should speak (0.0 = definitely silent, 1.0 = definitely speak)
    pub speak_probability: f32,
    /// Whether the advisor recommends speaking (speak_probability >= threshold)
    pub should_speak: bool,
}

/// Neural turn decision advisor.
///
/// Implementations wrap lightweight ML models (e.g. CPU-local MLPs) that predict
/// speak/silent from turn features. Core calls this AFTER actions have executed
/// but BEFORE finalizing the TurnReport's replay action, allowing neuro to
/// override the rule-based classification for training/evaluation.
///
/// Full behavioral integration (changing what actions are generated) requires
/// earlier injection in the planning phase, but post-hoc classification enables
/// shadow-mode comparison and gradual rollout.
pub trait TurnDecisionAdvisor: Send + Sync {
    /// Advise whether this turn should speak based on its replay features.
    ///
    /// Returns None if the advisor cannot provide advice (model not loaded,
    /// circuit breaker tripped, feature extraction failed, etc.). Core uses
    /// the rule-based decision when None.
    ///
    /// The replay parameter contains all features needed for prediction:
    /// propensity, salience, attention, priority, scope, event type, state
    /// delta, action results. The advisor extracts its own feature vector.
    fn advise(&self, replay: &TurnReplay) -> Option<TurnAdvice>;
}
