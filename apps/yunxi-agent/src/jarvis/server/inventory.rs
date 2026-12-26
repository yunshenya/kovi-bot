// SPDX-License-Identifier: GPL-3.0-only
//! 只列当前进程可调用的模型。统计的是业务入口调用，未做因果归因的量保持未知。
use super::*;
use yunxi_runtime::continuous::NeuralSuiteStatus;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Observed {
    Turn,
    Hopfield,
    Router,
    BiRouter,
    Memory,
    Workspace,
    Theory,
    Prosody,
    Naturalness,
    WmGate,
    Inertia,
    Initiative,
    Circadian,
    Autobio,
    Multimodal,
    Sensorimotor,
    Attention,
    Epistemic,
}

const MINUTE: i64 = 60_000;
#[derive(Default, Clone, Copy)]
struct Counts {
    calls: u64,
    changed_due: u64,
}

pub(super) struct Activity {
    since: i64,
    minutes: std::sync::Mutex<BTreeMap<(i64, Observed), Counts>>,
}

impl Default for Activity {
    fn default() -> Self {
        Self {
            since: now_epoch_ms(),
            minutes: Default::default(),
        }
    }
}

impl Activity {
    pub(super) fn start_ms(&self) -> i64 {
        self.since
            .max((now_epoch_ms().div_euclid(MINUTE) - 1439) * MINUTE)
    }

    pub(super) fn observe(&self, key: Observed) {
        self.add(key, now_epoch_ms(), false);
    }

    pub(super) fn schedule(&self, changed: bool) {
        self.add(Observed::Turn, now_epoch_ms(), changed);
    }

    fn add(&self, key: Observed, at: i64, changed: bool) {
        let mut minutes = self.minutes.lock().unwrap_or_else(|p| p.into_inner());
        let minute = at.div_euclid(MINUTE);
        while minutes
            .first_key_value()
            .is_some_and(|((m, _), _)| *m <= minute - 1440)
        {
            minutes.pop_first();
        }
        let row = minutes.entry((minute, key)).or_default();
        row.calls += 1;
        row.changed_due += u64::from(changed);
    }

    fn totals(&self, now: i64) -> BTreeMap<Observed, Counts> {
        let minute = now.div_euclid(MINUTE);
        let mut out = BTreeMap::new();
        let minutes = self.minutes.lock().unwrap_or_else(|p| p.into_inner());
        for ((at, key), v) in minutes.iter() {
            if *at <= minute - 1440 || *at > minute {
                continue;
            }
            let c = out.entry(*key).or_insert_with(Counts::default);
            c.calls += v.calls;
            c.changed_due += v.changed_due;
        }
        out
    }
}

#[derive(Serialize)]
pub(super) struct Entry {
    pub(super) params: usize,
    version: Option<u64>,
    service_calls: Option<u64>,
    changed_schedule: Option<u64>,
    changed_final_action: Option<u64>,
    supervision: Option<&'static str>,
    last_independent_validation_ms: Option<i64>,
}

