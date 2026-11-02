// SPDX-License-Identifier: GPL-3.0-only
//! M24 role card sections: headings tagged `〔二代〕`/`[v1]` etc. are injected
//! only in that engine generation. Port of surfcore `src/role-card.js` (59ec306).

use std::sync::LazyLock;

use fancy_regex::Regex;
use serde::Serialize;

use crate::js;

/// `MODE_TAGS` — surfcore `src/role-card.js:17-20`.
static V2_TAG: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        r"[\[〔（(]\s*(?:二代|2\s*代|v2|reserved2)\s*[\]〕）)]",
        "gi",
    )
});
static V1_TAG: LazyLock<Regex> =
    LazyLock::new(|| js::regex(r"[\[〔（(]\s*(?:一代|1\s*代|v1|reserved)\s*[\]〕）)]", "gi"));
static TRAIL_TABS: LazyLock<Regex> = LazyLock::new(|| js::regex(r"[ \t]+$", ""));
static MULTI_TABS: LazyLock<Regex> = LazyLock::new(|| js::regex(r"[ \t]{2,}", "g"));
static HEADING: LazyLock<Regex> = LazyLock::new(|| js::regex(r"^(#{1,6})\s+(.*)$", ""));
static BLANK_RUN: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\n{3,}", "g"));

/// Old-generation instructions that must be tagged `〔一代〕`.
/// surfcore `src/role-card.js:108`.
pub const GEN1_ROLE_LINE_RE_SOURCE: &str =
    r"\[SILENT\]|空格分隔|按空格|用空格|空格分句|空格代表|自动转发|回复会自动|输出\s*\[SILENT\]";

fn detect_mode(heading: &str) -> &'static str {
    if js::test(&V2_TAG, heading) {
        "v2"
    } else if js::test(&V1_TAG, heading) {
        "v1"
    } else {
        "all"
    }
}

fn strip_mode_tags(heading: &str) -> String {
    let out = js::replace_all(&V1_TAG, &js::replace_all(&V2_TAG, heading, ""), "");
    let out = js::replace_first(&TRAIL_TABS, &out, "");
    js::trim(&js::replace_all(&MULTI_TABS, &out, " ")).to_string()
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RoleSection {
    pub mode: &'static str,
    pub heading: Option<String>,
    pub lines: Vec<String>,
}

/// `parseRoleSections` — surfcore `src/role-card.js:43`.
pub fn parse_role_sections(text: &str) -> Vec<RoleSection> {
    let mut sections: Vec<RoleSection> = Vec::new();
    for line in text.split('\n') {
        let caps = HEADING.captures(line).ok().flatten();
        let Some(caps) = caps else {
            match sections.last_mut() {
                Some(cur) => cur.lines.push(line.to_string()),
                None => sections.push(RoleSection {
                    mode: "all",
                    heading: None,
                    lines: vec![line.to_string()],
                }),
            }
            continue;
        };
        let hashes = caps.get(1).map_or("", |m| m.as_str());
        let raw = caps.get(2).map_or("", |m| m.as_str());
        let title = strip_mode_tags(raw);
        sections.push(RoleSection {
            mode: detect_mode(raw),
            lines: vec![format!("{hashes} {title}")],
            heading: Some(title),
        });
    }
    sections
}

/// `selectRoleText` — surfcore `src/role-card.js:67`. `mode` other than
/// `"v1"` means v2.
pub fn select_role_text(text: &str, mode: &str) -> String {
    let want = if mode == "v1" { "v1" } else { "v2" };
    let joined = parse_role_sections(text)
        .into_iter()
        .filter(|s| s.mode == "all" || s.mode == want)
        .map(|s| s.lines.join("\n"))
        .collect::<Vec<_>>()
        .join("\n");
    js::trim(&js::replace_all(&BLANK_RUN, &joined, "\n\n")).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_by_mode() {
        let card = "# 你是谁\n芸汐。\n## 说话 〔二代〕\n用工具。\n## 分条 [v1]\n空格。";
        assert_eq!(
            select_role_text(card, "v2"),
            "# 你是谁\n芸汐。\n## 说话\n用工具。"
        );
        assert_eq!(
            select_role_text(card, "v1"),
            "# 你是谁\n芸汐。\n## 分条\n空格。"
        );
    }
}
