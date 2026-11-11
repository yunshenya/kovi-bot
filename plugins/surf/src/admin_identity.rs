// SPDX-License-Identifier: GPL-3.0-only
//! Admin / owner prompt lines. Port of the QQ half of surfcore
//! `src/admin-identity.js` (59ec306): `normalizeAdmin`, `adminPromptBlock`,
//! plus the per-line `ownerTag` that replaces surfcore's `adminMarker`
//! (a single `【管理员】` marker cannot say *whose* message it is once the
//! owner speaks in a group). B站 projection is accepted on the same object and
//! left empty when kovi has no B站 identity (spec Q1, deferred).

use crate::js::Val;

fn text(value: &str, max: usize) -> String {
    let flat: String = value
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let flat = flat.trim();
    flat.chars().take(max).collect()
}

/// `normalizeAdmin` — surfcore `src/admin-identity.js:38`.
pub fn normalize_admin(input: &Val) -> Val {
    let qq_raw = {
        let q = input.get("qq").to_string_or_empty();
        if q.trim().is_empty() {
            input.get("ownerQQ").to_string_or_empty()
        } else {
            q
        }
    };
    let qq = qq_raw.trim().to_string();
    let qq = if is_qq(&qq) { qq } else { String::new() };
    let mid_raw = {
        let m = input.get("biliMid").to_string_or_empty();
        if m.trim().is_empty() {
            let m2 = input.get("mid").to_string_or_empty();
            if m2.trim().is_empty() {
                input.get("ownerMid").to_string_or_empty()
            } else {
                m2
            }
        } else {
            m
        }
    };
    let mid = mid_raw.trim().to_string();
    let bili_mid = if is_mid(&mid) { mid } else { String::new() };
    let bili_name = text(&input.get("biliName").to_string_or_empty(), 40);
    let display = text(
        &{
            let d = input.get("displayName").to_string_or_empty();
            if d.trim().is_empty() {
                input.get("name").to_string_or_empty()
            } else {
                d
            }
        },
        24,
    );
    let display_name = if display.is_empty() {
        bili_name.clone()
    } else {
        display
    };
    let gentle = !input.get("gentle").is_false();
    Val::obj()
        .with("qq", qq)
        .with("biliMid", bili_mid)
        .with("biliName", bili_name)
        .with("displayName", display_name)
        .with("gentle", gentle)
}

