// SPDX-License-Identifier: GPL-3.0-only
//! 只读影子对拍器（Shadow Comparison Runner）。
//!
//! 将同一段真实/回放事件流并行喂给：
//! - 旧回合制 Surf 基线统计（每条入站消息均触发一次回合/模型评估口径）；
//! - 新三层连续感知行动环（Layer 0 反射与去重 + Layer 1 基底节习惯网与 4 条仲裁 + Layer 2 深思）。
//!
//! 绝不持有真实外部发送权，只输出可量化对比报告：Token 节省率（Layer 1 自主消化占比）、
//! 4 条仲裁规则触发分布、规则 4 随机抽检复评一致率与漂移告警、直呼首答 P95 时延与发言密度。

use serde::{Deserialize, Serialize};
use yunxi_contracts::identity::{
    AccountBinding, AgentId, PlatformKind, Principal, PrincipalId, PrincipalRole, Space, SpaceId,
    SpaceKind,
};

use super::action::{ExternalAction, ThoughtProposal};
use super::habit::{CalibratedRuleHabit, HabitPolicy};
use super::loop_engine::{ContinuousAgent, ContinuousConfig, Thinker};
use super::scheduler::{PerceptionEvent, TriggerReason};
use super::situation_card::SituationCard;

/// 影子对拍量化报告。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShadowComparisonReport {
    /// 脚本重放估算每次深思恰好调用一次。实际服务的请求数和用量由 HTTP 层单独记录。
    pub estimate_only: bool,
    pub total_events: u64,
    pub legacy_estimated_llm_calls: u64,
    pub continuous_llm_calls: u64,
    pub llm_call_reduction_ratio: f64,
    pub dedup_dropped: u64,
    pub layer1_evaluations: u64,
    pub layer1_autonomous: u64,
    pub layer1_offload_rate: f64,
    pub layer1_reacts: u64,
    pub layer1_cached_acks: u64,
    pub habit_invalidations: u64,
    pub distillation_samples_recorded: u64,
    pub distillation_feedback_backfilled: u64,
    pub rule1_escalations: u64,
    pub rule2_escalations: u64,
    pub rule3_escalations: u64,
    pub rule4_audit_samples: u64,
    pub audit_samples: u64,
    pub audit_agreement_rate: Option<f64>,
    pub drift_alert: bool,
    pub external_speaks: u64,
    pub external_reacts: u64,
    pub hard_rejections: u64,
    pub max_card_chars: usize,
    pub direct_reflex_p95_ms: Option<i64>,
}

/// 只读影子运行器：只观测与记账，绝不执行真实网络发信。
pub struct ShadowRunner<P: HabitPolicy = CalibratedRuleHabit> {
    pub agent: ContinuousAgent<P>,
    legacy_estimated_llm_calls: u64,
}

impl ShadowRunner<CalibratedRuleHabit> {
    pub fn new(agent_id: AgentId, generation: u64, now_ms: i64, cfg: ContinuousConfig) -> Self {
        Self {
            agent: ContinuousAgent::new(agent_id, generation, now_ms, cfg),
            legacy_estimated_llm_calls: 0,
        }
    }
}

impl<P: HabitPolicy> ShadowRunner<P> {
    pub fn register_space(&mut self, space: Space) {
        self.agent.register_space(space);
    }

    /// 吸收一条影子观测，同时记录旧回合制口径下的预期 LLM 调用次数。
    pub fn observe_shadow(&mut self, event: PerceptionEvent, legacy_would_call_llm: bool) {
        if legacy_would_call_llm {
            self.legacy_estimated_llm_calls = self.legacy_estimated_llm_calls.saturating_add(1);
        }
        self.agent.observe(event);
    }

    pub fn advance_shadow<T: Thinker>(&mut self, now_ms: i64, thinker: &mut T) {
        let _ = self.agent.advance_to(now_ms, thinker);
    }

    pub fn report(&self) -> ShadowComparisonReport {
        let m = &self.agent.metrics;
        let reduction = if self.legacy_estimated_llm_calls == 0 {
            0.0
        } else {
            1.0 - (m.thoughts_run as f64 / self.legacy_estimated_llm_calls as f64)
        };
        ShadowComparisonReport {
            total_events: m.events_observed,
            estimate_only: true,
            legacy_estimated_llm_calls: self.legacy_estimated_llm_calls,
            continuous_llm_calls: m.thoughts_run,
            llm_call_reduction_ratio: reduction,
            dedup_dropped: m.dedup_dropped,
            layer1_evaluations: m.layer1_evaluations,
            layer1_autonomous: m.layer1_autonomous,
            layer1_offload_rate: m.layer1_offload_rate(),
            layer1_reacts: m.layer1_reacts,
            layer1_cached_acks: m.layer1_cached_acks,
            habit_invalidations: m.habit_invalidations,
            distillation_samples_recorded: m.distillation_samples_recorded,
            distillation_feedback_backfilled: m.distillation_feedback_backfilled,
            rule1_escalations: m.rule1_escalations,
            rule2_escalations: m.rule2_escalations,
            rule3_escalations: m.rule3_escalations,
            rule4_audit_samples: m.rule4_audit_samples,
            audit_samples: self.agent.audit_stats.total_samples,
            audit_agreement_rate: self.agent.audit_stats.agreement_rate(),
            drift_alert: self.agent.drift_alert(),
            external_speaks: m.external_speaks,
            external_reacts: m.external_reacts,
            hard_rejections: m.hard_rejections,
            max_card_chars: m.max_card_chars,
            direct_reflex_p95_ms: p95_i64(&m.reflex_latencies_ms),
        }
    }
}

