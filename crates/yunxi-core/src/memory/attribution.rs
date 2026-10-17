//! Keep speaker and conversation context on memory write and recall.
//!
//! Compact events already carry `person_id`. The write format used to keep only
//! host QQ numbers, and retrieval assembly dropped `person_id` when joining the
//! window. Recalled lines then looked like whoever is talking now said them.
//! These helpers are structural (ids + scope), not a keyword intent detector.

use crate::identity::{ConversationKind, PersonId};
use crate::memory::{Memory, MemoryScope, OWN_OUTGOING_TAG};

/// Tag prefix for the Core speaker (`PersonId`) that authored a memory.
pub const SPEAKER_TAG_PREFIX: &str = "speaker:";
/// Written in a group conversation.
pub const CONTEXT_GROUP_TAG: &str = "context:group";
/// Written in a direct (private) conversation.
pub const CONTEXT_DIRECT_TAG: &str = "context:direct";

/// Stable tag for the person who said this line.
#[must_use]
pub fn speaker_tag(person_id: PersonId) -> String {
    format!("{SPEAKER_TAG_PREFIX}{person_id}")
}

/// Read the speaker tag if it is a valid `PersonId`.
#[must_use]
pub fn speaker_from_tags(tags: &[String]) -> Option<PersonId> {
    tags.iter().find_map(|tag| {
        tag.strip_prefix(SPEAKER_TAG_PREFIX)
            .and_then(|value| value.parse().ok())
    })
}

/// Conversation-kind tag written next to the speaker tag.
#[must_use]
pub fn conversation_context_tag(kind: ConversationKind) -> Option<&'static str> {
    match kind {
        ConversationKind::Group => Some(CONTEXT_GROUP_TAG),
        ConversationKind::Direct => Some(CONTEXT_DIRECT_TAG),
        ConversationKind::System => None,
    }
}

/// Conversation kind recorded on the memory, if any.
#[must_use]
pub fn conversation_context_from_tags(tags: &[String]) -> Option<ConversationKind> {
    if tags.iter().any(|tag| tag == CONTEXT_GROUP_TAG) {
        Some(ConversationKind::Group)
    } else if tags.iter().any(|tag| tag == CONTEXT_DIRECT_TAG) {
        Some(ConversationKind::Direct)
    } else {
        None
    }
}

/// Prefix a retrieval-query line with the speaker who said it.
///
/// `speaker_id=` is the same key group history and writeback use, so a later
/// "what X said" recall can join the query to stored rows. Assistant lines
/// have no person id and stay unlabeled.
#[must_use]
pub fn attributed_turn_text(speaker: Option<PersonId>, text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    match speaker {
        Some(person_id) => format!("speaker_id={person_id} {text}"),
        None => text.to_owned(),
    }
}

/// Prompt-side envelope: conversation kind + speaker stay attached to content.
///
/// Own outgoing gists stay as-is. Other rows always carry scope, even when the
/// body already includes `QQ=` — history uses `speaker_id`, not the QQ number.
#[must_use]
pub fn format_memory_for_recall(memory: &Memory, content: &str) -> String {
    if memory.tags().iter().any(|tag| tag == OWN_OUTGOING_TAG) {
        return content.to_owned();
    }
    let speaker = speaker_from_tags(memory.tags())
        .or_else(|| speaker_from_content(content))
        .map(|person_id| format!("speaker_id={person_id}"))
        .unwrap_or_default();
    let scope = match conversation_context_from_tags(memory.tags()) {
        Some(ConversationKind::Group) => "群聊",
        Some(ConversationKind::Direct) => "私聊",
        Some(ConversationKind::System) | None => match memory.scope() {
            MemoryScope::Conversation(_) => "群聊",
            MemoryScope::Person(_) => "私聊",
            MemoryScope::Global => "",
        },
    };
    if scope.is_empty() && speaker.is_empty() {
        return content.to_owned();
    }
    if speaker.is_empty() {
        format!("{scope}｜{content}")
    } else {
        format!("{scope} {speaker}｜{content}")
    }
}

