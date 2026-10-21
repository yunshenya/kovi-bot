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
//! 决策前的条数在另一列：`pre_state_delta_lines`。
//!
//! replay-v3 是 22 维，不含 PR #33 的列。replay-v4 把那 11 个可空列纳入向量。
//! 每一列是一对 `(value, present)`：`NULL` / 整段 `pre_decision` 缺失编码为
//! value=0 且 present=0，与记下来的 false / 0 区分开。缩放常数是 schema 的
//! 一部分；改常数或改列都要升 [`FEATURE_SCHEMA_VERSION`]（schema hash 只覆盖名字）。
//!
//! | 特征 | 来源 | 决策前？ |
//! |---|---|---|
//! | `event_*` | 事件信封 `event_type` | 是：入站即知 |
//! | `salience_norm` | 注意力系统 `salience` | 是：闸门之前 |
//! | `attention_*` | 注意力处置 | 是：闸门之前 |
//! | `priority_*` | 事件优先级（生产取值 high/normal/low） | 是：信封字段 |
//! | `scope_*` | 作用域种类（生产取值 conversation/global/person） | 是：信封字段 |
//! | `hour_sin` / `hour_cos` | 事件 `occurred_at` 的小时（不是墙上时钟） | 是：事件自带时间戳 |
//! | `mentioned_bot` (+ `_present`) | 入站 `addressed_to_agent` | 是 |
//! | `reply_to_bot` (+ `_present`) | 入站 `replies_to_agent` | 是 |
//! | `is_private` (+ `_present`) | 会话种类 Direct | 是 |
//! | `secs_since_bot_spoke` (+ `_present`) | 开口前的 scope 窗口；log1p，一天饱和 | 是 |
//! | `secs_since_last_inbound` (+ `_present`) | 同上 | 是 |
//! | `burst_len` (+ `_present`) | 同一发送者连续入站；非入站记 0 | 是 |
//! | `group_activity_1m` (+ `_present`) | 60 秒入站窗口 | 是 |
//! | `msg_chars` (+ `_present`) | 入站字数，不是词面 | 是 |
//! | `has_question` (+ `_present`) | 已落库的问号标记（`?` / `？`），不是关键词意图 | 是 |
//! | `pre_state_delta_lines` (+ `_present`) | 决策前状态条数 | 是 |
//! | `turngate_score` (+ `_present`) | 决策前若已有 TurnGate 分数；非有限值当缺失 | 是 |
//!
//! 训练读导出的扁平列（[`ExportedTurnColumns`]），服务读 Core
//! [`yunxi_core::TurnReplay`]（[`features_for_serving`]）。两边都进
//! [`extract_features_from_replay`]，向量必须一致。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 当前特征 schema 版本（变更时提升）。
pub const FEATURE_SCHEMA_VERSION: &str = "replay-v4";

/// replay-v3 的维度。v4 在这 22 维之后追加 PR #33 列，不重排前缀。
pub const REPLAY_V3_DIM: usize = 22;

/// PR #33 写入账本、并由训练导出器写出的可空 pre-decision 列数。
pub const PRE_DECISION_COLUMN_COUNT: usize = 11;

/// replay-v4 输入维度：22 + 11 列 × (value, present)。
pub const FEATURE_DIM: usize = REPLAY_V3_DIM + PRE_DECISION_COLUMN_COUNT * 2;

/// `secs_since_*` 的饱和上界（一秒为一天）。更长的间隔编码为 1。
pub const SECS_SINCE_CAP: f32 = 86_400.0;
/// `burst_len` 饱和上界。非入站回合的 0 是记下来的值，不是缺失。
pub const BURST_LEN_CAP: f32 = 16.0;
/// `group_activity_1m` 饱和上界。
pub const GROUP_ACTIVITY_CAP: f32 = 32.0;
/// `msg_chars` 饱和上界（入站字数）。
pub const MSG_CHARS_CAP: f32 = 200.0;
/// `pre_state_delta_lines` 饱和上界。这是决策前条数，不是整轮 `state_delta_lines`。
pub const PRE_STATE_DELTA_CAP: f32 = 8.0;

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
    /// SHA256(sorted feature names)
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
    for column in PRE_DECISION_COLUMNS {
        names.push((*column).to_string());
        names.push(format!("{column}_present"));
    }
    debug_assert_eq!(names.len(), FEATURE_DIM);
    names
}

