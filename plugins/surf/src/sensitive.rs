// SPDX-License-Identifier: GPL-3.0-only
//! Outbound sensitive-content heuristic. Port of surfcore `src/sensitive.js:15`
//! (59ec306). Complements an exact known-token list; it is not a security
//! boundary by itself.

use std::sync::LazyLock;

use fancy_regex::Regex;

use crate::js;

/// `SENSITIVE_RE` source, verbatim. surfcore `src/sensitive.js:15`.
pub const SENSITIVE_RE_SOURCE: &str = r#"((?<![A-Za-z0-9])[A-Za-z]:[\\/][^\s"'<>|]+|\\\\[^\\\s"'<>|]+\\[^\s"'<>|]+|(?<![A-Za-z0-9])(?:\/home\/|\/Users\/|\/etc\/|\/var\/|\/root\/)[^\s"'<>|]*|(?:token|密码|密钥|口令|password|passwd|secret|api[_-]?key|authorization|bearer|access[_-]?key|credential)["']?(?:\s*(?:[:=：]|是|为)\s*["']?[^\s，。；、"']{3,}|\s+[A-Za-z0-9_\-./]{3,}))"#;

/// Compiled `SENSITIVE_RE` (flag `i`).
pub static SENSITIVE_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(SENSITIVE_RE_SOURCE, "i"));

/// `SENSITIVE_RE.test(text)`.
pub fn is_sensitive(text: &str) -> bool {
    js::test(&SENSITIVE_RE, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_paths_and_credentials() {
        assert!(is_sensitive(r"C:\Users\x"));
        assert!(is_sensitive("看 /home/me/a"));
        assert!(is_sensitive("token=abcdef"));
        assert!(!is_sensitive("今天天气不错"));
        assert!(!is_sensitive("token"));
    }
}
