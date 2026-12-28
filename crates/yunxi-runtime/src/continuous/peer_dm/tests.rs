// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use crate::continuous::{
    ArbitrationConfig, ArbitrationDecision, AuditSampler, EscalationReason, GlobalSelfState,
    HabitAction, arbitrate,
};
use yunxi_contracts::identity::{Principal, PrincipalId, RelationshipStore, Space, SpaceId};

fn room() -> SpaceRuntimeState {
    let mut st = SpaceRuntimeState::new(Space {
        id: SpaceId("qq:private:test".into()),
        kind: SpaceKind::DirectMessage,
        platform: PlatformKind::Qq,
        external_key: "test".into(),
        member_count: None,
        quiet_hours: None,
    });
    st.note_peer(Principal {
        id: PrincipalId("peer".into()),
        role: PrincipalRole::Peer,
        callable_name: "小橘".into(),
        bindings: vec![],
    });
    st
}

fn message(st: &mut SpaceRuntimeState, text: &str, me: bool, ms: i64) {
    st.push_line("同名".into(), me, text.into(), ms);
    if !me {
        st.recent_lines.back_mut().unwrap().speaker_id = Some(PrincipalId("peer".into()));
    }
}

#[test]
fn uncertain_silence_and_unfamiliar_context_reach_the_arbiter() {
    let cfg = ArbitrationConfig::default();
    let mut sampler = AuditSampler::new(317);
    for (logits, familiarity) in [([1., -4., 0.85], 1.), ([4., -4., -4.], 0.2)] {
        let out = PrivateTurn::decision(logits, familiarity, 3);
        assert_eq!(out.top_action().0, HabitAction::Silent);
        assert!(out.normalized_entropy() < cfg.max_normalized_entropy);
        assert!(matches!(
            arbitrate(out, &cfg, &mut sampler),
            ArbitrationDecision::Escalate {
                reason: EscalationReason::Rule2UncertainOrOod { .. },
                ..
            }
        ));
    }
    let confident = PrivateTurn::decision([4., -4., -4.], 1., 3);
    assert!(matches!(
        arbitrate(confident, &cfg, &mut sampler),
        ArbitrationDecision::Autonomous {
            action: HabitAction::Silent,
            ..
        }
    ));
}

#[test]
fn same_messages_and_clock_depend_on_the_order_of_confirmed_turns() {
    let decide = |first: &str, second: &str| {
        let mut st = room();
        message(&mut st, "刚到家", false, 0);
        message(&mut st, first, true, 2_000);
        message(&mut st, "今天过得好快", false, 4_000);
        message(&mut st, second, true, 6_000);
        st.advance_watermark();
        message(&mut st, "嗯嗯", false, 7_000);
        let features = HabitFeatures::extract(
            &st,
            &GlobalSelfState::new(0),
            &RelationshipStore::default(),
            9_000,
            &[],
        );
        let out = PrivateTurn::read(&st)
            .unwrap()
            .evaluate(&features, 9_000)
            .unwrap();
        assert_eq!(&out.probs[2..5], &[0.; 3]);
        assert!(out.familiarity > 0.45, "{out:?}");
        out.top_action().0
    };
    let question = "想听听后来的故事吗？";
    let statement = "那我先去休息啦。";
    assert_eq!(
        decide(statement, question),
        HabitAction::NeedSpeakOrUnderstand
    );
    assert_eq!(decide(question, statement), HabitAction::Silent);
}

#[test]
fn the_same_parting_depends_on_previous_speech_not_privilege() {
    let ask = HabitAction::NeedSpeakOrUnderstand;
    let quiet = HabitAction::Silent;
    for (previous, extra, tail, expected) in [
        ("我正好也刚回家。", None, "晚安", ask),
        ("好，晚安呀。", None, "晚安", quiet),
        ("好，晚安呀。", Some("窗户记得关一下哦。"), "晚安", quiet),
        ("晚安，这回我真的不再回啦。", None, "晚安～", quiet),
        ("晚安，这回我真的不再回啦。", None, "你怎么还在回我？", ask),
        (
            "晚安，这回我真的不再回啦。",
            None,
            "明天七点能叫我吗？",
            ask,
        ),
    ] {
        let mut st = room();
        message(&mut st, "今天有点累", false, 100);
        message(&mut st, previous, true, 2_300);
        if let Some(extra) = extra {
            message(&mut st, extra, true, 3_500);
        }
        st.advance_watermark();
        message(&mut st, tail, false, 6_100);
        let decide = |st: &SpaceRuntimeState| {
            let f = HabitFeatures::extract(
                st,
                &GlobalSelfState::new(0),
                &RelationshipStore::default(),
                8_100,
                &[],
            );
            let out = PrivateTurn::read(st).unwrap().evaluate(&f, 8_100).unwrap();
            assert_eq!(out.top_action().0, expected, "{previous} / {tail} {out:?}");
            assert!(out.familiarity > 0.45, "{out:?}");
            out.probs
        };
        let friend = decide(&st);
        st.last_actor.as_mut().unwrap().role = PrincipalRole::Owner;
        assert_eq!(friend, decide(&st));
    }
}

#[test]
fn model_context_stops_before_another_identity_and_its_reply() {
    let mut st = room();
    message(&mut st, "你好呀", false, 0);
    st.recent_lines.back_mut().unwrap().speaker_id = Some(PrincipalId("another".into()));
    message(&mut st, "要一起去吗？", true, 1_000);
    st.advance_watermark();
    message(&mut st, "嗯嗯", false, 1_500);
    let peer = PrivateTurn::read(&st).unwrap();
    assert!(!peer.answered_since(0));
    let rows = peer.history();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].text, rows[0].gap_ms), ("嗯嗯", 0));
    st.recent_lines[0].speaker_id = None;
    assert_eq!(PrivateTurn::read(&st).unwrap().history().len(), 1);
    for i in 0..10 {
        message(&mut st, &i.to_string(), false, 2_000 + 100 * i);
    }
    let rows = PrivateTurn::read(&st).unwrap().history();
    assert_eq!(rows.len(), 8);
    assert_eq!(
        (rows[0].text, rows[0].gap_ms, rows[7].gap_ms),
        ("2", 0, 100)
    );
    st.space.platform = PlatformKind::LocalCli;
    assert!(PrivateTurn::read(&st).is_none());
    st.space.platform = PlatformKind::Qq;
    st.space.kind = SpaceKind::Group;
    assert!(PrivateTurn::read(&st).is_none());
    st.space.kind = SpaceKind::DirectMessage;
    st.last_actor.as_mut().unwrap().role = PrincipalRole::Owner;
    assert!(PrivateTurn::read(&st).is_some());
    st.last_actor.as_mut().unwrap().role = PrincipalRole::Admin;
    assert!(PrivateTurn::read(&st).is_none());
    st.last_actor.as_mut().unwrap().role = PrincipalRole::Peer;
    st.advance_watermark();
    assert!(PrivateTurn::read(&st).is_none());
}
