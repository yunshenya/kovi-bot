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
use crate::heads::{HeadMode, TurnDecision, TurnDecisionHead, TurnDecisionOutput};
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
                    "speak_threshold": 0.5,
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
        let deviation = (actual_rate / self.expected_speak_rate.max(0.01)).abs();
        let all_silent = actual_speak_count == 0;

        if (deviation > 3.0 || (all_silent && self.expected_speak_rate > 0.02)) && !self.tripped {
            eprintln!(
                "[NEURO CIRCUIT BREAKER] Speak rate {:.1}% vs expected {:.1}% (window {}), \
                     auto-reverting to rules",
                actual_rate * 100.0,
                self.expected_speak_rate * 100.0,
                self.window_size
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
        // TODO: 实际加载编码器和头权重
        // 加载失败时 encoder/head 保持 None，推理时自动走规则兜底
        eprintln!("[NEURO] Model loading not yet implemented (will fall back to rules)");
    }

    /// 检查 turn_decision 头是否可用。
    pub fn turn_decision_available(&self) -> bool {
        if !self.config.enabled {
            return false;
        }

        // 断路器熔断时视为不可用
        if self.circuit_breaker.lock().unwrap().is_tripped() {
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
            .unwrap_or(HeadMode::Active)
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

        self.metrics
            .encoder_requests
            .fetch_add(1, Ordering::Relaxed);

        let encoded = encoder.encode(raw_features);
        let output = head.predict_structured(&encoded);

        // 验证输出：NaN/Inf/超范围 → 降级
        if !self.validate_output(&output) {
            eprintln!(
                "[NEURO] Invalid turn_decision output (NaN or out of range), falling back to rules"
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
        if let Ok(mut cb) = self.circuit_breaker.lock() {
            cb.record_decision(spoke);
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
            circuit_breaker_tripped: self.circuit_breaker.lock().unwrap().is_tripped(),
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
        // Extract features from replay (same logic as in the model plugin)
        let state_delta_lines = replay
            .state_delta
            .split('；')
            .filter(|s| !s.is_empty())
            .count();

        let mut features_row = crate::TurnReplayRow {
            propensity: replay.propensity,
            salience: replay.salience.into(),
            attention: replay.attention.clone(),
            priority: replay.priority.clone(),
            scope_kind: replay.scope_kind.clone(),
            event_type: replay.event_type.clone(),
            state_delta_lines: state_delta_lines.try_into().unwrap_or(i16::MAX),
            action_results: replay.action_results.into(),
            chosen_action: replay.chosen_action.clone(),
            delivered: replay.delivered,
            ..crate::TurnReplayRow::default()
        };
        features_row.apply_pre_decision(replay);

        let turn_features = crate::extract_features_from_replay(&features_row);
        let output = self.predict_turn_decision(&turn_features.features)?;

        // Convert TurnDecisionOutput to TurnAdvice
        // The NeuroRuntime returns speak_prob directly; threshold is 0.5
        let should_speak = output.speak_prob >= 0.5;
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
            pre_decision: None,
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
}
