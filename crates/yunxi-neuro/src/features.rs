//! 特征提取：从回放账本提取**决策前**数值特征。
//!
//! 只提取数值特征，不含文本/用户 ID。特征 schema 版本化，与权重文件绑定校验。
//!
//! # 决策前可用性（replay-v4）
//!
//! 每一维都必须在规则作出 speak/silent **之前**已知。生产表里的
//! `action_results` / `delivered` / `recall_hits` 是动作执行之后的结果，
//! 与标签（`chosen_action == "speak"`）几乎一一对应，不能进特征。
//! `propensity` 在生产里恒为 1.0，没有区分力，也不进特征。
//! 落库列 `state_delta_lines` 是**整轮合计**（含开口之后的状态迁移），
//! 生产里 `>= 6` 几乎等于 speak，所以 `state_delta_norm` 已从 schema 删除。
//!
//! PR #33 的 11 个可空 pre-decision 列仍写入账本、并作为可选字段导出；
//! replay-v4 纳入这些决策前列，每列附带 presence 位，区分未知与零值。
//!
//! | 特征 | 来源 | 决策前？ |
//! |---|---|---|
//! | `event_*` | 事件信封 `event_type` | 是：入站即知 |
//! | `salience_norm` | 注意力系统 `salience` | 是：闸门之前 |
//! | `attention_*` | 注意力处置 | 是：闸门之前 |
//! | `priority_*` | 事件优先级（生产取值 high/normal/low） | 是：信封字段 |
//! | `scope_*` | 作用域种类（生产取值 conversation/global/person） | 是：信封字段 |
//! | `hour_sin` / `hour_cos` | 事件 `occurred_at` 的小时（不是墙上时钟） | 是：事件自带时间戳 |

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 当前特征 schema 版本（变更时提升）。
pub const FEATURE_SCHEMA_VERSION: &str = "replay-v4";

const CONTEXT_FEATURES: [&str; 11] = [
    "mentioned_bot",
    "reply_to_bot",
    "is_private",
    "secs_since_bot_spoke",
    "secs_since_last_inbound",
    "burst_len",
    "group_activity_1m",
    "msg_chars",
    "has_question",
    "pre_state_delta_lines",
    "turngate_score",
];
const FEATURE_COUNT: usize = EVENT_TYPE_FEATURES.len() + 13 + CONTEXT_FEATURES.len() * 2;

/// 生产里实际出现的事件类型 one-hot；其余全部落入 `event_other`。
pub const EVENT_TYPE_FEATURES: [&str; 9] = [
    "event_message_received",
    "event_idle_tick",
    "event_message_interpreted",
    "event_interaction_cues_observed",
    "event_autonomous_conversation_tick",
    "event_maintenance_tick",
    "event_message_collision_detected",
    "event_tool_completed",
    "event_other",
];

const EVENT_TYPE_VALUES: [&str; 8] = [
    "message_received",
    "idle_tick",
    "message_interpreted",
    "interaction_cues_observed",
    "autonomous_conversation_tick",
    "maintenance_tick",
    "message_collision_detected",
    "tool_completed",
];

/// 特征 schema 元数据 (用于版本校验)。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FeatureSchema {
    pub version: String,
    pub feature_names: Vec<String>,
    /// SHA256(feature names in input-vector order)
    pub schema_hash: String,
}

