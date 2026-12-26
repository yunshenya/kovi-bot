// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use yunxi_runtime::continuous::HabitAction;

fn group(id: u64, text: &str, members: u32) -> Value {
    json!({"user_id":51,"sender_name":"小蓝","message_type":"group","group_id":id,"member_count":members,"plain":text,"settle":false})
}

fn features(g: &JarvisInner, room: u64, now: i64) -> HabitFeatures {
    HabitFeatures::extract(
        &g.agent.spaces[&SpaceId(format!("qq:group:{room}"))],
        &g.agent.self_state,
        &g.agent.relationships,
        now,
        g.agent.habit_policy.affinity_cues(),
    )
}

#[tokio::test]
async fn only_explicit_requests_cancel_or_suppress_contact() {
    let f = Fixture::new().await;
    let keep = [
        "项目延期了",
        "我不打算去了",
        "今天不回家了",
        "我打算辞职了",
        "项目延期了怎么办？",
        "晚安",
        "我说的不是别回我",
        "你是说别回我吗？",
        "她说“别回我”",
        "明天不要回家",
        "他说，不用回",
        "朋友告诉我，先别回我。",
        "同事说，别回我，谢谢。",
        "别回我，还是回我一下",
        "别回我，我在开会吗？",
        "不用回复了，这话是什么意思？",
        "其实我说的是“别回我，谢谢”",
    ];
    let pause = [
        "别回我",
        "先别回复了",
        "晚安，不用回啦",
        "我睡了不用回",
        "please don't reply to this",
        "先去忙了，这条不用回",
        "别再发消息了",
        "别回我，我开会呢",
        "请不要回复这条消息，谢谢",
        "不用回复了，谢谢。",
        "这条不用回。我先睡了，晚安。",
        "不要再给我发消息了，我正在开车。",
        "Please don't reply, thanks!",
    ];
    for (n, (text, stop)) in keep
        .into_iter()
        .map(|s| (s, false))
        .chain(pause.into_iter().map(|s| (s, true)))
        .enumerate()
    {
        let id = 7200 + n as u64;
        let mut p = dm(id, text, false);
        p["is_owner"] = json!(true);
        submit(&f.state, p).await;
        let g = f.state.inner.lock().await;
        let rid = format!("qq:private:{id}");
        let st = &g.agent.spaces[&SpaceId(rid.clone())];
        assert_eq!(st.pending_due_at_ms.is_none(), stop, "排期 {text}");
        assert_eq!(st.unread_lines().is_empty(), stop, "水位 {text}");
        let mute = g.neural_suite.initiative.rooms[&rid].suppressed_until_ms;
        assert_eq!(
            mute,
            if stop {
                st.recent_lines.back().unwrap().occurred_at_ms + 4 * 3_600_000
            } else {
                0
            },
            "主动联系 {text}"
        );
    }
}

#[tokio::test]
async fn group_actions_require_evidence_and_fragments_expire() {
    let f = Fixture::new().await;
    for (i, t) in [
        "我今天考试通过了！",
        "我这两天胃疼好难受",
        "我有个事想问一下，",
    ]
    .into_iter()
    .enumerate()
    {
        submit(&f.state, group(7111 + i as u64, t, 30)).await;
    }
    let mut g = f.state.inner.lock().await;
    let frag = SpaceId("qq:group:7113".into());
    let now = g.agent.spaces[&frag]
        .recent_lines
        .back()
        .unwrap()
        .occurred_at_ms;
    let a = features(&g, 7111, now);
    let b = features(&g, 7112, now);
    let c = features(&g, 7113, now);
    assert_eq!(
        [a.dense_vector[8], b.dense_vector[8], c.dense_vector[9]],
        [1., -1., 1.]
    );
    let first = g
        .agent
        .spaces
        .values()
        .filter_map(|s| s.pending_due_at_ms)
        .max()
        .unwrap();
    let batch = f.state.prepare_batch(&mut g, first);
    assert!(batch.turns.is_empty(), "普通群聊不应强行升级");
    assert!(
        batch.receipts["qq:group:7111"]
            .reaction
            .as_deref()
            .unwrap()
            .contains('👏')
    );
    assert!(batch.receipts["qq:group:7112"].reaction.is_none());
    assert!(batch.receipts["qq:group:7113"].reaction.is_none());
    assert!(g.agent.spaces[&frag].pending_due_at_ms.is_some());
    let late = f.state.prepare_batch(&mut g, now + 17_999);
    assert!(late.turns.is_empty());
    assert_eq!(g.agent.spaces[&frag].pending_due_at_ms, Some(now + 18_000));
    let _ = f.state.prepare_batch(&mut g, now + 18_000);
    assert!(g.agent.spaces[&frag].pending_due_at_ms.is_none());
}

