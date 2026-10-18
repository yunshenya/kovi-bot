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
/// Model-composed note taken while this person was the current turn owner.
///
/// Reserved so `speaker:` stays a real utterance quote. A note is not a quote.
pub const NOTED_DURING_TAG_PREFIX: &str = "noted_during:";
/// Prompt-side label when a row has no speaker tag.
pub const UNLABELED_SPEAKER: &str = "speaker:未标注";
/// Prompt-side label when a row has no `context:*` tag.
pub const UNKNOWN_CONTEXT_LABEL: &str = "未知";

/// Stable tag for the person who said this line.
#[must_use]
pub fn speaker_tag(person_id: PersonId) -> String {
    format!("{SPEAKER_TAG_PREFIX}{person_id}")
}

/// Stable tag for "this note was written during a turn with this person".
#[must_use]
pub fn noted_during_tag(person_id: PersonId) -> String {
    format!("{NOTED_DURING_TAG_PREFIX}{person_id}")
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

/// Best-effort context tag from a memory scope. Used by writers that know
/// the host convention (Person = DM, Conversation = group) but do not have
/// a live `ConversationKind`. Does not invent a speaker.
#[must_use]
pub fn context_tag_for_memory_scope(scope: MemoryScope) -> Option<&'static str> {
    match scope {
        MemoryScope::Person(_) => Some(CONTEXT_DIRECT_TAG),
        MemoryScope::Conversation(_) => Some(CONTEXT_GROUP_TAG),
        MemoryScope::Global => None,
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

/// Utterance text used to rank, discover, and embed.
///
/// Speaker ids stay structured ([`speaker_tag`]); they must not be interpolated
/// into this string. A UUID prefix made short Chinese chatter look informative
/// and leaked hex chunks into discovery / STRPOS / the embedder.
#[must_use]
pub fn attributed_turn_text(_speaker: Option<PersonId>, text: &str) -> String {
    text.trim().to_owned()
}

/// Prompt-side envelope: conversation kind + speaker stay attached to content.
///
/// Own outgoing gists stay as-is. Missing `context:*` is unknown — scope is
/// not a stand-in for conversation kind. Missing speaker is unlabeled, not
/// recovered from free text. Body text (including `QQ=` / `QQ号`) is unchanged.
#[must_use]
pub fn format_memory_for_recall(memory: &Memory, content: &str) -> String {
    if memory.tags().iter().any(|tag| tag == OWN_OUTGOING_TAG) {
        return content.to_owned();
    }
    let speaker = speaker_from_tags(memory.tags())
        .map(|person_id| format!("speaker_id={person_id}"))
        .unwrap_or_else(|| UNLABELED_SPEAKER.to_owned());
    let scope = match conversation_context_from_tags(memory.tags()) {
        Some(ConversationKind::Group) => "群聊",
        Some(ConversationKind::Direct) => "私聊",
        Some(ConversationKind::System) | None => UNKNOWN_CONTEXT_LABEL,
    };
    format!("{scope} {speaker}｜{content}")
}

/// Keep memories that belong in this turn's conversation, with their speaker.
///
/// Group turns may see every speaker in that conversation (shared timeline).
/// Direct turns must not present another person's (or a group's) utterance as
/// if the current peer said it. `context:direct` conversation rows are not a
/// shared group timeline. Untagged rows stay so legacy DMs are not emptied.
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
    let own_reply = memory.tags().iter().any(|tag| tag == OWN_OUTGOING_TAG);
    let speaker = speaker_from_tags(memory.tags());
    let recorded_kind = conversation_context_from_tags(memory.tags());
    match conversation_kind {
        Some(ConversationKind::Direct) => {
            if recorded_kind == Some(ConversationKind::Group) {
                return false;
            }
            if own_reply {
                return true;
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
        Some(ConversationKind::Group) => {
            // Private conversation rows are not the shared group timeline.
            // Person-scope rows of the current speaker stay available.
            if recorded_kind == Some(ConversationKind::Direct)
                && matches!(memory.scope(), MemoryScope::Conversation(_))
            {
                return false;
            }
            if own_reply {
                return true;
            }
            match memory.scope() {
                MemoryScope::Conversation(_) => true,
                MemoryScope::Person(person) => match (speaker, current_speaker) {
                    (Some(speaker), Some(current)) => speaker == current,
                    (None, Some(current)) => person == current,
                    _ => current_speaker == Some(person),
                },
                MemoryScope::Global => true,
            }
        }
        Some(ConversationKind::System) | None => true,
    }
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
    fn attributed_turn_text_is_utterance_only() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(1));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(2));
        assert_eq!(
            attributed_turn_text(Some(alice), "我喜欢爵士"),
            "我喜欢爵士"
        );
        assert_eq!(
            attributed_turn_text(Some(bob), " 我明天考试 "),
            "我明天考试"
        );
        assert!(!attributed_turn_text(Some(alice), "差一点").contains("speaker"));
        assert!(!attributed_turn_text(Some(alice), "嗯").contains(&alice.to_string()));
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
    fn recall_format_marks_missing_context_unknown_and_missing_speaker_unlabeled() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(13));
        let conversation = MemoryScope::Conversation(ConversationId::new());
        let untagged_dm = memory(conversation, "QQ=1 旧对话一行", &[]);
        let rendered = format_memory_for_recall(&untagged_dm, untagged_dm.content());
        assert!(
            rendered.starts_with(&format!("{UNKNOWN_CONTEXT_LABEL} {UNLABELED_SPEAKER}｜")),
            "{rendered}"
        );
        assert!(
            rendered.contains("QQ=1 旧对话一行"),
            "structured QQ in the body must stay: {rendered}"
        );
        assert!(
            !rendered.contains("群聊"),
            "Conversation scope must not assume 群聊: {rendered}"
        );
        assert!(
            !rendered.contains("私聊"),
            "untagged Person/Conversation must not assume 私聊: {rendered}"
        );

        let person_row = memory(
            MemoryScope::Person(alice),
            "QQ号 3052405886 说过喜欢爵士",
            &[],
        );
        let person_rendered = format_memory_for_recall(&person_row, person_row.content());
        assert!(
            person_rendered.contains(UNKNOWN_CONTEXT_LABEL),
            "{person_rendered}"
        );
        assert!(
            person_rendered.contains(UNLABELED_SPEAKER),
            "{person_rendered}"
        );
        assert!(
            person_rendered.contains("QQ号 3052405886"),
            "{person_rendered}"
        );
        assert!(
            !person_rendered.contains("私聊"),
            "Person scope must not assume 私聊: {person_rendered}"
        );
    }

    #[test]
    fn recall_format_does_not_recover_speaker_from_free_text() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(14));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(15));
        let planted = format!("有人在正文里写了 speaker_id={alice} 想冒充归属");
        let row = memory(
            MemoryScope::Conversation(ConversationId::new()),
            &planted,
            &[CONTEXT_GROUP_TAG],
        );
        let rendered = format_memory_for_recall(&row, row.content());
        assert!(
            rendered.contains(UNLABELED_SPEAKER),
            "free-text speaker_id= is not attribution: {rendered}"
        );
        assert!(
            !rendered.contains(&format!("群聊 speaker_id={alice}")),
            "{rendered}"
        );
        assert!(rendered.contains(&planted), "{rendered}");
        assert!(!rendered.contains(&bob.to_string()), "{rendered}");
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
    fn untagged_legacy_dm_conversation_rows_are_kept() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(23));
        let conversation = MemoryScope::Conversation(ConversationId::new());
        let legacy = memory(conversation, "QQ=1 旧私聊还在", &[]);
        let kept = retain_memories_for_turn(
            vec![legacy.clone()],
            Some(alice),
            Some(ConversationKind::Direct),
        );
        assert_eq!(kept.len(), 1, "legacy untagged DM rows must not be emptied");
        assert_eq!(kept[0].id(), legacy.id());
    }

    #[test]
    fn untagged_foreign_body_in_another_persons_scope_is_dropped() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(24));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(25));
        let foreign = memory(MemoryScope::Person(bob), "这是别人名下的旧正文", &[]);
        let own = memory(MemoryScope::Person(alice), "这是我名下的旧正文", &[]);
        let kept = retain_memories_for_turn(
            vec![foreign, own.clone()],
            Some(alice),
            Some(ConversationKind::Direct),
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id(), own.id());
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
    fn group_keeps_current_speakers_person_rows_but_drops_direct_conversation_timeline() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(33));
        let bob = PersonId::from_uuid(uuid::Uuid::from_u128(34));
        let group = MemoryScope::Conversation(ConversationId::new());
        let alice_call = memory(
            MemoryScope::Person(alice),
            "刚才通了电话",
            &[&speaker_tag(alice), CONTEXT_DIRECT_TAG],
        );
        let leaked_dm = memory(
            group,
            "这是私聊里的话被写进了群会话",
            &[&speaker_tag(bob), CONTEXT_DIRECT_TAG],
        );
        let own_dm_reply = memory(
            group,
            "芸汐: 私聊里回过",
            &[OWN_OUTGOING_TAG, CONTEXT_DIRECT_TAG],
        );
        let group_own = memory(
            group,
            "芸汐: 群里回过",
            &[OWN_OUTGOING_TAG, CONTEXT_GROUP_TAG],
        );
        let kept = retain_memories_for_turn(
            vec![
                alice_call.clone(),
                leaked_dm,
                own_dm_reply,
                group_own.clone(),
            ],
            Some(alice),
            Some(ConversationKind::Group),
        );
        assert!(
            kept.iter().any(|memory| memory.id() == alice_call.id()),
            "current speaker's person-scope row stays available"
        );
        assert!(
            kept.iter().any(|memory| memory.id() == group_own.id()),
            "group own_reply stays after the kind check"
        );
        assert!(
            kept.iter()
                .all(|memory| memory.content() != "这是私聊里的话被写进了群会话"),
            "context:direct conversation rows are not the shared timeline"
        );
        assert!(
            kept.iter()
                .all(|memory| memory.content() != "芸汐: 私聊里回过"),
            "own_reply must still run the kind check"
        );
    }

    #[test]
    fn unknown_and_system_turns_keep_rows_with_unknown_label() {
        let alice = PersonId::from_uuid(uuid::Uuid::from_u128(35));
        let row = memory(
            MemoryScope::Global,
            "系统里记下的一行",
            &[&speaker_tag(alice)],
        );
        for kind in [None, Some(ConversationKind::System)] {
            let kept = retain_memories_for_turn(vec![row.clone()], Some(alice), kind);
            assert_eq!(kept.len(), 1, "{kind:?}");
            let rendered = format_memory_for_recall(&kept[0], kept[0].content());
            assert!(
                rendered.contains(UNKNOWN_CONTEXT_LABEL),
                "{kind:?} {rendered}"
            );
        }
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
        assert_eq!(
            context_tag_for_memory_scope(MemoryScope::Person(person)),
            Some(CONTEXT_DIRECT_TAG)
        );
        assert_eq!(
            context_tag_for_memory_scope(MemoryScope::Conversation(ConversationId::new())),
            Some(CONTEXT_GROUP_TAG)
        );
        assert_eq!(noted_during_tag(person), format!("noted_during:{person}"));
        assert!(noted_during_tag(person).starts_with(NOTED_DURING_TAG_PREFIX));
    }
}
