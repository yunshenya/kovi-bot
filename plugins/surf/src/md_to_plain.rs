// SPDX-License-Identifier: GPL-3.0-only
//! M30/M31 outgoing-text shaping: Markdown → QQ plain text, length splitting and
//! surrogate-safe truncation. Port of surfcore `src/md-to-plain.js` (59ec306).
//!
//! Lengths are UTF-16 code units, exactly as in JS.

use std::sync::LazyLock;

use fancy_regex::Regex;

use crate::js::{self, Val};

/// Default per-message cap for `splitForQQ`. surfcore `src/md-to-plain.js:40`.
pub const QQ_MESSAGE_MAX: usize = 4000;

macro_rules! re {
    ($name:ident, $src:expr, $flags:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| js::regex($src, $flags));
    };
}

// surfcore `src/md-to-plain.js:5-35`
re!(FENCE, r"```[a-zA-Z0-9_+-]*\n?([\s\S]*?)```", "g");
re!(TRAIL_NL, r"\n+$", "");
re!(INLINE_CODE, r"`([^`\n]+)`", "g");
re!(IMAGE, r"!\[([^\]\n]{0,500})\]\(([^)\s]{1,2000})\)", "g");
re!(LINK, r"\[([^\]\n]{1,500})\]\(([^)\s]{1,2000})\)", "g");
re!(BOLD_ITALIC, r"\*\*\*([^*]+)\*\*\*", "g");
re!(BOLD, r"\*\*([^*]+)\*\*", "g");
re!(ITALIC, r"\*(?!\s)([^*\n]*?[^\s*])\*", "g");
re!(STRIKE, r"~~([^~]+)~~", "g");
re!(UNDERLINE, r"__([^_]+)__", "g");
re!(HEADING, r"^#{1,6}\s+", "gm");
re!(QUOTE, r"^>\s?", "gm");
re!(BULLET, r"^\s*[-*+]\s+", "gm");
re!(ORDERED, r"^\s*\d+\.\s+", "gm");
re!(TABLE_RULE, r"^\s*\|?[\s:|-]+\|?\s*$", "");
re!(TABLE_CHARS, r"[\s:|-]", "g");
re!(NON_WS, r"\S", "");
re!(PIPE_HEAD, r"^\s*\|", "gm");
re!(PIPE_TAIL, r"\|\s*$", "gm");
re!(BLANK_RUN, r"\n{3,}", "g");

fn group<'a>(c: &'a fancy_regex::Captures<'_, str>, i: usize) -> &'a str {
    c.get(i).map_or("", |m| m.as_str())
}

/// `mdToPlain` — surfcore `src/md-to-plain.js:2`.
pub fn md_to_plain(md: &Val) -> String {
    let mut s = md.to_string_or_empty();
    s = js::replace_all_with(&FENCE, &s, |c| {
        js::replace_first(&TRAIL_NL, group(c, 1), "")
    });
    s = js::replace_all_with(&INLINE_CODE, &s, |c| group(c, 1).to_string());
    s = js::replace_all_with(&IMAGE, &s, |c| {
        let alt = group(c, 1);
        if alt.is_empty() { group(c, 2) } else { alt }.to_string()
    });
    s = js::replace_all_with(&LINK, &s, |c| format!("{} ({})", group(c, 1), group(c, 2)));
    for re in [&*BOLD_ITALIC, &*BOLD, &*ITALIC, &*STRIKE, &*UNDERLINE] {
        s = js::replace_all_with(re, &s, |c| group(c, 1).to_string());
    }
    s = js::replace_all(&HEADING, &s, "");
    s = js::replace_all(&QUOTE, &s, "");
    s = js::replace_all(&BULLET, &s, "• ");
    s = js::replace_all_with(&ORDERED, &s, |c| format!("{} ", js::trim(group(c, 0))));
    s = s
        .split('\n')
        .filter(|line| {
            !js::test(&TABLE_RULE, line)
                || !line.contains('|')
                || js::test(&NON_WS, &js::replace_all(&TABLE_CHARS, line, ""))
        })
        .collect::<Vec<_>>()
        .join("\n");
    s = js::replace_all(&PIPE_HEAD, &s, "");
    s = js::replace_all(&PIPE_TAIL, &s, "");
    s = js::replace_all(&BLANK_RUN, &s, "\n\n");
    js::trim(&s).to_string()
}