impl FeatureSchema {
    pub fn current() -> Self {
        let names = current_feature_names();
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

fn current_feature_names() -> Vec<String> {
    let mut names = EVENT_TYPE_FEATURES
        .iter()
        .map(|name| (*name).to_string())
        .collect::<Vec<_>>();
    names.extend([
        "salience_norm".to_string(),
        "attention_attend".to_string(),
        "attention_must_handle".to_string(),
        "attention_observe_only".to_string(),
        "attention_ignore".to_string(),
        "priority_high".to_string(),
        "priority_normal".to_string(),
        "priority_low".to_string(),
        "scope_conversation".to_string(),
        "scope_global".to_string(),
        "scope_person".to_string(),
        "hour_sin".to_string(),
        "hour_cos".to_string(),
    ]);
    for name in CONTEXT_FEATURES {
        names.push(name.to_owned());
        names.push(format!("{name}_present"));
    }
    names
}

/// 计算特征 schema hash (SHA256 十六进制，顺序也是模型契约)。
fn compute_schema_hash(names: &[String]) -> String {
    let canonical = names.join("|");
    let digest = Sha256::digest(canonical.as_bytes());
    hex::encode(digest)
}

/// 单条回合的数值特征向量。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnFeatures {
    pub features: Vec<f32>,
    pub label: f32, // 0.0=silent, 1.0=speak
}

/// 从回放账本的一行提取决策前特征。
pub fn extract_features_from_replay(replay: &TurnReplayRow) -> TurnFeatures {
    // The fixed layout does not need names, sorting or SHA256 per request.
    let mut features = Vec::with_capacity(FEATURE_COUNT);

    // event_type: 8 个生产取值 + other
    let event = replay.event_type.as_str();
    let mut matched = false;
    for value in EVENT_TYPE_VALUES {
        let hit = event == value;
        features.push(if hit { 1.0 } else { 0.0 });
        matched |= hit;
    }
    features.push(if matched { 0.0 } else { 1.0 });

    // salience: 归一化到 [0,1], 范围 [0, 100]
    features.push((f32::from(replay.salience)).clamp(0.0, 100.0) / 100.0);

    // attention: one-hot 4 类（注意力闸门的决策前读数）
    features.push(f32::from(replay.attention == "attend"));
    features.push(f32::from(replay.attention == "must_handle"));
    features.push(f32::from(replay.attention == "observe_only"));
    features.push(f32::from(replay.attention == "ignore"));

    // priority: 生产取值 high/normal/low。critical 并入 high；urgent 从未出现。
    let priority = replay.priority.to_lowercase();
    features.push(f32::from(priority == "high" || priority == "critical"));
    features.push(f32::from(priority == "normal"));
    features.push(f32::from(priority == "low"));

    // scope_kind: 生产取值 conversation/global/person。group 从未写入。
    let scope = replay.scope_kind.as_str();
    features.push(f32::from(scope == "conversation"));
    features.push(f32::from(scope == "global"));
    features.push(f32::from(scope == "person"));

    // time-of-day: 事件 occurred_at 的小时（循环编码）。未知则 0,0。
    let (hour_sin, hour_cos) = hour_cycle(replay.hour_of_day);
    features.push(hour_sin);
    features.push(hour_cos);

    let context = [
        replay.mentioned_bot.map(f32::from),
        replay.reply_to_bot.map(f32::from),
        replay.is_private.map(f32::from),
        replay
            .secs_since_bot_spoke
            .map(|v| (v.max(0) as f32).min(3600.0).ln_1p() / 3600.0_f32.ln_1p()),
        replay
            .secs_since_last_inbound
            .map(|v| (v.max(0) as f32).min(3600.0).ln_1p() / 3600.0_f32.ln_1p()),
        replay
            .burst_len
            .map(|v| f32::from(v).clamp(0.0, 32.0) / 32.0),
        replay
            .group_activity_1m
            .map(|v| f32::from(v).clamp(0.0, 120.0) / 120.0),
        replay
            .msg_chars
            .map(|v| f32::from(v).clamp(0.0, 1024.0) / 1024.0),
        replay.has_question.map(f32::from),
        replay
            .pre_state_delta_lines
            .map(|v| f32::from(v).clamp(0.0, 32.0) / 32.0),
        replay
            .turngate_score
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 1.0)),
    ];
    for value in context {
        features.push(value.unwrap_or(0.0));
        features.push(f32::from(value.is_some()));
    }

    debug_assert_eq!(features.len(), FEATURE_COUNT);

    // 标签 = 规则自己的 speak/silent 决策，不是 delivered / action_results。
    let label = if replay.chosen_action == "speak" {
        1.0
    } else {
        0.0
    };

    TurnFeatures { features, label }
}

