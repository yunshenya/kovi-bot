// SPDX-License-Identifier: GPL-3.0-only
//! 堵住唯一的阻塞线程，在真实的取样和回写之间插入业务操作，不依赖训练快慢。
use super::*;
use std::{future::Future, pin::Pin, sync::mpsc};

fn with_pool(job: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(job);
}

async fn pause<F: Future>(s: &JarvisAppState, job: F) -> (mpsc::Sender<()>, Pin<Box<F>>) {
    let (release, rx) = mpsc::channel();
    let (ready, started) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = ready.send(());
        let _ = rx.recv_timeout(Duration::from_secs(30));
    });
    started.await.unwrap();
    let mut job = Box::pin(job);
    tokio::select! {
        biased;
        _ = &mut job => panic!("未交给阻塞线程执行"),
        _ = tokio::task::yield_now() => {}
    }
    assert_eq!(s.trainer.load()["active"], true);
    assert!(s.inner.try_lock().is_ok(), "训练等待中仍持有业务锁");
    (release, job)
}

const ROOM: &str = "qq:private:571";

async fn with_sample() -> Fixture {
    let f = Fixture::with_training(Some(all_permissions(ROOM))).await;
    f.state
        .inner
        .lock()
        .await
        .neural_suite
        .tool_router
        .record_distill_sample_in(
            Some(&SpaceId(ROOM.into())),
            &[0.1; 16],
            "帮我检查下宿主机内存情况",
            Some("inspect_host"),
            1,
        );
    f
}

#[test]
fn sleep_merges_only_candidates_while_serving_continues() {
    with_pool(async {
        let f = with_sample().await;
        let s = &f.state;
        let (release, job) = pause(s, s.consolidate(23, false)).await;
        let (count, weights) = {
            let mut g = s.inner.try_lock().unwrap();
            g.neural_suite.hopfield.store_memory(
                "room:qq:private:572:test",
                "训练期间的记忆",
                &[0.1; 16],
                0.9,
                17,
            );
            let router = &mut g.neural_suite.tool_router;
            router.total_predictions += 1;
            (router.total_predictions, router.weights.clone())
        };
        assert_eq!(
            submit(s, dm(572, "训练期间的新内容", false)).await["queued"],
            true
        );
        assert_eq!(
            s.fit_open_brain(true).await.unwrap_err(),
            StatusCode::CONFLICT
        );
        drop(release);
        let report = job.await.unwrap();
        assert_eq!(report.cycle_index, 1);
        let g = s.inner.lock().await;
        let live = &g.neural_suite;
        assert_eq!(live.tool_router.weights, weights);
        assert!(
            live.hopfield
                .traces
                .iter()
                .any(|m| m.text == "训练期间的记忆")
        );
        assert_eq!(live.tool_router.total_predictions, count);
        assert_eq!(live.sleep_cycles, report.cycle_index);
        assert_eq!(live.last_sleep_report.as_ref(), Some(&report));
        assert!(live.sleep_candidates.as_ref().unwrap().router.is_some());
        assert!(g.room_messages.contains_key("qq:private:572"));
        assert_eq!(s.trainer.load()["active"], false);
    });
}

#[test]
fn sleep_rejects_changed_model_samples_consent_and_erasure() {
    with_pool(async {
        let f = with_sample().await;
        let s = &f.state;
        assert_eq!(
            submit(s, dm(573, "这个房间随后擦除", false)).await["queued"],
            true
        );
        for change in 1..=4 {
            let (release, job) = pause(s, s.consolidate(24, false)).await;
            {
                let mut g = s.inner.try_lock().unwrap();
                match change {
                    1 => g.neural_suite.naturalness.model_version += 1,
                    2 => {
                        let router = &mut g.neural_suite.tool_router;
                        router.distill_buffer.pop_front().unwrap();
                        router.record_distill_sample_in(
                            Some(&SpaceId(ROOM.into())),
                            &[0.2; 16],
                            "新样本",
                            None,
                            2,
                        );
                        assert_eq!(router.distill_buffer.len(), 1);
                    }
                    3 => {
                        s.purge(&mut g, "qq:private:573").unwrap();
                    }
                    4 => g
                        .agent
                        .cfg
                        .distillation_consent
                        .allowed_online_spaces
                        .clear(),
                    _ => unreachable!(),
                }
            }
            drop(release);
            assert_eq!(
                job.await.unwrap_err(),
                StatusCode::CONFLICT,
                "change {change}"
            );
            assert_eq!(s.trainer.load()["stale_results"], change);
            let g = s.inner.lock().await;
            assert_eq!(g.neural_suite.sleep_cycles, 0);
            assert!(g.neural_suite.sleep_candidates.is_none());
            assert!(g.neural_suite.last_sleep_report.is_none());
        }
    });
}

