// SPDX-License-Identifier: GPL-3.0-only
//! 独立抽检仅发送冻结的数值特征。忙碌、超预算和失败都不回退到业务思考。
use super::*;
use std::time::Instant;
use yunxi_runtime::continuous::{HabitAction, PendingAuditContext};

pub(super) const LIMIT: usize = 8;

#[derive(Default)]
pub(super) struct Budget(VecDeque<Instant>);

impl Budget {
    fn reserve(&mut self, now: Instant) -> bool {
        self.0
            .retain(|t| now.saturating_duration_since(*t) < Duration::from_secs(3600));
        if self.0.len() >= LIMIT {
            return false;
        }
        self.0.push_back(now);
        true
    }
}

fn eligible(g: &JarvisInner, room: &SpaceId, seq: u64) -> bool {
    let cfg = &g.agent.cfg;
    !g.agent.halted
        && g.agent.spaces.contains_key(room)
        && g.cancel_seq(&room.0) == seq
        && cfg.distillation_consent.allowed_live_spaces.contains(room)
        && cfg.distillation_consent.allows_online(room)
}

impl JarvisAppState {
    pub(super) fn submit_audit(&self, g: &JarvisInner, sample: PendingAuditContext) {
        let seq = g.cancel_seq(&sample.space_id.0);
        if !self.llm_cfg.is_live_enabled() || !eligible(g, &sample.space_id, seq) {
            return;
        }
        // 复评最多一个在途请求，放弃忙时样本，绝不占业务调度名额。
        let Ok(mut budget) = self.audit_budget.clone().try_lock_owned() else {
            return;
        };
        let state = self.clone();
        tokio::spawn(async move {
            {
                let guard = state.inner.lock().await;
                if !eligible(&guard, &sample.space_id, seq) || !budget.reserve(Instant::now()) {
                    return;
                }
            }
            let Some(result) = state.review_action(&sample).await else {
                return;
            };
            let mut guard = state.inner.lock().await;
            if eligible(&guard, &sample.space_id, seq) {
                guard.agent.finish_audit(sample, result);
            }
        });
    }

    async fn review_action(&self, sample: &PendingAuditContext) -> Option<HabitAction> {
        let config = &self.llm_cfg;
        let request = json!({"model":config.model_name,"temperature":0,"max_tokens":24,
            "messages":[{"role":"system","content":"只读复评。依据群聊标志、群规模、人数对数、未读量、问句、实质内容、亲近信号、纯水、喜忧、半句话、近期互动、熟悉度、精力、情绪、专注、文本长度这16个数值，独立选一个动作。只输出 silent / wait_more / react / recall_memory / domain_tool / need_speak_or_understand 之一，无标点。"},
                {"role":"user","content":serde_json::to_string(&sample.feature_vector).ok()?}]});
        let req = self
            .http_client
            .post(config.chat_url.as_ref()?)
            .bearer_auth(config.api_key.as_ref()?)
            .timeout(Duration::from_secs(config.timeout_secs.clamp(1, 10)))
            .json(&request);
        let mut attempt = self.usage.turn().attempt("audit");
        let response = attempt.send(req).await.ok()?;
        let result = response
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_value::<HabitAction>(json!(s.trim())).ok())
            .filter(|_| {
                response
                    .pointer("/choices/0/finish_reason")
                    .and_then(Value::as_str)
                    == Some("stop")
            });
        attempt.finish(if result.is_some() {
            "ok"
        } else {
            "invalid_audit"
        });
        result
    }
}
