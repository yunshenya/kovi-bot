//! One bounded research episode. No file access, scenario ID, seed, model or clock source.
pub mod continuous;
mod search;

use serde::{Deserialize, Serialize};
use yunxi_contracts::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Observing,
    Waiting,
    Accepted,
    Unresolved(Verdict),
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub recipe: Recipe,
    pub purpose: Purpose,
    pub verifier_version: u16,
    pub provider_version: u16,
    pub proof: Evidence,
    pub family: String,
    // Which independently observable channel agreed last time?
    pub matched_counter: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    skills: Vec<Skill>,
}

impl Memory {
    pub fn skills(&self) -> &[Skill] {
        &self.skills
    }

    pub fn revoke(&mut self, root: u64) {
        self.skills.retain(|s| !s.proof.roots.contains(&root));
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    state: State,
    paused: bool,
    catalog: Vec<Capability>,
    samples: Vec<Batch>,
    sequence: u64,
    now: u64,
    goal: Option<Goal>,
    revision: u32,
    remaining: u32,
    candidates: Vec<Recipe>,
    memory: Memory,
    preferred: Option<Recipe>,
    evidence: Evidence,
    pending: Option<Action>,
    trace: Vec<Experience>,
}

impl Agent {
    pub fn new(memory: Memory) -> Self {
        Self {
            state: State::Observing,
            paused: false,
            catalog: vec![],
            samples: vec![],
            sequence: 0,
            now: 0,
            goal: None,
            revision: 1,
            remaining: BUDGET,
            candidates: vec![],
            memory,
            preferred: None,
            evidence: Evidence {
                grade: Grade::Observation,
                roots: vec![],
                action_id: None,
                available_at: 0,
            },
            pending: None,
            trace: vec![],
        }
    }

    pub fn state(&self) -> State {
        self.state
    }
    pub fn paused(&self) -> bool {
        self.paused
    }
    pub fn memory(&self) -> &Memory {
        &self.memory
    }
    pub fn trace(&self) -> &[Experience] {
        &self.trace
    }
    pub fn goal(&self) -> Option<&Goal> {
        self.goal.as_ref()
    }
    pub fn spent(&self) -> u32 {
        BUDGET - self.remaining
    }
    pub fn pending(&self) -> Option<&Action> {
        self.pending.as_ref()
    }
    pub fn active(&self) -> bool {
        !self.paused && matches!(self.state, State::Observing | State::Waiting)
    }

    pub fn pause(&mut self) {
        self.paused = true;
    }
    pub fn resume(&mut self) {
        self.paused = false;
    }
    pub fn cancel(&mut self) {
        if matches!(self.state, State::Observing | State::Waiting) {
            self.state = State::Cancelled;
            self.paused = false;
        }
    }

    /// The caller checkpoints both sides of this transition before advancing the world.
    pub fn accept(&mut self, input: Envelope) -> Result<Option<Action>, &'static str> {
        if !self.active() {
            return Err("episode stopped or paused");
        }
        if input.sequence != self.sequence + 1
            || input.available_at < self.now
            || input.occurred_at > input.available_at
        {
            return Err("out-of-order or future input");
        }
        self.now = input.available_at;
        self.sequence = input.sequence;
        let mut reason = match input.event {
            Event::Observation(batch) => self.observe(batch),
            Event::Catalog(catalog) => {
                self.catalog = catalog;
                "catalog_changed"
            }
            Event::Receipt(receipt) => self.settle(receipt),
            Event::Wake => "clock",
        };
        let remaining = self.remaining;
        let mut action = None;
        if self.state == State::Waiting && self.pending.is_none() {
            let plan = self.plan();
            reason = plan.0;
            action = plan.1;
        } else if let Some(pending) = &self.pending
            && self.now >= pending.expires
        {
            self.state = State::Unresolved(Verdict::Unknown);
            reason = "receipt_unknown";
        }
        self.trace.push(Experience {
            sequence: input.sequence,
            occurred_at: input.occurred_at,
            available_at: input.available_at,
            goal: self.goal.clone(),
            evidence: self.evidence.clone(),
            decision: Decision {
                id: self.sequence,
                cutoff_at: self.now,
                remaining,
                inputs: self.features(),
                candidates: self.candidates.clone(),
                reason: reason.into(),
                action: action.clone(),
            },
            settled_at: None,
            outcome: None,
        });
        if action.is_some() {
            self.pending.clone_from(&action);
        }
        Ok(action)
    }

