//! Offline retrieval eval: synthetic fixtures, no real chat data.
//!
//! Compares the lexicographic overlap ranker (`legacy_select_memories`) with
//! semantic MMR (`select_memories`) on labeled pools.

use chrono::{Duration, Utc};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;
use yunxi_core::{
    Memory, MemoryDraft, MemoryId, MemoryKind, MemoryScope, PersonId, RetrievalPolicy,
    eval_selection, legacy_select_memories, query_information, query_is_uninformative,
    select_memories,
};

fn memory(content: &str, importance: u8, days_ago: i64) -> Memory {
    let draft = MemoryDraft::new(
        MemoryScope::Person(PersonId::from_uuid(Uuid::from_u128(7))),
        MemoryKind::Fact,
        content,
        Utc::now() - Duration::days(days_ago),
    )
    .expect("draft")
    .with_importance(importance)
    .expect("importance");
    Memory::from_draft(MemoryId::new(), &draft, Utc::now()).expect("memory")
}

fn ids(memories: &[Memory]) -> HashSet<MemoryId> {
    memories.iter().map(Memory::id).collect()
}

#[test]
fn yidian_regression_old_versus_new() {
    let policy = RetrievalPolicy::semantic_default();
    let hit = memory("那天你差一点没赶上末班地铁", 70, 3);
    let mut pool = vec![hit.clone()];
    for index in 0..40 {
        pool.push(memory(&format!("她随口说了一点日常琐事 {index}"), 40, 1));
    }
    let now = Utc::now();
    let new = select_memories(&pool, "差一点", now, None, &HashMap::new(), &policy);
    let old = legacy_select_memories(&pool, "差一点", now, 32);
    let relevant = ids(&[hit]);
    let new_scores = eval_selection(&new.injected_memories(), &relevant, 5);
    let old_scores = eval_selection(&old, &relevant, 5);
    eprintln!(
        "yidian old injected={} p@5={:.3} recall={:.3} | new injected={} p@5={:.3} recall={:.3} uninf={} q_info={:.3}",
        old_scores.injected,
        old_scores.precision_at_k,
        old_scores.recall,
        new_scores.injected,
        new_scores.precision_at_k,
        new_scores.recall,
        query_is_uninformative("差一点", &policy),
        query_information("差一点"),
    );
    assert!(old_scores.injected >= 20);
    assert_eq!(new_scores.injected, 0);
    assert!(old_scores.precision_at_k <= 0.25);
}

#[test]
fn jazz_question_keeps_the_preference() {
    let policy = RetrievalPolicy::semantic_default();
    let jazz = memory("他喜欢在夜里听爵士乐，尤其是萨克斯", 80, 10);
    let weather = memory("今天下了很大的雨，出门要带伞", 90, 1);
    let food = memory("中午吃了番茄炒蛋", 50, 2);
    let pool = vec![jazz.clone(), weather, food];
    let new = select_memories(
        &pool,
        "你还记得我喜欢爵士吗",
        Utc::now(),
        None,
        &HashMap::new(),
        &policy,
    );
    let old = legacy_select_memories(&pool, "你还记得我喜欢爵士吗", Utc::now(), 32);
    let relevant = ids(&[jazz]);
    let new_scores = eval_selection(&new.injected_memories(), &relevant, 5);
    let old_scores = eval_selection(&old, &relevant, 5);
    eprintln!(
        "jazz old injected={} p@5={:.3} recall={:.3} | new injected={} p@5={:.3} recall={:.3}",
        old_scores.injected,
        old_scores.precision_at_k,
        old_scores.recall,
        new_scores.injected,
        new_scores.precision_at_k,
        new_scores.recall,
    );
    assert!(new_scores.recall > 0.0);
    assert!(new_scores.injected <= 3);
    assert!(new_scores.injected <= old_scores.injected);
}

#[test]
fn paraphrase_needs_embeddings_to_beat_importance() {
    let policy = RetrievalPolicy::semantic_default();
    let quiet = memory("他讨厌吵闹的环境", 40, 20);
    let books = memory("周末常去图书馆看书", 90, 1);
    let pool = vec![quiet.clone(), books];
    let mut semantic = HashMap::new();
    semantic.insert(quiet.id().into_uuid(), 0.82);
    semantic.insert(pool[1].id().into_uuid(), 0.12);
    let new = select_memories(
        &pool,
        "有没有安静一点的地方",
        Utc::now(),
        None,
        &semantic,
        &policy,
    );
    let relevant = ids(&[quiet]);
    let scores = eval_selection(&new.injected_memories(), &relevant, 1);
    eprintln!(
        "paraphrase new injected={} p@1={:.3} recall={:.3}",
        scores.injected, scores.precision_at_k, scores.recall
    );
    assert!(scores.precision_at_k > 0.5);
    assert_eq!(scores.recall, 1.0);
}
