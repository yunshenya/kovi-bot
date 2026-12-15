// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use decision::Choice;
use yunxi_lab::study::recall::Snapshot;

fn row(root: u32, context: u8, key: u8, value: u8) -> Reading {
    Reading {
        root,
        context,
        key,
        value,
        quality: 0.95,
        age: root,
    }
}

fn fixture() -> Snapshot {
    Snapshot {
        task: 0,
        signals: std::array::from_fn(|i| Reading {
            age: 7 - i as u32,
            ..row(i as u32 + 1, 0, 0, 1)
        }),
        episodes: vec![row(20, 1, 0, 2)],
        links: vec![row(400, 0, 2, 3)],
    }
}

#[test]
fn citations_choose_the_strongest_complete_chain() {
    // Each near miss outranks every valid row. Aggregate votes still support
    // context 1, task 0 -> relay 2 -> action 3.
    let mut s = fixture();
    s.episodes.extend([
        row(21, 2, 0, 2),
        row(22, 1, 3, 2),
        row(23, 1, 0, 1),
        row(24, 1, 0, 2),
        row(25, 1, 0, 2),
    ]);
    s.links.extend([
        row(401, 0, 1, 3),
        row(402, 0, 2, 0),
        row(403, 0, 2, 3),
        row(404, 0, 2, 3),
    ]);
    let t = Trace {
        state: [0., 1., 0., 0.],
        relay: [0., 0.20, 0.80, 0.],
        action: [0.25, 0., 0., 0.75],
        state_weights: vec![0.125; 8],
        episode_weights: vec![0.08, 0.24, 0.21, 0.20, 0.17, 0.10],
        link_weights: vec![0.10, 0.30, 0.25, 0.20, 0.15],
    };
    assert_eq!(
        choose(&s, &t),
        Some(Choice {
            action: 3,
            episode_root: 24,
            link_root: 403
        })
    );
    // The stale scores alone must not authorize either missing transition.
    let mut missing = s.clone();
    missing.episodes.iter_mut().for_each(|r| r.value = 1);
    assert_eq!(choose(&missing, &t), None);
    s.links.iter_mut().for_each(|r| r.value = 0);
    assert_eq!(choose(&s, &t), None);
}

#[test]
fn unanimous_but_unrelated_or_empty_memory_cannot_authorize_action() {
    let model = Model::load().unwrap();
    assert_eq!(learned(&model, &fixture()), Some(3));
    for case in 0..5 {
        let mut s = fixture();
        match case {
            0 => s.episodes[0].context = 0,
            1 => s.episodes[0].key = 1,
            2 => s.links[0].key = 3,
            3 => s.episodes.clear(),
            _ => s.links.clear(),
        }
        if case < 3 {
            assert_eq!(model.infer(&s).action[3], 1.);
        }
        assert_eq!(learned(&model, &s), None);
        assert_eq!(rule(&s, false), None);
        assert_eq!(rule(&s, true), None);
    }
}

#[test]
fn reliability_vote_and_latest_observation_are_distinct_controls() {
    let mut s = fixture();
    s.episodes.push(Reading {
        quality: 0.65,
        ..row(19, 1, 0, 1)
    });
    s.links.push(row(500, 0, 1, 0));
    assert_eq!(rule(&s, false), Some(3));
    assert_eq!(rule(&s, true), Some(0));
}

#[test]
fn first_counts_older_readings_within_each_relation() {
    let s = World::new(17, false).snapshot();
    for k in 0..=3 {
        let kept = first(&s, k);
        assert_eq!(kept.task, s.task);
        assert_eq!(kept.signals, s.signals);
        assert_eq!((kept.episodes.len(), kept.links.len()), (16 * k, 4 * k));
        for (all, subset) in [(&s.episodes, &kept.episodes), (&s.links, &kept.links)] {
            for r in all {
                let older = all
                    .iter()
                    .filter(|p| (p.context, p.key) == (r.context, r.key) && p.age > r.age)
                    .count();
                assert_eq!(subset.contains(r), older < k);
            }
        }
    }
}

#[test]
fn mismatch_cycles_only_values() {
    let mut rows = [
        row(33, 1, 2, 1),
        row(42, 1, 3, 0),
        row(25, 2, 1, 3),
        row(27, 0, 1, 2),
    ];
    rows[2].quality = 0.65;
    let before = rows;
    mismatch(&mut rows);
    for ((r, old), value) in rows.into_iter().zip(before).zip([2, 1, 0, 3]) {
        assert_eq!(r, Reading { value, ..old });
    }
}

#[test]
fn root_ids_do_not_enter_attention_or_votes() {
    let model = Model::load().unwrap();
    let mut s = World::new(31, true).snapshot();
    let before = model.infer(&s);
    for r in s
        .signals
        .iter_mut()
        .chain(&mut s.episodes)
        .chain(&mut s.links)
    {
        r.root ^= 1 << 31;
    }
    let after = model.infer(&s);
    assert_eq!(
        serde_json::to_value(before).unwrap(),
        serde_json::to_value(after).unwrap()
    );
}

#[test]
fn control_branches_use_the_same_world_without_answer_labels() {
    let model = Model::load().unwrap();
    let initial = Model::initial().unwrap();
    let mut saw_wrong_guess = false;
    for seed in 0..4 {
        let w = World::new(seed, false);
        let s = w.snapshot();
        let result = evaluate(seed, "test", &w, &model, &initial);
        let decisions = &result.decisions;
        assert_eq!(decisions["short"].action, Some(s.task));
        saw_wrong_guess |= !decisions["short"].passed;
        for decision in decisions.values() {
            assert_eq!(decision.passed, decision.action.is_some_and(|a| w.judge(a)));
        }
        let t = model.infer(&s);
        assert_eq!(result.evidence, choose(&s, &t));
        assert_eq!(decisions["full"].action, learned(&model, &s));
        assert_eq!(decisions["rule"].action, rule(&s, false));
        assert_eq!(decisions["latest"].action, rule(&s, true));
        assert_eq!(decisions["untrained"].action, learned(&initial, &s));
        assert_eq!(decisions["first"].action, learned(&model, &first(&s, 1)));
        assert_eq!(decisions["two"].action, learned(&model, &first(&s, 2)));

        // Independent copies catch accidental carry-over from a previous arm.
        let mut wrong_episode = s.clone();
        mismatch(&mut wrong_episode.episodes);
        let mut wrong_link = s.clone();
        mismatch(&mut wrong_link.links);
        assert_eq!(
            decisions["wrong_episode"].action,
            learned(&model, &wrong_episode)
        );
        assert_eq!(decisions["wrong_link"].action, learned(&model, &wrong_link));
        wrong_episode.links = wrong_link.links;
        assert_eq!(
            decisions["shuffled"].action,
            learned(&model, &wrong_episode)
        );

        // Counterfactual removals target the proposed path, even on mistakes.
        let mut a = s.clone();
        a.episodes
            .retain(|r| (r.context, r.key) != (best(&t.state), s.task));
        let mut b = s.clone();
        b.links.retain(|r| r.key != best(&t.relay));
        assert_eq!(decisions["revoked_episode"].action, learned(&model, &a));
        assert_eq!(decisions["revoked_link"].action, learned(&model, &b));
        assert_eq!(
            result.removal.episode,
            decisions["revoked_episode"].action.is_none()
        );
        assert_eq!(
            result.removal.link,
            decisions["revoked_link"].action.is_none()
        );
        for name in ["no_episode", "no_link"] {
            assert_eq!(decisions[name].action, None);
        }
        assert!(result.removal.all);
    }
    assert!(saw_wrong_guess);
}
