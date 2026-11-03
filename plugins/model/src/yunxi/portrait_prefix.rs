//! 每轮短画像：关系、称呼、长期要求。
//!
//! 想法来自「稳定事实不该靠这一轮的话去检索，而该一直放在前缀里、并且保持短」。
//! 这里是按本仓库已有的关系读数、显示名和带 subject 的档案重新写的，不是把别处的
//! 提示词或文件布局搬过来。
//!
//! 三条都走已经在装的数据，不另开存储，也不看用户这句话里有没有某个词：
//! - 关系：这一轮已经读到的 [`yunxi_core::RelationState`]，一句定性；五个数字仍由
//!   `relation_values` 单独带，这里不重复；
//! - 称呼：当前群名片 / QQ 昵称，再加上 subject 恰好是「称呼」的那条长期要求；
//! - 长期要求：其余带 subject 的档案，条数和字数有上限。召回顺序是新的在前，
//!   这里不重新排名。
//!
//! 三段都空就不下发。装不下时先丢掉靠后的长期要求，关系和称呼留下。

use super::memory_writeback::SenderNames;
use yunxi_core::{Memory, RelationState};

/// 写长期要求时用来表示「以后怎么称呼我」的 subject。
///
/// 只认这一个键：它是 `memory.remember` 里约定的分类，不是从正文里猜意图。
/// 正文里出现「叫我……」但 subject 不是这个键的，仍算普通长期要求。
const PREFERRED_ADDRESS_SUBJECT: &str = "称呼";

/// 短画像的预算。默认值与 `[prompt]` 里的四个旋钮一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PortraitBudget {
    pub enabled: bool,
    pub max_requirement_lines: usize,
    pub max_line_chars: usize,
    pub max_chars: usize,
}

/// 这一轮真正写进前缀的短画像。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PortraitText {
    pub text: String,
    pub has_relation: bool,
    pub has_address: bool,
    pub has_requirements: bool,
}

/// 开着时，有任意一段就返回正文；关着或三段都空则 `None`。
#[must_use]
pub(crate) fn render_portrait(
    relation: Option<&RelationState>,
    names: &SenderNames,
    profile: &[Memory],
    budget: PortraitBudget,
) -> Option<PortraitText> {
    if !budget.enabled {
        return None;
    }
    let kept = yunxi_core::latest_by_fact_key(profile);
    let preferred = preferred_address(&kept);
    let relation_line = relation.map(relation_portrait_clause);
    let address_line = address_line(names, preferred.as_deref(), budget.max_line_chars);
    let requirements =
        requirement_lines(&kept, budget.max_requirement_lines, budget.max_line_chars);
    assemble(
        relation_line.as_deref(),
        address_line.as_deref(),
        &requirements,
        budget.max_chars,
    )
}

/// 定性分档与语气档里的关系句同一套顺序（张力优先）。
/// 中间那一档语气句会留空，短画像仍给一句，避免「这个人」在前缀里消失。
///
/// 交接块也用这一句当「要记住」的短约束，不把整段画像再贴一遍。
pub(crate) fn relation_portrait_clause(relation: &RelationState) -> String {
    if relation.tension >= 0.35 {
        "和对方还有点生分、需要分寸".to_owned()
    } else if relation.affinity >= 0.6 {
        "挺喜欢这个人，可以自然地热络一点".to_owned()
    } else if relation.affinity >= 0.25 {
        "对这个人是有好感的".to_owned()
    } else if relation.affinity <= -0.25 {
        "对这个人提不起劲，礼貌但不热络".to_owned()
    } else if relation.comfort >= 0.5 && relation.familiarity >= 0.5 {
        "和对方已经很亲近、放松".to_owned()
    } else if relation.familiarity < 0.25 {
        "和对方还不熟，保持礼貌".to_owned()
    } else {
        "和对方不远不近，按平常相处".to_owned()
    }
}

fn preferred_address(profile: &[Memory]) -> Option<String> {
    profile.iter().find_map(|memory| {
        let subject = memory.subject().map(str::trim).unwrap_or("");
        if subject != PREFERRED_ADDRESS_SUBJECT {
            return None;
        }
        let text = flatten(memory.content());
        (!text.is_empty()).then_some(text)
    })
}

fn address_line(
    names: &SenderNames,
    preferred: Option<&str>,
    max_line_chars: usize,
) -> Option<String> {
    let display = if names.card.is_empty() && names.nickname.is_empty() {
        None
    } else {
        Some(format!(
            "群名片={}；QQ昵称={}。默认用群名片，名片为空再用昵称",
            json_quote(&names.card),
            json_quote(&names.nickname),
        ))
    };
    let preferred = preferred
        .map(|text| truncate_chars(text, max_line_chars))
        .filter(|text| !text.is_empty());
    match (display, preferred) {
        (None, None) => None,
        (Some(display), None) => Some(format!("称呼：{display}")),
        (None, Some(preferred)) => {
            Some(format!("称呼：对方要求的叫法：{}", json_quote(&preferred)))
        }
        (Some(display), Some(preferred)) => Some(format!(
            "称呼：{display}。对方要求的叫法：{}",
            json_quote(&preferred)
        )),
    }
}

