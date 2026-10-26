//! Group-chat reply shaping: bubbles are the lines the model wrote.
//!
//! This is structural packing, not a content filter. It does not scan for
//! intents, emotions, or banned phrases, and it does not guess clause
//! boundaries. A group bubble is one non-empty line, the same idea the group
//! prompt already asks for ("第二句写成下一行"). The private multi-bubble path
//! (`split_two_short_lines` in the core adapter) only splits exactly two short
//! plain lines and refuses lists, code, and longer replies, so it is not this
//! rule. Group and private still share the principle that the model defines
//! the bubble boundary and the host never cuts inside one.
//!
//! Limits drop whole trailing bubbles. A single bubble that is longer than
//! `max_chars` is kept whole: cutting it would send a half clause. The last
//! bubble is treated as an unfinished token tail only when the provider
//! actually stopped with `finish_reason=length`.

/// Provider stop reason that means the output budget cut the completion off.
const LENGTH_FINISH_REASON: &str = "length";

/// Split group text into line bubbles and apply whole-bubble limits.
///
/// `finish_reason == Some("length")` drops the last bubble when another bubble
/// remains. `"stop"`, any other reason, and `None` never drop a bubble for
/// truncation. `max_bubbles == 0` leaves the input untouched (no split, no
/// cap), matching the previous "do not pack" sentinel. `max_chars == 0` means
/// no per-bubble character cap.
#[must_use]
pub(crate) fn shape_group_reply_bubbles(
    bubbles: Vec<String>,
    max_chars: usize,
    max_bubbles: usize,
    finish_reason: Option<&str>,
) -> Vec<String> {
    if bubbles.is_empty() || max_bubbles == 0 {
        return bubbles;
    }
    let mut lines = lines_as_bubbles(&bubbles);
    if lines.is_empty() {
        // An empty placeholder (a structured @ with no text) must survive.
        return bubbles;
    }
    if finish_reason == Some(LENGTH_FINISH_REASON) && lines.len() > 1 {
        lines.pop();
    }
    apply_whole_bubble_limits(lines, max_chars, max_bubbles)
}

/// Pack group bubbles without a truncation signal.
///
/// Callers that do not have `finish_reason` (the core adapter drops it before
/// this layer) must not guess a cut. This never trims a trailing line.
#[must_use]
pub(crate) fn pack_group_reply_bubbles(
    bubbles: Vec<String>,
    max_chars: usize,
    max_bubbles: usize,
) -> Vec<String> {
    shape_group_reply_bubbles(bubbles, max_chars, max_bubbles, None)
}

fn lines_as_bubbles(bubbles: &[String]) -> Vec<String> {
    let mut lines = Vec::new();
    for bubble in bubbles {
        for line in bubble.lines() {
            let line = line.trim();
            if !line.is_empty() {
                lines.push(line.to_owned());
            }
        }
    }
    lines
}

/// Drop trailing bubbles past `max_bubbles`, then drop from the first later
/// bubble that exceeds `max_chars`. The first bubble is never sliced.
fn apply_whole_bubble_limits(
    mut bubbles: Vec<String>,
    max_chars: usize,
    max_bubbles: usize,
) -> Vec<String> {
    if max_bubbles > 0 && bubbles.len() > max_bubbles {
        bubbles.truncate(max_bubbles);
    }
    if max_chars > 0
        && let Some(overflow_at) = bubbles
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, bubble)| bubble.chars().count() > max_chars)
            .map(|(index, _)| index)
    {
        bubbles.truncate(overflow_at);
    }
    bubbles
}

#[cfg(test)]
mod tests {
    use super::{pack_group_reply_bubbles, shape_group_reply_bubbles};

    fn shape(
        text: &str,
        max_chars: usize,
        max_bubbles: usize,
        finish_reason: Option<&str>,
    ) -> Vec<String> {
        shape_group_reply_bubbles(vec![text.to_owned()], max_chars, max_bubbles, finish_reason)
    }

    #[test]
    fn short_unpunctuated_group_replies_stay_intact() {
        assert_eq!(shape("嗯", 60, 3, Some("stop")), vec!["嗯".to_owned()]);
        assert_eq!(shape("好啊", 60, 3, Some("stop")), vec!["好啊".to_owned()]);
    }