    fn features(&self) -> Features {
        let records = self.samples.iter().map(|b| b.rows.len()).sum::<usize>();
        let unique = self
            .samples
            .iter()
            .map(|b| {
                b.rows
                    .iter()
                    .map(|r| r.id)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
            })
            .sum::<usize>();
        Features {
            independent_batches: self.samples.len(),
            disagreeing_batches: self
                .samples
                .iter()
                .filter(|b| b.published != b.counter)
                .count(),
            records,
            replayed_records: records - unique,
            total_work: self.samples.iter().map(|b| b.work).sum(),
            available_skills: self.memory.skills.len(),
            capabilities: self.catalog.clone(),
        }
    }

    fn observe(&mut self, batch: Batch) -> &'static str {
        if let Some(previous) = self.samples.iter().find(|b| b.root == batch.root) {
            if previous != &batch {
                self.state = State::Unresolved(Verdict::Insufficient);
                return "root_conflict";
            }
            return "duplicate";
        }
        if self.goal.is_some() {
            return "goal_frozen";
        }
        self.evidence = Evidence {
            grade: Grade::Observation,
            roots: vec![batch.root],
            action_id: None,
            available_at: self.now,
        };
        self.samples.push(batch);
        let Some(proposal) = search::discover(&self.samples) else {
            return "rest";
        };
        self.evidence.roots.clone_from(&proposal.roots);
        let goal = Goal {
            id: self.sequence,
            purpose: proposal.purpose,
            roots: proposal.roots,
            deadline: self.now + 24,
            budget: BUDGET,
            verifier: SCHEMA,
        };
        self.candidates = proposal.alternatives;
        for skill in self
            .memory
            .skills
            .iter()
            .rev()
            .filter(|s| s.purpose == goal.purpose)
        {
            if skill.verifier_version != goal.verifier
                || !self
                    .catalog
                    .iter()
                    .any(|c| c.effect == Effect::Check && c.version == skill.provider_version)
                || skill.proof.grade != Grade::Independent
            {
                continue;
            }
            let applicable = self.candidates.contains(&skill.recipe)
                && self
                    .samples
                    .iter()
                    .filter(|b| goal.roots.contains(&b.root))
                    .all(|b| {
                        let output = skill.recipe.evaluate(&b.rows);
                        &output
                            == if skill.matched_counter {
                                &b.counter
                            } else {
                                &b.published
                            }
                    });
            if applicable {
                self.preferred = Some(skill.recipe);
                break;
            }
            self.revision += 1;
        }
        self.goal = Some(goal);
        self.state = State::Waiting;
        "propose"
    }

    fn plan(&mut self) -> (&'static str, Option<Action>) {
        let goal = self.goal.as_ref().expect("waiting implies accepted goal");
        let (reason, operation) = if let Some(previous) = self.preferred {
            ("reuse_checked_skill", Operation::Submit(previous))
        } else if let [recipe] = self.candidates.as_slice() {
            ("submit_survivor", Operation::Submit(*recipe))
        } else if let Some(test) = self
            .samples
            .iter()
            .filter(|b| goal.roots.contains(&b.root))
            .find_map(|b| search::experiment(&self.candidates, b))
        {
            (
                if self.revision > 1 {
                    "replan_probe"
                } else {
                    "separate_predictions"
                },
                Operation::Probe(test),
            )
        } else {
            self.state = State::Unresolved(Verdict::Insufficient);
            return ("no_discriminating_test", None);
        };
        let Some(capability) = self
            .catalog
            .iter()
            .find(|c| c.effect == operation.effect())
            .copied()
        else {
            self.state = State::Unresolved(Verdict::Insufficient);
            return ("no_provider", None);
        };
        if !capability.granted || self.now >= goal.deadline || self.remaining < capability.cost {
            self.state = State::Unresolved(Verdict::Insufficient);
            return ("authority_or_budget_exhausted", None);
        }
        if !capability.online {
            return ("await_provider", None);
        }
        self.remaining -= capability.cost;
        let action = Action {
            goal_id: goal.id,
            revision: self.revision,
            id: self.sequence,
            attempt: 1,
            issued_at: self.now,
            expires: goal.deadline.min(self.now + 6),
            capability,
            operation,
        };
        (reason, Some(action))
    }

    fn settle(&mut self, receipt: Receipt) -> &'static str {
        let Some(action) = &self.pending else {
            return "unmatched_receipt";
        };
        let incompatible = matches!(
            (&action.operation, &receipt.result),
            (Operation::Probe(_), Outcome::Checked(_))
                | (Operation::Submit(_), Outcome::Measured(_))
        );
        if (action.id, action.attempt) != (receipt.action_id, receipt.attempt)
            || incompatible
            || self.now >= action.expires
        {
            return "stale_receipt";
        }
        let action = self.pending.take().expect("correlated");
        let prior = &mut self.trace[action.id as usize - 1];
        prior.settled_at = Some(self.now);
        prior.outcome = Some(receipt.result.clone());
        let mut evidence = Evidence {
            grade: Grade::Experiment,
            roots: self.evidence.roots.clone(),
            action_id: Some(action.id),
            available_at: self.now,
        };
        match (action.operation, receipt.result) {
            (Operation::Probe(rows), Outcome::Measured(counts)) => {
                self.candidates
                    .retain(|recipe| recipe.evaluate(&rows) == counts);
                self.evidence = evidence;
                "tested"
            }
            (Operation::Submit(recipe), Outcome::Checked(Verdict::Pass)) => {
                evidence.grade = Grade::Independent;
                self.evidence = evidence.clone();
                let goal = self.goal.as_ref().expect("submitted under goal");
                let sample = self
                    .samples
                    .iter()
                    .find(|b| goal.roots.contains(&b.root))
                    .expect("supported");
                self.memory.skills.push(Skill {
                    recipe,
                    purpose: goal.purpose,
                    verifier_version: goal.verifier,
                    provider_version: action.capability.version,
                    proof: evidence,
                    family: sample.family.clone(),
                    matched_counter: recipe.evaluate(&sample.rows) == sample.counter,
                });
                self.state = State::Accepted;
                "independent_pass"
            }
            (Operation::Submit(recipe), Outcome::Checked(Verdict::Fail)) => {
                self.candidates.retain(|&r| r != recipe);
                self.memory.skills.retain(|s| s.recipe != recipe);
                evidence.grade = Grade::Independent;
                self.evidence = evidence;
                self.preferred = None;
                self.revision += 1;
                if self.candidates.is_empty() {
                    self.state = State::Unresolved(Verdict::Fail);
                }
                "refuted"
            }
            (Operation::Submit(_), Outcome::Checked(other)) => {
                self.state = State::Unresolved(other);
                "unverified"
            }
            (_, Outcome::Unavailable) => {
                self.revision += 1;
                self.catalog
                    .iter_mut()
                    .filter(|c| c.effect == action.capability.effect)
                    .for_each(|c| c.online = false);
                "unavailable"
            }
            (_, Outcome::Denied) => {
                self.state = State::Unresolved(Verdict::Insufficient);
                "authority_revoked"
            }
            _ => {
                self.state = State::Unresolved(Verdict::Insufficient);
                "missing_evidence"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_and_resources_are_checked_before_dispatch() {
        let mut agent = Agent::new(Memory::default());
        let mut input = Envelope {
            sequence: 1,
            occurred_at: 3,
            available_at: 2,
            event: Event::Wake,
        };
        assert!(agent.accept(input.clone()).is_err());
        input.occurred_at = 2;
        agent.accept(input.clone()).unwrap();
        assert!(agent.accept(input).is_err());
        agent.goal = Some(Goal {
            id: 1,
            purpose: Purpose::ReduceWork,
            roots: vec![1, 2, 3],
            deadline: 10,
            budget: BUDGET,
            verifier: SCHEMA,
        });
        agent.state = State::Waiting;
        agent.catalog.push(Capability {
            effect: Effect::Check,
            version: 1,
            cost: 2,
            granted: true,
            online: true,
        });
        agent.candidates.push(Recipe {
            clock: Clock::Received,
            local: false,
            normalize: true,
            unique: true,
            method: Method::Index,
        });
        for (at, remaining, grant) in [(10, 2, true), (9, 1, true), (9, 2, false)] {
            let mut copy = agent.clone();
            copy.now = at;
            copy.remaining = remaining;
            copy.catalog[0].granted = grant;
            assert!(copy.plan().1.is_none());
            assert_eq!(copy.remaining, remaining);
            assert_eq!(copy.state, State::Unresolved(Verdict::Insufficient));
        }
        agent.now = 9;
        agent.remaining = 2;
        assert_eq!(agent.plan().1.unwrap().expires, 10);
        assert_eq!(agent.remaining, 0);
    }
}