fn requirement_lines(profile: &[Memory], max_lines: usize, max_line_chars: usize) -> Vec<String> {
    profile
        .iter()
        .filter(|memory| memory.subject().map(str::trim) != Some(PREFERRED_ADDRESS_SUBJECT))
        .filter_map(|memory| {
            let body = flatten(memory.content());
            if body.is_empty() {
                return None;
            }
            let line = match memory
                .subject()
                .map(str::trim)
                .filter(|subject| !subject.is_empty())
            {
                Some(subject) => format!("{}：{body}", flatten(subject)),
                None => body,
            };
            Some(truncate_chars(&line, max_line_chars))
        })
        .filter(|line| !line.is_empty())
        .take(max_lines)
        .collect()
}

fn assemble(
    relation: Option<&str>,
    address: Option<&str>,
    requirements: &[String],
    max_chars: usize,
) -> Option<PortraitText> {
    let mut head = Vec::new();
    if let Some(relation) = relation {
        head.push(format!("关系：{relation}"));
    }
    if let Some(address) = address {
        head.push(address.to_owned());
    }
    if head.is_empty() && requirements.is_empty() {
        return None;
    }
    let mut kept_requirements = Vec::new();
    for line in requirements {
        let mut trial = kept_requirements.clone();
        trial.push(line.clone());
        if render_text(&head, &trial).chars().count() <= max_chars {
            kept_requirements = trial;
        } else {
            break;
        }
    }
    let mut text = render_text(&head, &kept_requirements);
    if text.chars().count() > max_chars {
        text = truncate_chars(&text, max_chars);
    }
    let text = text.trim().to_owned();
    if text.is_empty() {
        return None;
    }
    Some(PortraitText {
        has_relation: text.lines().any(|line| line.starts_with("关系：")),
        has_address: text.lines().any(|line| line.starts_with("称呼：")),
        has_requirements: text.lines().any(|line| line.starts_with("长期要求：")),
        text,
    })
}

