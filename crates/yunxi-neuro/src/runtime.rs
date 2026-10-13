//! 多头推理运行时：编码器 + N 个任务头，per-head shadow/active 路由。
//!
//! # 多重保护网 (无 shadow 观察期)
//!
//! 1. **加载时校验**: 模型文件缺失/损坏/schema 不匹配 → 自动降级到规则，单次告警
//! 2. **推理时校验**: NaN/Inf/超范围输出 → 该次请求走规则兜底
//! 3. **断路器**: 跟踪 speak rate，偏离训练分布 >3x 或长时间全静默 → 自动回退规则并响亮告警
//! 4. **配置急停**: `[neuro] enabled=false` 立即关闭所有头
//!
//! 训练时保证：CLI 拒绝写入验证集不超过规则基线的模型 (除非 --force)。

use crate::encoder::SharedEncoder;
use crate::heads::{HeadMode, NeuroHead, TurnDecision, TurnDecisionHead, TurnDecisionOutput};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// 全局 neuro 配置 (涵盖编码器 + 所有头)。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NeuroConfig {
    /// 全局开关 (false 时所有头都不运行)
    pub enabled: bool,
    /// 模型目录 (相对工作目录)
    pub model_dir: String,
    /// 各任务头配置
    pub heads: HashMap<String, HeadConfig>,
}

impl Default for NeuroConfig {
    fn default() -> Self {
        let mut heads = HashMap::new();
        // Turn decision 头默认 active: 有模型文件就用，多重保护网兜底
        heads.insert(
            "turn_decision".to_string(),
            HeadConfig {
                mode: HeadMode::Active,
                model_file: "turn_decision.neuro.bin".to_string(),
                config: serde_json::json!({
                    "proactive_threshold": 0.6,
                }),
            },
        );

        Self {
            enabled: true, // 默认开启，无模型时自动降级
            model_dir: "models/yunxi-neuro".to_string(),
            heads,
        }
    }
}

/// 单个任务头配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeadConfig {
    /// 运行模式
    pub mode: HeadMode,
    /// 权重文件名 (相对 model_dir)
    pub model_file: String,
    /// 头特定配置 (JSON blob，各头自行解析)
    #[serde(default)]
    pub config: serde_json::Value,
}

impl HeadConfig {
    #[must_use]
    pub fn explicit_speak_threshold(&self) -> Option<f32> {
        self.config
            .get("speak_threshold")
            .and_then(serde_json::Value::as_f64)
            .map(|v| v as f32)
    }

    #[must_use]
    pub fn explicit_proactive_threshold(&self) -> Option<f32> {
        self.config
            .get("proactive_threshold")
            .and_then(serde_json::Value::as_f64)
            .map(|v| v as f32)
    }
}

/// 多头推理运行时。
pub struct NeuroRuntime {
    config: NeuroConfig,
    encoder: Option<SharedEncoder>,
    turn_decision_head: Option<TurnDecisionHead>,
    metrics: NeuroMetrics,
    circuit_breaker: Mutex<CircuitBreaker>,
}

struct NeuroMetrics {
    encoder_requests: AtomicU64,
    turn_decision_requests: AtomicU64,
    turn_decision_predictions: AtomicU64,
    turn_decision_fallbacks: AtomicU64,
    turn_decision_shadow_divergences: AtomicU64,
}

impl Default for NeuroMetrics {
    fn default() -> Self {
        Self {
            encoder_requests: AtomicU64::new(0),
            turn_decision_requests: AtomicU64::new(0),
            turn_decision_predictions: AtomicU64::new(0),
            turn_decision_fallbacks: AtomicU64::new(0),
            turn_decision_shadow_divergences: AtomicU64::new(0),
        }
    }
}

/// 断路器：跟踪 speak rate，偏离训练分布时自动回退。
struct CircuitBreaker {
    /// 滑动窗口 (最近 N 次决策)
    window: VecDeque<bool>, // true=speak, false=silent
    /// 窗口容量
    window_size: usize,
    /// 训练集 speak 比例 (训练时写入，加载时读取)
    expected_speak_rate: f32,
    /// 是否已熔断 (回退到规则)
    tripped: bool,
}