/// 注意力 + 事件类型的 one-hot，给平凡特征基线用（不含泄漏列）。
pub fn trivial_baseline_features(replay: &TurnReplayRow) -> Vec<f32> {
    let mut features = Vec::with_capacity(4 + EVENT_TYPE_FEATURES.len());
    features.push(f32::from(replay.attention == "attend"));
    features.push(f32::from(replay.attention == "must_handle"));
    features.push(f32::from(replay.attention == "observe_only"));
    features.push(f32::from(replay.attention == "ignore"));
    let event = replay.event_type.as_str();
    let mut matched = false;
    for value in EVENT_TYPE_VALUES {
        let hit = event == value;
        features.push(f32::from(hit));
        matched |= hit;
    }
    features.push(f32::from(!matched));
    features
}

fn hour_cycle(hour: Option<u8>) -> (f32, f32) {
    let Some(hour) = hour else {
        return (0.0, 0.0);
    };
    let angle = std::f32::consts::TAU * (f32::from(hour % 24) / 24.0);
    (angle.sin(), angle.cos())
}

/// 对齐 PostgreSQL `yunxi_turn_replays` 的决策前投影。
///
/// PR #33 的 11 个可空列挂在行上供落库 / 导出；[`extract_features_from_replay`]
/// 将它们与 presence 位一同编码（replay-v4）。
#[derive(Debug, Clone, Default)]
pub struct TurnReplayRow {
    pub salience: i16,
    pub attention: String,  // attend / must_handle / observe_only / ignore
    pub priority: String,   // high / normal / low（生产）
    pub scope_kind: String, // conversation / global / person（生产）
    pub event_type: String,
    pub state_delta_lines: i16,
    pub chosen_action: String, // speak / silent / act / initiative
    /// 事件 `occurred_at` 的小时；Core 不读墙上时钟，只转发事件自带的时间。
    pub hour_of_day: Option<u8>,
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

    fn speak_row() -> TurnReplayRow {
        TurnReplayRow {
            salience: 70,
            attention: "attend".to_string(),
            priority: "normal".to_string(),
            scope_kind: "conversation".to_string(),
            event_type: "message_received".to_string(),
            state_delta_lines: 2,
            chosen_action: "speak".to_string(),
            hour_of_day: Some(15),
            ..TurnReplayRow::default()
        }
    }

    #[test]
    fn feature_schema_hash_is_stable() {
        let schema1 = FeatureSchema::current();
        let schema2 = FeatureSchema::current();
        assert_eq!(schema1.schema_hash, schema2.schema_hash);
        assert_eq!(schema1.version, "replay-v4");
        assert_eq!(schema1.feature_count(), 44);
    }

    #[test]
    fn feature_extraction_produces_correct_dimension() {
        let features = extract_features_from_replay(&speak_row());
        assert_eq!(
            features.features.len(),
            FeatureSchema::current().feature_count()
        );
        assert_eq!(features.label, 1.0);
    }

    #[test]
    fn label_is_rule_chosen_action_not_post_decision_outcome() {
        let mut row = speak_row();
        row.chosen_action = "silent".to_string();
        let features = extract_features_from_replay(&row);
        assert_eq!(features.label, 0.0);
    }

    #[test]
    fn production_scope_and_priority_are_encoded() {
        let mut row = speak_row();
        row.scope_kind = "global".to_string();
        row.priority = "high".to_string();
        let features = extract_features_from_replay(&row);
        let names = FeatureSchema::current().feature_names;
        let value = |name: &str| {
            let idx = names.iter().position(|n| n == name).expect(name);
            features.features[idx]
        };
        assert_eq!(value("scope_global"), 1.0);
        assert_eq!(value("scope_conversation"), 0.0);
        assert_eq!(value("priority_high"), 1.0);
        assert_eq!(value("priority_normal"), 0.0);
        assert!(!names.iter().any(|n| n == "scope_group"));
        assert!(!names.iter().any(|n| n == "priority_urgent"));
        assert!(!names.iter().any(|n| n == "action_results"));
        assert!(!names.iter().any(|n| n == "propensity"));
        assert!(!names.iter().any(|n| n == "state_delta_norm"));
    }

