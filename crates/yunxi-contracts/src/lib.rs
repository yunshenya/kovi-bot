//! Versioned, platform-free values shared by the controller and the simulated providers.
mod aggregate;
pub mod delivery;
pub mod embodiment;
pub mod identity;
pub use aggregate::*;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Pass,
    Fail,
    Fault,
    Insufficient,
    Unknown,
}

pub const SCHEMA: u16 = 1;
pub const BUDGET: u32 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Purpose {
    Reconcile,
    ReduceWork,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub id: u64,
    pub purpose: Purpose,
    pub roots: Vec<u64>,
    pub deadline: u64,
    pub budget: u32,
    pub verifier: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    Measure,
    Check,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    pub effect: Effect,
    pub version: u16,
    pub cost: u32,
    pub online: bool,
    pub granted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    Probe(Vec<Record>),
    Submit(Recipe),
}

impl Operation {
    pub fn effect(&self) -> Effect {
        match self {
            Self::Probe(_) => Effect::Measure,
            Self::Submit(_) => Effect::Check,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Action {
    pub goal_id: u64,
    pub revision: u32,
    pub id: u64,
    pub attempt: u32,
    pub issued_at: u64,
    pub expires: u64,
    pub capability: Capability,
    pub operation: Operation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Measured(Histogram),
    Checked(Verdict),
    Unavailable,
    Denied,
    NoEvidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub action_id: u64,
    pub attempt: u32,
    pub result: Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Observation(Batch),
    Catalog(Vec<Capability>),
    Receipt(Receipt),
    Wake,
}

/// Times use monotone virtual ticks in one run. Record timestamps have their own business clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub sequence: u64,
    pub occurred_at: u64,
    pub available_at: u64,
    pub event: Event,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grade {
    Observation,
    Experiment,
    Independent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub grade: Grade,
    pub roots: Vec<u64>,
    pub action_id: Option<u64>,
    pub available_at: u64,
}

/// Only public observations and pre-action costs. Never include hidden case labels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Features {
    pub independent_batches: usize,
    pub disagreeing_batches: usize,
    pub records: usize,
    pub replayed_records: usize,
    pub total_work: usize,
    pub available_skills: usize,
    pub capabilities: Vec<Capability>,
}

/// Fixed before dispatch. Results are appended separately, never used to reconstruct this prefix.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub id: u64,
    pub cutoff_at: u64,
    pub remaining: u32,
    pub inputs: Features,
    pub candidates: Vec<Recipe>,
    pub reason: String,
    pub action: Option<Action>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Experience {
    pub sequence: u64,
    pub occurred_at: u64,
    pub available_at: u64,
    pub goal: Option<Goal>,
    pub evidence: Evidence,
    pub decision: Decision,
    pub settled_at: Option<u64>,
    pub outcome: Option<Outcome>,
}