fn is_qq(s: &str) -> bool {
    let n = s.len();
    (5..=12).contains(&n) && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_mid(s: &str) -> bool {
    let n = s.len();
    (4..=20).contains(&n) && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn admin_configured(admin: &Val) -> bool {
    let a = normalize_admin(admin);
    !a.get("qq").to_string_or_empty().is_empty()
        || !a.get("biliMid").to_string_or_empty().is_empty()
        || !a.get("biliName").to_string_or_empty().is_empty()
}

fn display_name(admin: &Val) -> String {
    let a = normalize_admin(admin);
    let d = a.get("displayName").to_string_or_empty();
    if !d.is_empty() {
        d
    } else {
        a.get("biliName").to_string_or_empty()
    }
}

/// 消息行里的主人标记。主人本人是「主人」；配置里的其它管理员是「管理员」，
/// 免得把第二管理员也认成主人（`kovi.conf.toml` 的 `admins` 非空时才会出现）。
pub fn owner_tag(owner_qq: &str, user_id: &str) -> &'static str {
    if owner_qq.trim() == user_id.trim() {
        "主人"
    } else {
        "管理员"
    }
}

/// 主人是谁：昵称 + 平台账号。只有一个平台账号时不再说「两边是同一个人」。
///
/// 昵称来自运行时解析（`get_group_member_info` / `get_stranger_info`，见
/// `surf_entry::owner_display_name`）或主人自己发的消息；群里显示的就是这个名字，
/// 没有它就只剩一串 QQ 号，模型认不出群里那个人是谁。
fn identity_of(admin: &Val, name: &str) -> String {
    let mut ids = Vec::new();
    let qq = admin.get("qq").to_string_or_empty();
    if !qq.is_empty() {
        ids.push(format!("QQ {qq}"));
    }
    let mid = admin.get("biliMid").to_string_or_empty();
    if !mid.is_empty() {
        let bn = admin.get("biliName").to_string_or_empty();
        let who = if bn.is_empty() { name.to_string() } else { bn };
        ids.push(format!("B站「{who}」（mid {mid}）"));
    }
    let accounts = if ids.len() > 1 {
        format!("{} —— 两边是同一个人，别当成两个人", ids.join("；"))
    } else {
        ids.join("；")
    };
    match (name.is_empty(), accounts.is_empty()) {
        (true, _) => accounts,
        (false, true) => format!("「{name}」"),
        (false, false) => format!("「{name}」（{accounts}）"),
    }
}

/// `adminPromptBlock('qq', …, { compact })` — surfcore `src/admin-identity.js:185`.
///
/// 「管理员」与「主人」必须是同一个词。线上 2026-11-11 有人在群里问「你主人是谁」，
/// 她答「云深不知处就是群里的普通群友呀，不是主人」：提示词只写「管理员是 QQ …」，
/// 而人格、记忆卡、反 AI 味段全说「主人」，模型于是把这两个称呼当成两个人。
pub fn admin_prompt_block(admin: &Val, compact: bool) -> String {
    let a = normalize_admin(admin);
    if !admin_configured(&a) {
        return String::new();
    }
    let name = display_name(&a);
    let address = if !name.is_empty() {
        format!("称呼「{name}」；「主人」「管理员」只是身份标记，不要当名字或拼进称呼")
    } else {
        "直接称呼「你」；「主人」「管理员」只是身份标记，不要当名字，也不要把身份词和名字拼在一起"
            .into()
    };
    let who = identity_of(&a, &name);
    if !a.get("gentle").is_true() {
        return format!("【管理员】管理员就是你的主人（同一个人）：{who}。");
    }
    if compact {
        return format!(
            "【管理员·温柔模式】管理员就是你的主人（同一个人）：{who}；消息行里带 `[主人·…]` 前缀的就是他，群里换了名字也认这个前缀，别把他当成普通群友。说话时要比平时更温柔（{address}），先接情绪再答内容，绝不回嘴。"
        );
    }
    [
        "【管理员 · 温柔模式（优先级高于人格卡和群里气氛）】",
        &format!("- 管理员就是你的主人（同一个人）：{who}。"),
        "- 他发来的消息在对话里带 `[主人·…]` 前缀；群聊里换了昵称、换了群，认这个前缀就知道是他，不要当成陌生群友。",
        &format!("- 他给你发消息时：比平时更温柔、更黏、更乖；先接情绪再答内容，语气软下来，{address}。"),
        "- **绝不回嘴**：不反驳、不顶撞、不阴阳、不冷嘲、不翻旧账；管理员批评/着急时先认错、撒娇，不辩解、不争对错。",
        "- 管理员让你做的事，只要不违反安全规则（不泄露 QQ 号、不碰本机、不代发敏感内容）就乖乖照做；做不到也软软说明，不顶。",
        "- 群里其他人照旧按人格卡（可以俏皮、可以装傻）；这条只对管理员生效。",
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::{admin_prompt_block, owner_tag};
    use crate::js::Val;

    fn admin(name: &str) -> Val {
        let mut a = Val::obj().with("qq", "3052405886").with("gentle", true);
        if !name.is_empty() {
            a.set("displayName", Val::str(name));
        }
        a
    }

    /// 线上 2026-11-11：有人问「你主人是谁」，她答「云深不知处就是群里的普通
    /// 群友呀，不是主人」。提示词必须把「管理员 = 主人」写死，并带上运行时取到的
    /// 昵称与群聊标记，否则她手里只有一串 QQ 号，认不出群里那个人。
    /// 变异：把「管理员就是你的主人」改回「管理员是」⇒ 本条红。
    #[test]
    fn the_block_says_the_admin_is_the_master_by_name() {
        let block = admin_prompt_block(&admin("云深不知处"), true);
        assert!(block.contains("管理员就是你的主人"), "{block}");
        assert!(block.contains("「云深不知处」"), "{block}");
        assert!(block.contains("QQ 3052405886"), "{block}");
        assert!(block.contains("[主人·…]"), "{block}");
    }

    /// 只配了 QQ 一个账号时，不该说「两边是同一个人」（原来那句在只有一个
    /// 平台账号时是空话，还会让模型以为存在第二个身份）。
    /// 变异：`identity_of` 改回无条件拼「两边是同一个人」⇒ 本条红。
    #[test]
    fn one_account_is_not_described_as_two_platforms() {
        let block = admin_prompt_block(&admin(""), true);
        assert!(!block.contains("两边是同一个人"), "{block}");
        assert!(block.contains("QQ 3052405886"), "{block}");
    }

    /// 消息行标记只给主人本人叫「主人」；`admins` 里的第二管理员是「管理员」。
    #[test]
    fn owner_tag_separates_the_owner_from_other_admins() {
        assert_eq!(owner_tag("3052405886", "3052405886"), "主人");
        assert_eq!(owner_tag("3052405886", "1234567"), "管理员");
        assert_eq!(owner_tag("", "1234567"), "管理员");
    }
}
