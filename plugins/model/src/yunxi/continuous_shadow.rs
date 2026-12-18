// SPDX-License-Identifier: GPL-3.0-only
//! WP-G / WP-H 生产 QQ 只读影子旁路观测器（默认关闭）。
//!
//! 设计红线：
//! - **默认关闭**（`SHADOW_ENABLED = false`，未开启时仅 1 次 `AtomicBool::load(Relaxed)` 立即返回）；
//! - **只读旁路**：绝不发送真实 QQ 消息、绝不触碰 `session_slot()` 全局锁、绝不消耗旧 Surf 业务随机数；
//! - **严格逐空间许可**：只有列入 `allowed_spaces` 的群/私聊才会进入连续环影子运行与自蒸馏样本采集；
//! - **严格脱敏**：报告与自蒸馏样本仅保存 16 维结构化特征、哈希空间标签、动作与回执反馈，绝不存消息正文与原始 QQ 号；
//! - **零额外大模型开销**：直接观察旧 Surf 真实回合的实际结果（说话/调工具/沉默）作为 Layer 2 教师标签，
//!   自动沉淀真实自蒸馏样本并可随时通过管理端触发纯 Rust 2,582 参数 `NeuralHabitNet` 离线训练、门禁晋升与一键回滚。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use surf::runtime::{InboundMessage, Kind};
use yunxi_contracts::identity::{AgentId, SpaceId};
#[cfg(test)]
use yunxi_runtime::continuous::HabitNetWeights;
use yunxi_runtime::continuous::{
    ContinuousAgent, ContinuousConfig, DistillationSource, ExternalAction, HabitAction,
    HabitDistillTrainer, HabitFeatures, HabitPolicy, HabitRolloutMode, HabitTrainConfig,
    HabitTrainOutcome, HybridHabitPolicy, InMemoryCognitiveExecutor, PerceptionEvent,
    PreparedThought, PromotionGateConfig, PromotionVerdict, TURN_TOKEN_DIM, ThoughtProposal,
};

use crate::yunxi::gateway_identity::{map_qq_principal, map_qq_space};

static SHADOW_ENABLED: AtomicBool = AtomicBool::new(false);

/// 显式逐空间影子观测许可（默认全关）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ShadowConsent {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_spaces: HashSet<String>,
}

/// 触发纯 Rust 习惯网自蒸馏训练的请求参数。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ShadowTrainRequest {
    /// 通过门禁后期望切换的灰度模式；默认 `AssistUncertainOnly`（先只接管规则拿不准区域）。
    #[serde(default)]
    pub target_mode: Option<HabitRolloutMode>,
    #[serde(default)]
    pub epochs: Option<usize>,
    #[serde(default)]
    pub min_validation_samples: Option<usize>,
}

/// 主人通过后台即时纠正某个空间/线索的请求。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ShadowCorrectionRequest {
    pub space_key: Option<String>,
    pub cue_tag: Option<String>,
    pub reason: String,
}

/// 只读影子运行与自蒸馏健康报告（不含任何消息正文与原始 QQ 号）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ContinuousShadowReport {
    pub enabled: bool,
    pub allowed_space_count: usize,
    pub rollout_mode: HabitRolloutMode,
    pub neural_active: bool,
    pub active_model_version: Option<u64>,
    pub active_weights_checksum: Option<u64>,
    pub inbound_observed: u64,
    pub dedup_dropped: u64,
    pub legacy_turns_observed: u64,
    pub legacy_speaks_observed: u64,
    pub layer1_evaluations: u64,
    pub layer1_autonomous: u64,
    pub layer1_offload_rate: f64,
    pub layer1_reacts: u64,
    pub layer1_cached_acks: u64,
    pub shadow_layer1_misses: u64,
    pub rule1_escalations: u64,
    pub rule2_escalations: u64,
    pub rule3_escalations: u64,
    pub rule4_audit_escalations: u64,
    pub audit_samples: u64,
    pub audit_agreement_rate: Option<f64>,
    pub drift_alert: bool,
    pub habit_invalidations: u64,
    pub distillation_samples_recorded: u64,
    pub distillation_feedback_backfilled: u64,
    pub buffered_distillation_samples: usize,
    pub max_card_chars: usize,
}

