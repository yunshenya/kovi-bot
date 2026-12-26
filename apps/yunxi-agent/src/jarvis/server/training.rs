// SPDX-License-Identifier: GPL-3.0-only
//! 在线学习的许可只取自本机配置。消息载荷、旧快照、认证令牌都不是训练许可。
use super::*;
use std::io;
use yunxi_runtime::continuous::{DistillationConsent, SleepConsolidationReport};

pub(super) fn load(dir: Option<&Path>) -> io::Result<DistillationConsent> {
    let mut consent = DistillationConsent::default();
    if let Some(dir) = dir {
        let path = dir.join("jarvis-training.json");
        match std::fs::read(&path) {
            Ok(data) => {
                consent = serde_json::from_slice(&data).map_err(|err| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{}: {err}", path.display()),
                    )
                })?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    consent.allow_synthetic_and_shadow = false;
    Ok(consent)
}

/// 旧版部分子网在升级词向量时会自动重放全部历史样本。升级期间隔离无法核实来源的
/// 队列，随后原样还给快照。服务睡眠只读取逐行带来源的缓冲。
pub(super) fn rebootstrap(suite: &mut NeuralBrainSuite) {
    let eou = std::mem::take(&mut suite.turn_eou.replay_buffer);
    let social = std::mem::take(&mut suite.social_cortex.online_samples);
    let initiative = std::mem::take(&mut suite.initiative.online_samples);
    let prospective = std::mem::take(&mut suite.prospective.online_samples);
    let multimodal = std::mem::take(&mut suite.multimodal_affect.online_samples);

    if !suite.turn_eou.bootstrapped_with_static_embed
        || suite.turn_eou.schema_version < yunxi_runtime::continuous::TURN_EOU_SCHEMA_VERSION
    {
        suite.turn_eou.rebootstrap_with_current_embedder();
    }
    if !suite.social_cortex.bootstrapped_with_static_embed
        || suite.social_cortex.schema_version
            < yunxi_runtime::continuous::SOCIAL_CORTEX_SCHEMA_VERSION
    {
        suite.social_cortex.rebootstrap_with_current_embedder();
    } else {
        suite.social_cortex.refresh_proto_bank_256();
    }
    if !suite.initiative.bootstrapped_with_static_embed
        || suite.initiative.schema_version < yunxi_runtime::continuous::INITIATIVE_SCHEMA_VERSION
    {
        suite.initiative.rebootstrap_with_current_embedder();
    }
    if !suite.prospective.bootstrapped_with_static_embed
        || suite.prospective.schema_version < PROSPECTIVE_SCHEMA_VERSION
    {
        suite.prospective.rebootstrap_with_current_embedder();
    }
    if !suite.multimodal_affect.bootstrapped_with_static_embed {
        suite.multimodal_affect.rebootstrap_with_current_embedder();
    }
    suite.ensure_all_transformers_upgraded();

    suite.turn_eou.replay_buffer = eou;
    suite.social_cortex.online_samples = social;
    suite.initiative.online_samples = initiative;
    suite.prospective.online_samples = prospective;
    suite.multimodal_affect.online_samples = multimodal;
}

impl JarvisInner {
    /// 开放路由只给模型候选分数。真正选工具的是本轮模型或本地规则，
    /// 未知其随机机制，因此不构造选择概率，也不把预取结果算进自主选择。
    pub(super) fn record_tool_choices(
        &mut self,
        room: &str,
        ranking: &OpenToolRoutePrediction,
        context: &[f32; 16],
        tools: &[ToolExecutionRecord],
        usage: &crate::jarvis::usage::TurnUsage,
        now: i64,
    ) {
        let scores: Vec<_> = ranking
            .ranked
            .iter()
            .map(|s| (s.name.clone(), s.probability))
            .collect();
        let probs: Vec<_> = scores.iter().map(|(_, p)| *p).collect();
        let suite = &mut self.neural_suite;
        let set = suite.conformal.predict_set(&probs);
        self.activity.observe(Observed::Epistemic);
        let (uncertainty, _) = suite
            .epistemic_ensemble
            .epistemic_disagreement(&context.map(f64::from));
        for i in 0..tools.len().max(1) {
            let tool = tools.get(i);
            let chosen = tool.map_or(
                if usage.requests() > 0 && !usage.has_response() {
                    "unknown"
                } else {
                    "none"
                },
                |t| &t.tool,
            );
            let actual_model = usage.requests() > 0;
            let log = &mut suite.propensity_log;
            log.record_decision(
                now,
                room,
                if actual_model {
                    "model_tool_selection"
                } else {
                    "local_turn"
                },
                chosen,
                Vec::new(),
                actual_model,
                set.set_size,
                uncertainty,
                suite.critic.last_value,
            );
            if let Some(row) = log.records.back_mut() {
                row.live_approved = true;
                row.turn = Some(usage.turn);
                row.ranking_scores = scores.clone();
                if let Some(t) = tool {
                    row.execution_id = Some(t.id.clone());
                    row.execution_status = Some(t.status.clone());
                    // 工单在最后一轮思考完成前就可能被批准，回看同一个 ID 的持久回执。
                    let status = if t.status == "pending_approval" {
                        self.approvals
                            .tickets
                            .iter()
                            .find(|ticket| {
                                ticket.id == t.id && ticket.room_id.as_deref() == Some(room)
                            })
                            .map_or(t.status.as_str(), |ticket| ticket.status.as_str())
                    } else {
                        &t.status
                    };
                    log.observe_tool_result(&t.id, status);
                }
            }
        }
    }

    pub(super) fn allows_online(&self, rid: &str) -> bool {
        self.agent
            .cfg
            .distillation_consent
            .allows_online(&SpaceId(rid.to_owned()))
    }

    pub(super) fn allows_text_training(&self, rid: &str) -> bool {
        self.agent
            .cfg
            .distillation_consent
            .allows_text_training(&SpaceId(rid.to_owned()))
    }

    pub(super) fn sleep(&mut self, now_ms: i64) -> SleepConsolidationReport {
        self.neural_suite
            .run_live_sleep_consolidation(&self.agent.cfg.distillation_consent, now_ms)
    }

    pub(super) fn exportable_preferences(&self) -> PreferenceDistillBuffer {
        self.neural_suite
            .pref_buffer
            .for_export(&self.agent.cfg.distillation_consent)
    }

    pub(super) fn commit_preferences(
        &mut self,
        space: &SpaceId,
        pending: PreferenceDistillBuffer,
        accepted: Option<&str>,
    ) {
        let buf = &mut self.neural_suite.pref_buffer;
        let before = buf.total_logged;
        buf.commit_live(space, &self.agent.cfg.distillation_consent, pending);
        if let Some(text) = accepted
            && before < buf.total_logged
            && let Some(row) = buf.records.back()
            && row.live_space.as_ref() == Some(space)
            && row.response == text
        {
            self.last_preference_id
                .insert(space.clone(), row.id.clone());
        }
    }

    /// 纠正只关联本房间最近一轮实际接受的回答。重启、撤权、缓存淘汰时均不猜测。
    pub(super) fn correct_preference(
        &mut self,
        space: &SpaceId,
        id: String,
        reason: String,
        now_ms: i64,
    ) {
        let consent = &self.agent.cfg.distillation_consent;
        if !consent.allows_content(space) {
            return;
        }
        let Some(row) = self
            .neural_suite
            .pref_buffer
            .records
            .iter()
            .rev()
            .find(|row| row.id == id && row.live_space.as_ref() == Some(space))
        else {
            return;
        };
        if consent.allows_online(space) {
            let feat = yunxi_runtime::continuous::extract_expression_features(&row.response);
            self.neural_suite.naturalness.train_step(&feat, 0.0, 0.12);
        }
        let mut pending = PreferenceDistillBuffer::default();
        pending.record(
            row.prompt.clone(),
            row.response.clone(),
            0.0,
            -0.9,
            Some(reason),
            now_ms,
        );
        self.commit_preferences(space, pending, None);
    }
}
