//! 上下文交接：Persona 决定裁切边界上留哪几句，Core 仍只按条数丢。
//!
//! 历史窗口的裁切在 `core_model` 里按条数完成（私聊 8/16、群聊 24/48）。
//! 这里不重新挑「哪条更重要」，只把边界上的短摘录和已经有的短约束收成一块，
//! 让下一轮还能接上。全文不进这一块。

/// 一条发言在交接里的样子。`role` 只是「对方 / 群成员 / 芸汐」，不猜身份。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HandoffLine<'a> {
    pub role: &'a str,
    pub text: &'a str,
}

/// 交接预算。`near_limit_messages` 用现成的软窗口，不另设一套语义阈值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HandoffBudget {
    pub enabled: bool,
    /// 保留条数达到这个数就交接，即使这一轮还没丢掉消息。
    pub near_limit_messages: usize,
    /// 交接正文的字符上限（不含系统说明那一行）。
    pub max_chars: usize,
}

/// 单条摘录的字数。短到不能把被裁掉的原文再贴一遍。
const EXCERPT_CHARS: usize = 36;
/// 「未了」最多带几条摘录。
const MAX_UNFINISHED: usize = 2;
/// 只在裁切边界附近找问句，不回翻整段被丢掉的历史。
const BOUNDARY_NEIGHBORHOOD: usize = 4;
/// 短约束最多几条。关系和档案各算一条就够，不把画像再贴一遍。
const MAX_CONSTRAINT_LINES: usize = 2;

