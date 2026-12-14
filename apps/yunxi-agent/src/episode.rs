//! The sole bridge between the simulator and the decision engine.
use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use yunxi_contracts::{BUDGET, Experience, SCHEMA};
use yunxi_lab::{Case, World};
use yunxi_runtime::{Agent, Memory, State};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Episode {
    pub(crate) case: Case,
    pub(crate) seed: u64,
    pub(crate) agent: Agent,
    pub(crate) world: World,
    pub(crate) exhausted: bool,
    pub(crate) prior: Option<(u64, u32)>,
}

impl Episode {
    pub(crate) fn new(case: Case, seed: u64, memory: Memory) -> Self {
        Self {
            case,
            seed,
            agent: Agent::new(memory),
            world: World::new(case, seed),
            exhausted: false,
            prior: None,
        }
    }
    pub(crate) fn after(case: Case, seed: u64, previous: &Episode) -> Result<Self> {
        if !previous.passed() {
            return Err("previous episode has no accepted result".into());
        }
        Ok(Self {
            prior: Some((previous.seed, previous.agent.spent())),
            ..Self::new(case, seed, previous.agent.memory().clone())
        })
    }

    pub(crate) fn active(&self) -> bool {
        !self.exhausted && self.agent.active()
    }

    pub(crate) fn step(&mut self) -> Result<()> {
        if self.active() {
            if let Some(event) = self.world.advance() {
                if let Some(action) = self.agent.accept(event)? {
                    self.world.dispatch(action)?;
                }
            } else {
                self.exhausted = true;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<Self> {
        while self.active() {
            self.step()?;
        }
        Ok(self)
    }

    pub(crate) fn passed(&self) -> bool {
        self.agent.state() == State::Accepted
    }
    pub(crate) fn actions(&self) -> usize {
        self.agent
            .trace()
            .iter()
            .filter(|e| e.decision.action.is_some())
            .count()
    }
    pub(crate) fn chose(&self, reason: &str) -> bool {
        self.agent
            .trace()
            .iter()
            .any(|e| e.decision.reason == reason)
    }

    pub(crate) fn summary(&self) -> Value {
        json!({
            "case":self.case,"seed":self.seed,"state":self.agent.state(),"paused":self.agent.paused(),
            "stream_ended":self.exhausted,
            "prior":self.prior.map(|(seed,spent)|json!({"seed":seed,"spent":spent})),"goal":self.agent.goal(),"tick":self.world.tick(),
            "decisions":self.agent.trace().iter().map(|e|json!({
                "tick":e.decision.cutoff_at,"why":e.decision.reason,
                "hypotheses":e.decision.candidates,"inputs":e.decision.inputs,"action":e.decision.action,"result":e.outcome,
            })).collect::<Vec<_>>(),
            "actions":self.actions(),"executed":self.world.executions(),"spent":self.agent.spent(),
            "reserved_or_unsettled":self.agent.pending(),"skills":self.agent.memory().skills(),
        })
    }

    pub(crate) fn export<'a>(&'a self, branch: &'a str) -> impl Iterator<Item = Row<'a>> {
        self.agent.trace().iter().map(move |e| Row {
            schema: SCHEMA,
            source: "synthetic",
            policy: "version-space-v1",
            seed: self.seed,
            branch,
            terminal: self.agent.state(),
            paused: self.agent.paused(),
            pair_seed: self.seed,
            case: self.case,
            initial_budget: BUDGET,
            event: e,
            // Only an independent business verdict supplies a binary target.
            verified: match &e.outcome {
                Some(yunxi_contracts::Outcome::Checked(v)) => match v {
                    yunxi_contracts::Verdict::Pass => Some(true),
                    yunxi_contracts::Verdict::Fail => Some(false),
                    _ => None,
                },
                _ => None,
            },
        })
    }
}

#[derive(Serialize)]
pub(crate) struct Row<'a> {
    schema: u16,
    source: &'static str,
    policy: &'static str,
    seed: u64,
    branch: &'a str,
    pub(crate) pair_seed: u64,
    terminal: State,
    paused: bool,
    case: Case,
    initial_budget: u32,
    event: &'a Experience,
    verified: Option<bool>,
}

pub(crate) fn practice(seed: u64) -> Result<Episode> {
    Episode::new(
        Case::Discovery,
        seed ^ 0xd1b5_4a32_d192_ed03,
        Memory::default(),
    )
    .finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunxi_contracts::{Clock, Grade, Operation, Outcome, Purpose, Verdict};

    fn run(case: Case) -> Episode {
        Episode::new(case, 42, Memory::default()).finish().unwrap()
    }

    #[test]
    fn same_public_history_requires_the_experiment_to_choose_opposite_rules() {
        let local = run(Case::Discovery);
        let utc = run(Case::Reversal);
        assert!(local.passed() && utc.passed());
        let first = |ep: &Episode| {
            ep.agent
                .trace()
                .iter()
                .find(|e| e.decision.action.is_some())
                .unwrap()
                .decision
                .clone()
        };
        let decision = first(&local);
        assert_eq!(decision, first(&utc));
        assert_eq!(decision.candidates.len(), 2);
        let Operation::Probe(rows) = decision.action.unwrap().operation else {
            panic!("missing probe")
        };
        assert_ne!(
            decision.candidates[0].evaluate(&rows),
            decision.candidates[1].evaluate(&rows)
        );
        assert!(local.agent.memory().skills()[0].recipe.local);
        assert!(!utc.agent.memory().skills()[0].recipe.local);
        assert_eq!(
            local.agent.memory().skills()[0].proof.grade,
            Grade::Independent
        );
        assert_eq!(local.actions(), 2);
    }

    #[test]
    fn repeats_and_noise_cannot_create_support_but_cost_alone_can() {
        for case in [Case::Normal, Case::Noise, Case::Sparse] {
            let ep = run(case);
            assert!(ep.exhausted && ep.agent.goal().is_none());
            assert_eq!(ep.actions(), 0);
        }
        let ep = run(Case::Optimize);
        assert_eq!(ep.agent.goal().unwrap().purpose, Purpose::ReduceWork);
        assert!(ep.passed());
        let ep = run(Case::Discovery);
        let roots = &ep.agent.goal().unwrap().roots;
        assert_eq!(
            roots
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            3
        );
        assert_eq!(
            ep.agent
                .trace()
                .iter()
                .filter(|e| e.decision.reason == "duplicate")
                .count(),
            2
        );
    }

    #[test]
    fn successful_transfer_is_cheaper_and_reversible_on_the_same_snapshot() {
        let mut memory = practice(42).unwrap().agent.memory().clone();
        let root = memory.skills()[0].proof.roots[0];
        let snapshot = Episode::new(Case::Transfer, 42, Memory::default());
        let warm = Episode {
            agent: Agent::new(memory.clone()),
            ..snapshot.clone()
        }
        .finish()
        .unwrap();
        let cold = snapshot.clone().finish().unwrap();
        assert!(warm.passed() && cold.passed());
        assert!(warm.chose("reuse_checked_skill") && warm.agent.spent() < cold.agent.spent());
        assert_ne!(
            warm.agent.memory().skills()[0].family,
            warm.agent.memory().skills()[1].family
        );
        memory.revoke(root);
        assert_eq!(
            cold,
            Episode {
                agent: Agent::new(memory),
                ..snapshot
            }
            .finish()
            .unwrap()
        );
    }

    #[test]
    fn reject_changed_preconditions_and_retire_refuted_skills() {
        let memory = practice(42).unwrap().agent.memory().clone();
        let shift = Episode::new(Case::Shift, 42, memory.clone())
            .finish()
            .unwrap();
        assert!(shift.chose("replan_probe") && !shift.chose("reuse_checked_skill"));
        assert_eq!(
            shift.agent.memory().skills().last().unwrap().recipe.clock,
            Clock::Received
        );
        let flip = Episode::new(Case::Reversal, 42, memory).finish().unwrap();
        assert!(flip.passed() && flip.chose("reuse_checked_skill"));
        assert!(
            flip.agent
                .trace()
                .iter()
                .any(|e| e.outcome == Some(Outcome::Checked(Verdict::Fail)))
        );
        assert_eq!(flip.agent.memory().skills().len(), 1);
        assert!(!flip.agent.memory().skills()[0].recipe.local);
    }

    #[test]
    fn missing_delayed_and_faulty_evidence_never_authorize_a_retry() {
        for (case, verdict, actions) in [
            (Case::Lost, Verdict::Unknown, 1),
            (Case::Impossible, Verdict::Insufficient, 1),
            (Case::Outside, Verdict::Insufficient, 1),
            (Case::Revoked, Verdict::Insufficient, 1),
            (Case::VerifierFault, Verdict::Fault, 2),
        ] {
            let ep = run(case);
            assert_eq!(ep.agent.state(), State::Unresolved(verdict));
            assert_eq!(ep.actions(), actions);
            assert!(ep.agent.memory().skills().is_empty());
            assert!(!ep.export("test").any(|r| r.verified.is_some()));
        }
        let ep = run(Case::Delayed);
        assert!(ep.passed());
        assert_eq!(ep.actions(), 2);
        assert_eq!(
            ep.export("test")
                .filter(|r| r.verified == Some(true))
                .count(),
            1
        );
        for e in ep.agent.trace() {
            assert!(
                e.occurred_at <= e.available_at && e.evidence.available_at <= e.decision.cutoff_at
            );
            if e.decision.action.is_some() {
                assert_eq!(e.settled_at, Some(e.decision.cutoff_at + 4));
            }
        }
    }

    #[test]
    fn interruption_at_every_tick_preserves_outbox_budget_and_tool_version() {
        let baseline = run(Case::Recovery);
        assert!(baseline.passed() && baseline.chose("await_provider"));
        assert_eq!(baseline.agent.spent(), 4);
        assert_eq!(baseline.world.executions(), 2);
        assert_eq!(baseline.agent.memory().skills()[0].provider_version, 2);
        let mut ep = Episode::new(Case::Recovery, 42, Memory::default());
        while ep.active() {
            ep.step().unwrap();
            ep.agent.pause();
            let frozen = ep.clone();
            ep.step().unwrap();
            assert_eq!(ep, frozen);
            let mut restored: Episode =
                serde_json::from_slice(&serde_json::to_vec(&ep).unwrap()).unwrap();
            restored.agent.resume();
            assert_eq!(restored.finish().unwrap(), baseline);
            ep.agent.resume();
        }
    }

    #[test]
    fn cancellation_and_stale_receipts_cannot_advance_a_goal() {
        let mut ep = Episode::new(Case::Discovery, 42, Memory::default());
        while ep.active() && ep.agent.pending().is_none() {
            ep.step().unwrap();
        }
        let stale = ep.world.advance().unwrap();
        let mut mismatched = stale.clone();
        let yunxi_contracts::Event::Receipt(r) = &mut mismatched.event else {
            panic!("receipt expected")
        };
        r.attempt += 1;
        assert_eq!(ep.agent.accept(mismatched).unwrap(), None);
        assert!(ep.agent.pending().is_some());
        assert!(ep.agent.accept(stale).is_err());
        ep.agent.cancel();
        ep.agent.resume();
        assert_eq!(ep.agent.state(), State::Cancelled);
        assert!(!ep.active());
        assert_eq!(ep.actions(), 1);
    }
}