#[tokio::test]
async fn failed_sleep_publication_restores_last_committed_cycle() {
    let f = with_sample().await;
    let s = &f.state;
    let first = s.consolidate(32, false).await.unwrap();
    let read = || async {
        let g = s.inner.lock().await;
        let live = &g.neural_suite;
        assert_eq!(live.sleep_cycles, 1);
        assert_eq!(live.last_sleep_report.as_ref(), Some(&first));
        serde_json::to_vec(live.sleep_candidates.as_ref().unwrap()).unwrap()
    };
    let before = read().await;
    let blocked = s.state_dir.join("neural-suite.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    assert_eq!(
        s.consolidate(33, false).await.unwrap_err(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(read().await, before);
    std::fs::remove_dir(&blocked).unwrap();
    assert_eq!(s.consolidate(34, false).await.unwrap().cycle_index, 2);
}

#[test]
fn open_adaptation_checks_its_input_before_publishing_candidates() {
    with_pool(async {
        let f = Fixture::new().await;
        let s = &f.state;
        let serving = {
            let mut g = s.inner.lock().await;
            let brain = &mut g.open_brain;
            for i in 1..=24 {
                let mut obs = OpenObservation {
                    environment_id: "test:training".into(),
                    at_ms: i * 10,
                    signals: vec![],
                    ambient_activity: 0.2,
                    actor_count: 2,
                    novelty_hint: 0.2,
                    self_energy: 0.8,
                    urgent_stimulus: false,
                    safety_stop: false,
                    custom_channels: vec![],
                };
                brain.perceive_and_decide(&obs, None);
                obs.at_ms += 5;
                obs.ambient_activity = 0.7;
                assert!(brain.observe_outcome(&obs, OutcomeFeedback::PositiveEngagement));
            }
            (
                brain.jepa.weights().clone(),
                brain.open_action_jepa.weights().clone(),
            )
        };
        let (release, job) = pause(s, s.fit_open_brain(true)).await;
        s.inner.try_lock().unwrap().open_brain.online_transitions[0].at_ms += 1;
        drop(release);
        assert_eq!(job.await.unwrap_err(), StatusCode::CONFLICT);
        assert!(s.inner.lock().await.open_brain.candidate.is_none());
        let report = api_brain_adapt(State(s.clone()), headers())
            .await
            .unwrap()
            .0;
        assert!(!report.adapted);
        assert!(report.report.is_some() && report.open_action_report.is_some());
        let g = s.inner.lock().await;
        assert!(g.open_brain.candidate.is_some() && g.open_brain.open_candidate.is_some());
        assert_eq!(g.open_brain.jepa.weights(), &serving.0);
        assert_eq!(g.open_brain.open_action_jepa.weights(), &serving.1);
    });
}

#[test]
fn social_candidate_rechecks_the_store_before_publication() {
    with_pool(async {
        let f = Fixture::new().await;
        let s = &f.state;
        let (release, job) = pause(s, s.fit_social()).await;
        s.inner.try_lock().unwrap().candidate_unavailable = true;
        drop(release);
        assert_eq!(job.await.unwrap_err(), StatusCode::CONFLICT);
        assert!(s.inner.lock().await.candidate_report.is_none());
        assert!(!s.state_dir.join("jepa-candidate.json").exists());
    });
}

#[test]
fn abandoned_request_keeps_training_slot_until_cpu_finishes() {
    with_pool(async {
        let f = Fixture::new().await;
        let s = &f.state;
        let (release, job) = pause(s, api_train_jepa(State(s.clone()), headers())).await;
        drop(job);
        assert_eq!(s.trainer.load()["active"], true);
        assert_eq!(
            s.fit_open_brain(true).await.unwrap_err(),
            StatusCode::CONFLICT
        );
        drop(release);
        tokio::time::timeout(Duration::from_secs(30), async {
            while s.trainer.load()["active"] == true {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(s.inner.lock().await.candidate_report.is_none());
        assert!(!s.state_dir.join("jepa-candidate.json").exists());
    });
}
