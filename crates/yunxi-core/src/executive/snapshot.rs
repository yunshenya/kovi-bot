//! Bounded, serializable Executive state exposed to planners.

use super::decision_record::DecisionRecord;
use crate::model::CognitiveCapabilitySnapshot;
use crate::world_model::expectation::Expectation;
use serde::{Deserialize, Serialize};

pub const MAX_SNAPSHOT_ITEMS: usize = 8;

pub type ExpectationSnapshot = Expectation;
pub type DecisionRecordSnapshot = DecisionRecord;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExecutiveSnapshot {
    pub pending_expectations: Vec<ExpectationSnapshot>,
    pub recent_decisions: Vec<DecisionRecordSnapshot>,
    pub cognitive_capability: CognitiveCapabilitySnapshot,
    pub version: u64,
}

impl ExecutiveSnapshot {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version == 0
            && (!self.pending_expectations.is_empty() || !self.recent_decisions.is_empty())
        {
            return Err("non-empty Executive snapshot must have a version");
        }
        for (name, length) in [
            ("expectations", self.pending_expectations.len()),
            ("decisions", self.recent_decisions.len()),
        ] {
            if length > MAX_SNAPSHOT_ITEMS {
                return Err(match name {
                    "expectations" => "Executive snapshot has too many expectations",
                    _ => "Executive snapshot has too many decisions",
                });
            }
        }
        for expectation in &self.pending_expectations {
            expectation
                .validate()
                .map_err(|_| "Executive snapshot contains an invalid expectation")?;
        }
        for decision in &self.recent_decisions {
            decision
                .validate()
                .map_err(|_| "Executive snapshot contains an invalid decision")?;
        }
        self.cognitive_capability.validate()
    }
}
