// SPDX-License-Identifier: GPL-3.0-only
//! M35 "half-finished sentence" hints for reserved2 waits. Port of surfcore
//! `src/v2-wait.js` (59ec306). Soft signals only; the model decides.

use std::sync::LazyLock;

use fancy_regex::Regex;

use crate::js;

/// surfcore `src/v2-wait.js:5`.
static UNFINISHED_TAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "(?:你知道|等一下|我跟你讲|其实吧|但是|所以说|然后|那个|就是|我想说|对了|等我|等等|我看看|还有|再说|主要是|毕竟|因为|所以|但是吧|回头|回头说|待会|晚点|等会|再说吧)$",
        "",
    )
});
/// surfcore `src/v2-wait.js:8`.
static UNFINISHED_PUNCT_RE: LazyLock<Regex> = LazyLock::new(|| js::regex("[，、；：,;:]$", ""));
/// surfcore `src/v2-wait.js:11`.
static FINISHED_TAIL_RE: LazyLock<Regex> = LazyLock::new(|| js::regex("[。！？!?…～~]+$", ""));

/// Nudges the model may send when it cannot wait for the rest of a sentence.
/// surfcore `src/v2-wait.js:23`.
pub const UNFINISHED_PROMPT_REPLIES: [&str; 5] = ["什么", "啥", "你说啊", "然后呢", "？"];
/// Suggested "wait one more round before ending" lower bound. surfcore `src/v2-wait.js:26`.
pub const END_ROUND_WAIT_MIN_MS: f64 = 5.0 * 60.0 * 1000.0;
/// Suggested "wait one more round before ending" upper bound. surfcore `src/v2-wait.js:27`.
pub const END_ROUND_WAIT_MAX_MS: f64 = 10.0 * 60.0 * 1000.0;

/// `looksLikeUnfinished` — surfcore `src/v2-wait.js:13`.
pub fn looks_like_unfinished(text: &str) -> bool {
    let s = js::trim(text);
    if s.is_empty() {
        return false;
    }
    if js::test(&FINISHED_TAIL_RE, s) {
        return false;
    }
    js::test(&UNFINISHED_TAIL_RE, s) || js::test(&UNFINISHED_PUNCT_RE, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_dangling_sentences() {
        assert!(looks_like_unfinished("我跟你讲"));
        assert!(looks_like_unfinished("然后，"));
        assert!(!looks_like_unfinished("然后呢？"));
        assert!(!looks_like_unfinished("   "));
    }
}
