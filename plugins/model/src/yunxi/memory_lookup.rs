//! 模型能提交的**受限**长期记忆查询参数（`memory.recall` 工具）。
//!
//! 这些类型以前住在 `memory::MemoryManager` 里，随它一起被搬出来。它们与"怎么存"
//! 无关，只是**协议**：模型给关键词、时间窗、类型与重要度下限，作用域由宿主按当前
//! 会话强制指定——协议里故意不包含 SQL、表名、会话对象或聊天范围，模型改不了它自己
//! 能看谁。
//!
//! `deny_unknown_fields` + `#[serde(default)]` 是刻意的：模型多写一个字段、少写一个
//! 字段都不该让整次查询失败，但**多写的字段也不能被静默忽略**（那会让它以为参数生效了）。

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// 模型可选择的记忆类型。查询范围与所属对象不在协议里，由程序强制指定。
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemoryLookupType {
    Conversation,
    UserProfile,
    GroupInfo,
    Event,
    Preference,
    Emotion,
}

impl MemoryLookupType {
    /// 映射到 Core 的 `MemoryKind` 名。
    pub(crate) const fn kind(self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::UserProfile | Self::GroupInfo => "profile",
            Self::Event => "event",
            Self::Preference => "preference",
            Self::Emotion => "emotion",
        }
    }
}

const fn default_memory_lookup_limit() -> usize {
    5
}

/// 模型能提交的受限查询参数。
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct MemoryLookup {
    pub(crate) keywords: Vec<String>,
    pub(crate) since_days: Option<u32>,
    pub(crate) memory_types: Vec<MemoryLookupType>,
    pub(crate) min_importance: Option<u8>,
    #[serde(default = "default_memory_lookup_limit")]
    pub(crate) limit: usize,
}

impl Default for MemoryLookup {
    fn default() -> Self {
        Self {
            keywords: Vec::new(),
            since_days: None,
            memory_types: Vec::new(),
            min_importance: None,
            limit: default_memory_lookup_limit(),
        }
    }
}

impl MemoryLookup {
    /// 收口模型的输入：关键词去重截断、天数夹进配置上限、条数夹进配置上限。
    ///
    /// 完全空的查询默认只取最近一周，避免模型无条件遍历全部历史。
    pub(crate) fn normalized(mut self, max_results: usize, max_days: u32) -> Self {
        let mut seen_keywords = HashSet::new();
        self.keywords = self
            .keywords
            .into_iter()
            .map(|keyword| keyword.trim().chars().take(48).collect::<String>())
            .filter(|keyword| !keyword.is_empty())
            .filter(|keyword| seen_keywords.insert(keyword.to_lowercase()))
            .take(5)
            .collect();
        self.memory_types.truncate(6);
        self.since_days = self.since_days.map(|days| days.clamp(1, max_days));
        self.min_importance = self.min_importance.map(|importance| importance.min(100));
        self.limit = self.limit.clamp(1, max_results);

        if self.keywords.is_empty()
            && self.since_days.is_none()
            && self.memory_types.is_empty()
            && self.min_importance.is_none()
        {
            self.since_days = Some(7);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::{MemoryLookup, MemoryLookupType};

    #[test]
    fn lookup_parses_the_documented_shape_and_rejects_unknown_fields() {
        let lookup: MemoryLookup = serde_json::from_value(serde_json::json!({
            "keywords": ["爵士", "音乐"],
            "since_days": 30,
            "memory_types": ["preference"],
            "min_importance": 50
        }))
        .expect("应能解析");
        assert_eq!(lookup.keywords, ["爵士", "音乐"]);
        assert_eq!(lookup.memory_types, [MemoryLookupType::Preference]);

        // 多写一个字段必须报错，而不是被静默忽略——否则模型会以为那个参数生效了。
        assert!(
            serde_json::from_value::<MemoryLookup>(serde_json::json!({
                "keywords": ["x"],
                "table": "yunxi_memories"
            }))
            .is_err()
        );
    }

    #[test]
    fn normalization_bounds_keywords_days_and_limit() {
        let lookup = MemoryLookup {
            keywords: vec![
                "  爵士  ".to_string(),
                "爵士".to_string(),
                "JAZZ".to_string(),
                "jazz".to_string(),
                "音乐".to_string(),
                "第五个".to_string(),
                "第六个".to_string(),
            ],
            since_days: Some(9_999),
            min_importance: Some(250),
            limit: 999,
            ..MemoryLookup::default()
        }
        .normalized(8, 365);
        assert_eq!(
            lookup.keywords,
            ["爵士", "JAZZ", "音乐", "第五个", "第六个"]
        );
        assert_eq!(lookup.since_days, Some(365));
        assert_eq!(lookup.min_importance, Some(100));
        assert_eq!(lookup.limit, 8);
    }

    /// 完全空的查询不能变成"遍历全部历史"：默认收窄到最近一周。
    #[test]
    fn an_empty_query_defaults_to_the_last_week() {
        let lookup = MemoryLookup::default().normalized(8, 365);
        assert_eq!(lookup.since_days, Some(7));
    }
}
