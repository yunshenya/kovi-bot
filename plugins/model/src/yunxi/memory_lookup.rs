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
use yunxi_core::{MAX_MEMORY_IMPORTANCE, MemoryKind};

const fn default_memory_lookup_limit() -> usize {
    5
}

/// 模型能提交的受限查询参数。
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct MemoryLookup {
    pub(crate) keywords: Vec<String>,
    pub(crate) since_days: Option<u32>,
    pub(crate) memory_types: Vec<MemoryKind>,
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
        // 类别去重（同一类别写两遍只是重复的谓词），并夹到 Core 的类别总数——上限只是
        // "别让模型把参数写成长列"，合法取值本身由 Core 的穷举表说了算。
        let mut seen_kinds: Vec<MemoryKind> = Vec::new();
        self.memory_types.retain(|kind| {
            if seen_kinds.contains(kind) {
                false
            } else {
                seen_kinds.push(*kind);
                true
            }
        });
        self.memory_types.truncate(MemoryKind::ALL.len());
        self.since_days = self.since_days.map(|days| days.clamp(1, max_days));
        self.min_importance = self
            .min_importance
            .map(|importance| importance.min(MAX_MEMORY_IMPORTANCE));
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
    use super::MemoryLookup;
    use yunxi_core::{MAX_MEMORY_IMPORTANCE, MemoryKind};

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
        assert_eq!(lookup.memory_types, [MemoryKind::Preference]);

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
        assert_eq!(lookup.min_importance, Some(MAX_MEMORY_IMPORTANCE));
        assert_eq!(lookup.limit, 8);
    }

    /// 模型给的类别是 **Core 的类别**，不是旧的那套显示名（审计 A8）。
    ///
    /// 旧的 `MemoryLookupType` 用 `user_profile` / `group_info` 两个名字指向同一个
    /// Core 类别，还漏了 `fact`——模型因此永远问不到"稳定事实"。现在直接用
    /// `MemoryKind` 的拼写，Core 加一类这里自动多一个可问的取值。
    #[test]
    fn memory_types_speak_the_core_kind_spellings() {
        for kind in MemoryKind::ALL {
            let lookup: MemoryLookup =
                serde_json::from_value(serde_json::json!({ "memory_types": [kind.as_str()] }))
                    .unwrap_or_else(|error| panic!("{} 应当可解析：{error}", kind.as_str()));
            assert_eq!(lookup.memory_types, [kind]);
        }
        for legacy in ["user_profile", "group_info"] {
            assert!(
                serde_json::from_value::<MemoryLookup>(
                    serde_json::json!({ "memory_types": [legacy] })
                )
                .is_err(),
                "旧拼写 {legacy} 不该再被接受：它和别的名字指向同一类，模型会以为它们不同"
            );
        }
        // 重复类别只留一份。
        let lookup: MemoryLookup = serde_json::from_value(serde_json::json!({
            "memory_types": ["fact", "fact", "preference"]
        }))
        .expect("应能解析");
        assert_eq!(
            lookup.normalized(8, 365).memory_types,
            [MemoryKind::Fact, MemoryKind::Preference]
        );
    }

    /// 完全空的查询不能变成"遍历全部历史"：默认收窄到最近一周。
    #[test]
    fn an_empty_query_defaults_to_the_last_week() {
        let lookup = MemoryLookup::default().normalized(8, 365);
        assert_eq!(lookup.since_days, Some(7));
    }
}