fn render_text(head: &[String], requirements: &[String]) -> String {
    let mut lines = head.to_vec();
    if !requirements.is_empty() {
        lines.push("长期要求：".to_owned());
        lines.extend(requirements.iter().map(|line| format!("- {line}")));
    }
    lines.join("\n")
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

fn json_quote(value: &str) -> String {
    serde_json::Value::String(value.to_owned()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use yunxi_core::{Memory, MemoryDraft, MemoryId, MemoryKind, MemoryScope, PersonId};

    fn budget() -> PortraitBudget {
        PortraitBudget {
            enabled: true,
            max_requirement_lines: 4,
            max_line_chars: 80,
            max_chars: 640,
        }
    }

    fn names(card: Option<&str>, nickname: Option<&str>) -> SenderNames {
        SenderNames::from_raw(card, nickname)
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + secs, 0).expect("timestamp")
    }

    fn profile_row(person: PersonId, subject: &str, content: &str, secs: i64) -> Memory {
        let when = at(secs);
        let draft = MemoryDraft::new(
            MemoryScope::Person(person),
            MemoryKind::Profile,
            content,
            when,
        )
        .expect("draft")
        .with_subject(subject)
        .expect("subject");
        Memory::from_draft(MemoryId::new(), &draft, when).expect("memory")
    }

    fn relation(person: PersonId, familiarity: f32, affinity: f32, tension: f32) -> RelationState {
        RelationState {
            person_id: person,
            familiarity,
            affinity,
            trust: 0.2,
            comfort: 0.2,
            tension,
        }
    }

    #[test]
    fn nothing_to_say_injects_nothing() {
        let rendered = render_portrait(None, &names(None, None), &[], budget());
        assert!(rendered.is_none());
    }

    #[test]
    fn disabled_budget_injects_nothing_even_when_facts_exist() {
        let person = PersonId::new();
        let mut off = budget();
        off.enabled = false;
        let profile = [profile_row(person, "群聊禁忌", "别提工作", 1)];
        assert!(
            render_portrait(
                Some(&relation(person, 0.2, 0.0, 0.0)),
                &names(Some("张三"), None),
                &profile,
                off,
            )
            .is_none()
        );
    }

    #[test]
    fn middle_band_relation_is_still_one_short_line_without_numbers() {
        let person = PersonId::new();
        let state = relation(person, 0.4, 0.0, 0.1);
        let rendered = render_portrait(Some(&state), &names(None, None), &[], budget())
            .expect("relation alone is enough");
        assert!(rendered.has_relation);
        assert!(!rendered.has_address);
        assert!(!rendered.has_requirements);
        assert!(rendered.text.contains("关系：和对方不远不近，按平常相处"));
        assert!(
            !rendered.text.contains("0."),
            "{text}",
            text = rendered.text
        );
        assert!(
            !rendered.text.contains("好感"),
            "{text}",
            text = rendered.text
        );
    }

    #[test]
    fn tension_clause_wins_over_affinity() {
        let person = PersonId::new();
        let state = relation(person, 0.8, 0.8, 0.5);
        let rendered =
            render_portrait(Some(&state), &names(None, None), &[], budget()).expect("relation");
        assert!(rendered.text.contains("生分"));
        assert!(!rendered.text.contains("挺喜欢"));
    }

    #[test]
    fn address_is_present_without_standing_requirements() {
        let rendered = render_portrait(None, &names(Some("张三"), Some("不忻")), &[], budget())
            .expect("names alone");
        assert!(rendered.has_address);
        assert!(!rendered.has_requirements);
        assert!(rendered.text.contains("群名片=\"张三\""));
        assert!(rendered.text.contains("QQ昵称=\"不忻\""));
        assert!(rendered.text.contains("默认用群名片"));
    }

    #[test]
    fn nickname_is_the_fallback_when_the_card_is_empty() {
        let rendered =
            render_portrait(None, &names(None, Some("不忻")), &[], budget()).expect("nickname");
        assert!(rendered.text.contains("群名片=\"\""));
        assert!(rendered.text.contains("名片为空再用昵称"));
    }

    #[test]
    fn address_subject_moves_to_the_address_line_and_is_not_repeated() {
        let person = PersonId::new();
        let profile = [
            profile_row(person, "称呼", "以后叫我小明", 1),
            profile_row(person, "群聊禁忌", "别提工作", 2),
        ];
        let rendered =
            render_portrait(None, &names(Some("张三"), Some("不忻")), &profile, budget())
                .expect("portrait");
        assert!(rendered.text.contains("对方要求的叫法：\"以后叫我小明\""));
        assert!(rendered.text.contains("群聊禁忌：别提工作"));
        let requirements = rendered
            .text
            .split("长期要求：")
            .nth(1)
            .expect("requirements");
        assert!(!requirements.contains("小明"), "{requirements}");
        assert!(!requirements.contains("称呼："), "{requirements}");
    }

    #[test]
    fn newer_address_subject_replaces_the_older_one() {
        let person = PersonId::new();
        let profile = [
            profile_row(person, "称呼", "叫我旧名字", 1),
            profile_row(person, "称呼", "叫我新名字", 9),
        ];
        let rendered =
            render_portrait(None, &names(None, None), &profile, budget()).expect("address");
        assert!(rendered.text.contains("叫我新名字"));
        assert!(!rendered.text.contains("叫我旧名字"));
    }

    #[test]
    fn a_requirement_that_merely_mentions_a_name_stays_a_requirement() {
        let person = PersonId::new();
        let profile = [profile_row(person, "习惯", "以后叫我小明也行", 1)];
        let rendered = render_portrait(None, &names(Some("张三"), None), &profile, budget())
            .expect("portrait");
        assert!(!rendered.text.contains("对方要求的叫法"));
        assert!(rendered.text.contains("习惯：以后叫我小明也行"));
    }

    #[test]
    fn requirement_lines_and_total_chars_stay_inside_the_budget() {
        let person = PersonId::new();
        let profile: Vec<_> = (0..6)
            .map(|index| profile_row(person, &format!("事项{index}"), &"长".repeat(100), index))
            .collect();
        let mut tight = budget();
        tight.max_requirement_lines = 4;
        tight.max_line_chars = 20;
        tight.max_chars = 100;
        let rendered = render_portrait(
            Some(&relation(person, 0.1, 0.0, 0.0)),
            &names(Some("张三"), None),
            &profile,
            tight,
        )
        .expect("portrait");
        assert!(rendered.has_relation, "{}", rendered.text);
        assert!(rendered.has_address, "{}", rendered.text);
        assert!(rendered.has_requirements, "{}", rendered.text);
        assert!(rendered.text.chars().count() <= 100, "{}", rendered.text);
        let bullets = rendered.text.matches("\n- ").count();
        assert_eq!(bullets, 1, "{}", rendered.text);
        assert!(
            rendered
                .text
                .lines()
                .filter(|line| line.starts_with("- "))
                .all(|line| line.chars().count() <= 22),
            "{}",
            rendered.text
        );
    }

    #[test]
    fn display_names_are_json_quoted_so_a_card_cannot_break_the_line() {
        let rendered =
            render_portrait(None, &names(Some("张\"三"), None), &[], budget()).expect("names");
        assert_eq!(rendered.text.lines().count(), 1, "{}", rendered.text);
        assert!(
            rendered.text.contains("群名片=\"张\\\"三\""),
            "{}",
            rendered.text
        );
    }
}
