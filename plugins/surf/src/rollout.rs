// SPDX-License-Identifier: GPL-3.0-only
//! Gray rollout for the surf engine (P8).
//!
//! Stages are explicit config. Nothing here promotes a session on its own.
//! Stage `off` is the kill switch: [`RolloutConfig::tick_open`] is false, and
//! the adapter returns before it takes the session lock or sends. The legacy
//! engine was retired on 2026-11-03, so `engine` is `surf` only.
//!
//! Hosts constructed in process default to [`RolloutStage::Off`], so a missed
//! `apply` admits nobody. Tests that exercise the pre-P8 allow-list set
//! [`RolloutStage::Full`] themselves.

use anyhow::bail;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn enabled() -> bool {
    true
}

/// Who surf may serve. The process default is [`RolloutStage::Off`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RolloutStage {
    /// Admit nobody. Safe default.
    #[default]
    Off,
    /// Stage A: only `private:<ownerQQ>`, the closed-agent slice.
    Owner,
    /// Stage B: that private chat, plus one group that is also on the access list.
    Group,
    /// Stage C: the existing allow-list (and closed-agent, if that mode is stored).
    Full,
}

impl RolloutStage {
    pub fn as_str(self) -> &'static str {
        match self {
            RolloutStage::Off => "off",
            RolloutStage::Owner => "owner",
            RolloutStage::Group => "group",
            RolloutStage::Full => "full",
        }
    }
}

/// `[surf]` in `bot.conf.toml`. Missing table means stage `off` and the
/// surfcore defaults for the four independent loop toggles.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RolloutConfig {
    stage: RolloutStage,
    /// Stage B group number. `0` means unset (no group is admitted).
    pilot_group: i64,
    /// surfcore `purpose.enabled`. Independent of `stage`.
    #[serde(default = "enabled")]
    purpose_enabled: bool,
    /// Morning greeting. surfcore's default is off.
    greetings_enabled: bool,
    /// History catch-up. Independent of `stage`; the stage still filters keys.
    #[serde(default = "enabled")]
    history_enabled: bool,
    /// Write researched slang meanings. Never confirms a row by itself.
    slang_auto_apply: bool,
    /// surfcore `socialV2.ignoreSpamCommands`: 群友的 `#sl` 这类纯 `#` 短指令
    /// 不唤醒、不回复。主人、@、引用放行。
    #[serde(default = "enabled")]
    ignore_spam_commands: bool,
    /// 按 QQ 号的称呼（surfcore `alignments.json` 的宿主侧等价物）。
    /// 只对**私聊当前对方**注入，不把别人的称呼带进别的会话。
    #[serde(default)]
    aliases: BTreeMap<String, String>,
    /// 鱼群保护误判的真人成员：名字里带“鱼”但确实是群友，不是同类 bot。
    /// 空表 = 沿用 surfcore 默认（任何 `…鱼` 都算 fish）。
    #[serde(default)]
    fish_exempt_names: Vec<String>,
    /// 同上，按 QQ 号豁免；号比昵称稳定，昵称改了也不会重新被当成 fish。
    #[serde(default)]
    fish_exempt_ids: Vec<String>,
}

impl Default for RolloutConfig {
    fn default() -> Self {
        Self {
            stage: RolloutStage::Off,
            pilot_group: 0,
            purpose_enabled: true,
            greetings_enabled: false,
            history_enabled: true,
            slang_auto_apply: false,
            ignore_spam_commands: true,
            aliases: BTreeMap::new(),
            fish_exempt_names: Vec::new(),
            fish_exempt_ids: Vec::new(),
        }
    }
}

impl RolloutConfig {
    pub fn stage(&self) -> RolloutStage {
        self.stage
    }

    pub fn pilot_group(&self) -> i64 {
        self.pilot_group
    }

    pub fn purpose_enabled(&self) -> bool {
        self.purpose_enabled
    }

    pub fn greetings_enabled(&self) -> bool {
        self.greetings_enabled
    }

    pub fn history_enabled(&self) -> bool {
        self.history_enabled
    }

    pub fn slang_auto_apply(&self) -> bool {
        self.slang_auto_apply
    }

    /// `socialV2.ignoreSpamCommands`；缺省开，与 surfcore 一致。
    pub fn ignore_spam_commands(&self) -> bool {
        self.ignore_spam_commands
    }

