//! **legacy 载荷格式**：`kovi_bot_*` 那批表里 JSON 的形状。
//!
//! 这些结构体以前住在 `memory::MemoryManager` 里，是**活数据模型**（读写两边共用）。
//! 现在它们只剩一个用途：让离线迁移器**读得懂**旧行。所以它们是只读的、字段全部照
//! 抄旧格式（包括那套 0..=10 的量纲），并且刻意不实现任何业务方法——旧表归档之后
//! 这个模块就可以整段删掉，而不会牵动任何生产代码。
//!
//! 一个字段都不许"顺手现代化"：这些类型的作用就是精确匹配库里已有的 JSON，
//! 改一个类型就会让整批旧行解析失败（迁移会把它记成 `invalid`，然后那批数据就没人搬）。

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

/// 旧版记忆类型（`MemoryEntry.memory_type`）。
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub(crate) enum MemoryType {
    Conversation,
    UserProfile,
    GroupInfo,
    Event,
    Preference,
    Emotion,
}

/// 旧版记忆条目：`kovi_bot_memories.payload`。
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct MemoryEntry {
    pub id: String,
    pub content: String,
    pub timestamp: DateTime<Local>,
    pub memory_type: MemoryType,
    /// 重要性 0..=10（Core 的刻度是 0..=100，迁移时 ×10）。
    pub importance: u8,
    pub tags: Vec<String>,
    pub context: String,
    #[serde(default)]
    pub subject_id: Option<i64>,
}

/// 旧版情绪记录条目（`UserProfile.mood_history` 的元素）。
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct MoodEntry {
    pub mood: String,
    pub intensity: u8,
    pub timestamp: DateTime<Local>,
    pub trigger: String,
}

/// 旧版用户档案：`kovi_bot_user_profiles.payload`。
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct UserProfile {
    pub user_id: i64,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub personality_traits: Vec<String>,
    #[serde(default)]
    pub interests: Vec<String>,
    /// 关系亲密度 0..=10。
    #[serde(default)]
    pub relationship_level: u8,
    pub last_interaction: DateTime<Local>,
    #[serde(default)]
    pub interaction_count: u32,
    #[serde(default)]
    pub last_private_interaction: Option<DateTime<Local>>,
    #[serde(default)]
    pub mood_history: Vec<MoodEntry>,
}

/// 旧版群档案：`kovi_bot_group_profiles.payload`。
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct GroupProfile {
    pub group_id: i64,
    #[serde(default)]
    pub group_name: String,
    #[serde(default)]
    pub active_members: Vec<i64>,
    #[serde(default)]
    pub group_personality: String,
    #[serde(default)]
    pub conversation_topics: Vec<String>,
    pub last_activity: DateTime<Local>,
    #[serde(default)]
    pub activity_level: u8,
}

/// 旧版她自己的人格状态：`kovi_bot_personality.payload`。
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct BotPersonalityPayload {
    pub current_mood: String,
    #[serde(default = "default_mood_intensity")]
    pub mood_intensity: u8,
    #[serde(default = "default_level")]
    pub energy_level: u8,
    #[serde(default = "default_level")]
    pub social_confidence: u8,
    #[serde(default = "default_level")]
    pub curiosity_level: u8,
    pub last_mood_change: DateTime<Local>,
    #[serde(default)]
    pub personality_traits: Vec<String>,
}

const fn default_mood_intensity() -> u8 {
    5
}

const fn default_level() -> u8 {
    6
}

#[cfg(test)]
mod tests {
    use super::{BotPersonalityPayload, MemoryEntry, MemoryType, UserProfile};

    /// 迁移的底线是"别丢"：库里已有的形状必须原样解析出来。这几条样本抄的就是
    /// 生产行（`payload` 字段名与量纲都是 0..=10 的老刻度）。
    #[test]
    fn legacy_payload_shapes_parse() {
        let entry: MemoryEntry = serde_json::from_value(serde_json::json!({
            "id": "abc",
            "content": "用户喜欢爵士音乐",
            "timestamp": "2026-09-13T18:54:08.123456+08:00",
            "memory_type": "Conversation",
            "importance": 7,
            "tags": ["音乐"],
            "context": "private_chat",
            "subject_id": 3052405886_i64
        }))
        .expect("旧记忆行应能解析");
        assert_eq!(entry.memory_type, MemoryType::Conversation);
        assert_eq!(entry.importance, 7);
        assert_eq!(entry.subject_id, Some(3052405886));

        let profile: UserProfile = serde_json::from_value(serde_json::json!({
            "user_id": 3052405886_i64,
            "nickname": "云深不知处",
            "personality_traits": ["安静"],
            "interests": ["Rust"],
            "relationship_level": 6,
            "last_interaction": "2026-09-13T18:54:08.123456+08:00",
            "interaction_count": 42,
            "last_private_interaction": "2026-09-13T18:00:00+08:00",
            "mood_history": []
        }))
        .expect("旧档案行应能解析");
        assert_eq!(profile.relationship_level, 6);
        assert_eq!(profile.interaction_count, 42);
    }

    /// 缺字段的老行也要能读：默认值照抄旧结构体的语义，而不是让整批迁移失败。
    #[test]
    fn missing_optional_fields_fall_back_to_legacy_defaults() {
        let personality: BotPersonalityPayload = serde_json::from_value(serde_json::json!({
            "current_mood": "playful",
            "last_mood_change": "2026-09-16T10:00:00+08:00"
        }))
        .expect("缺字段的旧人格行应能解析");
        assert_eq!(personality.mood_intensity, 5);
        assert_eq!(personality.energy_level, 6);
        assert!(personality.personality_traits.is_empty());

        let entry: MemoryEntry = serde_json::from_value(serde_json::json!({
            "id": "abc",
            "content": "x",
            "timestamp": "2026-09-13T18:54:08+08:00",
            "memory_type": "Event",
            "importance": 3,
            "tags": [],
            "context": "group_chat"
        }))
        .expect("没有 subject_id 的老行应能解析");
        assert_eq!(entry.subject_id, None);
    }
}
