// SPDX-License-Identifier: GPL-3.0-only
//! 可热加载人设与称呼配置（`state_dir/persona.json`，WP-O）。
//!
//! 彻底消除源码中写死的“芸汐 / @芸汐 / 固定性格提示词”：
//! 可随时通过 `POST /api/jarvis/persona` 在线改名、加昵称、调性格底色，零重编译即时生效。

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonaConfig {
    pub display_name: String,
    pub aliases: Vec<String>,
    /// 客观身份事实（可为空，不再承载提示词工程禁令/格式约束）。
    #[serde(default)]
    pub bio_prompt: String,
    /// 保留向后兼容字段，默认空，不再注入提示词规则。
    #[serde(default)]
    pub style_rules: String,
}

impl Default for PersonaConfig {
    fn default() -> Self {
        Self {
            display_name: "芸汐".into(),
            aliases: vec!["芸汐".into(), "@芸汐".into()],
            bio_prompt: "芸汐，19岁大一女生，家在成都新都。".into(),
            style_rules: String::new(),
        }
    }
}

impl PersonaConfig {
    pub fn load_or_default(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .filter(|p| !p.display_name.trim().is_empty())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, body)?;
        std::fs::rename(tmp, path)
    }

    /// 检查一段文本是否出现当前角色的任意名字或别名（零硬编码角色名）。
    pub fn mentions_self(&self, text: &str) -> bool {
        let lower = text.to_lowercase();
        let dn = self.display_name.trim().to_lowercase();
        if !dn.is_empty() && lower.contains(&dn) {
            return true;
        }
        self.aliases.iter().any(|a| {
            let k = a.trim().to_lowercase();
            !k.is_empty() && lower.contains(&k)
        })
    }

    /// 检查一段文本是否是在**直接呼唤/点名**当前角色（自动排除“我刚问过芸汐她说…”这类第三人称转述）。
    pub fn is_direct_address(&self, text: &str) -> bool {
        if !self.mentions_self(text) {
            return false;
        }
        let mut refs: Vec<&str> = Vec::with_capacity(self.aliases.len() + 1);
        if !self.display_name.trim().is_empty() {
            refs.push(self.display_name.trim());
        }
        for a in &self.aliases {
            if !a.trim().is_empty() {
                refs.push(a.trim());
            }
        }
        !yunxi_runtime::continuous::is_third_party_mention_text(text, &refs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_persona_mentions_self_without_hardcoded_name() {
        let mut p = PersonaConfig::default();
        assert!(p.mentions_self("@芸汐 在吗"));
        assert!(p.is_direct_address("@芸汐 在吗"));
        assert!(p.is_direct_address("芸汐，帮我查下磁盘"));
        assert!(!p.is_direct_address("我刚才问过芸汐，她说今天服务器磁盘挺宽裕的"));
        assert!(!p.mentions_self("@星澜 在吗"));

        p.display_name = "星澜".into();
        p.aliases = vec!["星澜".into(), "StarLan".into()];
        assert!(p.mentions_self("hey starlan 帮我看下"));
        assert!(p.mentions_self("星澜在吗"));
        assert!(!p.mentions_self("芸汐在吗"));
    }
}