/// Keep memories that belong in this turn's conversation, with their speaker.
///
/// Group turns may see every speaker in that conversation (shared timeline).
/// Direct turns must not present another person's (or a group's) utterance as
/// if the current peer said it.
#[must_use]
pub fn retain_memories_for_turn(
    memories: impl IntoIterator<Item = Memory>,
    current_speaker: Option<PersonId>,
    conversation_kind: Option<ConversationKind>,
) -> Vec<Memory> {
    memories
        .into_iter()
        .filter(|memory| memory_belongs_in_turn(memory, current_speaker, conversation_kind))
        .collect()
}

fn memory_belongs_in_turn(
    memory: &Memory,
    current_speaker: Option<PersonId>,
    conversation_kind: Option<ConversationKind>,
) -> bool {
    if memory.tags().iter().any(|tag| tag == OWN_OUTGOING_TAG) {
        return true;
    }
    let speaker = speaker_from_tags(memory.tags());
    let recorded_kind = conversation_context_from_tags(memory.tags());
    match conversation_kind {
        Some(ConversationKind::Direct) => {
            if recorded_kind == Some(ConversationKind::Group) {
                return false;
            }
            match (speaker, current_speaker) {
                (Some(speaker), Some(current)) => speaker == current,
                (Some(_), None) => false,
                (None, _) => match memory.scope() {
                    MemoryScope::Person(person) => current_speaker == Some(person),
                    MemoryScope::Conversation(_) => true,
                    MemoryScope::Global => false,
                },
            }
        }
        Some(ConversationKind::Group) => match memory.scope() {
            MemoryScope::Conversation(_) => true,
            MemoryScope::Person(person) => match (speaker, current_speaker) {
                (Some(speaker), Some(current)) => speaker == current,
                (None, Some(current)) => person == current,
                _ => current_speaker == Some(person),
            },
            MemoryScope::Global => true,
        },
        Some(ConversationKind::System) | None => true,
    }
}