/// 训练接口返回的精简安全摘要（不返回原始样本，含校验和与留出对比）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ShadowTrainResponse {
    pub ok: bool,
    pub promoted: bool,
    pub rollout_mode: HabitRolloutMode,
    pub param_count: usize,
    pub train_samples: usize,
    pub val_samples: usize,
    pub relative_brier_gain: f64,
    pub verdict: PromotionVerdict,
    pub weights_checksum: Option<u64>,
    pub baseline_accuracy: f64,
    pub candidate_accuracy: f64,
    pub baseline_brier: f64,
    pub candidate_brier: f64,
    pub baseline_nll: f64,
    pub candidate_nll: f64,
}

struct SilentSnapshot {
    dense: [f32; 16],
    sequence: Vec<[f32; TURN_TOKEN_DIM]>,
    at_ms: i64,
}

pub(crate) struct ContinuousShadowObserver {
    consent: ShadowConsent,
    agent: ContinuousAgent<HybridHabitPolicy>,
    /// 记录各空间最近一次已升级待 Layer 2（旧 Surf 实际回合）落账的工单。
    pending_prepared: BTreeMap<SpaceId, PreparedThought>,
    /// 记录各空间最近一次由 Layer 1 自主判为沉默时的特征向量与脱敏逐轮序列，用于捕获真实漏答并回补自蒸馏样本。
    last_autonomous_silent: BTreeMap<SpaceId, SilentSnapshot>,
    legacy_turns_observed: u64,
    legacy_speaks_observed: u64,
    shadow_layer1_misses: u64,
    model_version_counter: u64,
}

fn canonical_qq_space_id(key: &str) -> SpaceId {
    map_qq_space(key, None, 1)
        .map(|(s, _)| s.id)
        .unwrap_or_else(|| SpaceId(format!("space:qq:{key}")))
}

impl ContinuousShadowObserver {
    pub(crate) fn new(now_ms: i64) -> Self {
        let mut cfg = ContinuousConfig {
            distillation_source: DistillationSource::LiveAuthorized,
            ..ContinuousConfig::default()
        };
        cfg.distillation_consent.allow_synthetic_and_shadow = false;
        let agent = ContinuousAgent::with_habit(
            AgentId("agent:yunxi:shadow".into()),
            1,
            now_ms,
            cfg,
            HybridHabitPolicy::default(),
        );
        Self {
            consent: ShadowConsent::default(),
            agent,
            pending_prepared: BTreeMap::new(),
            last_autonomous_silent: BTreeMap::new(),
            legacy_turns_observed: 0,
            legacy_speaks_observed: 0,
            shadow_layer1_misses: 0,
            model_version_counter: 0,
        }
    }

    pub(crate) fn set_consent(&mut self, consent: ShadowConsent) {
        let mut allowed_ids = BTreeSet::new();
        for key in &consent.allowed_spaces {
            allowed_ids.insert(canonical_qq_space_id(key));
        }
        self.agent.cfg.distillation_consent.allowed_live_spaces = allowed_ids;
        self.consent = consent;
    }

    /// 观察一条真实 QQ 入站消息（位于 `session_slot()` 锁外，未许可空间直接返回）。
    pub(crate) fn observe_inbound(
        &mut self,
        msg: &InboundMessage,
        owner_qq: Option<&str>,
        member_count: Option<f64>,
        now_ms: f64,
    ) -> bool {
        let key = msg.key();
        if !self.consent.enabled || !self.consent.allowed_spaces.contains(&key) {
            return false;
        }
        let mc_u32 = member_count
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v.round() as u32);
        let Some((space, _conv)) = map_qq_space(&key, mc_u32, 1) else {
            return false;
        };
        let self_id_str = msg.self_id.to_string();
        let principal = map_qq_principal(
            &msg.user_id.to_string(),
            &msg.display_name,
            owner_qq.unwrap_or(""),
            &[],
            &self_id_str,
            true,
        );
        let now_i64 = now_ms.round() as i64;
        let space_id = space.id.clone();
        self.agent.register_space(space);

        // 先结算该空间先前已到点的排期，再注入本条观测。
        self.pump_due_layer1(now_i64);

        let segs = msg.segments.as_array().unwrap_or(&[]);
        let at_self = segs.iter().any(|s| {
            s.get("type").as_str() == Some("at")
                && s.get("data").get("qq").as_str() == Some(self_id_str.as_str())
        });
        let has_media = segs.iter().any(|s| {
            matches!(
                s.get("type").as_str(),
                Some("image" | "mface" | "record" | "video")
            )
        });
        let mentioned_self = msg.kind == Kind::Group
            && (at_self || msg.plain.contains("@芸汐") || msg.plain.contains("芸汐"));
        self.agent.observe(PerceptionEvent::Message {
            space_id: space_id.clone(),
            principal,
            text: msg.plain.clone(),
            mentioned_self,
            quoted_self: msg.quote_target_is_self,
            has_media,
            occurred_at_ms: now_i64,
        });