    /// QQ 号 → 希望被怎么叫。空表表示没配置。
    pub fn aliases(&self) -> &BTreeMap<String, String> {
        &self.aliases
    }

    /// 名字豁免：这些昵称不按 fish 判定。
    pub fn fish_exempt_names(&self) -> &[String] {
        &self.fish_exempt_names
    }

    /// QQ 号豁免：比昵称稳定，防止改名后重新被当成 fish。
    pub fn fish_exempt_ids(&self) -> &[String] {
        &self.fish_exempt_ids
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.pilot_group < 0 {
            bail!("surf.pilot_group 不能为负数");
        }
        for (qq, name) in &self.aliases {
            if qq.parse::<i64>().is_err() || name.trim().is_empty() || name.chars().count() > 32 {
                bail!("surf.aliases 的键必须是 QQ 号，值必须是不超过 32 字的非空称呼");
            }
        }
        for name in &self.fish_exempt_names {
            if name.trim().is_empty() || name.chars().count() > 32 {
                bail!("surf.fish_exempt_names 必须是不超过 32 字的非空昵称");
            }
        }
        for qq in &self.fish_exempt_ids {
            if qq.parse::<i64>().is_err() {
                bail!("surf.fish_exempt_ids 必须是 QQ 号");
            }
        }
        Ok(())
    }

    /// `false` means the adapter must return before the session lock and
    /// before any QQ send.
    pub fn tick_open(&self) -> bool {
        self.stage != RolloutStage::Off
    }

    /// Stage A does not take groups. Stage B takes only the pilot group.
    /// Stage C takes every group; surf's allow-list still applies afterwards.
    pub fn claims_group(&self, group_id: i64) -> bool {
        match self.stage {
            RolloutStage::Off | RolloutStage::Owner => false,
            RolloutStage::Group => self.pilot_group > 0 && group_id == self.pilot_group,
            RolloutStage::Full => true,
        }
    }

    /// Stage A and B take only the owner's private chat. Stage C takes every
    /// private chat; the allow-list still applies afterwards.
    pub fn claims_private(&self, user_id: i64, owner_qq: &str) -> bool {
        match self.stage {
            RolloutStage::Off => false,
            RolloutStage::Owner | RolloutStage::Group => {
                let owner = owner_qq.trim();
                !owner.is_empty() && user_id.to_string() == owner
            }
            RolloutStage::Full => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RolloutConfig;

    #[test]
    fn aliases_must_be_qq_numbers_with_a_short_name() {
        let ok: RolloutConfig = toml::from_str("[aliases]\n\"10001\" = \"甲甲\"\n").expect("解析");
        assert_eq!(ok.aliases().get("10001").map(String::as_str), Some("甲甲"));
        ok.validate().expect("合法");
        for bad in [
            "[aliases]\n\"abc\" = \"甲甲\"\n",
            "[aliases]\n\"10001\" = \"\"\n",
            "[aliases]\n\"10001\" = \"一二三四五六七八九十一二三四五六七八九十一二三四五六七八九十一二三\"\n",
        ] {
            let parsed: RolloutConfig = toml::from_str(bad).expect("能解析，校验在 validate");
            assert!(parsed.validate().is_err(), "{bad}");
        }
    }

    /// 鱼群豁免是「真人成员」的名单：昵称与 QQ 号都要能过；QQ 号写错必须
    /// 在启动校验时就拒绝。变异：删掉 `fish_exempt_ids` 的 QQ 号校验即红。
    #[test]
    fn fish_exemptions_parse_and_validate() {
        let ok: RolloutConfig = toml::from_str(
            "fish_exempt_names = [\"韭菜胖头鱼\"]\nfish_exempt_ids = [\"2936381527\"]\n",
        )
        .expect("解析");
        assert_eq!(
            ok.fish_exempt_names(),
            &["韭菜胖头鱼".to_string()],
            "昵称豁免"
        );
        assert_eq!(ok.fish_exempt_ids(), &["2936381527".to_string()]);
        ok.validate().expect("合法");
        let bad: RolloutConfig =
            toml::from_str("fish_exempt_ids = [\"not-a-qq\"]\n").expect("能解析，校验在 validate");
        assert!(bad.validate().is_err());
    }
}