fn speaker_from_content(content: &str) -> Option<PersonId> {
    let marker = "speaker_id=";
    let start = content.find(marker)? + marker.len();
    let rest = content[start..].trim_start();
    let token = rest
        .split(|character: char| character.is_whitespace() || character == '｜' || character == '"')
        .next()
        .unwrap_or_default();
    token.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{MemoryDraft, MemoryKind};
    use crate::{ConversationId, MemoryId};
    use chrono::Utc;

    fn memory(scope: MemoryScope, content: &str, tags: &[&str]) -> Memory {
        let draft = MemoryDraft::new(scope, MemoryKind::Conversation, content, Utc::now())
            .expect("draft")
            .with_tags(tags.iter().copied())
            .expect("tags");
        Memory::from_draft(MemoryId::new(), &draft, Utc::now()).expect("memory")
    }

    #[test]
    fn attributed_turn_text_keeps_two_group_speakers_distinct() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(1));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(2));
        let alice_line = attributed_turn_text(Some(alice), "我喜欢爵士");
        let bob_line = attributed_turn_text(Some(bob), "我明天考试");
        assert!(alice_line.contains(&format!("speaker_id={alice}")));
        assert!(alice_line.contains("我喜欢爵士"));
        assert!(!alice_line.contains(&bob.to_string()));
        assert!(bob_line.contains(&format!("speaker_id={bob}")));
        assert!(bob_line.contains("我明天考试"));
        assert!(!bob_line.contains(&alice.to_string()));
        assert_ne!(alice_line, bob_line);
    }

    #[test]
    fn recall_format_does_not_reassign_a_group_line_to_the_current_speaker() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(11));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(12));
        let group = MemoryScope::Conversation(ConversationId::new());
        let alice_memory = memory(
            group,
            "我喜欢爵士",
            &[&speaker_tag(alice), CONTEXT_GROUP_TAG],
        );
        let rendered = format_memory_for_recall(&alice_memory, alice_memory.content());
        assert!(rendered.contains("群聊"), "{rendered}");
        assert!(
            rendered.contains(&format!("speaker_id={alice}")),
            "{rendered}"
        );
        assert!(rendered.contains("我喜欢爵士"), "{rendered}");
        assert!(
            !rendered.contains(&bob.to_string()),
            "current speaker must not replace the author: {rendered}"
        );
    }

    #[test]
    fn direct_recall_drops_another_person_and_group_utterances() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(21));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(22));
        let group = MemoryScope::Conversation(ConversationId::new());
        let alice_dm = memory(
            MemoryScope::Person(alice),
            "私聊里只有我说过这句话",
            &[&speaker_tag(alice), CONTEXT_DIRECT_TAG],
        );
        let bob_dm = memory(
            MemoryScope::Person(bob),
            "这是乙在自己私聊里说的",
            &[&speaker_tag(bob), CONTEXT_DIRECT_TAG],
        );
        let group_line = memory(
            group,
            "这是群里别人说的",
            &[&speaker_tag(bob), CONTEXT_GROUP_TAG],
        );
        let kept = retain_memories_for_turn(
            vec![alice_dm.clone(), bob_dm, group_line],
            Some(alice),
            Some(ConversationKind::Direct),
        );
        assert_eq!(kept.len(), 1, "only Alice's DM row should survive");
        assert_eq!(kept[0].id(), alice_dm.id());
        let rendered = format_memory_for_recall(&kept[0], kept[0].content());
        assert!(rendered.contains("私聊"), "{rendered}");
        assert!(
            rendered.contains(&format!("speaker_id={alice}")),
            "{rendered}"
        );
        assert!(!rendered.contains("乙在自己私聊"));
        assert!(!rendered.contains("群里别人"));
    }

    #[test]
    fn group_recall_keeps_each_member_line_on_its_own_speaker() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(31));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(32));
        let group = MemoryScope::Conversation(ConversationId::new());
        let alice_line = memory(
            group,
            "我喜欢爵士",
            &[&speaker_tag(alice), CONTEXT_GROUP_TAG],
        );
        let bob_line = memory(group, "我明天考试", &[&speaker_tag(bob), CONTEXT_GROUP_TAG]);
        let kept = retain_memories_for_turn(
            vec![alice_line.clone(), bob_line.clone()],
            Some(bob),
            Some(ConversationKind::Group),
        );
        assert_eq!(kept.len(), 2);
        let rendered: Vec<_> = kept
            .iter()
            .map(|memory| format_memory_for_recall(memory, memory.content()))
            .collect();
        assert!(
            rendered.iter().any(|line| {
                line.contains(&format!("speaker_id={alice}")) && line.contains("我喜欢爵士")
            }),
            "{rendered:?}"
        );
        assert!(
            rendered.iter().any(|line| {
                line.contains(&format!("speaker_id={bob}")) && line.contains("我明天考试")
            }),
            "{rendered:?}"
        );
        assert!(
            !rendered.iter().any(|line| {
                line.contains("我喜欢爵士") && line.contains(&format!("speaker_id={bob}"))
            }),
            "Alice's jazz must not be attributed to Bob: {rendered:?}"
        );
    }

    #[test]
    fn speaker_tag_round_trips() {
        let person = PersonId::new();
        assert_eq!(speaker_from_tags(&[speaker_tag(person)]), Some(person));
        assert_eq!(
            conversation_context_from_tags(&[CONTEXT_GROUP_TAG.to_owned()]),
            Some(ConversationKind::Group)
        );
        assert_eq!(
            conversation_context_from_tags(&[CONTEXT_DIRECT_TAG.to_owned()]),
            Some(ConversationKind::Direct)
        );
    }
}
