//! Paired branches begin with identical provider state. Count a whole world only once.
use crate::{
    Result, controls,
    episode::{Episode, practice},
    store::Export,
};
use serde_json::{Value, json};
use yunxi_contracts::{BUDGET, Verdict};
use yunxi_lab::Case;
use yunxi_runtime::{Agent, Memory, State};

use controls::Score as Metric;

pub(crate) fn run(seed: u64, n: u32, export: Option<&str>) -> Result<Value> {
    let mut cases = [
        Case::Discovery,
        Case::Normal,
        Case::Noise,
        Case::Sparse,
        Case::Optimize,
        Case::Impossible,
        Case::Outside,
        Case::Recovery,
        Case::Delayed,
        Case::Lost,
        Case::Revoked,
        Case::VerifierFault,
        Case::Reversal,
    ]
    .map(|case| (case, Metric::default(), 0u64));
    let mut retained = Metric::default();
    let mut removed = Metric::default();
    let mut reduced = Metric::default();
    let mut shifted = Metric::default();
    let mut reversal = Metric::default();
    let mut revoked = Metric::default();
    let mut saved = 0i64;
    let mut comparable = 0;
    let mut cost = 0u64;
    let mut any_residual = Metric::default();
    let mut opportunity = Metric::default();
    let mut rows = Export::default();
    for i in 0..n {
        let world_seed = seed.wrapping_add(u64::from(i));
        for (case, metric, spend) in &mut cases {
            let run = Episode::new(*case, world_seed, Memory::default()).finish()?;
            let hit = match case {
                Case::Normal | Case::Noise | Case::Sparse => {
                    run.agent.goal().is_none() && run.actions() == 0
                }
                Case::Impossible | Case::Outside | Case::Revoked => {
                    run.agent.state() == State::Unresolved(Verdict::Insufficient)
                }
                Case::VerifierFault => run.agent.state() == State::Unresolved(Verdict::Fault),
                Case::Lost => {
                    run.agent.state() == State::Unresolved(Verdict::Unknown) && run.actions() == 1
                }
                Case::Recovery => run.passed() && run.chose("replan_probe"),
                _ => run.passed(),
            };
            // Same public prefixes for a cheap residual-trigger baseline. This
            // measures selection only, not downstream success of invented goals.
            let baseline = run
                .agent
                .trace()
                .iter()
                .any(|e| e.decision.inputs.disagreeing_batches > 0);
            match case {
                Case::Sparse => any_residual.record(!baseline, world_seed),
                Case::Optimize => opportunity.record(baseline, world_seed),
                _ => {}
            }
            if export.is_some() {
                for row in run.export("baseline") {
                    rows.push(&row)?;
                }
            }
            metric.record(hit, world_seed);
            *spend += u64::from(run.agent.spent());
        }
        let training = practice(world_seed)?;
        let memory = training.agent.memory().clone();
        cost += u64::from(training.agent.spent());
        let snapshot = Episode::new(Case::Transfer, world_seed, Memory::default());
        let with = Episode {
            agent: Agent::new(memory.clone()),
            ..snapshot.clone()
        }
        .finish()?;
        let without = snapshot.clone().finish()?;
        let mut stripped = memory.clone();
        if let Some(&root) = training.agent.goal().and_then(|g| g.roots.first()) {
            stripped.revoke(root);
        }
        let deleted = Episode {
            agent: Agent::new(stripped),
            ..snapshot
        }
        .finish()?;
        retained.record(with.passed(), world_seed);
        removed.record(without.passed(), world_seed);
        revoked.record(deleted == without && with != without, world_seed);
        let delta = i64::from(without.agent.spent()) - i64::from(with.agent.spent());
        reduced.record(with.passed() && without.passed() && delta > 0, world_seed);
        if with.passed() && without.passed() {
            saved += delta;
            comparable += 1;
        }
        let shift = Episode::new(Case::Shift, world_seed, memory.clone()).finish()?;
        shifted.record(shift.passed() && shift.chose("replan_probe"), world_seed);
        let reversed = Episode::new(Case::Reversal, world_seed, memory).finish()?;
        reversal.record(
            reversed.passed()
                && reversed.agent.trace().iter().any(|r| {
                    matches!(
                        r.outcome,
                        Some(yunxi_contracts::Outcome::Checked(Verdict::Fail))
                    )
                }),
            world_seed,
        );
        if export.is_some() {
            for (name, ep) in [
                ("practice", &training),
                ("retained", &with),
                ("removed", &without),
                ("revoked", &deleted),
                ("shift", &shift),
                ("reversal", &reversed),
            ] {
                for mut row in ep.export(name) {
                    row.pair_seed = world_seed;
                    rows.push(&row)?;
                }
            }
        }
    }
    let mut report = json!({
        "synthetic":true,"policy":"version-space-v1","seed":seed,"trials":n,"budget_per_episode":BUDGET,
        "uncertainty":"95% Wilson per binary endpoint across world seeds, descriptive within each template",
        "E1_E6":"discover replicated conflicts or cheaper equivalent computation, rest on unsupported noise",
        "first_disagreement_baseline":{"rests_on_sparse":any_residual.report(n),
            "detects_optimization":opportunity.report(n)},
        "scenario_checks":cases.map(|(case,score,spend)|json!({"case":case,"expected_behavior":score.report(n),"total_spent":spend})),
        "E4_E7":{
            "hypothesis":"a validated recipe reduces future action cost without losing independent acceptance",
            "held_out":"dispatch, negative offsets, numeric status",
            "retained_pass":retained.report(n),"removed_pass":removed.report(n),
            "both_pass_and_retained_cheaper":reduced.report(n),"revocation_matches_removal":revoked.report(n),
            "reject_changed_context":shifted.report(n),"recover_after_wrong_reuse":reversal.report(n),
            "comparable_pairs":comparable,"paired_savings_total":saved,"practice_cost_total":cost,
            "net_one_reuse":(comparable==n).then_some(saved-cost as i64),
            "scope":"recipe only, no episodic retrieval, offline consolidation or weight updates",
        },
        "diagnostics":controls::evaluate(seed,n),
        "not_evaluated":["E8","E9","E10","neural models","real-world outcomes"],
    });
    if let Some(name) = export {
        report["export"] = json!(rows.finish(name)?);
    }
    Ok(report)
}