        // 立刻前瞻性评估（模拟防抖/反射到点），不改变任何生产时钟。
        let eval_at = now_i64 + self.agent.cfg.scheduler.active_debounce_ms.max(2_500);
        let before_ignored = self.agent.metrics.glances_ignored;
        self.pump_due_layer1(eval_at);
        if self.agent.metrics.glances_ignored > before_ignored
            && let Some(st) = self.agent.spaces.get(&space_id)
        {
            let cues = self.agent.habit_policy.affinity_cues();
            let f = HabitFeatures::extract(
                st,
                &self.agent.self_state,
                &self.agent.relationships,
                eval_at,
                cues,
            );
            self.last_autonomous_silent.insert(
                space_id,
                SilentSnapshot {
                    dense: f.dense_vector,
                    sequence: f.turn_sequence,
                    at_ms: now_i64,
                },
            );
        }
        true
    }

    fn pump_due_layer1(&mut self, now_ms: i64) {
        let executor = InMemoryCognitiveExecutor::default();
        let (_l1_entries, prepared) = self.agent.prepare_due_thoughts(now_ms, &executor);
        for prep in prepared {
            self.pending_prepared.insert(prep.space_id.clone(), prep);
        }
    }

    /// 观察旧 Surf 真实回合结束结果作为 Layer 2 教师信号（绝不发真实消息、不存正文）。
    pub(crate) fn observe_legacy_turn_outcome(
        &mut self,
        key: &str,
        delivered_speech: bool,
        used_external_tool: bool,
        now_ms: f64,
    ) -> bool {
        if !self.consent.enabled || !self.consent.allowed_spaces.contains(key) {
            return false;
        }
        let now_i64 = now_ms.round() as i64;
        let space_id = canonical_qq_space_id(key);
        self.legacy_turns_observed = self.legacy_turns_observed.saturating_add(1);
        if delivered_speech {
            self.legacy_speaks_observed = self.legacy_speaks_observed.saturating_add(1);
        }

        let proposal = if delivered_speech {
            ThoughtProposal {
                internal: Vec::new(),
                external: ExternalAction::Say {
                    space_id: space_id.clone(),
                    text: "shadow_say".into(),
                    reply_to: None,
                },
            }
        } else if used_external_tool {
            ThoughtProposal {
                internal: Vec::new(),
                external: ExternalAction::DomainTool {
                    tool: "shadow_tool".into(),
                    payload: String::new(),
                    required_grant: None,
                },
            }
        } else {
            ThoughtProposal::default()
        };

        if let Some(prep) = self.pending_prepared.remove(&space_id) {
            let _ = self
                .agent
                .commit_prepared_thought(prep, proposal, Vec::new(), now_i64);
            self.last_autonomous_silent.remove(&space_id);
            return true;
        }

        // 若 Layer 1 此前自主判为沉默，而旧 Surf 真实大模型实际上开了口 → 记一次真实漏答并补录自蒸馏正样本。
        if delivered_speech
            && let Some(snap) = self.last_autonomous_silent.remove(&space_id)
            && now_i64.saturating_sub(snap.at_ms) <= 5 * 60_000
        {
            self.shadow_layer1_misses = self.shadow_layer1_misses.saturating_add(1);
            self.agent
                .habit_trust
                .bump_volatility(&space_id, 0.25, now_i64);
            if self
                .agent
                .distillation
                .record_with_sequence(
                    &space_id,
                    self.agent.cfg.distillation_source,
                    &self.agent.cfg.distillation_consent,
                    snap.dense,
                    snap.sequence,
                    None,
                    HabitAction::NeedSpeakOrUnderstand,
                    false,
                    now_i64,
                )
                .is_some()
            {
                self.agent.metrics.distillation_samples_recorded += 1;
            }
        }
        true
    }

    /// 响应主人通过后台下发的即时纠正，立即令该空间习惯与程序性缓存失效。
    pub(crate) fn apply_owner_correction(&mut self, req: ShadowCorrectionRequest, now_ms: i64) {
        let space_id = req.space_key.as_deref().map(canonical_qq_space_id);
        self.agent.observe(PerceptionEvent::OwnerCorrection {
            space_id,
            cue_tag: req.cue_tag,
            reason: req.reason,
            occurred_at_ms: now_ms,
        });
    }

    /// 用已采集的真实自蒸馏样本训练 2,582 参数纯 Rust 习惯网；仅过门禁才热切换进影子策略。
    pub(crate) fn train_from_collected(&mut self, req: &ShadowTrainRequest) -> ShadowTrainResponse {
        let samples: Vec<_> = self.agent.distillation.samples.iter().cloned().collect();
        self.model_version_counter = self.model_version_counter.saturating_add(1);
        let mut train_cfg = HabitTrainConfig {
            model_version: self.model_version_counter,
            ..HabitTrainConfig::default()
        };
        if let Some(ep) = req.epochs {
            train_cfg.epochs = ep.clamp(10, 400);
        }
        let mut gate_cfg = PromotionGateConfig::default();
        if let Some(min_val) = req.min_validation_samples {
            gate_cfg.min_validation_samples = min_val.max(4);
        }

        let outcome: HabitTrainOutcome = HabitDistillTrainer::train_and_evaluate(
            &samples,
            &self.agent.habit_policy.rule,
            &train_cfg,
            &gate_cfg,
        );
        let target_mode = req
            .target_mode
            .unwrap_or(HabitRolloutMode::AssistUncertainOnly);
        let promoted = self
            .agent
            .habit_policy
            .promote_if_passed(&outcome, target_mode)
            .unwrap_or(false);
        let checksum = outcome.weights.as_ref().map(|w| w.checksum);

        ShadowTrainResponse {
            ok: true,
            promoted,
            rollout_mode: self.agent.habit_policy.mode,
            param_count: outcome.param_count,
            train_samples: outcome.train_samples,
            val_samples: outcome.val_samples,
            relative_brier_gain: outcome.relative_brier_gain,
            verdict: outcome.verdict,
            weights_checksum: checksum,
            baseline_accuracy: outcome.baseline_val.accuracy,
            candidate_accuracy: outcome.candidate_val.accuracy,
            baseline_brier: outcome.baseline_val.brier_score,
            candidate_brier: outcome.candidate_val.brier_score,
            baseline_nll: outcome.baseline_val.nll,
            candidate_nll: outcome.candidate_val.nll,
        }
    }

    pub(crate) fn rollback_to_rules(&mut self) {
        self.agent.habit_policy.rollback_to_rules();
    }

    #[cfg(test)]
    pub(crate) fn active_weights(&self) -> Option<&HabitNetWeights> {
        self.agent
            .habit_policy
            .active_net
            .as_ref()
            .map(yunxi_runtime::continuous::NeuralHabitNet::weights)
    }

    pub(crate) fn report(&self) -> ContinuousShadowReport {
        let m = &self.agent.metrics;
        let active_weights = self
            .agent
            .habit_policy
            .active_net
            .as_ref()
            .map(yunxi_runtime::continuous::NeuralHabitNet::weights);
        ContinuousShadowReport {
            enabled: self.consent.enabled,
            allowed_space_count: self.consent.allowed_spaces.len(),
            rollout_mode: self.agent.habit_policy.mode,
            neural_active: self.agent.habit_policy.is_neural_active(),
            active_model_version: active_weights.map(|w| w.model_version),
            active_weights_checksum: active_weights.map(|w| w.checksum),
            inbound_observed: m.events_observed,
            dedup_dropped: m.dedup_dropped,
            legacy_turns_observed: self.legacy_turns_observed,
            legacy_speaks_observed: self.legacy_speaks_observed,
            layer1_evaluations: m.layer1_evaluations,
            layer1_autonomous: m.layer1_autonomous,
            layer1_offload_rate: m.layer1_offload_rate(),
            layer1_reacts: m.layer1_reacts,
            layer1_cached_acks: m.layer1_cached_acks,
            shadow_layer1_misses: self.shadow_layer1_misses,
            rule1_escalations: m.rule1_escalations,
            rule2_escalations: m.rule2_escalations,
            rule3_escalations: m.rule3_escalations,
            rule4_audit_escalations: m.rule4_audit_escalations,
            audit_samples: self.agent.audit_stats.total_samples,
            audit_agreement_rate: self.agent.audit_stats.agreement_rate(),
            drift_alert: self.agent.drift_alert(),
            habit_invalidations: m.habit_invalidations,
            distillation_samples_recorded: m.distillation_samples_recorded,
            distillation_feedback_backfilled: m.distillation_feedback_backfilled,
            buffered_distillation_samples: self.agent.distillation.samples.len(),
            max_card_chars: m.max_card_chars,
        }
    }
}