/// 开着、并且（已经按条数裁过 **或** 保留条数顶到软窗口）时，返回交接正文。
///
/// `dropped` 从裁切边界往更老排：第一条是刚被丢掉的那条。
/// 问号只在这附近的几条里优先，远处的问句不专门捞出来。
#[must_use]
pub(crate) fn render_handoff(
    kept: &[HandoffLine<'_>],
    dropped: &[HandoffLine<'_>],
    constraints: &[&str],
    budget: HandoffBudget,
) -> Option<String> {
    if !budget.enabled || budget.max_chars == 0 {
        return None;
    }
    let near_limit = budget.near_limit_messages > 0 && kept.len() >= budget.near_limit_messages;
    if dropped.is_empty() && !near_limit {
        return None;
    }

    let mut lines = Vec::new();
    if let Some(line) = kept.iter().find(|line| !flatten(line.text).is_empty()) {
        lines.push(format!("正在聊：{}：{}", line.role, excerpt(line.text)));
    }
    if !dropped.is_empty() {
        let picks = unfinished_excerpts(dropped);
        if picks.is_empty() {
            lines.push(format!(
                "未了：裁掉 {} 条，靠近边界的没有可摘录的正文",
                dropped.len()
            ));
        } else {
            lines.push(format!(
                "未了：裁掉 {} 条，靠近边界的是：{}",
                dropped.len(),
                picks.join("；")
            ));
        }
    }
    let mut remembered = Vec::new();
    for constraint in constraints.iter().take(MAX_CONSTRAINT_LINES) {
        let line = excerpt(constraint);
        if line.is_empty() {
            continue;
        }
        remembered.push(line);
    }
    if !remembered.is_empty() {
        lines.push(format!("要记住：{}", remembered.join("；")));
    }
    if lines.is_empty() {
        return None;
    }
    let text = truncate_chars(&lines.join("\n"), budget.max_chars);
    let text = text.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn unfinished_excerpts(dropped: &[HandoffLine<'_>]) -> Vec<String> {
    let mut questions = Vec::new();
    let mut closest: Option<String> = None;
    for line in dropped.iter().take(BOUNDARY_NEIGHBORHOOD) {
        let flat = flatten(line.text);
        if flat.is_empty() {
            continue;
        }
        let rendered = format!("{}：{}", line.role, truncate_chars(&flat, EXCERPT_CHARS));
        let open = flat.ends_with('?') || flat.ends_with('？');
        if closest.is_none() {
            closest = Some(rendered.clone());
        }
        if open {
            questions.push(rendered);
            if questions.len() == MAX_UNFINISHED {
                break;
            }
        }
    }
    if questions.is_empty() {
        closest.into_iter().collect()
    } else {
        questions
    }
}

fn excerpt(value: &str) -> String {
    truncate_chars(&flatten(value), EXCERPT_CHARS)
}

fn flatten(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    if max_chars == 0 || value.is_empty() {
        return String::new();
    }
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut bounded: String = value.chars().take(max_chars - 1).collect();
    bounded.push('…');
    bounded
}

#[cfg(test)]
mod tests {
    use super::{HandoffBudget, HandoffLine, render_handoff};

    fn budget(enabled: bool, near_limit: usize, max_chars: usize) -> HandoffBudget {
        HandoffBudget {
            enabled,
            near_limit_messages: near_limit,
            max_chars,
        }
    }

    fn line<'a>(role: &'a str, text: &'a str) -> HandoffLine<'a> {
        HandoffLine { role, text }
    }

    #[test]
    fn near_the_window_injects_a_handoff_without_pretending_something_was_cut() {
        let text = "草稿画到第三页";
        let kept: Vec<HandoffLine<'_>> = (0..8).map(|_| line("对方", text)).collect();
        let body = render_handoff(&kept, &[], &["别在群里提工作"], budget(true, 8, 480))
            .expect("顶到软窗口就该有交接");
        assert!(body.contains("正在聊：对方：草稿画到第三页"), "{body}");
        assert!(body.contains("要记住：别在群里提工作"), "{body}");
        assert!(
            !body.contains("未了"),
            "还没裁掉消息时不要编一条未了：{body}"
        );
    }

    #[test]
    fn turning_it_off_drops_the_handoff_even_when_the_window_is_full() {
        let kept = [line("对方", "还在聊")];
        let dropped = [line("对方", "那张图还改吗？")];
        assert!(render_handoff(&kept, &dropped, &["记住这个"], budget(false, 1, 480)).is_none());
        assert!(
            render_handoff(&kept, &[], &[], budget(true, 8, 480)).is_none(),
            "没顶到软窗口、也没裁掉消息时不交接"
        );
    }

    #[test]
    fn an_overlong_handoff_is_cut_by_the_character_budget() {
        let kept_text = format!("头{}", "中".repeat(80));
        let dropped_text = "还改吗？尾标记UNIQUE_DROP".repeat(4);
        let kept = [line("对方", &kept_text)];
        let dropped = [line("对方", &dropped_text)];
        let constraint = "要记住的长约束UNIQUE_CONSTRAINT";
        let tight = render_handoff(&kept, &dropped, &[constraint], budget(true, 1, 40))
            .expect("预算再小也留下被截断的交接");
        let loose =
            render_handoff(&kept, &dropped, &[constraint], budget(true, 1, 2_000)).expect("宽预算");
        assert!(tight.chars().count() <= 40, "{}", tight.chars().count());
        assert!(
            loose.chars().count() > 40,
            "宽预算应该比 40 字更长，否则没证明是预算在截"
        );
        assert!(
            !tight.contains("UNIQUE_CONSTRAINT"),
            "超预算的后半段不该留下：{tight}"
        );
        assert!(
            loose.contains("UNIQUE_CONSTRAINT"),
            "宽预算要看得到短约束：{loose}"
        );
        assert!(
            !loose.contains(&"还改吗？尾标记UNIQUE_DROP".repeat(4)),
            "被裁掉的原文不整段复读：{loose}"
        );
    }

    #[test]
    fn cut_messages_leave_a_boundary_excerpt_and_prefer_a_nearby_question() {
        let kept = [line("对方", "草稿画到第三页")];
        let dropped = [
            line("对方", "先吃饭"),
            line("对方", "那张图还改吗？"),
            line("群成员", "很久以前还改吗？"),
        ];
        let body = render_handoff(&kept, &dropped, &[], budget(true, 8, 480)).expect("交接");
        assert!(body.contains("未了：裁掉 3 条"), "{body}");
        assert!(body.contains("那张图还改吗？"), "{body}");
        assert!(
            !body.contains("先吃饭"),
            "边界附近有问句时，未了用问句而不是刚裁掉的陈述：{body}"
        );
        assert!(
            body.contains("很久以前还改吗？"),
            "它还在边界附近四条里：{body}"
        );

        let far = [
            line("对方", "先吃饭"),
            line("对方", "第二句"),
            line("对方", "第三句"),
            line("对方", "第四句"),
            line("对方", "很久以前还改吗？"),
        ];
        let body = render_handoff(&kept, &far, &[], budget(true, 1, 480)).expect("交接");
        assert!(body.contains("先吃饭"), "{body}");
        assert!(!body.contains("很久以前"), "不回翻远处的问句：{body}");
    }
}