impl CircuitBreaker {
    fn new(window_size: usize, expected_speak_rate: f32) -> Self {
        Self {
            window: VecDeque::with_capacity(window_size),
            window_size,
            expected_speak_rate,
            tripped: false,
        }
    }

    /// 记录一次决策，检查是否需要熔断。
    fn record_decision(&mut self, spoke: bool) {
        if self.window.len() >= self.window_size {
            self.window.pop_front();
        }
        self.window.push_back(spoke);

        // 只在窗口满时检查
        if self.window.len() < self.window_size {
            return;
        }

        let actual_speak_count = self.window.iter().filter(|&&s| s).count();
        let actual_rate = actual_speak_count as f32 / self.window.len() as f32;

        // 熔断条件：speak rate 偏离 >3x 或长时间全静默
        let expected = self.expected_speak_rate.max(0.01);
        let excessive = actual_rate > expected * 3.0;
        let insufficient = actual_rate < expected / 3.0;
        let all_silent = actual_speak_count == 0;

        if (excessive || insufficient || (all_silent && self.expected_speak_rate > 0.02))
            && !self.tripped
        {
            tracing::warn!(
                actual_rate,
                expected = self.expected_speak_rate,
                window = self.window_size,
                "Neuro circuit breaker tripped; falling back to rules"
            );
            self.tripped = true;
        }
    }

    fn is_tripped(&self) -> bool {
        self.tripped
    }

    /// 重置断路器 (手动恢复)。
    #[allow(dead_code)]
    fn reset(&mut self) {
        self.tripped = false;
        self.window.clear();
    }
}

impl NeuroRuntime {
    /// 创建运行时 (加载编码器和各头)。
    pub fn new(config: NeuroConfig) -> Self {
        let mut runtime = Self {
            config,
            encoder: None,
            turn_decision_head: None,
            metrics: NeuroMetrics::default(),
            // 断路器: 窗口 200 次决策，训练集 speak rate ~4%
            circuit_breaker: Mutex::new(CircuitBreaker::new(200, 0.04)),
        };

        if runtime.config.enabled {
            runtime.load_models();
        }

        runtime
    }

