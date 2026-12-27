// SPDX-License-Identifier: GPL-3.0-only
//! 训练只读领取时的副本。完成后重新检查代次、授权、原权重和数据，只提交对照候选。
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use yunxi_runtime::continuous::{DistillationConsent, SleepConsolidationReport};

#[derive(Default)]
pub(super) struct Trainer {
    permit: Arc<Mutex<()>>,
    conflicts: AtomicU64,
}

impl Trainer {
    pub(super) fn load(&self) -> Value {
        json!({
            "active": self.permit.try_lock().is_err(),
            "limit": 1,
            "stale_results": self.conflicts.load(Ordering::Relaxed)
        })
    }
}

struct Source {
    generation: u64,
    erasures: u64,
    consent: DistillationConsent,
}

impl Source {
    fn current(&self, g: &JarvisInner) -> bool {
        !g.agent.halted
            && g.agent.generation == self.generation
            && g.agent.fence.verify_write(self.generation).is_ok()
            && self.erasures == g.erasures
            && self.consent == g.agent.cfg.distillation_consent
    }
}

fn same_sleep_inputs(live: &NeuralBrainSuite, draft: &NeuralBrainSuite, cycle: u64) -> bool {
    live.sleep_cycles == cycle
        && live.tool_router.weights == draft.tool_router.weights
        && live.bi_router.weights == draft.bi_router.weights
        && live.bi_router.usage_prototypes == draft.bi_router.usage_prototypes
        && live.naturalness == draft.naturalness
        && live.critic.weights.model_version == draft.critic.weights.model_version
        // 队列可能满后等长轮换，不能只比较长度。
        && live.tool_router.distill_buffer == draft.tool_router.distill_buffer
        && live.bi_router.distill_buffer == draft.bi_router.distill_buffer
        && live.pref_buffer.records == draft.pref_buffer.records
}

fn same_world_inputs(live: &OpenWorldBrain, draft: &OpenWorldBrain) -> bool {
    live.manifest == draft.manifest
        && live.jepa.weights() == draft.jepa.weights()
        && live.open_action_jepa.weights() == draft.open_action_jepa.weights()
        && live.min_transitions_to_adapt == draft.min_transitions_to_adapt
        && live.online_transitions == draft.online_transitions
        && live.online_open_transitions == draft.online_open_transitions
}

impl JarvisAppState {
    /// 人工请求仍串行，只等待专用训练位。自动任务忙时跳过，不把副本堆进阻塞线程池。
    async fn fit<I: Send + 'static, O: Send + 'static, R>(
        &self,
        automatic: bool,
        capture: impl FnOnce(&JarvisInner) -> Result<I, StatusCode>,
        train: impl FnOnce(I) -> O + Send + 'static,
        publish: impl FnOnce(&mut JarvisInner, O) -> Result<R, StatusCode>,
    ) -> Result<R, StatusCode> {
        let gate = self.trainer.permit.clone();
        let permit = if automatic {
            gate.try_lock_owned().map_err(|_| StatusCode::CONFLICT)?
        } else {
            gate.lock_owned().await
        };
        let (source, input) = {
            let g = self.inner.lock().await;
            let source = Source {
                generation: g.agent.generation,
                erasures: g.erasures,
                consent: g.agent.cfg.distillation_consent.clone(),
            };
            if !source.current(&g) || *self.shutdown_tx.borrow() {
                return Err(StatusCode::CONFLICT);
            }
            (source, capture(&g)?)
        };
        // 外层请求取消不会中止 spawn_blocking。把许可一并移交，直至计算真正结束。
        let (_permit, output) = tokio::task::spawn_blocking(move || (permit, train(input)))
            .await
            .map_err(|err| {
                eprintln!("[yunxi-jarvis] 候选训练任务退出: {err}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
        let mut g = self.inner.lock().await;
        let result = if source.current(&g) && !*self.shutdown_tx.borrow() {
            publish(&mut g, output)
        } else {
            Err(StatusCode::CONFLICT)
        };
        if matches!(result, Err(StatusCode::CONFLICT)) {
            self.trainer.conflicts.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    pub(super) async fn consolidate(
        &self,
        now: i64,
        idle_only: bool,
    ) -> Result<SleepConsolidationReport, StatusCode> {
        self.fit(
            idle_only,
            |g| {
                if idle_only && now.saturating_sub(g.last_owner_active_ms) < 300_000 {
                    return Err(StatusCode::CONFLICT);
                }
                Ok((
                    Box::new(g.neural_suite.clone()),
                    g.agent.cfg.distillation_consent.clone(),
                ))
            },
            move |(mut draft, consent)| {
                let cycle = draft.sleep_cycles;
                let report = draft.run_live_sleep_consolidation(&consent, now);
                (draft, cycle, report)
            },
            |g, (draft, cycle, report)| {
                if !same_sleep_inputs(&g.neural_suite, &draft, cycle) {
                    return Err(StatusCode::CONFLICT);
                }
                // 服务中的记忆、计数器和现役网络一直在变化，不能整套换回旧副本。
                let live = &mut g.neural_suite;
                let previous =
                    std::mem::replace(&mut live.sleep_candidates, draft.sleep_candidates);
                let last = std::mem::replace(&mut live.last_sleep_report, draft.last_sleep_report);
                live.sleep_cycles = draft.sleep_cycles;
                if let Err(err) = self.persist_cancel_for_api(g, now_epoch_ms()) {
                    let live = &mut g.neural_suite;
                    live.sleep_cycles = cycle;
                    live.last_sleep_report = last;
                    live.sleep_candidates = previous;
                    return Err(err);
                }
                Ok(report)
            },
        )
        .await
    }

    pub(super) async fn fit_open_brain(
        &self,
        automatic: bool,
    ) -> Result<OnlineAdaptationOutcome, StatusCode> {
        self.fit(
            automatic,
            |g| Ok(Box::new(g.open_brain.clone())),
            |mut draft| {
                let report = draft.adapt_online();
                (draft, report)
            },
            |g, (draft, report)| {
                if !same_world_inputs(&g.open_brain, &draft) {
                    return Err(StatusCode::CONFLICT);
                }
                g.open_brain.candidate = draft.candidate;
                g.open_brain.open_candidate = draft.open_candidate;
                Ok(report)
            },
        )
        .await
    }

    pub(super) async fn fit_social(&self) -> Result<IntactJepaReport, StatusCode> {
        self.fit(
            false,
            |g| {
                if g.candidate_unavailable {
                    return Err(StatusCode::CONFLICT);
                }
                let w = g.agent.habit_policy.model.weights();
                Ok((w.checksum, w.model_version))
            },
            |(checksum, version)| {
                let rows = generate_social_crowd_transitions(240, 2026_1218);
                let cfg = IntactJepaTrainConfig {
                    model_version: version.saturating_add(1),
                    ..Default::default()
                };
                (checksum, version, IntactJepaTrainer::train(&rows, &cfg))
            },
            |g, (base_checksum, version, result)| {
                let (model, report) = result.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                let w = g.agent.habit_policy.model.weights();
                if w.checksum != base_checksum
                    || w.model_version != version
                    || g.candidate_unavailable
                {
                    return Err(StatusCode::CONFLICT);
                }
                let candidate = SocialCandidate {
                    base_checksum,
                    created_at_ms: now_epoch_ms(),
                    report: report.clone(),
                    weights: model.weights().clone(),
                };
                self.snapshots
                    .save_candidate(candidate)
                    .map_err(storage::http_error)?;
                g.candidate_report = Some(report.clone());
                Ok(report)
            },
        )
        .await
    }
}
