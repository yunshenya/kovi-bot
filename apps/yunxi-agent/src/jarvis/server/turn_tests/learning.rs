// SPDX-License-Identifier: GPL-3.0-only
use super::*;

#[tokio::test]
async fn retraining_writes_only_a_verified_social_candidate() {
    let f = Fixture::new().await;
    let path = f.state.state_dir.join("jepa-weights.json");
    let original = std::fs::read(&path).unwrap();
    let active = f
        .state
        .inner
        .lock()
        .await
        .agent
        .habit_policy
        .model
        .weights()
        .clone();
    let report = api_train_jepa(State(f.state.clone()), headers())
        .await
        .unwrap()
        .0;
    assert!(report.candidate_only);
    assert_eq!(
        report.observation_schema,
        yunxi_runtime::continuous::jepa::ObservationSchema::SocialV2
    );
    assert_eq!(report.train_transitions + report.val_transitions, 240);
    assert_eq!(report.goal_checks, 60);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(
        f.state
            .inner
            .lock()
            .await
            .agent
            .habit_policy
            .model
            .weights(),
        &active
    );
    let state = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    let g = state.inner.lock().await;
    assert_eq!(g.agent.habit_policy.model.weights(), &active);
    assert_eq!(g.candidate_report.as_ref(), Some(&report));
    let blocked = f.state.state_dir.join("jepa-candidate.json.tmp");
    std::fs::create_dir(blocked).unwrap();
    assert!(
        api_train_jepa(State(f.state.clone()), headers())
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[tokio::test]
async fn only_matching_executed_commands_accept_one_new_observation() {
    let f = Fixture::new().await;
    let obs = OpenObservation {
        environment_id: "test:projection".into(),
        at_ms: 10,
        signals: vec![],
        ambient_activity: 0.3,
        actor_count: 2,
        novelty_hint: 0.2,
        self_energy: 0.8,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![],
    };
    let act = |t| {
        api_brain_observe(
            State(f.state.clone()),
            headers(),
            Json(OpenObserveRequest {
                observation: OpenObservation {
                    at_ms: t,
                    ..obs.clone()
                },
                requested_affordance_id: None,
            }),
        )
    };
    let a = act(10).await.unwrap().0;
    let b = act(20).await.unwrap().0;
    let feedback = |id: &str, t, ok| {
        api_brain_feedback(
            State(f.state.clone()),
            headers(),
            Json(OpenFeedbackRequest {
                next_observation: OpenObservation {
                    at_ms: t,
                    ..obs.clone()
                },
                auto_adapt: Some(false),
                decision_id: id.into(),
                execution_succeeded: ok,
                feedback: OutcomeFeedback::PositiveEngagement,
            }),
        )
    };
    for (id, t, ok, recorded) in [
        (&a.decision_id, 30, true, false),
        (&b.decision_id, 20, true, false),
        (&b.decision_id, 31, false, false),
        (&b.decision_id, 32, true, true),
        (&b.decision_id, 33, true, false),
    ] {
        assert_eq!(
            feedback(id, t, ok).await.unwrap().0["recorded_transition"],
            recorded
        );
    }
    let g = f.state.inner.lock().await;
    assert_eq!(g.open_brain.online_transitions.len(), 1);
    assert_eq!(g.open_brain.online_transitions[0].at_ms, 32);
}

#[tokio::test]
async fn workspace_ridge_is_read_only_and_scoped_to_the_broadcast() {
    let f = Fixture::new().await;
    let before = f
        .state
        .inner
        .lock()
        .await
        .neural_suite
        .global_workspace
        .total_broadcasts;
    send(&f.state, dm(839, "最近的蓝天你喜欢吗？", true)).await;
    let g = f.state.inner.lock().await;
    let (broadcast, shadow) = &g.workspace_by_room["qq:private:839"];
    assert_eq!(g.neural_suite.global_workspace.total_broadcasts, before + 1);
    assert_eq!(shadow.neural[0], broadcast.global_valence);
    assert_eq!(shadow.neural[2], broadcast.global_energy);
    assert_eq!(shadow.neural[5], broadcast.initiative_suppression);
    assert!(shadow.ridge.iter().all(|x| x.is_finite()));
    assert_ne!(shadow.neural, shadow.ridge);
    assert!(!shadow.affects_action);
    drop(g);
    for (id, visible) in [(839, true), (840, false)] {
        let query = serde_json::from_value(json!({"room_id":format!("qq:private:{id}")})).unwrap();
        let res = api_status(State(f.state.clone()), headers(), Query(query))
            .await
            .unwrap()
            .0;
        assert_eq!(res["workspace_comparison"].is_object(), visible);
        assert_eq!(res["last_global_workspace"].is_object(), visible);
    }
}
