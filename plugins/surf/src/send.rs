// SPDX-License-Identifier: GPL-3.0-only
//! M30/M31 human-like multi-message sending helpers from surfcore
//! `src/bridge.js` (59ec306): single-line flattening, long-segment splitting
//! with URL atoms, and inter-message gap computation.

use std::sync::LazyLock;

use fancy_regex::Regex;

use crate::js::{self, Val};
use crate::md_to_plain::safe_max;
use crate::rng::{Rng, rand_int};

/// Default segment cap. surfcore `src/bridge.js:8987`.
pub const SEGMENT_MAX_DEFAULT: usize = 500;
/// Minor punctuation a long segment is split after. surfcore `src/bridge.js:8996`.
pub const SEGMENT_SPLIT_CHARS: [char; 7] = ['，', '、', '；', '：', ',', ';', ':'];

static NL_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\s*\n\s*", "g"));
static SPACES_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"[ \t]{2,}", "g"));
static URL_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"https?:\/\/[^\s，。；、]+", "g"));
static PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\u0000URL(\d+)\u0000", "g"));

/// `singleLineForQQ` — surfcore `src/bridge.js:8975`.
pub fn single_line_for_qq(s: &Val) -> String {
    let s = js::replace_all(&NL_RE, &s.to_string_or_empty(), " ");
    js::trim(&js::replace_all(&SPACES_RE, &s, " ")).to_string()
}

/// 历史渲染给媒体和引用用的标记：`[图片]`、`[表情]`、`[表情包:标签]`、`[表情12]`、
/// `[转发消息 id=…]`、`[引用 甲：“…”]`。
///
/// 这些标记只该出现在**给模型的上下文**里。模型偶尔会把它们当成“发表情 / 引用”的
/// 语法直接写进正文：2026-11-05 09:44 群里出现过一次
/// `[表情包:灰棕发兽耳少女死鱼眼面无表情] 乱说的…`，那一轮 `tool_calls=0`，
/// 整行都是模型自己写的文本，于是标记原样发到了群里。
static HISTORY_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        r"(?:\[引用[^\[\]\n]{0,40}：“[^”\n]{0,300}”\]|\[\s*(?:表情包(?::[^\[\]\n]{0,40})?|表情(?::[^\[\]\n]{0,40}|\d{0,3})|图片|语音|视频|文件[^\[\]\n]{0,60}|转发消息[^\[\]\n]{0,60}|卡片消息)\s*\])",
        "g",
    )
});

/// 剥掉正文里混进来的历史标记，只删标记本身、保留它前后的台词。
/// 剥完为空说明这条本来就只有标记，调用方不该再把它发出去。
pub fn strip_history_markers(s: &str) -> String {
    let stripped = js::replace_all(&HISTORY_MARKER_RE, s, "");
    js::trim(&stripped).to_string()
}

/// 只去掉整句或末尾括号中的沉默旁白，返回原文的前缀。
/// 先说明没有新消息，再明确决定不发言，避免吞掉「群里好安静」等普通感叹。
pub(crate) fn strip_silence_narration(text: &str) -> &str {
    // 自主回合的结构化回执可能被误塞给发送工具。只识别独占行头的协议字段，
    // 避免吞掉引用、解释这些字样的正常聊天。
    if text.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("【目的】") || line.starts_with("【状态】")
    }) {
        return "";
    }
    static SILENCE: LazyLock<Regex> = LazyLock::new(|| {
        js::regex(
            concat!(
                r"^(?:本轮|这轮|目前|现在|暂时)?(?:没有?|无)新消息[，,。；;\s]*",
                r"(?:也?没有?(?:什么)?(?:自然|合适|适合)?(?:想|能|可以)?(?:接上?|聊|续)?的话题[，,。；;\s]*)?",
                r"(?:那|所以)?我?就?(?:先|继续)?",
                r"(?:安静(?:待着|着)?|保持沉默|不说话|不出声|不发言|不回复|不接话|不打扰)[了吧]?$",
            ),
            "",
        )
    });
    // 句末标点可能在括号内或括号外。保留问号，未命中时返回未经裁剪的原文。
    fn trim_ending(text: &str) -> &str {
        text.trim_end_matches(['。', '.', '…', '～', '~', '！', '!'])
            .trim_end()
    }
    let body = trim_ending(text);
    if js::test(&SILENCE, body) {
        return "";
    }
    // 正常台词后面附带的括号旁白，只删括号部分。
    for (open, close) in [('（', '）'), ('(', ')')] {
        if let Some((line, note)) = body.strip_suffix(close).and_then(|s| s.rsplit_once(open))
            && js::test(&SILENCE, trim_ending(note.trim()))
        {
            return line.trim_end();
        }
    }
    text
}