static GLOBAL_SHADOW: OnceLock<Mutex<ContinuousShadowObserver>> = OnceLock::new();

fn global_shadow() -> &'static Mutex<ContinuousShadowObserver> {
    GLOBAL_SHADOW.get_or_init(|| {
        let now_ms = chrono::Utc::now().timestamp_millis();
        Mutex::new(ContinuousShadowObserver::new(now_ms))
    })
}

/// 挂在 `surf_entry.rs`（`session_slot()` 锁外）的只读影子入站入口；默认关闭时 1 次原子读即返。
pub(crate) fn observe_inbound(
    msg: &InboundMessage,
    owner_qq: Option<&str>,
    member_count: Option<f64>,
    now_ms: f64,
) {
    if !SHADOW_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut guard) = global_shadow().lock() {
        let _ = guard.observe_inbound(msg, owner_qq, member_count, now_ms);
    }
}

/// 挂在 `surf_entry.rs` 回合结束处（`session_slot()` 锁外）的只读教师信号入口；默认关闭时 1 次原子读即返。
pub(crate) fn observe_legacy_turn_outcome(
    key: &str,
    delivered_speech: bool,
    used_external_tool: bool,
    now_ms: f64,
) {
    if !SHADOW_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut guard) = global_shadow().lock() {
        let _ =
            guard.observe_legacy_turn_outcome(key, delivered_speech, used_external_tool, now_ms);
    }
}

