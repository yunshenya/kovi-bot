//! Group-chat reply shaping: keep complete clauses instead of cutting mid-sentence.
//!
//! This is structural packing, not a content filter. It does not scan for
//! intents, emotions, or banned phrases. It only looks at clause-ending
//! punctuation so a long or token-truncated group reply is sent as finished
//! clauses (possibly several bubbles) rather than a half-finished sentence.

/// Punctuation that ends a spoken clause in QQ group chat.
const CLAUSE_ENDS: [char; 9] = ['，', '。', '！', '？', '；', '!', '?', '~', '～'];

/// Split a group reply into complete clauses packed into short bubbles.
///
/// - Short replies (within `max_chars`) stay one bubble, including unpunctuated
///   ones like「嗯」or「好啊」.
/// - A complete clause followed by a dangling tail is trimmed even inside
///   `max_chars`. That tail is a token cut, not her ending.
/// - Longer replies are packed at clause boundaries, never mid-clause.
/// - A trailing fragment with no clause ending is dropped when earlier complete
///   clauses exist (typical token-limit truncation). A lone fragment with no
///   punctuation is kept, because that is ordinary group-chat shape.
#[must_use]
pub(crate) fn split_group_reply_at_clauses(text: &str, max_chars: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed.to_owned()]
        };
    }
    let clauses = split_clauses(trimmed);
    let dangling_tail = clauses.iter().any(|clause| clause.complete)
        && clauses.iter().any(|clause| !clause.complete);
    if trimmed.chars().count() <= max_chars && !dangling_tail {
        return vec![trimmed.to_owned()];
    }

    if clauses.is_empty() {
        return vec![trimmed.to_owned()];
    }

    let mut bubbles = Vec::new();
    let mut current = String::new();
    for clause in &clauses {
        if !clause.complete {
            if current.is_empty() && bubbles.is_empty() {
                bubbles.push(clause.text.clone());
            }
            break;
        }
        let extra = clause.text.chars().count();
        if extra == 0 {
            continue;
        }
        if current.is_empty() {
            current.clone_from(&clause.text);
            continue;
        }
        let combined = current.chars().count().saturating_add(extra);
        if combined <= max_chars {
            current.push_str(&clause.text);
        } else {
            bubbles.push(std::mem::take(&mut current));
            current.clone_from(&clause.text);
        }
    }
    if !current.is_empty() {
        bubbles.push(current);
    }
    if bubbles.is_empty() {
        vec![trimmed.to_owned()]
    } else {
        bubbles
    }
}

/// Pack already-split bubbles at clause boundaries and cap how many go out.
#[must_use]
pub(crate) fn pack_group_reply_bubbles(
    bubbles: Vec<String>,
    max_chars: usize,
    max_bubbles: usize,
) -> Vec<String> {
    if bubbles.is_empty() || max_bubbles == 0 {
        return bubbles;
    }
    let mut packed = Vec::new();
    for bubble in &bubbles {
        for piece in split_group_reply_at_clauses(bubble, max_chars) {
            if packed.len() >= max_bubbles {
                packed.truncate(max_bubbles);
                return packed;
            }
            packed.push(piece);
        }
    }
    if packed.is_empty() { bubbles } else { packed }
}

struct Clause {
    text: String,
    complete: bool,
}

fn split_clauses(text: &str) -> Vec<Clause> {
    let mut clauses = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        current.push(character);
        if CLAUSE_ENDS.contains(&character) || character == '\n' {
            let piece = std::mem::take(&mut current);
            if !piece.trim().is_empty() {
                clauses.push(Clause {
                    text: piece,
                    complete: true,
                });
            }
        }
    }
    if !current.trim().is_empty() {
        clauses.push(Clause {
            text: current,
            complete: false,
        });
    }
    clauses
}

#[cfg(test)]
mod tests {
    use super::split_group_reply_at_clauses;

    #[test]
    fn short_unpunctuated_group_replies_stay_intact() {
        assert_eq!(
            split_group_reply_at_clauses("嗯", 60),
            vec!["嗯".to_owned()]
        );
        assert_eq!(
            split_group_reply_at_clauses("好啊", 60),
            vec!["好啊".to_owned()]
        );
    }

    #[test]
    fn long_replies_split_on_clause_boundaries_not_mid_sentence() {
        let text = "今天天气不错，我们晚点见，记得带伞啊。对了那件事我再想想";
        let bubbles = split_group_reply_at_clauses(text, 12);
        assert!(!bubbles.is_empty(), "{bubbles:?}");
        for bubble in &bubbles {
            assert!(
                bubble.ends_with('，') || bubble.ends_with('。') || bubble.ends_with('啊'),
                "bubbles must end on a clause boundary, got {bubble:?} from {bubbles:?}"
            );
            assert!(
                !bubble.contains("天气不") || bubble.contains("天气不错"),
                "must not emit a mid-clause stub: {bubbles:?}"
            );
        }
        assert!(bubbles.iter().any(|bubble| bubble.contains("天气不错")));
        assert!(
            !bubbles.iter().any(|bubble| bubble.contains("我再想想")),
            "truncated tail after a complete clause must be dropped: {bubbles:?}"
        );
    }

    #[test]
    fn truncated_tail_is_dropped_after_complete_clauses() {
        let text = "先这样吧，那我回头";
        let bubbles = split_group_reply_at_clauses(text, 20);
        assert_eq!(bubbles, vec!["先这样吧，".to_owned()]);
        assert!(!bubbles.iter().any(|bubble| bubble.contains("回头")));
    }

    #[test]
    fn an_oversized_single_clause_is_kept_whole() {
        let text = "这是一句没有逗号也没有句号但是很长的话放到群里";
        let bubbles = split_group_reply_at_clauses(text, 8);
        assert_eq!(bubbles, vec![text.to_owned()]);
    }

    #[test]
    fn packing_caps_bubbles_and_keeps_clause_ends() {
        use super::pack_group_reply_bubbles;
        let packed = pack_group_reply_bubbles(
            vec!["今天天气不错，我们晚点见，记得带伞啊。对了那件事我再想想".to_owned()],
            12,
            2,
        );
        assert_eq!(packed.len(), 2, "{packed:?}");
        for bubble in &packed {
            let last = bubble.chars().last();
            assert!(
                last == Some('，') || last == Some('。') || last == Some('啊'),
                "packed bubble must end on a clause: {packed:?}"
            );
        }
        assert!(!packed.iter().any(|bubble| bubble.contains("我再想想")));
    }
}