    /// 加载编码器和所有启用的头。
    ///
    /// **保护网 #1**: 文件缺失/损坏/schema 不匹配 → fall-soft，记一次告警，运行时降级。
    fn load_models(&mut self) {
        let Some(head_cfg) = self.config.heads.get("turn_decision").cloned() else {
            tracing::warn!("no turn_decision head configured; falling back to rules");
            return;
        };
        if head_cfg.mode == HeadMode::Off {
            return;
        }

        let path = std::path::Path::new(&self.config.model_dir).join(&head_cfg.model_file);
        if !path.exists() {
            tracing::warn!(
                path = %path.display(),
                "neuro model file missing; falling back to rules"
            );
            return;
        }

        let schema = crate::FeatureSchema::current();
        match crate::inspect_model_file(&path) {
            Ok(meta) => {
                if !meta.feature_schema_version.is_empty()
                    && meta.feature_schema_version != crate::FEATURE_SCHEMA_VERSION
                {
                    tracing::warn!(
                        path = %path.display(),
                        file_version = %meta.feature_schema_version,
                        expected = crate::FEATURE_SCHEMA_VERSION,
                        "neuro feature schema version mismatch; falling back to rules"
                    );
                    return;
                }
                if meta.schema_hash != schema.schema_hash {
                    tracing::warn!(
                        path = %path.display(),
                        "neuro feature schema hash mismatch; falling back to rules"
                    );
                    return;
                }
            }
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "neuro model header unreadable; falling back to rules"
                );
                return;
            }
        }

        match crate::load_trained_model(&path, &schema.schema_hash) {
            Ok((encoder, mut head, meta)) => {
                if encoder.input_dim() != 0 && encoder.input_dim() != schema.feature_count() {
                    tracing::warn!(
                        path = %path.display(),
                        file_dim = encoder.input_dim(),
                        expected = schema.feature_count(),
                        "neuro encoder input_dim mismatch; falling back to rules"
                    );
                    return;
                }
                if let Some(threshold) = head_cfg.explicit_speak_threshold() {
                    head.set_speak_threshold(threshold);
                }
                if let Some(threshold) = head_cfg.explicit_proactive_threshold() {
                    head.set_proactive_threshold(threshold);
                }
                tracing::info!(
                    path = %path.display(),
                    speak_threshold = head.speak_threshold(),
                    schema = %meta.feature_schema_version,
                    "loaded neuro turn_decision model"
                );
                self.encoder = Some(encoder);
                self.turn_decision_head = Some(head);
            }
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "neuro model load failed; falling back to rules"
                );
            }
        }
    }

    /// 检查 turn_decision 头是否可用。
    pub fn turn_decision_available(&self) -> bool {
        if self.turn_decision_mode() == HeadMode::Off {
            return false;
        }

        // 断路器熔断时视为不可用
        if self
            .circuit_breaker
            .lock()
            .map_or(true, |cb| cb.is_tripped())
        {
            return false;
        }

        self.turn_decision_head.is_some() && self.encoder.is_some()
    }

    /// 获取 turn_decision 头的运行模式。
    pub fn turn_decision_mode(&self) -> HeadMode {
        if !self.config.enabled {
            return HeadMode::Off;
        }

        self.config
            .heads
            .get("turn_decision")
            .map(|cfg| cfg.mode)
            .unwrap_or(HeadMode::Off)
    }

    /// 推理 turn_decision (shadow 或 active)。
    ///
    /// **保护网 #2**: NaN/Inf/超范围输出 → 返回 None，调用方走规则兜底。
    /// **保护网 #3**: 断路器熔断 → 返回 None。
    pub fn predict_turn_decision(&self, raw_features: &[f32]) -> Option<TurnDecisionOutput> {
        self.metrics
            .turn_decision_requests
            .fetch_add(1, Ordering::Relaxed);

        if !self.turn_decision_available() {
            self.metrics
                .turn_decision_fallbacks
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }

        let encoder = self.encoder.as_ref()?;
        let head = self.turn_decision_head.as_ref()?;

        if raw_features.len() != encoder.input_dim()
            || raw_features.iter().any(|value| !value.is_finite())
        {
            self.metrics
                .turn_decision_fallbacks
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }

        self.metrics
            .encoder_requests
            .fetch_add(1, Ordering::Relaxed);

        let encoded = encoder.encode(raw_features);
        if encoded.len() != head.input_dim() || encoded.iter().any(|value| !value.is_finite()) {
            self.metrics
                .turn_decision_fallbacks
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let output = head.predict_structured(&encoded);

        // 验证输出：NaN/Inf/超范围 → 降级
        if !self.validate_output(&output) {
            tracing::warn!(
                "invalid turn_decision output (NaN or out of range); falling back to rules"
            );
            self.metrics
                .turn_decision_fallbacks
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }

        self.metrics
            .turn_decision_predictions
            .fetch_add(1, Ordering::Relaxed);

        // 记录到断路器
        let spoke = output.decision != TurnDecision::Silent;
        let allowed = self.circuit_breaker.lock().is_ok_and(|mut cb| {
            cb.record_decision(spoke);
            !cb.is_tripped()
        });
        if !allowed {
            self.metrics
                .turn_decision_fallbacks
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }

        Some(output)
    }

    /// 验证输出有效性 (NaN/Inf/范围检查)。
    fn validate_output(&self, output: &TurnDecisionOutput) -> bool {
        let probs = [
            output.speak_prob,
            output.proactive_prob,
            output.tone_intensity,
        ];

        for &p in &probs {
            if !p.is_finite() || !(0.0..=1.0).contains(&p) {
                return false;
            }
        }

        if output.length_bucket > 2 {
            return false;
        }

        true
    }

    /// 记录 shadow 分歧。
    pub fn record_turn_decision_divergence(&self) {
        self.metrics
            .turn_decision_shadow_divergences
            .fetch_add(1, Ordering::Relaxed);
    }

    /// 快照指标。
    pub fn metrics_snapshot(&self) -> NeuroMetricsSnapshot {
        NeuroMetricsSnapshot {
            encoder_requests: self.metrics.encoder_requests.load(Ordering::Relaxed),
            turn_decision_requests: self.metrics.turn_decision_requests.load(Ordering::Relaxed),
            turn_decision_predictions: self
                .metrics
                .turn_decision_predictions
                .load(Ordering::Relaxed),
            turn_decision_fallbacks: self.metrics.turn_decision_fallbacks.load(Ordering::Relaxed),
            turn_decision_shadow_divergences: self
                .metrics
                .turn_decision_shadow_divergences
                .load(Ordering::Relaxed),
            circuit_breaker_tripped: self
                .circuit_breaker
                .lock()
                .map_or(true, |cb| cb.is_tripped()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NeuroMetricsSnapshot {
    pub encoder_requests: u64,
    pub turn_decision_requests: u64,
    pub turn_decision_predictions: u64,
    pub turn_decision_fallbacks: u64,
    pub turn_decision_shadow_divergences: u64,
    pub circuit_breaker_tripped: bool,
}

/// Adapter: NeuroRuntime implements TurnDecisionAdvisor by wrapping its
/// turn_decision head. The runtime handles all model loading, circuit breaking,
/// and fallback logic internally.
impl yunxi_core::TurnDecisionAdvisor for NeuroRuntime {
    fn advise(&self, replay: &yunxi_core::TurnReplay) -> Option<yunxi_core::TurnAdvice> {
        // Decision-time features only. action_results / delivered are outcomes
        // and must not enter the vector (they leak the label).
        let state_delta_lines = replay
            .state_delta
            .split('；')
            .filter(|s| !s.is_empty())
            .count();

        let mut features_row = crate::TurnReplayRow {
            salience: replay.salience.into(),
            attention: replay.attention.clone(),
            priority: replay.priority.clone(),
            scope_kind: replay.scope_kind.clone(),
            event_type: replay.event_type.clone(),
            state_delta_lines: state_delta_lines.try_into().unwrap_or(i16::MAX),
            chosen_action: replay.chosen_action.clone(),
            hour_of_day: replay.hour_of_day,
            ..crate::TurnReplayRow::default()
        };
        features_row.apply_pre_decision(replay);

        let turn_features = crate::extract_features_from_replay(&features_row);
        let output = self.predict_turn_decision(&turn_features.features)?;

        let should_speak = output.decision != TurnDecision::Silent;
        if self.turn_decision_mode() == HeadMode::Shadow {
            if should_speak != (replay.chosen_action == "speak") {
                self.record_turn_decision_divergence();
            }
            return None;
        }
        Some(yunxi_core::TurnAdvice {
            speak_probability: output.speak_prob,
            should_speak,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neuro_config_has_turn_decision_active_by_default() {
        let config = NeuroConfig::default();
        assert!(config.enabled, "Neuro should be enabled by default");
        assert!(config.heads.contains_key("turn_decision"));
        assert_eq!(
            config.heads.get("turn_decision").unwrap().mode,
            HeadMode::Active,
            "Turn decision head should be active by default"
        );
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn runtime_respects_global_enabled_flag() {
        let mut config = NeuroConfig::default();
        config.enabled = false;

        let runtime = NeuroRuntime::new(config);
        assert!(!runtime.turn_decision_available());
    }

    #[test]
    fn circuit_breaker_trips_on_excessive_speak_rate() {
        let mut cb = CircuitBreaker::new(100, 0.04); // 期望 4% speak rate

        // 模拟 20% speak rate (5x 期望)
        for i in 0..100 {
            cb.record_decision(i % 5 == 0);
        }

        assert!(
            cb.is_tripped(),
            "Circuit breaker should trip on 5x deviation"
        );
    }

    #[test]
    fn circuit_breaker_trips_on_all_silent() {
        let mut cb = CircuitBreaker::new(100, 0.04);

        // 全部静默
        for _ in 0..100 {
            cb.record_decision(false);
        }

        assert!(
            cb.is_tripped(),
            "Circuit breaker should trip when all silent"
        );
    }

    #[test]
    fn circuit_breaker_stays_closed_on_normal_rate() {
        let mut cb = CircuitBreaker::new(100, 0.04);

        // 模拟 4% speak rate (符合预期)
        for i in 0..100 {
            cb.record_decision(i % 25 == 0);
        }

        assert!(
            !cb.is_tripped(),
            "Circuit breaker should stay closed on expected rate"
        );
    }

    #[test]
    fn metrics_accumulate_correctly() {
        let runtime = NeuroRuntime::new(NeuroConfig::default());

        runtime
            .metrics
            .encoder_requests
            .fetch_add(5, Ordering::Relaxed);
        runtime
            .metrics
            .turn_decision_requests
            .fetch_add(3, Ordering::Relaxed);
        runtime
            .metrics
            .turn_decision_predictions
            .fetch_add(2, Ordering::Relaxed);
        runtime
            .metrics
            .turn_decision_fallbacks
            .fetch_add(1, Ordering::Relaxed);
        runtime.record_turn_decision_divergence();

        let snapshot = runtime.metrics_snapshot();
        assert_eq!(snapshot.encoder_requests, 5);
        assert_eq!(snapshot.turn_decision_requests, 3);
        assert_eq!(snapshot.turn_decision_predictions, 2);
        assert_eq!(snapshot.turn_decision_fallbacks, 1);
        assert_eq!(snapshot.turn_decision_shadow_divergences, 1);
    }

    #[test]
    fn validate_output_rejects_nan_and_out_of_range() {
        let runtime = NeuroRuntime::new(NeuroConfig::default());

        // Valid output
        let valid = TurnDecisionOutput {
            speak_prob: 0.5,
            proactive_prob: 0.3,
            tone_intensity: 0.7,
            length_bucket: 1,
            decision: TurnDecision::Speak,
        };
        assert!(runtime.validate_output(&valid));

        // NaN
        let nan_output = TurnDecisionOutput {
            speak_prob: f32::NAN,
            proactive_prob: 0.3,
            tone_intensity: 0.7,
            length_bucket: 1,
            decision: TurnDecision::Speak,
        };
        assert!(!runtime.validate_output(&nan_output));

        // Out of range
        let oor_output = TurnDecisionOutput {
            speak_prob: 1.5,
            proactive_prob: 0.3,
            tone_intensity: 0.7,
            length_bucket: 1,
            decision: TurnDecision::Speak,
        };
        assert!(!runtime.validate_output(&oor_output));

        // Invalid length bucket
        let bad_bucket = TurnDecisionOutput {
            speak_prob: 0.5,
            proactive_prob: 0.3,
            tone_intensity: 0.7,
            length_bucket: 5,
            decision: TurnDecision::Speak,
        };
        assert!(!runtime.validate_output(&bad_bucket));
    }

    fn runtime_with_loaded_models() -> NeuroRuntime {
        use crate::{EncoderConfig, FeatureSchema, SharedEncoder, TurnDecisionConfig};

        let schema = FeatureSchema::current();
        NeuroRuntime {
            config: NeuroConfig::default(),
            encoder: Some(SharedEncoder::new(
                schema.feature_count(),
                EncoderConfig {
                    hidden_size: 16,
                    output_dim: 16,
                },
                7,
            )),
            turn_decision_head: Some(TurnDecisionHead::new(16, TurnDecisionConfig::default(), 8)),
            metrics: NeuroMetrics::default(),
            circuit_breaker: Mutex::new(CircuitBreaker::new(200, 0.04)),
        }
    }

    #[test]
    fn shadow_advisor_records_divergence_without_overriding_rules() {
        use yunxi_core::TurnDecisionAdvisor;
        let mut runtime = runtime_with_loaded_models();
        runtime.config.heads.get_mut("turn_decision").unwrap().mode = HeadMode::Shadow;
        runtime
            .turn_decision_head
            .as_mut()
            .unwrap()
            .set_speak_threshold(0.0);
        assert!(runtime.advise(&test_replay()).is_none());
        assert_eq!(runtime.metrics_snapshot().turn_decision_predictions, 1);
        assert_eq!(
            runtime.metrics_snapshot().turn_decision_shadow_divergences,
            1
        );
        let mut replay = test_replay();
        replay.chosen_action = "speak".to_owned();
        assert!(runtime.advise(&replay).is_none());
        assert_eq!(
            runtime.metrics_snapshot().turn_decision_shadow_divergences,
            1
        );
    }

    #[test]
    fn off_mode_cannot_predict_with_loaded_weights() {
        let mut runtime = runtime_with_loaded_models();
        runtime.config.heads.get_mut("turn_decision").unwrap().mode = HeadMode::Off;
        assert!(!runtime.turn_decision_available());
        assert!(runtime.predict_turn_decision(&[0.0; 44]).is_none());
    }

    #[test]
    fn invalid_features_fall_back_before_inference() {
        let runtime = runtime_with_loaded_models();
        for features in [
            vec![],
            vec![0.0; 43],
            vec![0.0; 45],
            vec![f32::NAN; 44],
            vec![f32::INFINITY; 44],
        ] {
            assert!(runtime.predict_turn_decision(&features).is_none());
        }
        assert_eq!(runtime.metrics_snapshot().turn_decision_fallbacks, 5);
        assert_eq!(runtime.metrics_snapshot().encoder_requests, 0);
        assert!(runtime.predict_turn_decision(&[0.0; 44]).is_some());
    }

    #[test]
    fn overflowing_hidden_activations_fall_back_before_head_inference() {
        let mut runtime = runtime_with_loaded_models();
        let mlp = crate::mlp::Mlp::from_weights(
            44,
            16,
            vec![f32::MAX; 44 * 16],
            vec![0.0; 16],
            vec![1.0; 16],
            0.0,
        )
        .unwrap();
        runtime.encoder = Some(SharedEncoder::from_mlp(
            mlp,
            crate::EncoderConfig {
                hidden_size: 16,
                output_dim: 16,
            },
            crate::ENCODER_SCHEMA_VERSION.to_owned(),
        ));
        assert!(runtime.predict_turn_decision(&[1.0; 44]).is_none());
        assert_eq!(runtime.metrics_snapshot().turn_decision_predictions, 0);
        assert_eq!(runtime.metrics_snapshot().turn_decision_fallbacks, 1);
    }

    #[test]
    fn breaker_rejects_the_prediction_that_trips_it() {
        let mut runtime = runtime_with_loaded_models();
        runtime
            .turn_decision_head
            .as_mut()
            .unwrap()
            .set_speak_threshold(0.0);
        for _ in 0..199 {
            assert!(runtime.predict_turn_decision(&[0.0; 44]).is_some());
        }
        assert!(runtime.predict_turn_decision(&[0.0; 44]).is_none());
        assert!(runtime.metrics_snapshot().circuit_breaker_tripped);
        assert_eq!(runtime.metrics_snapshot().turn_decision_fallbacks, 1);
    }

    #[test]
    fn breaker_trips_on_nonzero_but_threefold_low_speak_rate() {
        let mut cb = CircuitBreaker::new(200, 0.04);
        for i in 0..200 {
            cb.record_decision(i == 0);
        }
        assert!(cb.is_tripped());
    }

    fn test_replay() -> yunxi_core::TurnReplay {
        use yunxi_core::replay::{DETERMINISTIC_PROPENSITY, REPLAY_POLICY_VERSION, TurnReplay};
        TurnReplay {
            policy_version: REPLAY_POLICY_VERSION.to_owned(),
            propensity: DETERMINISTIC_PROPENSITY,
            action_set: vec!["silent".to_owned()],
            chosen_action: "silent".to_owned(),
            event_type: "message_received".to_owned(),
            scope_kind: "conversation".to_owned(),
            priority: "normal".to_owned(),
            attention: "attend".to_owned(),
            attention_reason: "direct_conversation".to_owned(),
            salience: 50,
            state_delta: "test_delta".to_owned(),
            delivered: false,
            action_results: 0,
            expression_disposition: None,
            decision_source: None,
            decision_reason: None,
            hour_of_day: Some(12),
            pre_decision: None,
        }
    }

    #[test]
    fn advisor_uses_the_same_pre_decision_vector_as_offline_training() {
        use yunxi_core::{PreDecisionFeatures, TurnDecisionAdvisor};
        let runtime = runtime_with_loaded_models();
        let mut replay = test_replay();
        let mut row = crate::TurnReplayRow {
            salience: 50,
            attention: "attend".into(),
            priority: "normal".into(),
            scope_kind: "conversation".into(),
            event_type: "message_received".into(),
            hour_of_day: Some(12),
            mentioned_bot: Some(true),
            reply_to_bot: Some(true),
            is_private: Some(false),
            secs_since_bot_spoke: Some(30),
            secs_since_last_inbound: Some(2),
            burst_len: Some(3),
            group_activity_1m: Some(8),
            msg_chars: Some(45),
            has_question: Some(true),
            pre_state_delta_lines: Some(2),
            turngate_score: Some(0.7),
            ..Default::default()
        };
        replay.pre_decision = Some(PreDecisionFeatures {
            mentioned_bot: true,
            reply_to_bot: true,
            is_private: false,
            secs_since_bot_spoke: Some(30),
            secs_since_last_inbound: Some(2),
            burst_len: 3,
            group_activity_1m: 8,
            msg_chars: 45,
            has_question: true,
            pre_state_delta_lines: 2,
            turngate_score: Some(0.7),
        });
        for known in [true, false] {
            if !known {
                replay.pre_decision = None;
                row = crate::TurnReplayRow {
                    salience: 50,
                    attention: "attend".into(),
                    priority: "normal".into(),
                    scope_kind: "conversation".into(),
                    event_type: "message_received".into(),
                    hour_of_day: Some(12),
                    ..Default::default()
                };
            }
            let features = crate::extract_features_from_replay(&row).features;
            let expected = runtime
                .turn_decision_head
                .as_ref()
                .unwrap()
                .predict_structured(&runtime.encoder.as_ref().unwrap().encode(&features));
            let actual = runtime.advise(&replay).unwrap();
            assert_eq!(actual.speak_probability, expected.speak_prob);
            assert_eq!(
                actual.should_speak,
                expected.decision != TurnDecision::Silent
            );
        }
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn disabled_config_advise_returns_none() {
        use yunxi_core::TurnDecisionAdvisor;
        let mut config = NeuroConfig::default();
        config.enabled = false;
        let runtime = NeuroRuntime::new(config);
        assert!(
            runtime.advise(&test_replay()).is_none(),
            "[model.neuro] enabled=false must fall back to rules"
        );
    }

    #[test]
    fn tripped_breaker_advise_returns_none() {
        use yunxi_core::TurnDecisionAdvisor;
        let runtime = runtime_with_loaded_models();
        assert!(
            runtime.advise(&test_replay()).is_some(),
            "loaded runtime should advise before the breaker trips"
        );
        runtime.circuit_breaker.lock().unwrap().tripped = true;
        assert!(
            runtime.advise(&test_replay()).is_none(),
            "tripped circuit breaker must fall back to rules"
        );
    }

    fn unique_model_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "yunxi-runtime-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp model dir");
        dir
    }

    fn write_test_model(dir: &std::path::Path, threshold: f32, schema_hash: &str) {
        use crate::{
            EncoderConfig, FeatureSchema, SharedEncoder, TurnDecisionConfig, save_complete_model,
        };
        let schema = FeatureSchema::current();
        let encoder = SharedEncoder::new(
            schema.feature_count(),
            EncoderConfig {
                hidden_size: 8,
                output_dim: 8,
            },
            3,
        );
        let mut head = TurnDecisionHead::new(
            8,
            TurnDecisionConfig {
                hidden_size: 8,
                speak_threshold: threshold,
                proactive_threshold: 0.6,
            },
            4,
        );
        head.set_speak_threshold(threshold);
        save_complete_model(
            &encoder,
            &head,
            schema_hash,
            dir.join("turn_decision.neuro.bin"),
        )
        .expect("save test model");
    }

    fn config_for_dir(dir: &std::path::Path, speak_threshold: Option<f32>) -> NeuroConfig {
        let mut heads = HashMap::new();
        let mut config = serde_json::json!({});
        if let Some(threshold) = speak_threshold {
            config["speak_threshold"] = serde_json::json!(threshold);
        }
        heads.insert(
            "turn_decision".to_string(),
            HeadConfig {
                mode: HeadMode::Active,
                model_file: "turn_decision.neuro.bin".to_string(),
                config,
            },
        );
        NeuroConfig {
            enabled: true,
            model_dir: dir.to_string_lossy().into_owned(),
            heads,
        }
    }

    #[test]
    fn load_models_falls_back_when_file_missing() {
        use yunxi_core::TurnDecisionAdvisor;
        let runtime =
            NeuroRuntime::new(config_for_dir(std::path::Path::new("/no/such/neuro"), None));
        assert!(!runtime.turn_decision_available());
        assert!(runtime.advise(&test_replay()).is_none());
    }

    #[test]
    fn load_models_falls_back_on_corrupt_file() {
        use yunxi_core::TurnDecisionAdvisor;
        let dir = unique_model_dir("corrupt");
        std::fs::write(dir.join("turn_decision.neuro.bin"), b"not-a-model").expect("corrupt");
        let runtime = NeuroRuntime::new(config_for_dir(&dir, None));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!runtime.turn_decision_available());
        assert!(runtime.advise(&test_replay()).is_none());
    }

    #[test]
    fn load_models_falls_back_on_schema_mismatch() {
        use yunxi_core::TurnDecisionAdvisor;
        let dir = unique_model_dir("mismatch");
        write_test_model(&dir, 0.5, "0".repeat(64).as_str());
        let runtime = NeuroRuntime::new(config_for_dir(&dir, None));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!runtime.turn_decision_available());
        assert!(runtime.advise(&test_replay()).is_none());
    }

    #[test]
    fn load_models_uses_persisted_threshold_unless_config_overrides() {
        use crate::FeatureSchema;
        use yunxi_core::TurnDecisionAdvisor;
        let schema = FeatureSchema::current();
        let dir = unique_model_dir("thresh");
        write_test_model(&dir, 0.99, &schema.schema_hash);

        let from_file = NeuroRuntime::new(config_for_dir(&dir, None));
        assert!(from_file.turn_decision_available());
        let advice = from_file
            .advise(&test_replay())
            .expect("loaded model should advise");
        assert!(
            !advice.should_speak,
            "persisted 0.99 threshold should keep a typical random score silent"
        );
        assert_eq!(
            from_file
                .turn_decision_head
                .as_ref()
                .map(TurnDecisionHead::speak_threshold),
            Some(0.99)
        );

        let overridden = NeuroRuntime::new(config_for_dir(&dir, Some(0.0)));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            overridden
                .turn_decision_head
                .as_ref()
                .map(TurnDecisionHead::speak_threshold),
            Some(0.0)
        );
        let forced = overridden
            .advise(&test_replay())
            .expect("override should still advise");
        assert!(
            forced.should_speak,
            "explicit speak_threshold=0.0 must override the file"
        );
    }
}