fn is_high(u: Option<&u16>) -> bool {
    u.is_some_and(|&c| (0xd800..=0xdbff).contains(&c))
}

fn is_low(u: Option<&u16>) -> bool {
    u.is_some_and(|&c| (0xdc00..=0xdfff).contains(&c))
}

fn from16(u: &[u16]) -> String {
    String::from_utf16_lossy(u)
}

/// `max` as accepted by `splitForQQ` / `splitLongSegment`: a finite JS number
/// `>= 1`, floored; anything else falls back.
pub fn safe_max(max: &Val, fallback: usize) -> usize {
    match max {
        Val::Num(n) if n.is_finite() && *n >= 1.0 => n.floor() as usize,
        _ => fallback,
    }
}

/// `splitForQQ` — surfcore `src/md-to-plain.js:40`.
pub fn split_for_qq(text: &str, max: &Val) -> Vec<String> {
    let safe_max = safe_max(max, QQ_MESSAGE_MAX);
    let mut parts = Vec::new();
    let all: Vec<u16> = text.encode_utf16().collect();
    let mut rest: &[u16] = &all;
    while rest.len() > safe_max {
        let cut_nl = rest[..safe_max.min(rest.len())]
            .iter()
            .rposition(|&c| c == u16::from(b'\n'));
        let (mut cut, mut eat) = match cut_nl {
            Some(i) if i > 0 => (i, 1),
            _ => (safe_max, 0),
        };
        if cut >= 1 && is_high(rest.get(cut - 1)) {
            cut -= 1;
        }
        if cut == 0 {
            cut = if is_high(rest.first()) && is_low(rest.get(1)) {
                2
            } else {
                1
            };
            eat = 0;
        }
        parts.push(from16(&rest[..cut + eat]));
        rest = &rest[cut + eat..];
    }
    if !rest.is_empty() {
        parts.push(from16(rest));
    }
    parts
}

fn limit_of(max: &Val) -> usize {
    let n = max.to_number();
    if n.is_finite() {
        n.floor().max(0.0) as usize
    } else {
        0
    }
}

/// `truncateText` — surfcore `src/md-to-plain.js:81`. Never splits a
/// surrogate pair.
pub fn truncate_text(value: &Val, max: &Val) -> String {
    let s: Vec<u16> = value.to_string_or_empty().encode_utf16().collect();
    let limit = limit_of(max);
    if limit == 0 {
        return String::new();
    }
    if s.len() <= limit {
        return from16(&s);
    }
    let mut cut = limit;
    if is_high(s.get(cut - 1)) {
        cut -= 1;
    }
    if cut == 0 {
        cut = if is_high(s.first()) && is_low(s.get(1)) {
            2
        } else {
            1
        };
    }
    from16(&s[..cut])
}

/// `truncateTextTail` — surfcore `src/md-to-plain.js:103`.
pub fn truncate_text_tail(value: &Val, max: &Val) -> String {
    let s: Vec<u16> = value.to_string_or_empty().encode_utf16().collect();
    let limit = limit_of(max);
    if limit == 0 {
        return String::new();
    }
    if s.len() <= limit {
        return from16(&s);
    }
    let mut start = s.len() - limit;
    if is_low(s.get(start)) {
        start = if start > 0 && is_high(s.get(start - 1)) {
            start - 1
        } else {
            start + 1
        };
    }
    from16(&s[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_basics() {
        assert_eq!(
            md_to_plain(&Val::str("# 标题\n\n**粗** `c` 2 * 3 * 4")),
            "标题\n\n粗 c 2 * 3 * 4"
        );
        assert_eq!(md_to_plain(&Val::str("[a](http://x)")), "a (http://x)");
    }

    #[test]
    fn never_splits_surrogates() {
        assert_eq!(truncate_text(&Val::str("😀😀"), &Val::Num(3.0)), "😀");
        assert_eq!(truncate_text(&Val::str("😀"), &Val::Num(1.0)), "😀");
        assert_eq!(truncate_text_tail(&Val::str("a😀"), &Val::Num(1.0)), "😀");
        assert_eq!(split_for_qq("😀😀", &Val::Num(1.0)), vec!["😀", "😀"]);
    }
}