pub(crate) fn set_global_consent(consent: ShadowConsent) {
    let active = consent.enabled && !consent.allowed_spaces.is_empty();
    if let Ok(mut guard) = global_shadow().lock() {
        guard.set_consent(consent);
    }
    SHADOW_ENABLED.store(active, Ordering::Relaxed);
}

pub(crate) fn global_report() -> ContinuousShadowReport {
    global_shadow()
        .lock()
        .map(|g| g.report())
        .unwrap_or_else(|_| ContinuousShadowObserver::new(0).report())
}

pub(crate) fn train_global_habit(req: &ShadowTrainRequest) -> ShadowTrainResponse {
    global_shadow()
        .lock()
        .map(|mut g| g.train_from_collected(req))
        .unwrap_or_else(|_| ContinuousShadowObserver::new(0).train_from_collected(req))
}

pub(crate) fn rollback_global_habit() -> ContinuousShadowReport {
    if let Ok(mut g) = global_shadow().lock() {
        g.rollback_to_rules();
        g.report()
    } else {
        ContinuousShadowObserver::new(0).report()
    }
}

pub(crate) fn apply_global_owner_correction(
    req: ShadowCorrectionRequest,
) -> ContinuousShadowReport {
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Ok(mut g) = global_shadow().lock() {
        g.apply_owner_correction(req, now_ms);
        g.report()
    } else {
        ContinuousShadowObserver::new(0).report()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use surf::runtime::InboundMessage;

    fn sample_group_msg(group_id: i64, user_id: i64, text: &str) -> InboundMessage {
        InboundMessage {
            kind: Kind::Group,
            conversation_id: group_id,
            user_id,
            self_id: 999_999,
            message_id: 1,
            display_name: "测试群友".into(),
            plain: text.into(),
            segments: surf::js::Val::Arr(Vec::new()),
            is_owner: false,
            quote_target_is_self: false,
            sender_blocked: false,
        }
    }

    #[test]
    fn default_off_and_unconsented_spaces_record_nothing() {
        let mut obs = ContinuousShadowObserver::new(1_797_573_600_000);
        let msg = sample_group_msg(12345, 30001, "@芸汐 在吗");
        assert!(!obs.observe_inbound(&msg, Some("10001"), Some(30.0), 1_797_573_600_000.0));
        assert!(!obs.observe_legacy_turn_outcome("group:12345", true, false, 1_797_573_602_000.0));
        assert_eq!(obs.report().inbound_observed, 0);
        assert_eq!(obs.report().distillation_samples_recorded, 0);

        // 只授权 group:99999，不授权 group:12345 → 12345 仍严格 0 观测。
        let mut allowed = HashSet::new();
        allowed.insert("group:99999".into());
        obs.set_consent(ShadowConsent {
            enabled: true,
            allowed_spaces: allowed,
        });
        assert!(!obs.observe_inbound(&msg, Some("10001"), Some(30.0), 1_797_573_605_000.0));
        assert_eq!(obs.report().inbound_observed, 0);
    }

    #[test]
    fn consented_space_collects_live_distillation_misses_and_supports_owner_correction() {
        let base_ms: i64 = 1_797_573_600_000;
        let mut obs = ContinuousShadowObserver::new(base_ms);
        let mut allowed = HashSet::new();
        allowed.insert("group:12345".into());
        obs.set_consent(ShadowConsent {
            enabled: true,
            allowed_spaces: allowed,
        });

        // 1. 被直呼 → 走 Layer 2 准备工单 → 旧 Surf 实际说话落账 → 记 1 条 LiveAuthorized 自蒸馏样本。
        let m1 = sample_group_msg(12345, 30001, "@芸汐 成都今天冷不冷？");
        assert!(obs.observe_inbound(&m1, Some("10001"), Some(30.0), base_ms as f64));
        assert!(obs.observe_legacy_turn_outcome(
            "group:12345",
            true,
            false,
            (base_ms + 1_500) as f64
        ));

        // 2. 纯水词 → Layer 1 自主沉默，但假设旧 Surf 意外开口 → 捕获真实漏答并补录 1 条自蒸馏正样本。
        let m2 = sample_group_msg(12345, 30002, "哈哈");
        assert!(obs.observe_inbound(&m2, Some("10001"), Some(30.0), (base_ms + 30_000) as f64));
        assert!(obs.observe_legacy_turn_outcome(
            "group:12345",
            true,
            false,
            (base_ms + 32_000) as f64
        ));

        let rep = obs.report();
        assert_eq!(rep.distillation_samples_recorded, 2);
        assert_eq!(rep.shadow_layer1_misses, 1);
        assert!(rep.layer1_autonomous >= 1);

        // 3. 主人即时纠正 → 失效计数加 1。
        obs.apply_owner_correction(
            ShadowCorrectionRequest {
                space_key: Some("group:12345".into()),
                cue_tag: None,
                reason: "这个群先别自动回".into(),
            },
            base_ms + 40_000,
        );
        assert_eq!(obs.report().habit_invalidations, 1);

        // 4. 样本不足 20 条时触发训练 → 门禁坚决拒绝，保持 RuleOnly，不激活神经权重。
        let train_res = obs.train_from_collected(&ShadowTrainRequest::default());
        assert!(!train_res.promoted);
        assert_eq!(train_res.rollout_mode, HabitRolloutMode::RuleOnly);
        assert!(obs.active_weights().is_none());
        assert!(matches!(
            train_res.verdict,
            PromotionVerdict::Rejected { .. }
        ));
    }

    #[test]
    fn shadow_observer_can_train_promote_and_rollback_from_collected_samples() {
        let base_ms: i64 = 1_797_573_600_000;
        let mut obs = ContinuousShadowObserver::new(base_ms);
        let mut allowed = HashSet::new();
        allowed.insert("group:12345".into());
        obs.set_consent(ShadowConsent {
            enabled: true,
            allowed_spaces: allowed,
        });
        // 注入与真实自蒸馏完全同构的脱敏样本流，验证从缓冲训练 → 门禁晋升 → 一键回滚全链路。
        let samples =
            yunxi_runtime::continuous::generate_habit_distillation_dataset(240, 2026_1218);
        for s in samples {
            obs.agent.distillation.samples.push_back(s);
        }
        let res = obs.train_from_collected(&ShadowTrainRequest {
            target_mode: Some(HabitRolloutMode::AssistUncertainOnly),
            epochs: Some(120),
            min_validation_samples: Some(20),
        });
        assert!(res.promoted, "expected promotion: {res:?}");
        assert_eq!(res.rollout_mode, HabitRolloutMode::AssistUncertainOnly);
        assert!(obs.report().neural_active);
        assert!(obs.active_weights().is_some());

        obs.rollback_to_rules();
        assert!(!obs.report().neural_active);
        assert_eq!(obs.report().rollout_mode, HabitRolloutMode::RuleOnly);
        assert!(obs.active_weights().is_none());
    }
}
