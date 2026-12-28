// SPDX-License-Identifier: GPL-3.0-only
use super::*;

#[tokio::test]
async fn confirmed_scores_are_observations_until_a_real_correction() {
    let room = "qq:private:742";
    let f = Fixture::with_training(Some(all_permissions(room))).await;
    let s = &f.state;
    for (i, (bias, raw, shown)) in [
        (-12., "那只猫叼着一朵花。", "那只猫叼着一朵花。"),
        (12., "**还剩** `5.4%`。", "还剩 5.4%。"),
    ]
    .into_iter()
    .enumerate()
    {
        let baseline = {
            let mut g = s.inner.lock().await;
            let critic = &mut g.neural_suite.naturalness;
            critic.w2.fill(0.);
            critic.b2 = bias;
            critic.clone()
        };
        f.model.scripted.lock().await.push_back(raw.into());
        let _ = submit(s, dm(742, &format!("第{i}个问题，结果怎么样？"), true)).await;
        let snapshot: Value = serde_json::from_slice(
            &std::fs::read(s.state_dir.join("jarvis-snapshot.json")).unwrap(),
        )
        .unwrap();
        let feedback = &snapshot["outbox"]["rows"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["pending"]["feedback"];
        assert_eq!(feedback["records"][0]["kind"], "observed");
        assert_eq!(feedback["kto_samples"], json!([]));
        assert_eq!(feedback["dpo_pairs"], json!([]));
        delivery::acknowledge(s, headers(), "qq").await;
        let status = api_neural_status(State(s.clone()), headers())
            .await
            .unwrap()
            .0;
        let expected = baseline.assess_text(shown);
        assert_eq!(status["last_naturalness_assessment"], json!(expected));
        assert_eq!(status["last_naturalness"], json!(expected.score));
        {
            let g = s.inner.lock().await;
            assert_eq!(g.room_messages[room].back().unwrap().text, shown);
            let p = &g.neural_suite.pref_buffer;
            assert_eq!(p.records.len(), i * 2 + 1);
            assert_eq!(p.records.back().unwrap().reward, 0.);
            assert_eq!(p.kto_samples.len(), i);
            assert_eq!(g.exportable_preferences().records.len(), i);
        }
        correct(s, room).await;
        let g = s.inner.lock().await;
        let labels = g.exportable_preferences();
        assert_eq!(labels.records.len(), i + 1);
        assert_eq!(labels.kto_samples.len(), i + 1);
        assert!(
            labels
                .kto_samples
                .iter()
                .all(|row| !row.label && row.source == "owner_corrected")
        );
        assert_eq!(labels.records.back().unwrap().response, shown);
        assert_eq!(
            g.neural_suite.naturalness, baseline,
            "纠错不能直接改动在役权重"
        );
    }
    let report = s.consolidate(now_epoch_ms(), false).await.unwrap();
    let module = report
        .modules
        .iter()
        .find(|m| m.module == "neural_naturalness_critic")
        .unwrap();
    assert_eq!(module.samples_used, 2, "只训练已纠正的两条记录");
    assert!(!module.promoted);
}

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

#[tokio::test]
async fn sleep_candidates_survive_restart_without_altering_serving_models() {
    let room = "qq:private:840";
    let f = Fixture::with_training(Some(all_permissions(room))).await;
    let (before, expected) = {
        let mut g = f.state.inner.lock().await;
        let now = now_epoch_ms();
        let sid = SpaceId(room.into());
        g.neural_suite.tool_router.record_distill_sample_in(
            Some(&sid),
            &[0.1; 16],
            "帮我检查下宿主机内存情况",
            Some("inspect_host"),
            now,
        );
        let before = serde_json::to_vec(&g.neural_suite.tool_router.weights).unwrap();
        drop(g);
        let report = api_neural_sleep(State(f.state.clone()), headers())
            .await
            .unwrap()
            .0;
        assert!(
            report["report"]["modules"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["promoted"] == false)
        );
        let g = f.state.inner.lock().await;
        let candidates = g.neural_suite.sleep_candidates.as_ref().unwrap();
        assert!(candidates.router.is_some());
        assert_eq!(
            before,
            serde_json::to_vec(&g.neural_suite.tool_router.weights).unwrap()
        );
        let expected = serde_json::to_vec(candidates).unwrap();
        assert!(!String::from_utf8_lossy(&expected).contains("宿主机内存情况"));
        (before, expected)
    };
    let restored = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    let g = restored.inner.lock().await;
    assert_eq!(
        before,
        serde_json::to_vec(&g.neural_suite.tool_router.weights).unwrap()
    );
    assert_eq!(
        expected,
        serde_json::to_vec(g.neural_suite.sleep_candidates.as_ref().unwrap()).unwrap()
    );
    drop(g);
    std::fs::write(f.state.state_dir.join("jarvis-training.json"), b"{}").unwrap();
    let revoked = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    assert!(
        revoked
            .inner
            .lock()
            .await
            .neural_suite
            .sleep_candidates
            .is_none()
    );
}

#[tokio::test]
async fn http_attempts_and_executed_tools_are_measurements_not_policy_probabilities() {
    let f = Fixture::with_training(Some(all_permissions("qq:private:196"))).await;
    let mut p = dm(196, "帮我看一下 ledger_probe，好吗？", true);
    p["is_owner"] = json!(true);
    let _ = send(&f.state, p).await;
    let evidence = f.state.usage.summary();
    let requests = f.model.requests.lock().await;
    assert_eq!(requests.len(), 3, "{evidence}");
    assert!(requests[2]["messages"].to_string().contains("ledger-call"));
    let totals = &evidence["totals"];
    assert_eq!(totals["attempts"], 3);
    assert_eq!(totals["failed"], 1);
    assert_eq!(totals["input_tokens"], 53);
    assert_eq!(totals["output_tokens"], 7);
    assert_eq!(totals["missing_input"], 1);
    assert_eq!(totals["missing_output"], 1);
    let recent = evidence["recent"].as_array().unwrap();
    assert_eq!(recent[0]["outcome"], "truncated");
    assert_eq!(recent[2]["purpose"], "tool_followup");
    assert_eq!(
        recent
            .iter()
            .map(|r| r["call"].as_u64().unwrap())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        3
    );
    assert!(recent.iter().all(|r| r["turn"] == recent[0]["turn"]));
    assert!(!evidence.to_string().contains("ledger_probe"));
    let g = f.state.inner.lock().await;
    let log = &g.neural_suite.propensity_log;
    assert_eq!(log.records.len(), 1);
    let row = log.records.back().unwrap();
    assert_eq!(row.turn, recent[0]["turn"].as_u64());
    assert!(row.escalated_to_llm && !row.ranking_scores.is_empty());
    assert!(row.action_probs.is_empty() && row.chosen_propensity.is_none());
    assert_eq!(row.chosen_action, "read_notes");
    assert_eq!(row.execution_status.as_deref(), Some("ok"));
    assert!(row.execution_id.is_some());
    assert_eq!(
        row.execution_id.as_deref(),
        g.tool_log
            .iter()
            .find(|r| r.tool == "read_notes" && Some(r.id.as_str()) == row.execution_id.as_deref())
            .map(|x| x.id.as_str())
    );
    assert_eq!(row.observed_reward, Some(1.));
    assert!(log.evaluate_policy(|_, _| 1.).is_none());
}

#[tokio::test]
async fn local_tool_choice_waits_for_its_own_persisted_ticket_receipt() {
    let f = Fixture::with_training(Some(all_permissions(CONSOLE_SPACE_ID))).await;
    let s = &f.state;
    let mut ids = Vec::new();
    for key in ["a", "b"] {
        let call = ToolCallRequest {
            tool: "save_note".into(),
            args: json!({"key":key,"content":"value"}),
        };
        let rec = s
            .execute_tool_call_with_taint(&call, CONSOLE_SPACE_ID, &["search_web".into()], true)
            .await;
        assert_eq!(rec.status, "pending_approval");
        ids.push(rec.id.clone());
        let mut g = s.inner.lock().await;
        let pred = g.neural_suite.bi_router.route(&[0.; 16], "", &[]);
        g.record_tool_choices(
            CONSOLE_SPACE_ID,
            &pred,
            &[0.; 16],
            &[rec],
            &s.usage.turn(),
            now_epoch_ms(),
        );
        let row = g.neural_suite.propensity_log.records.back().unwrap();
        assert!(row.observed_reward.is_none() && !row.escalated_to_llm);
    }
    let _ = storage::approve(State(s.clone()), headers(), AxumPath(ids[0].clone()))
        .await
        .unwrap();
    let g = s.inner.lock().await;
    let rows = &g.neural_suite.propensity_log.records;
    assert_eq!(rows[0].observed_reward, Some(1.));
    assert_eq!(rows[0].execution_status.as_deref(), Some("executed"));
    assert_eq!(rows[1].observed_reward, None);
    assert_eq!(s.usage.summary()["totals"]["attempts"], 0);
}

#[tokio::test]
async fn inventory_only_counts_loaded_networks_and_measured_service_calls() {
    let f = Fixture::new().await;
    let s = &f.state;
    let before = api_neural_status(State(s.clone()), headers())
        .await
        .unwrap()
        .0;
    let _ = send(s, dm(195, "bluebird 这个名字怎么样？", true)).await;
    let status = api_neural_status(State(s.clone()), headers())
        .await
        .unwrap()
        .0;
    let models = status["networks"].as_object().unwrap();
    assert_eq!(status["total_neural_networks"], models.len());
    assert!(!models.contains_key("habit_micro_transformer"));
    assert_eq!(
        status["total_neural_params"],
        models.values().map(|p| p.as_u64().unwrap()).sum::<u64>()
    );
    let activity = &status["activity"];
    let ws = "neural_global_workspace_transformer";
    assert_eq!(before["activity"][ws]["service_calls"], 0);
    assert_eq!(activity[ws]["service_calls"], 1);
    assert_eq!(
        activity[ws]["version"],
        status["suite"]["global_workspace_version"]
    );
    assert_eq!(
        activity[ws]["supervision"],
        "bootstrap_no_live_label_provider"
    );
    assert!(activity[ws]["last_independent_validation_ms"].is_null());
    assert!(activity[ws]["changed_final_action"].is_null());
    assert_eq!(activity["neural_turn_completion_net"]["service_calls"], 1);
    assert_eq!(
        activity["neural_turn_completion_net"]["changed_schedule"],
        0
    );
    assert_eq!(activity["neural_tool_router"]["service_calls"], 0);
    let query = TokenQuery {
        token: None,
        room_id: None,
        after: None,
    };
    let main = api_status(State(s.clone()), headers(), Query(query))
        .await
        .unwrap()
        .0;
    assert_eq!(
        main["total_neural_networks"],
        status["total_neural_networks"]
    );
    assert_eq!(main["total_neural_params"], status["total_neural_params"]);
    assert!(main["jepa"]["last_surprise"].is_null() && main["jepa"]["last_familiarity"].is_null());
}

#[tokio::test]
async fn broken_comparison_never_blocks_or_replaces_the_serving_model() {
    let f = Fixture::new().await;
    let dir = &f.state.state_dir;
    let path = dir.join("jepa-weights.json");
    let current = std::fs::read(&path).unwrap();
    let broken = dir.join("jepa-candidate.json");
    std::fs::write(&broken, b"{").unwrap();
    let s = JarvisAppState::initialize(&config(dir)).unwrap();
    assert!(s.inner.lock().await.candidate_unavailable);
    assert_eq!(
        api_train_jepa(State(s), headers()).await.unwrap_err(),
        StatusCode::CONFLICT
    );
    assert_eq!(std::fs::read(broken).unwrap(), b"{");
    assert_eq!(std::fs::read(path).unwrap(), current);
}

#[tokio::test]
async fn independent_style_readout_only_counts_confirmed_replies_and_never_trains() {
    let room = "qq:private:743";
    let f = Fixture::with_training(Some(all_permissions(room))).await;
    let s = &f.state;
    for (epoch, text, verdict, total) in [
        (33, "街上好冷，咱们回家吧。", "natural", 1),
        (33, "请确认请确认请确认请确认", "unnatural", 2),
        (34, "街上好冷，咱们回家吧。", "natural", 1),
    ] {
        let net = {
            let mut g = s.inner.lock().await;
            let c = &mut g.neural_suite.naturalness;
            c.model_version = epoch;
            c.w1.fill(0.);
            c.w2.fill(0.);
            c.b1.fill(0.);
            c.w1[9] = 40.;
            c.w1[8] = 6.;
            c.w1[7] = 4.;
            c.w1[13] = -35.;
            c.w1[14] = 60.;
            c.w1[15] = -35.;
            c.w2[0] = 1.;
            c.b2 = -50.;
            c.clone()
        };
        let before = api_neural_status(State(s.clone()), headers())
            .await
            .unwrap()
            .0;
        f.model.scripted.lock().await.push_back(text.into());
        let result = submit(
            s,
            dm(743, &format!("第{epoch}组第{total}题，怎么说？"), true),
        )
        .await;
        assert_eq!(result["delivery_pending"], true);
        let waiting = api_neural_status(State(s.clone()), headers())
            .await
            .unwrap()
            .0;
        assert_eq!(
            before["naturalness_comparison"],
            waiting["naturalness_comparison"]
        );
        delivery::acknowledge(s, headers(), "qq").await;
        let status = api_neural_status(State(s.clone()), headers())
            .await
            .unwrap()
            .0;
        assert_eq!(status["last_naturalness"], 0.5);
        assert_eq!(status["last_naturalness_assessment"]["abstained"], true);
        assert_eq!(
            status["naturalness_comparison"],
            json!({
                "version":epoch,"confirmed":total,"serving_decided":0,"comparison_decided":total,"last":verdict
            })
        );
        let g = s.inner.lock().await;
        assert_eq!(g.room_messages[room].back().unwrap().text, text);
        assert_eq!(g.neural_suite.naturalness, net);
        let p = &g.neural_suite.pref_buffer;
        assert_eq!(p.records.back().unwrap().reward, 0.);
        assert!(p.kto_samples.is_empty() && p.dpo_pairs.is_empty());
        assert!(g.exportable_preferences().records.is_empty());
    }
}
