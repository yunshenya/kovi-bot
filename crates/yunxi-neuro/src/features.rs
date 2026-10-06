//! 特征提取：从回放账本提取数值特征。
//!
//! 只提取**数值**特征，不含文本/用户 ID。特征 schema 版本化，与权重文件绑定校验。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 当前特征 schema 版本 (变更时提升)。
pub const FEATURE_SCHEMA_VERSION: &str = "replay-v1";

/// 特征 schema 元数据 (用于版本校验)。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FeatureSchema {
    pub version: String,
    pub feature_names: Vec<String>,
    /// SHA256(sorted feature names)
    pub schema_hash: String,
}

impl FeatureSchema {
    pub fn current() -> Self {
        let names = vec![
            "propensity".to_string(),
            "salience_norm".to_string(),
            "attention_attend".to_string(),
            "attention_must_handle".to_string(),
            "attention_observe_only".to_string(),
            "attention_ignore".to_string(),
            "priority_urgent".to_string(),
            "priority_high".to_string(),
            "priority_normal".to_string(),
            "priority_low".to_string(),
            "scope_conversation".to_string(),
            "scope_group".to_string(),
            "has_state_delta".to_string(),
            "action_results".to_string(),
        ];

        let hash = compute_schema_hash(&names);

        Self {
            version: FEATURE_SCHEMA_VERSION.to_string(),
            feature_names: names,
            schema_hash: hash,
        }
    }

    pub fn feature_count(&self) -> usize {
        self.feature_names.len()
    }

    pub fn matches(&self, other: &FeatureSchema) -> bool {
        self.version == other.version && self.schema_hash == other.schema_hash
    }
}

/// 计算特征 schema hash (SHA256 十六进制)。
fn compute_schema_hash(names: &[String]) -> String {
    let mut sorted = names.to_vec();
    sorted.sort();
    let canonical = sorted.join("|");
    let digest = Sha256::digest(canonical.as_bytes());
    hex::encode(digest)
}

/// 单条回合的数值特征向量。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnFeatures {
    pub features: Vec<f32>,
    pub label: f32, // 0.0=silent, 1.0=speak
}

/// 从回放账本的一行提取特征 (模拟结构，真实导出从 DB 读)。
pub fn extract_features_from_replay(replay: &TurnReplayRow) -> TurnFeatures {
    let schema = FeatureSchema::current();
    let mut features = Vec::with_capacity(schema.feature_count());

    // propensity: 已归一化 [0,1]
    features.push(replay.propensity);

    // salience: 归一化到 [0,1], 假设范围 [0, 100]
    features.push((replay.salience as f32).clamp(0.0, 100.0) / 100.0);

    // attention: one-hot 4 类
    features.push(if replay.attention == "attend" {
        1.0
    } else {
        0.0
    });
    features.push(if replay.attention == "must_handle" {
        1.0
    } else {
        0.0
    });
    features.push(if replay.attention == "observe_only" {
        1.0
    } else {
        0.0
    });
    features.push(if replay.attention == "ignore" {
        1.0
    } else {
        0.0
    });

    // priority: one-hot 4 类 (大小写不敏感)
    let priority_lower = replay.priority.to_lowercase();
    features.push(if priority_lower == "urgent" { 1.0 } else { 0.0 });
    features.push(if priority_lower == "high" { 1.0 } else { 0.0 });
    features.push(if priority_lower == "normal" { 1.0 } else { 0.0 });
    features.push(if priority_lower == "low" { 1.0 } else { 0.0 });

    // scope_kind: one-hot 2 类
    features.push(if replay.scope_kind == "conversation" {
        1.0
    } else {
        0.0
    });
    features.push(if replay.scope_kind == "group" {
        1.0
    } else {
        0.0
    });

    // has_state_delta: 状态变化条数 >0
    features.push(if replay.state_delta_lines > 0 {
        1.0
    } else {
        0.0
    });

    // action_results: 归一化，假设范围 [0, 10]
    features.push((replay.action_results as f32).clamp(0.0, 10.0) / 10.0);

    // 标签: delivered=true 且 chosen_action 包含 "speak"
    let label = if replay.delivered && replay.chosen_action.contains("speak") {
        1.0
    } else {
        0.0
    };

    TurnFeatures { features, label }
}

/// 模拟 DB 行结构 (对齐 PostgreSQL yunxi_turn_replays 表)。
#[derive(Debug, Clone)]
pub struct TurnReplayRow {
    pub propensity: f32,
    pub salience: i16,
    pub attention: String,  // attend / must_handle / observe_only / ignore
    pub priority: String,   // urgent / high / normal / low
    pub scope_kind: String, // conversation / group
    pub event_type: String, // message_received / ...
    pub state_delta_lines: i16,
    pub action_results: i32,
    pub chosen_action: String, // speak / silent / ...
    pub delivered: bool,
}

// Hex encoding helper (避免依赖 hex crate)
mod hex {
    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_schema_hash_is_stable() {
        let schema1 = FeatureSchema::current();
        let schema2 = FeatureSchema::current();
        assert_eq!(schema1.schema_hash, schema2.schema_hash);
        assert_eq!(schema1.feature_count(), 14);
    }

    #[test]
    fn feature_extraction_produces_correct_dimension() {
        let row = TurnReplayRow {
            propensity: 0.8,
            salience: 70,
            attention: "attend".to_string(),
            priority: "Normal".to_string(),
            scope_kind: "conversation".to_string(),
            event_type: "message_received".to_string(),
            state_delta_lines: 2,
            action_results: 1,
            chosen_action: "speak".to_string(),
            delivered: true,
        };

        let features = extract_features_from_replay(&row);
        assert_eq!(
            features.features.len(),
            FeatureSchema::current().feature_count()
        );
        assert_eq!(features.label, 1.0); // speak + delivered
    }

    #[test]
    fn silent_turn_is_labeled_zero() {
        let row = TurnReplayRow {
            propensity: 0.2,
            salience: 30,
            attention: "observe_only".to_string(),
            priority: "low".to_string(),
            scope_kind: "group".to_string(),
            event_type: "message_received".to_string(),
            state_delta_lines: 0,
            action_results: 0,
            chosen_action: "silent".to_string(),
            delivered: false,
        };

        let features = extract_features_from_replay(&row);
        assert_eq!(features.label, 0.0);
    }

    #[test]
    fn schema_mismatch_is_detectable() {
        let schema1 = FeatureSchema::current();
        let mut schema2 = schema1.clone();
        schema2.feature_names.push("extra_field".to_string());
        schema2.schema_hash = compute_schema_hash(&schema2.feature_names);

        assert!(!schema1.matches(&schema2));
    }
}
