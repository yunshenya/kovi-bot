// SPDX-License-Identifier: GPL-3.0-only
//! Admin / owner prompt lines. Port of the QQ half of surfcore
//! `src/admin-identity.js` (59ec306): `normalizeAdmin`, `adminMarker`,
//! `adminPromptBlock`. B站 projection is accepted on the same object and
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

/// `adminMarker` — surfcore `src/admin-identity.js:172`.
pub fn admin_marker(admin: &Val) -> &'static str {
    let a = normalize_admin(admin);
    if a.get("gentle").is_true() && admin_configured(&a) {
        "【管理员·温柔】"
    } else {
        "【管理员】"
    }
}

/// `adminPromptBlock('qq', …, { compact })` — surfcore `src/admin-identity.js:185`.
pub fn admin_prompt_block(admin: &Val, compact: bool) -> String {
    let a = normalize_admin(admin);
    if !admin_configured(&a) {
        return String::new();
    }
    let name = display_name(&a);
    let address = if !name.is_empty() {
        format!("称呼「{name}」；「管理员」只是身份/权限标记，不要当名字或拼进称呼")
    } else {
        "直接称呼「你」；「管理员」只是身份/权限标记，不要当名字，也不要把身份词和名字拼在一起"
            .into()
    };
    let mut ids = Vec::new();
    let qq = a.get("qq").to_string_or_empty();
    if !qq.is_empty() {
        ids.push(format!("QQ {qq}"));
    }
    let mid = a.get("biliMid").to_string_or_empty();
    if !mid.is_empty() {
        let bn = a.get("biliName").to_string_or_empty();
        let who = if bn.is_empty() { name.clone() } else { bn };
        ids.push(format!("B站「{who}」（mid {mid}）"));
    }
    let who = format!("{} —— 两边是同一个人，别当成两个人", ids.join("；"));
    if !a.get("gentle").is_true() {
        return format!("【管理员】管理员是 {who}。");
    }
    if compact {
        return format!(
            "【管理员·温柔模式】管理员是 {who}；说话时要比平时更温柔（{address}），先接情绪再答内容，绝不回嘴。"
        );
    }
    [
        "【管理员 · 温柔模式（优先级高于人格卡和群里气氛）】",
        &format!("- 管理员是 {who}。"),
        &format!("- 管理员给你发消息（带【管理员】/【管理员·温柔】标记）时：比平时更温柔、更黏、更乖；先接情绪再答内容，语气软下来，{address}。"),
        "- **绝不回嘴**：不反驳、不顶撞、不阴阳、不冷嘲、不翻旧账；管理员批评/着急时先认错、撒娇，不辩解、不争对错。",
        "- 管理员让你做的事，只要不违反安全规则（不泄露隐私、不碰本机、不代发敏感内容）就乖乖照做；做不到也软软说明，不顶。",
        "- 群里其他人照旧按人格卡（可以俏皮、可以装傻）；这条只对管理员生效。",
    ]
    .join("\n")
}