impl JarvisInner {
    pub(super) fn inventory(&self, s: &NeuralSuiteStatus) -> BTreeMap<&'static str, Entry> {
        use Observed::*;
        let totals = self.activity.totals(now_epoch_ms());
        let mut result = BTreeMap::new();
        let mut add = |name, params, version, kind: Option<Observed>, supervision| {
            let counts = kind.map(|k| totals.get(&k).copied().unwrap_or_default());
            result.insert(
                name,
                Entry {
                    params,
                    version,
                    service_calls: counts.map(|v| v.calls),
                    changed_schedule: counts.filter(|_| kind == Some(Turn)).map(|v| v.changed_due),
                    changed_final_action: None,
                    supervision,
                    last_independent_validation_ms: None,
                },
            );
        };
        let j = self.agent.habit_policy.model.weights();
        let o = self.open_brain.open_action_jepa.weights();
        let i = &self.open_brain.intent_head;
        let n = &self.neural_suite;
        let c = &n.social_cortex;
        let a = yunxi_runtime::continuous::shared_atmosphere_head();
        add(
            "discrete_intact_jepa",
            j.param_count(),
            Some(j.model_version),
            None,
            Some("social_bootstrap_or_checkpoint"),
        );
        add(
            "open_action_intact_jepa",
            o.param_count(),
            Some(o.model_version),
            None,
            Some("open_observation_and_execution_receipt"),
        );
        add(
            "neural_intent_profile_head",
            i.param_count(),
            Some(i.model_version),
            None,
            None,
        );
        add(
            "hopfield_associative_memory",
            s.hopfield_params,
            Some(s.hopfield_version),
            Some(Hopfield),
            None,
        );
        add(
            "dopamine_td_critic",
            s.critic_params,
            Some(s.critic_version),
            None,
            Some("reward_transitions"),
        );
        add(
            "set_attention_encoder",
            s.set_attention_params,
            Some(n.set_attention.weights.model_version),
            Some(Attention),
            None,
        );
        add(
            "neural_tool_router",
            s.router_params,
            Some(s.router_version),
            Some(Router),
            Some("permitted_tool_decisions"),
        );
        add(
            "bi_encoder_open_router",
            s.bi_router_params,
            Some(s.bi_router_version),
            Some(BiRouter),
            Some("permitted_tool_decisions"),
        );
        add(
            "neural_atmosphere_head",
            a.w1.len() + a.b1.len() + a.w2.len() + a.b2.len(),
            None,
            None,
            Some("bootstrap"),
        );
        add(
            "neural_prosody_net",
            s.prosody_params,
            Some(n.prosody.model_version),
            Some(Prosody),
            None,
        );
        add(
            "neural_naturalness_critic",
            s.naturalness_params,
            Some(n.naturalness.model_version),
            Some(Naturalness),
            None,
        );
        add(
            "epistemic_predictor_ensemble",
            s.epistemic_ensemble_params,
            None,
            Some(Epistemic),
            None,
        );
        add(
            "neural_turn_completion_net",
            s.turn_eou_params,
            Some(s.turn_eou_version),
            Some(Turn),
            Some("permitted_speaker_intervals"),
        );
        add(
            "token_micro_transformer",
            s.token_transformer_params,
            Some(c.token_transformer.model_version),
            None,
            None,
        );
        add(
            "neural_social_signal_net",
            s.social_signal_params,
            Some(c.social_signal.model_version),
            None,
            Some("bootstrap"),
        );
        add(
            "neural_address_intent_net",
            s.address_intent_params,
            Some(c.address_intent.model_version),
            None,
            None,
        );
        add(
            "neural_safety_ooc_net",
            s.safety_ooc_params,
            Some(c.safety_ooc.model_version),
            None,
            None,
        );
        add(
            "crowd_cross_attention_router",
            s.crowd_cross_attn_params,
            Some(n.crowd_cross_attn.model_version),
            None,
            None,
        );
        add(
            "neural_spontaneous_initiative_net",
            s.initiative_net_params,
            Some(s.initiative_net_version),
            Some(Initiative),
            Some("confirmed_outreach_and_reply"),
        );
        add(
            "neural_prospective_intent_net",
            s.prospective_net_params,
            Some(s.prospective_net_version),
            None,
            None,
        );
        add(
            "neural_circadian_homeostasis_net",
            s.circadian_ode_params,
            Some(s.circadian_ode_version),
            Some(Circadian),
            None,
        );
        add(
            "neural_multimodal_affect_fusion_net",
            s.multimodal_affect_params,
            Some(s.multimodal_affect_version),
            Some(Multimodal),
            None,
        );
        add(
            "neural_relational_schema_net",
            s.relational_schema_params,
            Some(s.relational_schema_version),
            None,
            None,
        );
        add(
            "neural_memory_policy_modulator",
            s.memory_policy_params,
            Some(s.memory_policy_version),
            Some(Memory),
            None,
        );
        add(
            "neural_cerebellar_timing_net",
            s.cerebellar_timing_params,
            Some(s.cerebellar_timing_version),
            None,
            None,
        );
        add(
            "neural_theory_of_mind_net",
            s.tom_net_params,
            Some(s.tom_net_version),
            Some(Theory),
            None,
        );
        add(
            "neural_mood_inertia_acc_net",
            s.mood_inertia_acc_params,
            Some(s.mood_inertia_acc_version),
            Some(Inertia),
            None,
        );
        add(
            "neural_autobiographical_life_net",
            s.autobio_life_params,
            Some(s.autobio_life_version),
            Some(Autobio),
            None,
        );
        add(
            "neural_working_memory_gate_net",
            s.wm_gate_params,
            Some(s.wm_gate_version),
            Some(WmGate),
            None,
        );
        add(
            "neural_full_duplex_sensorimotor_net",
            s.sensorimotor_params,
            Some(s.sensorimotor_version),
            Some(Sensorimotor),
            None,
        );
        add(
            "neural_global_workspace_transformer",
            s.global_workspace_params,
            Some(s.global_workspace_version),
            Some(Workspace),
            Some("bootstrap_no_live_label_provider"),
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_minutes_and_future_clock_do_not_inflate_serving_counts() {
        let meter = Activity::default();
        meter.add(Observed::Turn, MINUTE, true);
        meter.add(Observed::Turn, 2 * MINUTE, false);
        meter.add(Observed::Turn, 1440 * MINUTE, true);
        meter.add(Observed::Workspace, 1440 * MINUTE, false);
        let recent = meter.totals(1441 * MINUTE);
        assert_eq!(recent[&Observed::Turn].calls, 2);
        assert_eq!(recent[&Observed::Turn].changed_due, 1);
        assert_eq!(recent[&Observed::Workspace].calls, 1);
        assert_eq!(meter.totals(MINUTE)[&Observed::Turn].calls, 1);
        assert!(meter.totals(2880 * MINUTE).is_empty());
    }
}
