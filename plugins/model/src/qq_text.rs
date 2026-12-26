// SPDX-License-Identifier: GPL-3.0-only

/// QQ 的 OneBot 文本段不会渲染 Markdown。保留段落、链接地址与代码正文。
pub(crate) fn render(text: &str) -> String {
    let mut fence: Option<&str> = None;
    let mut lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker)
                && trimmed
                    .trim_end()
                    .bytes()
                    .all(|b| b == marker.as_bytes()[0])
            {
                fence = None;
            } else {
                lines.push(line.to_owned());
            }
        } else {
            let line = without_block_markers(trimmed);
            let marker = line.as_bytes().first().copied();
            let width = line.bytes().take_while(|&b| Some(b) == marker).count();
            if matches!(marker, Some(b'`' | b'~'))
                && width >= 3
                && (marker == Some(b'~') || !line[width..].contains('`'))
            {
                fence = Some(&line[..width]);
            } else if !is_rule(line) {
                lines.push(render_inline(line, 0));
            }
        }
    }
    lines.join("\n").trim().to_owned()
}

fn is_rule(line: &str) -> bool {
    let mut chars = line.bytes().filter(|b| !b.is_ascii_whitespace());
    let Some(first @ (b'*' | b'-' | b'_')) = chars.next() else {
        return false;
    };
    let rest = chars.take_while(|&c| c == first).count();
    rest >= 2 && line.bytes().filter(|b| !b.is_ascii_whitespace()).count() == rest + 1
}

fn without_block_markers(mut line: &str) -> &str {
    if is_rule(line) {
        return line;
    }
    while let Some(rest) = line.strip_prefix("> ") {
        line = rest.trim_start();
    }
    let heading = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&heading)
        && let Some(rest) = line[heading..].strip_prefix(' ')
    {
        let body = rest.trim();
        let without_closer = body.trim_end_matches('#');
        return if without_closer.ends_with(char::is_whitespace) {
            without_closer.trim_end()
        } else {
            body
        };
    }

    for marker in ["- ", "+ ", "* ", "• "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return rest.trim_start();
        }
    }

    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && let Some(rest) = line[digits..]
            .strip_prefix(". ")
            .or_else(|| line[digits..].strip_prefix(") "))
            .or_else(|| line[digits..].strip_prefix("、 "))
    {
        return rest.trim_start();
    }
    line
}

fn delimiter(line: &str) -> Option<&str> {
    let first = *line.as_bytes().first()?;
    let len = line.bytes().take_while(|&b| b == first).count();
    match (first, len) {
        (b'`', _) | (b'~', 2) | (b'*' | b'_', 1..=3) => Some(&line[..len]),
        _ => None,
    }
}

fn closing_marker(text: &str, marker: &str) -> Option<usize> {
    let byte = marker.as_bytes()[0];
    text.match_indices(marker).find_map(|(pos, _)| {
        let (before, after) = (&text[..pos], &text[pos + marker.len()..]);
        let left = before.chars().next_back()?;
        let right = after.chars().next();
        let exact = left != char::from(byte) && right != Some(char::from(byte));
        let escaped = before.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1;
        let inside_word =
            byte == b'_' && left.is_alphanumeric() && right.is_some_and(char::is_alphanumeric);
        let valid = byte == b'`' || (!escaped && !left.is_whitespace() && !inside_word);
        (exact && valid).then_some(pos)
    })
}

fn inline_link(text: &str) -> Option<(&str, &str, &str)> {
    let text = text.strip_prefix("![").or_else(|| text.strip_prefix('['))?;
    let (label, rest) = text.split_once("](")?;
    let mut nesting = 0;
    for (offset, ch) in rest.char_indices() {
        match ch {
            '(' => nesting += 1,
            ')' if nesting == 0 => {
                let target = rest[..offset].trim();
                let target = target
                    .strip_prefix('<')
                    .and_then(|s| s.strip_suffix('>'))
                    .unwrap_or(target);
                if target.is_empty() || target.chars().any(char::is_whitespace) {
                    return None;
                }
                return Some((label, target, &rest[offset + 1..]));
            }
            ')' => nesting -= 1,
            _ => {}
        }
    }
    None
}

fn render_inline(mut text: &str, depth: usize) -> String {
    if depth == 8 {
        return text.to_owned();
    }
    let mut output = String::new();
    let mut previous: Option<char> = None;
    while let Some(ch) = text.chars().next() {
        let rest = &text[ch.len_utf8()..];
        if ch == '\\'
            && let Some(escaped) = rest.chars().next().filter(char::is_ascii_punctuation)
        {
            output.push(escaped);
            previous = Some(escaped);
            text = &rest[escaped.len_utf8()..];
            continue;
        }
        if let Some(marker) = delimiter(text) {
            let body = &text[marker.len()..];
            let opens = ch == '`'
                || (!(ch == '*'
                    && previous.is_some_and(|v| v.is_ascii_alphanumeric())
                    && body.starts_with(|v: char| v.is_ascii_alphanumeric()))
                    && (!previous.is_some_and(char::is_alphanumeric) || ch != '_')
                    && body.chars().next().is_some_and(|c| !c.is_whitespace()));
            if opens && let Some(end) = closing_marker(body, marker) {
                if ch == '`' {
                    output.push_str(&body[..end]);
                } else {
                    output.push_str(&render_inline(&body[..end], depth + 1));
                }
                previous = Some(ch);
                text = &body[end + marker.len()..];
                continue;
            }
            output.push_str(marker);
            previous = Some(ch);
            text = body;
            continue;
        }
        if let Some((label, target, tail)) = inline_link(text) {
            if label.is_empty() || label == target {
                output.push_str(target);
            } else {
                output.push_str(&render_inline(label, depth + 1));
                output.push('（');
                output.push_str(target);
                output.push('）');
            }
            previous = Some(')');
            text = tail;
            continue;
        }
        output.push(ch);
        previous = Some(ch);
        text = rest;
    }
    output
}

#[cfg(test)]
mod tests {
    use super::render;

    #[test]
    fn preserves_arithmetic_sequences_and_inline_code() {
        assert_eq!(render("2*3*4=24"), "2*3*4=24");
        assert_eq!(render("a*b*c 和 3**2**4"), "a*b*c 和 3**2**4");
        assert_eq!(render("2、3、5 是质数"), "2、3、5 是质数");
        assert_eq!(render("**早上好** `2**3`"), "早上好 2**3");
    }
}