    #[test]
    fn stopped_reply_with_an_internal_comma_is_sent_intact() {
        let text = "刷屏的话，就会被禁言";
        assert_eq!(shape(text, 60, 3, Some("stop")), vec![text.to_owned()]);
        assert_eq!(
            shape(text, 4, 3, Some("stop")),
            vec![text.to_owned()],
            "the only bubble stays whole even when it exceeds max chars"
        );
    }

    #[test]
    fn multiline_group_reply_splits_only_on_newlines() {
        assert_eq!(
            shape("刷屏的话，就会被禁言\n别连着发", 60, 3, Some("stop")),
            vec!["刷屏的话，就会被禁言".to_owned(), "别连着发".to_owned()]
        );
        assert_eq!(
            shape("第一句\n\n第二句\r\n第三句", 60, 3, None),
            vec![
                "第一句".to_owned(),
                "第二句".to_owned(),
                "第三句".to_owned()
            ]
        );
    }

    #[test]
    fn over_limit_drops_whole_trailing_bubbles() {
        assert_eq!(
            shape(
                "短句\n这是第二句比较长的话不要从中间切开\n第三句",
                4,
                3,
                Some("stop")
            ),
            vec!["短句".to_owned()]
        );
        assert_eq!(
            shape("一\n二\n三\n四", 10, 2, Some("stop")),
            vec!["一".to_owned(), "二".to_owned()]
        );
        let oversized = "这是一句没有逗号也没有句号但是很长的话放到群里";
        assert_eq!(
            shape(oversized, 8, 3, Some("stop")),
            vec![oversized.to_owned()]
        );
    }

    #[test]
    fn length_truncation_drops_the_last_bubble_only() {
        let text = "第一句说完了\n第二句也说完了\n第三句被掐";
        assert_eq!(
            shape(text, 60, 3, Some("length")),
            vec!["第一句说完了".to_owned(), "第二句也说完了".to_owned()]
        );
        assert_eq!(
            shape(text, 60, 3, Some("stop")),
            vec![
                "第一句说完了".to_owned(),
                "第二句也说完了".to_owned(),
                "第三句被掐".to_owned()
            ]
        );
        assert_eq!(
            shape("刷屏的话，就会被禁言", 60, 3, Some("length")),
            vec!["刷屏的话，就会被禁言".to_owned()],
            "a single length-cut bubble is kept whole"
        );
        assert_eq!(
            shape("一\n二\n三\n四被掐", 60, 2, Some("length")),
            vec!["一".to_owned(), "二".to_owned()],
            "the unfinished tail is dropped before the bubble cap"
        );
    }

    #[test]
    fn missing_finish_reason_does_not_trim_a_clause() {
        let packed = pack_group_reply_bubbles(vec!["先这样吧，那我回头".to_owned()], 60, 3);
        assert_eq!(packed, vec!["先这样吧，那我回头".to_owned()]);
    }

    #[test]
    fn an_empty_placeholder_bubble_is_left_alone() {
        assert_eq!(
            pack_group_reply_bubbles(vec![String::new()], 60, 3),
            vec![String::new()]
        );
    }

    #[test]
    fn shaper_never_manufactures_a_dangling_comma() {
        let samples = [
            "刷屏的话，就会被禁言",
            "今天天气不错，我们晚点见，记得带伞啊。对了那件事我再想想",
            "先这样吧，那我回头",
            "刷屏的话，\n就会被禁言",
        ];
        for sample in samples {
            for reason in [None, Some("stop"), Some("length"), Some("tool_calls")] {
                let bubbles = shape(sample, 8, 3, reason);
                for bubble in &bubbles {
                    assert!(
                        sample.lines().any(|line| line.trim() == bubble),
                        "shaper emitted a fragment that was not a model line: {bubble:?} from {sample:?} reason={reason:?} bubbles={bubbles:?}"
                    );
                }
                assert!(
                    bubbles.iter().all(|bubble| {
                        !bubble.ends_with('，')
                            || sample
                                .lines()
                                .any(|line| line.trim() == bubble && line.trim().ends_with('，'))
                    }),
                    "dangling comma produced by the shaper: sample={sample:?} reason={reason:?} bubbles={bubbles:?}"
                );
            }
        }
    }
}
