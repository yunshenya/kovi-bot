//! 模型请求资源边界与退役社交引擎配置兼容。

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct TrafficConfig {
    /// 退役兼容：旧入站限流开关；保留配置读写往返，Surf 不读取。
    enabled: bool,
    /// 退役兼容：旧入站限流窗口（秒）；保留配置读写往返，Surf 不读取。
    window_secs: u64,
    /// 退役兼容：旧单用户限流条数；保留配置读写往返，Surf 不读取。
    per_user_limit: usize,
    /// 退役兼容：旧全局限流条数；保留配置读写往返，Surf 不读取。
    global_limit: usize,
    /// 退役兼容：旧限流冷却时间（秒）；保留配置读写往返，Surf 不读取。
    cooldown_secs: u64,
    /// 退役兼容：旧等待房间排队上限；保留配置读写往返，Surf 不读取。
    max_pending_turns: usize,
    /// 退役兼容：旧等待房间扫描间隔（秒）；保留配置读写往返，Surf 不读取。
    window_drain_sweep_secs: u64,
    /// 退役兼容：旧等待房间卡住阈值（秒）；保留配置读写往返，Surf 不读取。
    window_stall_secs: u64,
    /// 退役兼容：旧回合影子日志阈值（秒）；保留配置读写往返，Surf 不读取。
    turn_stall_secs: u64,
    /// 退役兼容：旧回合回收阈值（秒）；保留配置读写往返，Surf 不读取。
    turn_reclaim_secs: u64,
    /// 退役兼容：旧回合时长上限（秒）；保留配置读写往返，Surf 不读取。
    turn_deadline_secs: u64,
    /// 退役兼容：旧入站文字长度上限；保留配置读写往返，Surf 不读取。
    max_input_chars: usize,
    /// 模型响应体大小上限（字节，64 KiB 到 16 MiB），同时约束普通与流式响应。
    max_model_response_bytes: usize,
    /// 模型请求等待队列上限（4 到 1024）。
    max_model_queue: usize,
    /// 模型请求排队超时（秒，必须大于 0）。
    model_queue_timeout_secs: u64,
}

impl TrafficConfig {
    pub fn max_model_response_bytes(&self) -> usize {
        self.max_model_response_bytes
    }

    pub fn max_model_queue(&self) -> usize {
        self.max_model_queue
    }

    pub fn model_queue_timeout_secs(&self) -> u64 {
        self.model_queue_timeout_secs
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !(64 * 1024..=16 * 1024 * 1024).contains(&self.max_model_response_bytes) {
            return Err(anyhow::anyhow!(
                "traffic.max_model_response_bytes 必须在 64 KiB 到 16 MiB 之间"
            ));
        }
        if !(4..=1_024).contains(&self.max_model_queue) || self.model_queue_timeout_secs == 0 {
            return Err(anyhow::anyhow!(
                "traffic.max_model_queue 必须在 4 到 1024 之间，队列超时必须大于 0"
            ));
        }
        Ok(())
    }
}

impl Default for TrafficConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            window_secs: 60,
            per_user_limit: 20,
            global_limit: 300,
            cooldown_secs: 120,
            max_pending_turns: 16,
            window_drain_sweep_secs: 30,
            window_stall_secs: 180,
            turn_stall_secs: 300,
            turn_reclaim_secs: 600,
            turn_deadline_secs: 0,
            max_input_chars: 6_000,
            max_model_response_bytes: 2 * 1024 * 1024,
            max_model_queue: 64,
            model_queue_timeout_secs: 15,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TrafficConfig;

    #[test]
    fn defaults_are_valid() {
        assert!(TrafficConfig::default().validate().is_ok());
    }

    #[test]
    fn legacy_fields_round_trip_without_retired_validation() {
        let source = r#"
enabled = false
window_secs = 0
per_user_limit = 100
global_limit = 1
cooldown_secs = 0
max_pending_turns = 0
window_drain_sweep_secs = 0
window_stall_secs = 0
turn_stall_secs = 1
turn_reclaim_secs = 0
turn_deadline_secs = 1
max_input_chars = 0
"#;
        let config: TrafficConfig = toml_edit::de::from_str(source).unwrap();
        assert!(
            config.validate().is_ok(),
            "退役机制的旧范围校验不能阻止现有配置加载"
        );

        let serialized = toml_edit::ser::to_string(&config).unwrap();
        let restored: serde_json::Value = toml_edit::de::from_str(&serialized).unwrap();
        let original: serde_json::Value = toml_edit::de::from_str(source).unwrap();
        for (field, expected) in original.as_object().unwrap() {
            assert_eq!(
                restored.get(field),
                Some(expected),
                "退役兼容字段 {field} 的值必须原样写回"
            );
        }
        assert!(
            crate::config::unknown_keys_in_source(&format!("[traffic]\n{source}")).is_empty(),
            "管理后台的未知键判定必须继续接受全部十二个兼容键"
        );
    }

    #[test]
    fn model_resource_limits_remain_enforced() {
        let cases: [(&str, &[u64], &[u64]); 3] = [
            (
                "max_model_response_bytes",
                &[64 * 1024, 16 * 1024 * 1024],
                &[64 * 1024 - 1, 16 * 1024 * 1024 + 1],
            ),
            ("max_model_queue", &[4, 1_024], &[3, 1_025]),
            ("model_queue_timeout_secs", &[1, 3_600], &[0]),
        ];
        for (field, accepted, rejected) in cases {
            for value in accepted {
                let config: TrafficConfig =
                    toml_edit::de::from_str(&format!("{field} = {value}")).unwrap();
                assert!(
                    config.validate().is_ok(),
                    "有效边界 {field}={value} 必须接受"
                );
            }
            for value in rejected {
                let config: TrafficConfig =
                    toml_edit::de::from_str(&format!("{field} = {value}")).unwrap();
                assert!(
                    config.validate().is_err(),
                    "无效模型资源边界 {field}={value} 必须拒绝"
                );
            }
        }
    }
}