#[tokio::test]
async fn no_generic_reaction_or_group_size_cliff() {
    let f = Fixture::new().await;
    for (n, t) in [
        "怎么回事？",
        "怎么回事？",
        "听说他通关了",
        "我没通关了",
        "我妈住院了但我考试通过了",
        "他说“通关了”",
        "今天风好大",
    ]
    .into_iter()
    .enumerate()
    {
        submit(&f.state, group(7130 + n as u64, t, 49 + n as u32)).await;
    }
    submit(&f.state, group(7137, "通关了", 30)).await;
    submit(&f.state, group(7137, "后来又出问题了", 30)).await;
    let g = f.state.inner.lock().await;
    let now = g.clock(now_epoch_ms());
    let mut last = None;
    for room in 7130..=7137 {
        let feat = features(&g, room, now);
        assert!(!feat.window_has_reactable_cheer);
        let a = &g.agent;
        let out = a.habit_policy.evaluate(
            &feat,
            &a.spaces[&SpaceId(format!("qq:group:{room}"))],
            &a.self_state,
            &a.relationships,
            now,
        );
        if !feat.window_has_question && feat.dense_vector[8] == 0. {
            assert_eq!(out.probs[HabitAction::React.index()], 0., "{room}");
        }
        assert_ne!(out.top_action().0, HabitAction::React);
        if room <= 7131 {
            assert_eq!(out.top_action().0, HabitAction::NeedSpeakOrUnderstand);
            if let Some(prev) = last {
                let diff: f32 = feat.dense_vector[1] - prev;
                assert!(diff > 0. && diff < 0.02, "{diff}");
            }
            last = Some(feat.dense_vector[1]);
        }
    }
}

#[tokio::test]
async fn sequence_and_crowd_use_stable_speakers() {
    let f = Fixture::new().await;
    for (id, name, text) in [
        (51, "小蓝", "第一句话"),
        (52, "小蓝", "第二句话"),
        (52, "小青", "我改了昵称"),
    ] {
        let mut p = group(7150, text, 30);
        p["user_id"] = json!(id);
        p["sender_name"] = json!(name);
        submit(&f.state, p).await;
    }
    let g = f.state.inner.lock().await;
    let feat = features(&g, 7150, g.clock(now_epoch_ms()));
    assert_eq!(feat.crowd.unique_speakers_recent, 2);
    let ids: Vec<_> = feat.turn_sequence.iter().map(|r| (r[2], r[3])).collect();
    assert_eq!(ids, [(0., 0.), (0., 1.), (1., 1.)]);
}

#[tokio::test]
async fn synthetic_social_rows_use_runtime_extractor() {
    let f = Fixture::new().await;
    for (i, t) in ["哈哈", "嗯", "哈哈哈", "666", "哈哈", "嗯"]
        .into_iter()
        .enumerate()
    {
        let mut p = group(7199, t, 30);
        p["user_id"] = json!(100 + i);
        submit(&f.state, p).await;
    }
    let sample = generate_social_crowd_transitions(8, 1);
    let g = f.state.inner.lock().await;
    let features = features(&g, 7199, g.clock(now_epoch_ms()));
    assert_eq!(features.dense_vector[..11], sample[0].obs_t[..11]);
    assert_eq!(features.dense_vector[15], sample[0].obs_t[15]);
    assert_eq!(sample[6].obs_t[8], -1.);
    assert_eq!(sample[3].obs_t[9], 1.);
}

#[tokio::test]
async fn sampled_business_commits_before_bounded_anonymous_review() {
    let f = Fixture::with_training(Some(all_permissions("qq:group:7160"))).await;
    let s = &f.state;
    let sid = SpaceId("qq:group:7160".into());
    s.inner.lock().await.agent.cfg.arbitration.audit_sample_rate = 1.;
    submit(s, group(7160, "我今天考试通过了！", 30)).await;
    let (before, at) = {
        let mut g = s.inner.lock().await;
        let at = g.agent.spaces[&sid].pending_due_at_ms.unwrap();
        let batch = s.prepare_batch(&mut g, at);
        assert!(batch.turns.is_empty());
        assert!(batch.receipts[&sid.0].reaction.is_some());
        assert_eq!(g.agent.audit_stats.total_samples, 0);
        (g.agent.export_snapshot(at), at)
    };
    async fn join(s: &JarvisAppState) {
        tokio::time::timeout(Duration::from_secs(10), s.audit_budget.lock())
            .await
            .map(drop)
            .unwrap();
    }
    join(s).await;
    let mut after = s.inner.lock().await.agent.export_snapshot(at);
    assert_eq!(after.audit_stats.disagreements, 1);
    after.audit_stats = Default::default();
    assert_eq!(before, after);
    let v = f.model.requests.lock().await[0].clone();
    assert!(
        v["tools"].is_null() && !v.to_string().contains("考试") && !v.to_string().contains(&sid.0)
    );
    assert_eq!(
        serde_json::from_str::<Vec<f32>>(v["messages"][1]["content"].as_str().unwrap())
            .unwrap()
            .len(),
        16
    );
    assert_eq!(s.usage.summary()["by_purpose"]["audit"]["attempts"], 1);
    for _ in 0..=audit::LIMIT {
        {
            let g = s.inner.lock().await;
            let row = &g.agent.audit_log[0];
            s.submit_audit(
                &g,
                yunxi_runtime::continuous::PendingAuditContext {
                    space_id: sid.clone(),
                    at_ms: at,
                    feature_vector: row.feature_vector,
                    proposed_action: row.habit_action,
                    habit_confidence: row.habit_confidence,
                    habit_familiarity: row.habit_familiarity,
                },
            );
        }
        join(s).await;
    }
    assert_eq!(f.model.requests.lock().await.len(), audit::LIMIT);
    assert_eq!(s.inner.lock().await.agent.metrics.thoughts_run, 0);
}