    #[test]
    fn feature_schema_excludes_post_decision_outcomes() {
        let names = FeatureSchema::current().feature_names;
        for leaked in [
            "state_delta_norm",
            "state_delta_lines",
            "action_results",
            "delivered",
            "recall_hits",
            "propensity",
        ] {
            assert!(
                !names.iter().any(|n| n == leaked),
                "{leaked} is a post-decision / leaking field and must not be a feature"
            );
        }
        let mut low = speak_row();
        let mut high = speak_row();
        low.state_delta_lines = 1;
        high.state_delta_lines = 99;
        assert_eq!(
            extract_features_from_replay(&low).features,
            extract_features_from_replay(&high).features,
            "stored whole-turn state_delta_lines must not change the vector"
        );
    }

    #[test]
    fn replay_v4_encodes_context_and_distinguishes_missing_from_zero() {
        let names = FeatureSchema::current().feature_names;
        for reserved in [
            "mentioned_bot",
            "mentioned_bot_present",
            "reply_to_bot",
            "is_private",
            "secs_since_bot_spoke",
            "secs_since_last_inbound",
            "burst_len",
            "group_activity_1m",
            "msg_chars",
            "has_question",
            "pre_state_delta_lines",
            "turngate_score",
        ] {
            assert!(
                names.iter().any(|n| n == reserved),
                "{reserved} must be present in replay-v4"
            );
        }
        let mut filled = speak_row();
        filled.mentioned_bot = Some(true);
        filled.reply_to_bot = Some(true);
        filled.is_private = Some(true);
        filled.secs_since_bot_spoke = Some(3);
        filled.secs_since_last_inbound = Some(1);
        filled.burst_len = Some(8);
        filled.group_activity_1m = Some(12);
        filled.msg_chars = Some(240);
        filled.has_question = Some(true);
        filled.pre_state_delta_lines = Some(4);
        filled.turngate_score = Some(0.9);
        let missing = extract_features_from_replay(&speak_row()).features;
        let known = extract_features_from_replay(&filled).features;
        assert_eq!(&missing[..22], &known[..22]);
        for name in CONTEXT_FEATURES {
            let at = names.iter().position(|n| n == name).unwrap();
            assert_eq!(missing[at + 1], 0.0);
            assert_eq!(known[at + 1], 1.0);
            assert!(known[at].is_finite());
            assert!((0.0..=1.0).contains(&known[at]));
        }
        filled.reply_to_bot = Some(false);
        let zero = extract_features_from_replay(&filled).features;
        let at = names.iter().position(|n| n == "reply_to_bot").unwrap();
        assert_eq!(zero[at], missing[at]);
        assert_ne!(zero[at + 1], missing[at + 1]);
        let values = [
            1.0,
            1.0,
            1.0,
            3.0_f32.ln_1p() / 3600.0_f32.ln_1p(),
            1.0_f32.ln_1p() / 3600.0_f32.ln_1p(),
            8.0 / 32.0,
            12.0 / 120.0,
            240.0 / 1024.0,
            1.0,
            4.0 / 32.0,
            0.9,
        ];
        for (name, expected) in CONTEXT_FEATURES.into_iter().zip(values) {
            let at = names.iter().position(|n| n == name).unwrap();
            assert_eq!(known[at], expected, "{name}");
        }
    }

    #[test]
    fn unknown_event_type_falls_into_other() {
        let mut row = speak_row();
        row.event_type = "host_declared".to_string();
        let features = extract_features_from_replay(&row);
        let names = FeatureSchema::current().feature_names;
        let other = names
            .iter()
            .position(|n| n == "event_other")
            .expect("event_other");
        let received = names
            .iter()
            .position(|n| n == "event_message_received")
            .expect("event_message_received");
        assert_eq!(features.features[other], 1.0);
        assert_eq!(features.features[received], 0.0);
    }

    #[test]
    fn schema_mismatch_is_detectable() {
        let schema1 = FeatureSchema::current();
        let mut schema2 = schema1.clone();
        schema2.feature_names.push("extra_field".to_string());
        schema2.schema_hash = compute_schema_hash(&schema2.feature_names);

        assert!(!schema1.matches(&schema2));
    }

    #[test]
    fn schema_hash_rejects_permuted_input_columns() {
        let schema = FeatureSchema::current();
        let mut reordered = schema.clone();
        reordered.feature_names.swap(0, 1);
        reordered.schema_hash = compute_schema_hash(&reordered.feature_names);
        assert!(!schema.matches(&reordered));
    }
}
