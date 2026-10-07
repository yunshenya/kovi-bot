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
            "mentioned_bot".to_string(),
            "mentioned_bot_present".to_string(),
            "reply_to_bot".to_string(),
            "reply_to_bot_present".to_string(),
            "is_private".to_string(),
            "is_private_present".to_string(),
            "secs_since_bot_spoke".to_string(),
            "secs_since_bot_spoke_present".to_string(),
            "secs_since_last_inbound".to_string(),
            "secs_since_last_inbound_present".to_string(),
            "burst_len".to_string(),
            "burst_len_present".to_string(),
            "group_activity_1m".to_string(),
            "group_activity_1m_present".to_string(),
            "msg_chars".to_string(),
            "msg_chars_present".to_string(),
            "has_question".to_string(),
            "has_question_present".to_string(),
            "pre_state_delta_lines".to_string(),
            "pre_state_delta_lines_present".to_string(),
            "turngate_score".to_string(),
            "turngate_score_present".to_string(),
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

    // Pre-decision columns: missing (old rows) → 0 + presence=0.
    push_optional_bool(&mut features, replay.mentioned_bot);
    push_optional_bool(&mut features, replay.reply_to_bot);
    push_optional_bool(&mut features, replay.is_private);
    push_optional_norm(
        &mut features,
        replay.secs_since_bot_spoke.map(|v| v as f32),
        86_400.0,
    );
    push_optional_norm(
        &mut features,
        replay.secs_since_last_inbound.map(|v| v as f32),
        86_400.0,
    );
    push_optional_norm(&mut features, replay.burst_len.map(|v| v as f32), 20.0);
    push_optional_norm(
        &mut features,
        replay.group_activity_1m.map(|v| v as f32),
        30.0,
    );
    push_optional_norm(&mut features, replay.msg_chars.map(|v| v as f32), 512.0);
    push_optional_bool(&mut features, replay.has_question);
    push_optional_norm(
        &mut features,
        replay.pre_state_delta_lines.map(|v| v as f32),
        10.0,
    );
    push_optional_norm(&mut features, replay.turngate_score, 1.0);

    // 标签: delivered=true 且 chosen_action 包含 "speak"
    let label = if replay.delivered && replay.chosen_action.contains("speak") {
        1.0
    } else {
        0.0
    };

    TurnFeatures { features, label }
}

fn push_optional_bool(features: &mut Vec<f32>, value: Option<bool>) {
    match value {
        Some(flag) => {
            features.push(if flag { 1.0 } else { 0.0 });
            features.push(1.0);
        }
        None => {
            features.push(0.0);
            features.push(0.0);
        }
    }
}

fn push_optional_norm(features: &mut Vec<f32>, value: Option<f32>, scale: f32) {
    match value {
        Some(raw) => {
            features.push((raw / scale).clamp(0.0, 1.0));
            features.push(1.0);
        }
        None => {
            features.push(0.0);
            features.push(0.0);
        }
    }
}

/// 模拟 DB 行结构 (对齐 PostgreSQL yunxi_turn_replays 表)。
///
/// New pre-decision columns are `Option`: missing (legacy rows) is `None`
/// and becomes 0 plus a presence flag in [`extract_features_from_replay`].
#[derive(Debug, Clone, Default)]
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
    pub mentioned_bot: Option<bool>,
    pub reply_to_bot: Option<bool>,
    pub is_private: Option<bool>,
    pub secs_since_bot_spoke: Option<i32>,
    pub secs_since_last_inbound: Option<i32>,
    pub burst_len: Option<i16>,
    pub group_activity_1m: Option<i16>,
    pub msg_chars: Option<i16>,
    pub has_question: Option<bool>,
    pub pre_state_delta_lines: Option<i16>,
    pub turngate_score: Option<f32>,
}

impl TurnReplayRow {
    /// Copy optional pre-decision fields off a Core replay when present.
    pub fn apply_pre_decision(&mut self, replay: &yunxi_core::TurnReplay) {
        if let Some(features) = &replay.pre_decision {
            self.mentioned_bot = Some(features.mentioned_bot);
            self.reply_to_bot = Some(features.reply_to_bot);
            self.is_private = Some(features.is_private);
            self.secs_since_bot_spoke = features.secs_since_bot_spoke;
            self.secs_since_last_inbound = features.secs_since_last_inbound;
            self.burst_len = Some(features.burst_len);
            self.group_activity_1m = Some(features.group_activity_1m);
            self.msg_chars = Some(features.msg_chars);
            self.has_question = Some(features.has_question);
            self.pre_state_delta_lines = Some(features.pre_state_delta_lines);
            self.turngate_score = features.turngate_score;
        }
    }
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
        assert_eq!(schema1.feature_count(), 36);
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
            ..TurnReplayRow::default()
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
            ..TurnReplayRow::default()
        };

        let features = extract_features_from_replay(&row);
        assert_eq!(features.label, 0.0);
    }

    #[test]
    fn missing_pre_decision_fields_are_zero_with_absent_flag() {
        let row = TurnReplayRow {
            propensity: 0.5,
            salience: 10,
            attention: "attend".to_string(),
            priority: "normal".to_string(),
            scope_kind: "conversation".to_string(),
            event_type: "message_received".to_string(),
            chosen_action: "silent".to_string(),
            ..TurnReplayRow::default()
        };
        let features = extract_features_from_replay(&row);
        let extra = &features.features[14..];
        assert_eq!(extra.len(), 22);
        assert!(
            extra.iter().all(|v| *v == 0.0),
            "legacy nulls must be 0 + presence 0, got {extra:?}"
        );

        let present = TurnReplayRow {
            mentioned_bot: Some(true),
            reply_to_bot: Some(false),
            is_private: Some(true),
            secs_since_bot_spoke: Some(60),
            secs_since_last_inbound: None,
            burst_len: Some(2),
            group_activity_1m: Some(3),
            msg_chars: Some(8),
            has_question: Some(true),
            pre_state_delta_lines: Some(1),
            turngate_score: None,
            chosen_action: "speak".to_string(),
            delivered: true,
            ..TurnReplayRow::default()
        };
        let features = extract_features_from_replay(&present);
        assert_eq!(features.features[14], 1.0); // mentioned_bot
        assert_eq!(features.features[15], 1.0); // mentioned_bot_present
        assert_eq!(features.features[16], 0.0); // reply_to_bot
        assert_eq!(features.features[17], 1.0); // reply_to_bot_present
        assert_eq!(features.features[22], 0.0); // secs_since_last_inbound value
        assert_eq!(features.features[23], 0.0); // secs_since_last_inbound absent
        assert_eq!(features.features[34], 0.0); // turngate_score value
        assert_eq!(features.features[35], 0.0); // turngate_score absent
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
