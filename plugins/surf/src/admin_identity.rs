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

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
}

/// 从 QQ 昵称里取出一个**能当面叫出口**的短名。
///
/// 昵称是用户自己写的展示名，往往带颜文字、括号注解和 emoji：线上主人的昵称是
/// 「云深不知处(˵¯͒〰¯͒˵)」。原先提示词直接命令「称呼「云深不知处(˵¯͒〰¯͒˵)」」，
/// 她就照念，把颜文字一起说了出来（2026-11-30 主人当场指出来）。**认出是谁**与
/// **怎么叫他**是两件事，得分开：识别仍用完整昵称，称呼只用这个短名。
///
/// 规则是确定性的，不猜语义：
/// 1. 去掉成对括号连同里面的内容（中英文/方头括号）；
/// 2. 只保留文字与数字，丢掉 emoji、符号、标点；
/// 3. 含汉字且超过 3 个字时取前 2 个字（「云深不知处」→「云深」）；纯 ASCII
///    昵称原样保留（截到 12），别把英文名砍成两个字母。
fn callable_name(full: &str) -> String {
    let mut bare = String::new();
    let mut depth = 0usize;
    for ch in full.chars() {
        match ch {
            '(' | '（' | '[' | '【' | '〔' | '{' => depth += 1,
            ')' | '）' | ']' | '】' | '〕' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => bare.push(ch),
            _ => {}
        }
    }
    let clean: String = bare.chars().filter(|c| c.is_alphanumeric()).collect();
    let count = clean.chars().count();
    if clean.chars().any(is_cjk) && count > 3 {
        clean.chars().take(2).collect()
    } else {
        clean.chars().take(12).collect()
    }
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
    // 称呼用短名；完整昵称仍留在 `identity_of` 里给人认（群里显示的就是全名）。
    let call = callable_name(&name);
    let address = if call.is_empty() {
        "直接称呼「你」；「主人」「管理员」只是身份标记，不要当名字，也不要把身份词和名字拼在一起"
            .into()
    } else {
        let private = if call == name {
            format!("称呼「{call}」；「主人」「管理员」只是身份标记，不要当名字或拼进称呼")
        } else {
            format!(
                "称呼「{call}」——这是从昵称「{name}」里取的短名：不要照搬整个昵称，\
                 也不要念括号里的符号、颜文字或 emoji；「主人」「管理员」只是身份标记，\
                 不要当名字或拼进称呼"
            )
        };
        // 群里只 @（2026-12-03）：群里念名字/昵称像念通讯录，也跟群场景那句
        // 「群里不用名字或昵称称呼人」冲突。短名只在私聊里用。
        format!("私聊里{private}；群里要叫他就 @，不写名字也不写昵称")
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
    use super::{admin_prompt_block, callable_name, owner_tag};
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

    /// 群里只 @：管理员短名只用在私聊称呼里。
    ///
    /// 2026-12-03 用户收紧「群里只 @、不叫名字也不叫昵称」。这一段原来无条件说
    /// 「称呼「云深」」，群里就会把短名念出来，和群场景那句直接冲突。
    ///
    /// 变异：把「私聊里」去掉、或删掉「群里要叫他就 @」⇒ 两条断言都红。
    #[test]
    fn the_admin_short_name_is_only_used_in_private_chat() {
        let block = admin_prompt_block(&admin("云深不知处"), true);
        assert!(
            block.contains("私聊里称呼「云深」"),
            "私聊里才用短名：{block}"
        );
        assert!(
            block.contains("群里要叫他就 @"),
            "群里要 @，不写名字也不写昵称：{block}"
        );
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

    /// 昵称里的颜文字不该被念出来。
    ///
    /// 线上 2026-11-30：主人的昵称是「云深不知处(˵¯͒〰¯͒˵)」，提示词原样命令
    /// 「称呼「云深不知处(˵¯͒〰¯͒˵)」」，她就把颜文字一起念了出来，主人当场纠正
    /// 「怎么直接把颜文字一起加上了」。
    ///
    /// **变异对照**：把 `address` 里的 `call` 改回 `name` ⇒ 本条红。
    #[test]
    fn the_owner_is_addressed_by_a_short_name_not_the_raw_nickname() {
        let raw = "云深不知处(˵¯͒〰¯͒˵)";
        let block = admin_prompt_block(&admin(raw), true);
        assert!(block.contains("称呼「云深」"), "{block}");
        assert!(
            !block.contains(&format!("称呼「{raw}」")),
            "不能把完整昵称当称呼念：{block}"
        );
        // 认出是谁仍然靠完整昵称（群里显示的就是它）。
        assert!(block.contains(&format!("「{raw}」")), "{block}");
    }

    #[test]
    fn callable_name_strips_decorations_and_shortens() {
        assert_eq!(callable_name("云深不知处(˵¯͒〰¯͒˵)"), "云深");
        assert_eq!(callable_name("云深"), "云深");
        assert_eq!(callable_name("小明"), "小明");
        assert_eq!(callable_name("Alice"), "Alice");
        assert_eq!(callable_name("(￣▽￣)"), "");
        assert_eq!(callable_name("云深【管理】😀"), "云深");
    }

    /// 消息行标记只给主人本人叫「主人」；`admins` 里的第二管理员是「管理员」。
    #[test]
    fn owner_tag_separates_the_owner_from_other_admins() {
        assert_eq!(owner_tag("3052405886", "3052405886"), "主人");
        assert_eq!(owner_tag("3052405886", "1234567"), "管理员");
        assert_eq!(owner_tag("", "1234567"), "管理员");
    }
}