fn u16s(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// `splitLongSegment` — surfcore `src/bridge.js:8984`. URLs are never cut;
/// lengths are UTF-16 code units.
pub fn split_long_segment(segment: &Val, max: &Val) -> Vec<String> {
    let s = js::trim(&segment.to_string_or_empty()).to_string();
    if s.is_empty() {
        return vec![];
    }
    let safe_max = safe_max(max, SEGMENT_MAX_DEFAULT);
    if js::len16(&s) <= safe_max {
        return vec![s];
    }
    let mut urls: Vec<String> = Vec::new();
    let masked = js::replace_all_with(&URL_RE, &s, |c| {
        urls.push(c.get(0).map_or("", |m| m.as_str()).to_string());
        format!("\u{0}URL{}\u{0}", urls.len() - 1)
    });
    let mut tokens = Vec::new();
    let mut cur_tok = String::new();
    for ch in masked.chars() {
        cur_tok.push(ch);
        if SEGMENT_SPLIT_CHARS.contains(&ch) {
            tokens.push(js::trim(&cur_tok).to_string());
            cur_tok.clear();
        }
    }
    tokens.push(js::trim(&cur_tok).to_string());

    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for tok in tokens {
        if tok.is_empty() {
            continue;
        }
        let tok_len = js::len16(&tok);
        if tok_len > safe_max {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            let mut last = 0;
            let mut pieces: Vec<(String, bool)> = Vec::new();
            for m in PLACEHOLDER_RE.find_iter(&tok).flatten() {
                if m.start() > last {
                    pieces.push((tok[last..m.start()].to_string(), false));
                }
                pieces.push((m.as_str().to_string(), true));
                last = m.end();
            }
            if last < tok.len() {
                pieces.push((tok[last..].to_string(), false));
            }
            for (text, is_placeholder) in pieces {
                if is_placeholder {
                    out.push(text);
                    continue;
                }
                let t = u16s(&text);
                let mut i = 0;
                while i < t.len() {
                    let mut end = (i + safe_max).min(t.len());
                    if end < t.len() && end - i > 1 && (0xd800..=0xdbff).contains(&t[end - 1]) {
                        end -= 1;
                    }
                    out.push(String::from_utf16_lossy(&t[i..end]));
                    i += if end > i { end - i } else { safe_max };
                }
            }
        } else if js::len16(&cur) + tok_len <= safe_max {
            cur.push_str(&tok);
        } else {
            out.push(std::mem::replace(&mut cur, tok));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out.into_iter()
        .map(|chunk| {
            js::replace_all_with(&PLACEHOLDER_RE, &chunk, |c| {
                let i: usize = c
                    .get(1)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(usize::MAX);
                urls.get(i).cloned().unwrap_or_default()
            })
        })
        .filter(|c| !c.is_empty())
        .collect()
}

fn num(cfg: &Val, key: &str) -> f64 {
    cfg.get(key).to_number()
}

/// `clampGapV2` — surfcore `src/bridge.js:9687`.
pub fn clamp_gap_v2(ms: f64, send_cfg: &Val) -> f64 {
    let min = js::max(
        100.0,
        js::or_num(num(send_cfg, "burstIntervalMinMs"), 300.0),
    );
    let max = js::max(min, js::or_num(num(send_cfg, "maxGapMs"), 10000.0));
    js::max(min, js::min(max, js::round(js::or_num(ms, min))))
}

/// `computeGapsV2` — surfcore `src/bridge.js:9693`. `messages` is the list of
/// outgoing texts; returns one delay per gap.
pub fn compute_gaps_v2(
    messages: &Val,
    gap_mode: &Val,
    gap_ms: &Val,
    gaps: &Val,
    send_cfg: &Val,
    rng: &mut dyn Rng,
) -> Vec<f64> {
    let mut delays = Vec::new();
    let Some(list) = messages.as_array() else {
        return delays;
    };
    if list.len() <= 1 {
        return delays;
    }
    let n = list.len() - 1;
    match gap_mode.as_str() {
        Some("fixed") => match gaps.as_array() {
            Some(g) if g.len() >= n => {
                for v in &g[..n] {
                    delays.push(clamp_gap_v2(v.to_number(), send_cfg));
                }
            }
            _ => {
                let base = js::or_num(
                    js::or_num(gap_ms.to_number(), num(send_cfg, "burstIntervalMinMs")),
                    1000.0,
                );
                let g = clamp_gap_v2(base, send_cfg);
                delays.extend(std::iter::repeat_n(g, n));
            }
        },
        Some("byLength") => {
            let base = js::or_num(num(send_cfg, "gapBaseMs"), 800.0);
            let per_char = js::or_num(num(send_cfg, "gapPerCharMs"), 20.0);
            for m in &list[..n] {
                let text = if m.truthy() {
                    m.to_js_string()
                } else {
                    String::new()
                };
                let chars = (js::len16(&text) as f64).max(1.0);
                delays.push(clamp_gap_v2(base + chars * per_char, send_cfg));
            }
        }
        _ => {
            let long_prob = js::min(
                1.0,
                js::max(0.0, js::or_num(num(send_cfg, "longGapProbability"), 0.0)),
            );
            for _ in 0..n {
                let use_long = long_prob > 0.0 && rng.random() < long_prob;
                let (min, max) = if use_long {
                    (
                        js::or_num(num(send_cfg, "longGapMinMs"), 5000.0),
                        js::or_num(num(send_cfg, "longGapMaxMs"), 10000.0),
                    )
                } else {
                    (
                        js::or_num(num(send_cfg, "burstIntervalMinMs"), 1000.0),
                        js::or_num(num(send_cfg, "burstIntervalMaxMs"), 3000.0),
                    )
                };
                let r = rand_int(rng, js::max(100.0, min), js::max(100.0, max));
                delays.push(clamp_gap_v2(r, send_cfg));
            }
        }
    }
    delays
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeqRng;

    #[test]
    fn keeps_urls_whole() {
        let seg = Val::str("看这个，https://example.com/a/very/long/path，好不好");
        let out = split_long_segment(&seg, &Val::Num(6.0));
        assert!(
            out.iter()
                .any(|s| s == "https://example.com/a/very/long/path")
        );
    }

    #[test]
    fn single_line() {
        assert_eq!(single_line_for_qq(&Val::str("  a \n  b\n\nc  ")), "a b c");
    }

    #[test]
    fn strips_history_markers_but_keeps_the_line() {
        // 2026-11-05 09:44 真实泄漏的那一行：标记是模型自己写的，后面才是台词。
        assert_eq!(
            strip_history_markers(
                "[表情包:灰棕发兽耳少女死鱼眼面无表情] 乱说的那就等小猫修好了再看呗，反正也不急"
            ),
            "乱说的那就等小猫修好了再看呗，反正也不急"
        );
        assert_eq!(strip_history_markers("[图片]看这个"), "看这个");
        assert_eq!(strip_history_markers("[表情][表情12] 在吗"), "在吗");
        assert_eq!(strip_history_markers("[引用 甲：“原文”] 收到"), "收到");
        assert_eq!(
            strip_history_markers("[转发消息 id=88] [卡片消息] 你看"),
            "你看"
        );
    }

    #[test]
    fn marker_only_text_becomes_empty() {
        assert_eq!(strip_history_markers("[表情包:猫耳害羞趴趴]"), "");
        assert_eq!(strip_history_markers(" [图片] "), "");
    }

    #[test]
    fn ordinary_brackets_survive() {
        assert_eq!(
            strip_history_markers("第[1]条说得很清楚"),
            "第[1]条说得很清楚"
        );
        assert_eq!(
            strip_history_markers("关键词[重点]在这里"),
            "关键词[重点]在这里"
        );
    }

    #[test]
    fn fixed_gaps() {
        let cfg = Val::obj().with("burstIntervalMinMs", 500.0);
        let msgs = Val::Arr(vec![Val::str("a"), Val::str("b"), Val::str("c")]);
        let mut rng = SeqRng::default();
        let d = compute_gaps_v2(
            &msgs,
            &Val::str("fixed"),
            &Val::Num(50.0),
            &Val::Undefined,
            &cfg,
            &mut rng,
        );
        assert_eq!(d, vec![500.0, 500.0]);
    }
}