/// PR #33 列进入向量的顺序。每一列后面紧跟 `{name}_present`。
const PRE_DECISION_COLUMNS: [&str; PRE_DECISION_COLUMN_COUNT] = [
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

/// 从回放账本的一行提取决策前特征。
pub fn extract_features_from_replay(replay: &TurnReplayRow) -> TurnFeatures {
    let schema = FeatureSchema::current();
    let mut features = Vec::with_capacity(schema.feature_count());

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

    // PR #33：可空列。NULL 与记下来的 0/false 不是同一维。
    push_bool(&mut features, replay.mentioned_bot);
    push_bool(&mut features, replay.reply_to_bot);
    push_bool(&mut features, replay.is_private);
    push_log_seconds(&mut features, replay.secs_since_bot_spoke);
    push_log_seconds(&mut features, replay.secs_since_last_inbound);
    push_count(&mut features, replay.burst_len, BURST_LEN_CAP);
    push_count(&mut features, replay.group_activity_1m, GROUP_ACTIVITY_CAP);
    push_count(&mut features, replay.msg_chars, MSG_CHARS_CAP);
    push_bool(&mut features, replay.has_question);
    push_count(
        &mut features,
        replay.pre_state_delta_lines,
        PRE_STATE_DELTA_CAP,
    );
    push_unit_score(&mut features, replay.turngate_score);

    debug_assert_eq!(features.len(), schema.feature_count());
    debug_assert!(features.iter().all(|value| value.is_finite()));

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

fn push_bool(features: &mut Vec<f32>, value: Option<bool>) {
    features.push(f32::from(value == Some(true)));
    features.push(f32::from(value.is_some()));
}

fn push_count(features: &mut Vec<f32>, value: Option<i16>, cap: f32) {
    push_saturating_unit(features, value.map(f32::from), cap);
}

fn push_saturating_unit(features: &mut Vec<f32>, value: Option<f32>, cap: f32) {
    debug_assert!(cap > 0.0);
    match value {
        Some(value) if value.is_finite() => {
            features.push((value.max(0.0) / cap).clamp(0.0, 1.0));
            features.push(1.0);
        }
        _ => {
            features.push(0.0);
            features.push(0.0);
        }
    }
}

/// log1p，上界 [`SECS_SINCE_CAP`]。负间隔按 0 秒记（与 Core `secs_between` 一致），仍算 present。
fn push_log_seconds(features: &mut Vec<f32>, value: Option<i32>) {
    match value {
        Some(secs) => {
            let secs = (secs.max(0) as f32).min(SECS_SINCE_CAP);
            let scaled = (secs + 1.0).ln() / (SECS_SINCE_CAP + 1.0).ln();
            features.push(scaled);
            features.push(1.0);
        }
        None => {
            features.push(0.0);
            features.push(0.0);
        }
    }
}

/// TurnGate 分数在引擎里是 `[0, 1]`。越界的有限值夹进区间；NaN / Inf 当缺失。
fn push_unit_score(features: &mut Vec<f32>, value: Option<f32>) {
    match value {
        Some(value) if value.is_finite() => {
            features.push(value.clamp(0.0, 1.0));
            features.push(1.0);
        }
        _ => {
            features.push(0.0);
            features.push(0.0);
        }
    }
}

/// 对齐 PostgreSQL `yunxi_turn_replays` 的决策前投影。
///
/// PR #33 的 11 个可空列既落库也进入 replay-v4 向量。`None` 表示这一列没记录。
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
    /// Serve path: one Core replay → the row [`extract_features_from_replay`] reads.
    ///
    /// `state_delta_lines` is the post-decision summary line count. It stays on
    /// the row for audit and is not a model input.
    #[must_use]
    pub fn from_core_replay(replay: &yunxi_core::TurnReplay) -> Self {
        let state_delta_lines = replay
            .state_delta
            .split('；')
            .filter(|segment| !segment.is_empty())
            .count();
        let mut row = Self {
            salience: i16::from(replay.salience),
            attention: replay.attention.clone(),
            priority: replay.priority.clone(),
            scope_kind: replay.scope_kind.clone(),
            event_type: replay.event_type.clone(),
            state_delta_lines: i16::try_from(state_delta_lines).unwrap_or(i16::MAX),
            chosen_action: replay.chosen_action.clone(),
            hour_of_day: replay.hour_of_day,
            ..Self::default()
        };
        row.apply_pre_decision(replay);
        row
    }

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

/// Flat columns the training exporter writes. This is the train-side input.
///
/// No `Default`: every call site has to name each PR #33 column, so a new
/// export field cannot silently stay out of the vector.
#[derive(Debug, Clone)]
pub struct ExportedTurnColumns {
    pub salience: i16,
    pub attention: String,
    pub priority: String,
    pub scope_kind: String,
    pub event_type: String,
    pub state_delta_lines: i16,
    pub hour_of_day: u8,
    pub label_speak: bool,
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

impl ExportedTurnColumns {
    /// Train path: exported JSONL columns → the same row serve builds.
    #[must_use]
    pub fn to_replay_row(&self) -> TurnReplayRow {
        TurnReplayRow {
            salience: self.salience,
            attention: self.attention.clone(),
            priority: self.priority.clone(),
            scope_kind: self.scope_kind.clone(),
            event_type: self.event_type.clone(),
            state_delta_lines: self.state_delta_lines,
            chosen_action: if self.label_speak {
                "speak".to_string()
            } else {
                "silent".to_string()
            },
            hour_of_day: Some(self.hour_of_day),
            mentioned_bot: self.mentioned_bot,
            reply_to_bot: self.reply_to_bot,
            is_private: self.is_private,
            secs_since_bot_spoke: self.secs_since_bot_spoke,
            secs_since_last_inbound: self.secs_since_last_inbound,
            burst_len: self.burst_len,
            group_activity_1m: self.group_activity_1m,
            msg_chars: self.msg_chars,
            has_question: self.has_question,
            pre_state_delta_lines: self.pre_state_delta_lines,
            turngate_score: self.turngate_score,
        }
    }

    #[must_use]
    pub fn features(&self) -> TurnFeatures {
        extract_features_from_replay(&self.to_replay_row())
    }
}

/// Serve path used by [`crate::NeuroRuntime`] advice. Same extractor as training.
#[must_use]
pub fn features_for_serving(replay: &yunxi_core::TurnReplay) -> TurnFeatures {
    extract_features_from_replay(&TurnReplayRow::from_core_replay(replay))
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
        assert_eq!(FEATURE_SCHEMA_VERSION, "replay-v4");
        assert_eq!(schema1.feature_count(), FEATURE_DIM);
        assert_eq!(FEATURE_DIM, 44);
        assert_eq!(schema1.feature_names, expected_feature_names());
        assert_eq!(SECS_SINCE_CAP, 86_400.0);
        assert_eq!(BURST_LEN_CAP, 16.0);
        assert_eq!(GROUP_ACTIVITY_CAP, 32.0);
        assert_eq!(MSG_CHARS_CAP, 200.0);
        assert_eq!(PRE_STATE_DELTA_CAP, 8.0);
    }

    fn expected_feature_names() -> Vec<String> {
        let mut names = [
            "event_message_received",
            "event_idle_tick",
            "event_message_interpreted",
            "event_interaction_cues_observed",
            "event_autonomous_conversation_tick",
            "event_maintenance_tick",
            "event_message_collision_detected",
            "event_tool_completed",
            "event_other",
            "salience_norm",
            "attention_attend",
            "attention_must_handle",
            "attention_observe_only",
            "attention_ignore",
            "priority_high",
            "priority_normal",
            "priority_low",
            "scope_conversation",
            "scope_global",
            "scope_person",
            "hour_sin",
            "hour_cos",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        assert_eq!(names.len(), REPLAY_V3_DIM);
        for column in [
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
        ] {
            names.push(column.to_owned());
            names.push(format!("{column}_present"));
        }
        names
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

    fn value_at<'a>(features: &'a [f32], name: &str) -> &'a f32 {
        let names = FeatureSchema::current().feature_names;
        let idx = names
            .iter()
            .position(|candidate| candidate == name)
            .expect(name);
        &features[idx]
    }

    #[test]
    fn replay_v4_encodes_pre_decision_columns_and_keeps_null_distinct() {
        let missing = extract_features_from_replay(&speak_row()).features;
        for name in FeatureSchema::current()
            .feature_names
            .iter()
            .skip(REPLAY_V3_DIM)
        {
            assert_eq!(
                *value_at(&missing, name),
                0.0,
                "{name} is null on a legacy row"
            );
        }

        let mut recorded_zero = speak_row();
        recorded_zero.mentioned_bot = Some(false);
        recorded_zero.reply_to_bot = Some(false);
        recorded_zero.is_private = Some(false);
        recorded_zero.secs_since_bot_spoke = Some(0);
        recorded_zero.secs_since_last_inbound = Some(0);
        recorded_zero.burst_len = Some(0);
        recorded_zero.group_activity_1m = Some(0);
        recorded_zero.msg_chars = Some(0);
        recorded_zero.has_question = Some(false);
        recorded_zero.pre_state_delta_lines = Some(0);
        recorded_zero.turngate_score = Some(0.0);
        let zeros = extract_features_from_replay(&recorded_zero).features;
        assert_ne!(
            missing, zeros,
            "a recorded false/zero must not collapse into a missing pre-decision block"
        );
        assert_eq!(*value_at(&zeros, "mentioned_bot"), 0.0);
        assert_eq!(*value_at(&zeros, "mentioned_bot_present"), 1.0);
        assert_eq!(*value_at(&zeros, "secs_since_bot_spoke"), 0.0);
        assert_eq!(*value_at(&zeros, "secs_since_bot_spoke_present"), 1.0);

        let mut filled = speak_row();
        filled.mentioned_bot = Some(true);
        filled.reply_to_bot = Some(false);
        filled.is_private = Some(true);
        filled.secs_since_bot_spoke = Some(90);
        filled.secs_since_last_inbound = None;
        filled.burst_len = Some(3);
        filled.group_activity_1m = Some(5);
        filled.msg_chars = Some(40);
        filled.has_question = Some(true);
        filled.pre_state_delta_lines = Some(2);
        filled.turngate_score = Some(0.25);
        let features = extract_features_from_replay(&filled).features;
        assert_eq!(*value_at(&features, "mentioned_bot"), 1.0);
        assert_eq!(*value_at(&features, "mentioned_bot_present"), 1.0);
        assert_eq!(*value_at(&features, "reply_to_bot"), 0.0);
        assert_eq!(*value_at(&features, "reply_to_bot_present"), 1.0);
        assert_eq!(*value_at(&features, "is_private"), 1.0);
        assert_eq!(*value_at(&features, "has_question"), 1.0);
        let secs = (91.0_f32).ln() / (SECS_SINCE_CAP + 1.0).ln();
        assert!((*value_at(&features, "secs_since_bot_spoke") - secs).abs() < 1e-6);
        assert_eq!(*value_at(&features, "secs_since_bot_spoke_present"), 1.0);
        assert_eq!(*value_at(&features, "secs_since_last_inbound"), 0.0);
        assert_eq!(*value_at(&features, "secs_since_last_inbound_present"), 0.0);
        assert!((*value_at(&features, "burst_len") - 3.0 / BURST_LEN_CAP).abs() < 1e-6);
        assert!(
            (*value_at(&features, "group_activity_1m") - 5.0 / GROUP_ACTIVITY_CAP).abs() < 1e-6
        );
        assert!((*value_at(&features, "msg_chars") - 40.0 / MSG_CHARS_CAP).abs() < 1e-6);
        assert!(
            (*value_at(&features, "pre_state_delta_lines") - 2.0 / PRE_STATE_DELTA_CAP).abs()
                < 1e-6
        );
        assert_eq!(*value_at(&features, "turngate_score"), 0.25);
        assert_eq!(*value_at(&features, "turngate_score_present"), 1.0);
        assert_ne!(features, missing);

        let mut saturated = filled.clone();
        saturated.secs_since_bot_spoke = Some(200_000);
        saturated.burst_len = Some(100);
        saturated.group_activity_1m = Some(80);
        saturated.msg_chars = Some(500);
        saturated.pre_state_delta_lines = Some(9);
        saturated.turngate_score = Some(1.5);
        let saturated_features = extract_features_from_replay(&saturated).features;
        for name in [
            "secs_since_bot_spoke",
            "burst_len",
            "group_activity_1m",
            "msg_chars",
            "pre_state_delta_lines",
            "turngate_score",
        ] {
            assert_eq!(
                *value_at(&saturated_features, name),
                1.0,
                "{name} saturates"
            );
            assert_eq!(
                *value_at(&saturated_features, &format!("{name}_present")),
                1.0
            );
        }

        let mut non_finite = filled.clone();
        non_finite.turngate_score = Some(f32::NAN);
        let non_finite_features = extract_features_from_replay(&non_finite).features;
        assert!(non_finite_features.iter().all(|value| value.is_finite()));
        assert_eq!(*value_at(&non_finite_features, "turngate_score"), 0.0);
        assert_eq!(
            *value_at(&non_finite_features, "turngate_score_present"),
            0.0
        );

        let mut negative_gap = filled.clone();
        negative_gap.secs_since_bot_spoke = Some(-5);
        let negative = extract_features_from_replay(&negative_gap).features;
        assert_eq!(*value_at(&negative, "secs_since_bot_spoke"), 0.0);
        assert_eq!(*value_at(&negative, "secs_since_bot_spoke_present"), 1.0);
    }

    #[test]
    fn one_pre_decision_column_moves_only_its_pair() {
        let base = extract_features_from_replay(&speak_row()).features;
        let mut only_mention = speak_row();
        only_mention.mentioned_bot = Some(true);
        let changed = extract_features_from_replay(&only_mention).features;
        let names = FeatureSchema::current().feature_names;
        for (name, (before, after)) in names.iter().zip(base.iter().zip(changed.iter())) {
            if name == "mentioned_bot" || name == "mentioned_bot_present" {
                assert_ne!(before, after, "{name} must change");
            } else {
                assert_eq!(before, after, "{name} must stay put");
            }
        }
    }

    fn sample_pre_decision() -> yunxi_core::PreDecisionFeatures {
        yunxi_core::PreDecisionFeatures {
            mentioned_bot: true,
            reply_to_bot: false,
            is_private: true,
            secs_since_bot_spoke: Some(90),
            secs_since_last_inbound: None,
            burst_len: 3,
            group_activity_1m: 5,
            msg_chars: 40,
            has_question: true,
            pre_state_delta_lines: 2,
            turngate_score: Some(0.25),
        }
    }

    fn sample_export_columns() -> ExportedTurnColumns {
        ExportedTurnColumns {
            salience: 70,
            attention: "attend".to_string(),
            priority: "normal".to_string(),
            scope_kind: "conversation".to_string(),
            event_type: "message_received".to_string(),
            state_delta_lines: 99,
            hour_of_day: 15,
            label_speak: true,
            mentioned_bot: Some(true),
            reply_to_bot: Some(false),
            is_private: Some(true),
            secs_since_bot_spoke: Some(90),
            secs_since_last_inbound: None,
            burst_len: Some(3),
            group_activity_1m: Some(5),
            msg_chars: Some(40),
            has_question: Some(true),
            pre_state_delta_lines: Some(2),
            turngate_score: Some(0.25),
        }
    }

    fn core_replay(pre: Option<yunxi_core::PreDecisionFeatures>) -> yunxi_core::TurnReplay {
        yunxi_core::TurnReplay {
            policy_version: yunxi_core::REPLAY_POLICY_VERSION.to_owned(),
            propensity: yunxi_core::DETERMINISTIC_PROPENSITY,
            action_set: vec!["speak".to_owned()],
            chosen_action: "speak".to_owned(),
            event_type: "message_received".to_owned(),
            scope_kind: "conversation".to_owned(),
            priority: "normal".to_owned(),
            attention: "attend".to_owned(),
            attention_reason: "direct_conversation".to_owned(),
            salience: 70,
            state_delta: "after；the；decision".to_owned(),
            delivered: true,
            action_results: 7,
            expression_disposition: None,
            decision_source: Some("rules".to_owned()),
            decision_reason: Some("rules_only".to_owned()),
            hour_of_day: Some(15),
            pre_decision: pre,
        }
    }

    #[test]
    fn train_export_columns_match_serve_features() {
        let trained = sample_export_columns().features();
        let served = features_for_serving(&core_replay(Some(sample_pre_decision())));
        assert_eq!(trained.features.len(), FEATURE_DIM);
        assert_eq!(
            trained.features, served.features,
            "train columns and the serve replay must produce the same vector"
        );
        assert_eq!(trained.label, served.label);
        assert_eq!(trained.label, 1.0);
        assert_eq!(*value_at(&trained.features, "mentioned_bot"), 1.0);
        assert_eq!(
            *value_at(&served.features, "pre_state_delta_lines_present"),
            1.0
        );

        let mut legacy_columns = sample_export_columns();
        legacy_columns.label_speak = false;
        legacy_columns.state_delta_lines = 6;
        legacy_columns.mentioned_bot = None;
        legacy_columns.reply_to_bot = None;
        legacy_columns.is_private = None;
        legacy_columns.secs_since_bot_spoke = None;
        legacy_columns.secs_since_last_inbound = None;
        legacy_columns.burst_len = None;
        legacy_columns.group_activity_1m = None;
        legacy_columns.msg_chars = None;
        legacy_columns.has_question = None;
        legacy_columns.pre_state_delta_lines = None;
        legacy_columns.turngate_score = None;
        let mut legacy_replay = core_replay(None);
        legacy_replay.chosen_action = "silent".to_owned();
        let trained_legacy = legacy_columns.features();
        let served_legacy = features_for_serving(&legacy_replay);
        assert_eq!(trained_legacy.features, served_legacy.features);
        assert_eq!(trained_legacy.label, 0.0);
        assert_ne!(
            trained.features, trained_legacy.features,
            "filled PR #33 columns must change the vector both sides share"
        );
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
}
