//! 证据可靠度按来源取——生产接线之后的行为测试。
//!
//! 单独一个文件，不再往 `mind/tests.rs` 末尾插：那个文件的收尾结构不确定，
//! 两次都把测试塞进了别的函数体内。

use super::belief::reliability_of;
use super::{
    BeliefNature, BeliefOperation, BeliefSource, BeliefUpdateProposal, EvidenceKind,
    EvidencePolarity, EvidenceRef, MindScope,
};

/// **来源决定可靠度，而且真的改变修订幅度。**
#[test]
fn evidence_reliability_follows_the_source_and_moves_the_revision() {
    let ladder = [
        BeliefSource::Seed,
        BeliefSource::Conversation,
        BeliefSource::ToolResult,
        BeliefSource::Experience,
        BeliefSource::Reflection,
        BeliefSource::Inference,
    ];
    let values = ladder.map(reliability_of);
    for pair in values.windows(2) {
        assert!(pair[0] > pair[1], "来源次序必须严格递减：{values:?}");
    }
    assert!(values[values.len() - 1] > 0.0, "再软的证据也不是零");
    assert_eq!(
        reliability_of(BeliefSource::Reflection),
        values[4],
        "同一种来源永远同一个数"
    );

    let now = chrono::Utc::now();
    let max_delta = 0.2;
    let proposal = |source: BeliefSource| BeliefUpdateProposal {
        operation: BeliefOperation::Reinforce,
        belief_id: None,
        expected_version: None,
        scope: MindScope::Global,
        proposition: "诚实比迎合更重要".to_owned(),
        confidence_delta: 0.2,
        stability_delta: 0.0,
        source,
        evidence_refs: vec![
            EvidenceRef::new(
                EvidenceKind::Event(crate::EventId::new()),
                EvidencePolarity::Supports,
                reliability_of(source),
                now,
            )
            .expect("valid evidence"),
        ],
        valid_until: None,
        nature: BeliefNature::Stance,
    };
    let (from_user, _) = crate::memory::consolidation::stance_deltas(
        &proposal(BeliefSource::Conversation),
        BeliefNature::Stance,
        max_delta,
        0,
        now,
    );
    let (from_model, _) = crate::memory::consolidation::stance_deltas(
        &proposal(BeliefSource::Inference),
        BeliefNature::Stance,
        max_delta,
        0,
        now,
    );
    assert!(
        from_user > from_model * 2.0,
        "用户明说该比模型推断推得远得多：{from_user} vs {from_model}"
    );
}