// 影子回放保留最近窗口内的精确 P95，不拿直方图上界冒充真实测量。
fn p95_i64(values: &std::collections::VecDeque<i64>) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted: Vec<i64> = values.iter().copied().collect();
    sorted.sort_unstable();
    let idx = ((sorted.len() * 95).div_ceil(100)).saturating_sub(1);
    sorted.get(idx).copied()
}

struct ShadowDemoThinker;

impl Thinker for ShadowDemoThinker {
    fn think(
        &mut self,
        _card: &SituationCard,
        space: &Space,
        trigger: &TriggerReason,
    ) -> ThoughtProposal {
        match trigger {
            TriggerReason::Reflex(_) => ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: space.id.clone(),
                    text: "在呢，刚看到你叫我".into(),
                    reply_to: None,
                },
            },
            TriggerReason::HabitEscalated { rule: 4, .. } => {
                // 规则 4 复评默认同意 Layer 1 的克制沉默。
                ThoughtProposal::default()
            }
            TriggerReason::HabitEscalated { rule: 1, .. } => ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: space.id.clone(),
                    text: "我也觉得今天成都这边凉快不少".into(),
                    reply_to: None,
                },
            },
            _ => ThoughtProposal::default(),
        }
    }
}

/// 运行一组 120 事件的多群混合影子对拍演示，输出可核验的三层决策降本增效指标。
pub fn run_default_shadow_comparison() -> ShadowComparisonReport {
    let base_ms: i64 = 1_797_573_600_000;
    let mut runner = ShadowRunner::new(
        AgentId("agent:yunxi".into()),
        1,
        base_ms,
        ContinuousConfig::default(),
    );
    let group = Space {
        id: SpaceId("group:shadow-1".into()),
        kind: SpaceKind::Group,
        platform: PlatformKind::Qq,
        external_key: "group:shadow-1".into(),
        member_count: Some(42),
        quiet_hours: None,
    };
    runner.register_space(group.clone());

    let peer_stranger = Principal {
        id: PrincipalId("p:stranger".into()),
        role: PrincipalRole::Peer,
        callable_name: "路人".into(),
        bindings: vec![AccountBinding {
            platform: PlatformKind::Qq,
            external_id: "80001".into(),
            binding_version: 1,
            verified: true,
            revoked_at: None,
        }],
    };
    let peer_close = Principal {
        id: PrincipalId("p:close".into()),
        role: PrincipalRole::Peer,
        callable_name: "小雨".into(),
        bindings: vec![AccountBinding {
            platform: PlatformKind::Qq,
            external_id: "80002".into(),
            binding_version: 1,
            verified: true,
            revoked_at: None,
        }],
    };
    let rel = runner
        .agent
        .relationships
        .get_or_create(peer_close.id.clone(), base_ms - 600_000);
    for k in 0..8 {
        rel.record_reciprocal_exchange(&group.id, false, 0.12, base_ms - 500_000 + k * 20_000);
    }

    let mut thinker = ShadowDemoThinker;
    for i in 0..120 {
        // 每 90 秒一条，覆盖 3 小时真实群聊节律（既测长时段省 token，也测每小时配额护栏）。
        let t = base_ms + (i as i64) * 90_000;
        let (principal, text, mention) = match i % 20 {
            0 => (peer_close.clone(), "@芸汐 你今天在忙啥呀".to_string(), true),
            5 => (
                peer_close.clone(),
                "成都今天下雨了吗，出门要带伞不？".to_string(),
                false,
            ),
            10 => (peer_close.clone(), "好耶！".to_string(), false),
            _ => (peer_stranger.clone(), "哈哈".to_string(), false),
        };
        runner.observe_shadow(
            PerceptionEvent::Message {
                space_id: group.id.clone(),
                principal: principal.clone(),
                text: text.clone(),
                mentioned_self: mention,
                quoted_self: false,
                has_media: false,
                occurred_at_ms: t,
            },
            true,
        );
        // 模拟网关偶发重复推送，验证 Layer 0 去重。
        if i % 30 == 1 {
            runner.observe_shadow(
                PerceptionEvent::Message {
                    space_id: group.id.clone(),
                    principal,
                    text,
                    mentioned_self: mention,
                    quoted_self: false,
                    has_media: false,
                    occurred_at_ms: t + 200,
                },
                true,
            );
        }
        // 先推进 500ms 触发 Layer 0 直呼反射，再推进到 2500ms 触发非直呼防抖进入 Layer 1。
        runner.advance_shadow(t + 500, &mut thinker);
        runner.advance_shadow(t + 2_500, &mut thinker);
    }

    runner.report()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shadow_comparison_demonstrates_llm_offload_and_audit_sampling() {
        let report = run_default_shadow_comparison();
        assert_eq!(report.total_events, 124);
        assert!(
            report.dedup_dropped >= 3,
            "expected dedup drops: {report:?}"
        );
        assert!(
            report.llm_call_reduction_ratio >= 0.65,
            "expected >=65% LLM call reduction, got {:.2}",
            report.llm_call_reduction_ratio
        );
        assert!(
            report.layer1_offload_rate >= 0.70,
            "expected >=70% Layer 1 offload, got {:.2}",
            report.layer1_offload_rate
        );
        assert!(report.layer1_reacts >= 1, "expected autonomous L1 react");
        assert!(report.rule1_escalations >= 1, "expected Rule 1 escalation");
        assert!(report.rule4_audit_samples >= 1, "expected Rule 4 audit");
        // 3 小时内小群每小时非点名上限 4 次，最多 12 次外发，绝不超配额。
        assert!(
            report.external_speaks + report.external_reacts <= 18,
            "speaks+reacts bounded: {report:?}"
        );
        assert!(
            report.direct_reflex_p95_ms.is_some_and(|ms| ms <= 1_000),
            "expected reflex P95 <= 1s: {:?}",
            report.direct_reflex_p95_ms
        );
    }
}
