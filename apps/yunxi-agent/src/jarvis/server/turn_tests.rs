// SPDX-License-Identifier: GPL-3.0-only
//! 跨层回归。真实调度器、存储和 OneBot 适配器，只有模型走本地回环。
use super::*;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Notify;

fn headers() -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert("authorization", "Bearer local-turn-tests".parse().unwrap());
    map
}

#[derive(Default)]
struct MockModel {
    pause: AtomicU64,
    started: Notify,
    release: Notify,
    requests: Mutex<Vec<Value>>,
    scripted: Mutex<VecDeque<String>>,
    responses: Mutex<VecDeque<(StatusCode, Value)>>,
}

struct Fixture {
    state: JarvisAppState,
    model: Arc<MockModel>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
        std::fs::remove_dir_all(self.state.state_dir.as_ref()).expect("remove test state");
    }
}

impl Fixture {
    async fn new() -> Self {
        Self::with_training(None).await
    }

    async fn with_training(policy: Option<Value>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        static INITIAL: OnceLock<Vec<u8>> = OnceLock::new();
        let dir = std::env::temp_dir().join(format!(
            "yunxi-turn-{}-{}-{}",
            std::process::id(),
            now_epoch_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        if let Some(policy) = policy {
            std::fs::write(
                dir.join("jarvis-training.json"),
                serde_json::to_vec(&policy).unwrap(),
            )
            .unwrap();
        }
        // 共享一次纯合成初始化的权重字节，每个用例独立反序列化，避免共享可变模型。
        let baseline =
            INITIAL.get_or_init(|| serde_json::to_vec(&NeuralBrainSuite::default()).unwrap());
        std::fs::write(dir.join("neural-suite.json"), baseline).unwrap();
        let mut state = JarvisAppState::initialize(&config(&dir)).unwrap();
        let model = Arc::new(MockModel::default());
        let shared = model.clone();
        let app = Router::new().route(
            "/completion",
            post(move |Json(body): Json<Value>| {
                let m = shared.clone();
                async move {
                    let query = body["messages"].to_string();
                    m.requests.lock().await.push(body);
                    if m.pause.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_ok()
                        || (query.contains("超时后不要重做") && query.contains("note-mock-id")) {
                        m.started.notify_one();
                        m.release.notified().await;
                    }
                    let scripted_response = m.responses.lock().await.pop_front();
                    if let Some((status, value)) = scripted_response {
                        // 给毫秒级重试时长一个非零的观测值。
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        return (status, Json(value)).into_response();
                    }
                    if let Some(text) = m.scripted.lock().await.pop_front() {
                        return Json(json!({"choices":[{"message":{"role":"assistant","content":text},"finish_reason":"stop"}]})).into_response();
                    }
                    if query.contains("摄像头画面刚出现明显变化"){
                        m.started.notify_one();
                        m.release.notified().await;
                    }
                    if query.contains("只读复评") {
                        return Json(json!({"choices":[{"message":{"role":"assistant","content":"need_speak_or_understand"},"finish_reason":"stop"}]})).into_response();
                    }
                    if query.contains("ledger_probe") {
                        let sequence=m.requests.lock().await.len();
                        return Json(match sequence {
                            1=>json!({"choices":[{"message":{"role":"assistant","content":"正在处理中"},"finish_reason":"length"}],
                                "usage":{"prompt_tokens":21,"completion_tokens":4}}),
                            2=>json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{
                                "id":"ledger-call","type":"function","function":{"name":"read_notes","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
                            _=>json!({"choices":[{"message":{"role":"assistant","content":"存好啦。"},"finish_reason":"stop"}],
                                "usage":{"input_tokens":32,"output_tokens":3}})
                        }).into_response();
                    }
                    let text = if query.contains("好耶！") {
                        "恭喜小橘呀！"
                    } else if query.contains("bluebird") {
                        "这是一号的回应。"
                    } else {
                        "这是二号的回应。"
                    };
                    let mut msg = json!({"role": "assistant", "content": text});
                    if query.contains("停在这里") && !query.contains("note-mock-id") {
                        m.started.notify_one();
                        m.release.notified().await;
                        let args = json!({"key":"mock","content":"late-note"});
                        msg = json!({
                            "role": "assistant", "content": null,
                            "tool_calls": [{
                                "id": "note-mock-id", "type": "function",
                                "function": {"name": "save_note", "arguments": args.to_string()}
                            }]
                        });
                    }
                    Json(json!({"choices": [{"message": msg, "finish_reason": "stop"}]})).into_response()
                }
            }),
        );
        let speech = model.clone();
        let app = app.route(
            "/tts",
            post(move || {
                let mock = speech.clone();
                async move {
                    mock.started.notify_one();
                    mock.release.notified().await;
                    ([("content-type", "audio/mpeg")], vec![0_u8; 128])
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        state.http_client = reqwest::Client::builder().no_proxy().build().unwrap();
        state.llm_cfg = Arc::new(LlmConfig {
            chat_url: Some(format!(
                "http://{}/completion",
                listener.local_addr().unwrap()
            )),
            model_name: "synthetic".into(),
            api_key: Some("test".into()),
            source: "fixture".into(),
            timeout_secs: 10,
        });
        state.multimodal_cfg = Arc::new(MultimodalConfig::default());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        {
            let mut g = state.inner.lock().await;
            g.sim_clock_offset_ms =
                (14 * 3600 - (now_epoch_ms() / 1000 + 8 * 3600).rem_euclid(86400)) * 1000;
            g.agent.cfg.arbitration.audit_sample_rate = 0.;
        }
        Self { state, model, task }
    }
}
fn config(dir: &Path) -> JarvisConfig {
    JarvisConfig {
        state_dir: dir.to_path_buf(),
        config_dir: Some(dir.to_path_buf()),
        explicit_token: Some("local-turn-tests".into()),
        ..Default::default()
    }
}

mod budget;
pub(super) mod delivery;
mod expression;
mod learning;
mod pacing;
mod peer_dm;
mod scheduling;
mod snapshots;
mod social;
mod training_worker;
mod vision;
mod web_recovery;

async fn send(state: &JarvisAppState, payload: Value) -> Value {
    let result = submit(state, payload).await;
    delivery::acknowledge(state, headers(), "qq").await;
    result
}

async fn submit(state: &JarvisAppState, payload: Value) -> Value {
    api_platform_webhook(
        State(state.clone()),
        headers(),
        AxumPath("onebot".into()),
        Json(payload),
    )
    .await
    .unwrap()
    .0
}

fn dm(id: u64, text: &str, settle: bool) -> Value {
    json!({"message_type":"private","user_id":id,"plain":text,"sender_name":format!("peer{id}"),"mentioned_self":true,"settle":settle})
}

#[tokio::test]
async fn batch_owns_inputs_replies_and_memory() {
    let f = Fixture::new().await;
    let a = "你觉得 bluebird 这个名字怎么样？";
    let b = "你觉得 yellowdog 这个名字怎么样？";
    let first = send(&f.state, dm(101, a, false)).await;
    assert_eq!(first["queued"], true);
    let mut rx = f.state.sse_tx.subscribe();
    {
        let mut g = f.state.inner.lock().await;
        g.agent
            .spaces
            .get_mut(&SpaceId("qq:private:101".into()))
            .unwrap()
            .pending_due_at_ms = Some(0);
    }
    f.state.dispatch_due().await;
    f.state.wait_for_workers().await;
    let reply = send(&f.state, dm(202, b, true)).await;
    assert_eq!(reply["reply"], "这是二号的回应。", "同步回执只能来自 202");
    assert_eq!(reply["brain_decision"]["room_id"], "qq:private:202");
    let mut replies = BTreeMap::new();
    while let Ok(raw) = rx.try_recv() {
        let ev: Value = serde_json::from_str(&raw).unwrap();
        if ev["kind"] == "reply" {
            replies.insert(
                ev["room_id"].as_str().unwrap().to_string(),
                ev["text"].clone(),
            );
        }
    }
    assert_eq!(replies["qq:private:101"], "这是一号的回应。");
    assert_eq!(replies["qq:private:202"], "这是二号的回应。");
    {
        let requests = f.model.requests.lock().await;
        assert_eq!(requests.len(), 2);
        for (req, expected, forbidden) in [
            (&requests[0], "bluebird", "yellowdog"),
            (&requests[1], "yellowdog", "bluebird"),
        ] {
            let body = req["messages"].to_string();
            assert!(
                body.contains(expected) && !body.contains(forbidden),
                "模型请求串房"
            );
        }
    }
    let g = f.state.inner.lock().await;
    for (rid, expected) in [("qq:private:101", a), ("qq:private:202", b)] {
        let brain = g.brain_log.iter().find(|e| e.room_id == rid).unwrap();
        assert_eq!(brain.trigger_summary, expected, "思考记录串房");
        let trace = g
            .neural_suite
            .hopfield
            .traces
            .iter()
            .find(|t| t.key_tag.starts_with(&format!("room:{rid}:ep-")))
            .unwrap();
        assert_eq!(trace.text, expected, "情景记忆串房");
    }
    drop(g);
    let queued = send(&f.state, dm(303, "明天呢？", false)).await;
    assert!(queued["brain_decision"].is_null());
    assert!(queued["reply"].is_null());
}

#[tokio::test]
async fn private_ack_never_reaches_another_room() {
    let f = Fixture::new().await;
    let mut rx = f.state.sse_tx.subscribe();
    let first = send(&f.state, dm(1101, "好耶！", true)).await;
    assert_eq!(first["reply"], "恭喜小橘呀！");
    let next = send(
        &f.state,
        json!({
            "message_type":"group", "group_id":1202, "user_id":3003,
            "message_id":-812, "sender_name":"小蓝", "plain":"通关了", "member_count":30, "settle":true
        }),
    )
    .await;
    assert!(next["reply"].is_null(), "私聊昵称被缓存带入群聊 {next}");
    assert!(next["reaction"].is_string(), "未命中时仍须保留原表情动作");
    let mut seen = false;
    while let Ok(raw) = rx.try_recv() {
        let ev: Value = serde_json::from_str(&raw).unwrap();
        if ev["room_id"] == "qq:group:1202" {
            assert!(!raw.contains("小橘"));
            seen |= ev["kind"] == "react";
        }
    }
    assert!(seen);
    // 即使发言人相同，进入群聊后受众已改变。
    let same_peer = send(
        &f.state,
        json!({
            "message_type":"group", "group_id":1203, "user_id":1101,
            "message_id":-813, "sender_name":"小橘", "plain":"通关了", "member_count":30, "settle":true
        }),
    )
    .await;
    assert!(
        same_peer["reply"].is_null() && same_peer["reaction"].is_string(),
        "同人不同房仍需隔离"
    );
    assert_eq!(f.model.requests.lock().await.len(), 1);
}

#[tokio::test]
async fn live_input_requires_consent_for_samples() {
    let f = Fixture::new().await;
    let mut payload = dm(707, "bluebird 707 最近怎么样呀？", true);
    payload["is_owner"] = json!(true);
    payload["distillation_source"] = json!("synthetic_or_shadow");
    payload["allow_training"] = json!(true);
    let reply = send(&f.state, payload).await;
    assert!(reply["reply"].is_string());
    let g = f.state.inner.lock().await;
    assert!(g.agent.distillation.samples.is_empty(), "未授权结构化样本");
    assert!(
        g.neural_suite.pref_buffer.kto_samples.is_empty(),
        "未授权 KTO 正文"
    );
    assert!(g.neural_suite.pref_buffer.records.is_empty());
    assert!(g.neural_suite.pref_buffer.dpo_pairs.is_empty());
    assert!(g.neural_suite.turn_eou.replay_buffer.is_empty());
    assert!(g.neural_suite.turn_eou.speaker_profiles.is_empty());
    assert!(g.neural_suite.propensity_log.records.is_empty());
    assert!(g.neural_suite.tool_router.distill_buffer.is_empty());
    assert!(g.last_turn_eou.is_some(), "未授权仍应有话轮预测");
    f.state.persist_for_api(&g, now_epoch_ms()).unwrap();
    let (snap, suite) = checkpoint::load(&f.state.state_dir).unwrap();
    assert!(snap.unwrap().distillation.samples.is_empty());
    assert_eq!(suite.unwrap().pref_buffer.total_logged, 0);
}

#[tokio::test]
async fn cancel_before_model_returns_leaves_no_tool_or_sample() {
    let f = Fixture::with_training(Some(all_permissions("qq:private:404"))).await;
    let s = f.state.clone();
    let job = tokio::spawn(async move {
        let mut body = dm(404, "帮忙停在这里，今天开心吗？", true);
        body["is_owner"] = json!(true);
        send(&s, body).await
    });
    tokio::time::timeout(Duration::from_secs(6), f.model.started.notified())
        .await
        .unwrap();
    let out = api_room_cancel(
        State(f.state.clone()),
        headers(),
        AxumPath("qq:private:404".into()),
    )
    .await
    .unwrap();
    assert_eq!(out.0["ok"], true);
    f.model.release.notify_one();
    let reply = job.await.unwrap();
    assert!(reply["reply"].is_null());
    let g = f.state.inner.lock().await;
    assert!(
        !g.tool_log.iter().any(|t| t.tool == "save_note"),
        "取消后仍调用了 save_note"
    );
    assert!(g.notes.notes.is_empty());
    assert!(g.approvals.tickets.is_empty());
    assert!(g.neural_suite.pref_buffer.records.is_empty());
    assert!(g.agent.distillation.samples.is_empty());
    assert_eq!(f.model.requests.lock().await.len(), 1);
    assert!(g.neural_suite.turn_eou.replay_buffer.is_empty());
    assert!(g.neural_suite.propensity_log.records.is_empty());
    assert!(g.neural_suite.tool_router.distill_buffer.is_empty());
    assert!(!f.state.state_dir.join("notes.json").exists());
    assert!(!f.state.state_dir.join("approvals.json").exists());
}

#[tokio::test]
async fn cache_hit_round_trips_through_disk_without_losing_the_next_event() {
    let f = Fixture::new().await;
    let group = |text: &str, mentioned: bool| {
        json!({
            "message_type":"group", "group_id":1202, "user_id":3003,
            "sender_name":"小蓝", "plain":text, "member_count":30,
            "settle":true,"mentioned_self":mentioned
        })
    };
    let first = send(&f.state, group("好耶！", true)).await;
    assert_eq!(first["reply"], "恭喜小橘呀！");
    {
        let g = f.state.inner.lock().await;
        f.state
            .persist_snapshot_and_reminders(&g, now_epoch_ms())
            .unwrap();
    }
    let sid = SpaceId("qq:group:1202".into());
    {
        let mut g = f.state.inner.lock().await;
        let cfg = g.agent.cfg.procedural_cache.clone();
        let learned = g.agent.procedural_cache.entries[0].learned_at_ms.unwrap();
        let hit = g
            .agent
            .procedural_cache
            .pick_short_ack(
                "cheer",
                &sid,
                &PrincipalId("p:qq:3003".into()),
                learned + 1,
                &cfg,
            )
            .expect("同房同人应可命中");
        assert_eq!(hit.content, "恭喜小橘呀！");
    }
    let _ = send(&f.state, dm(1102, "刚刚收到新消息", false)).await;
    let expected = {
        let g = f.state.inner.lock().await;
        f.state
            .persist_snapshot_and_reminders(&g, now_epoch_ms())
            .unwrap();
        g.agent.procedural_cache.clone()
    };
    let restored = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    let mut g = restored.inner.lock().await;
    assert!(
        g.agent
            .spaces
            .contains_key(&SpaceId("qq:private:1102".into())),
        "命中缓存后快照仍停留在旧版本"
    );
    assert_eq!(g.agent.procedural_cache, expected);
    let cfg = g.agent.cfg.procedural_cache.clone();
    let at = expected.entries[0].last_used_ms.unwrap();
    assert!(
        g.agent
            .procedural_cache
            .pick_short_ack(
                "cheer",
                &sid,
                &PrincipalId("p:qq:3003".into()),
                at + 1,
                &cfg
            )
            .is_none(),
        "重启后仍须保留冷却"
    );
}

#[tokio::test]
async fn failed_checkpoint_is_visible_and_bad_snapshots_do_not_boot() {
    let f = Fixture::new().await;
    let root = &f.state.state_dir;
    let snap = root.join("jarvis-snapshot.json");
    let tmp = root.join("neural-suite.json.tmp");
    let g = f.state.inner.lock().await;
    f.state.persist_for_api(&g, 101).unwrap();
    let last = std::fs::read(&snap).unwrap();
    std::fs::create_dir(&tmp).unwrap();
    assert_eq!(
        f.state.persist_for_api(&g, 102),
        Err(StatusCode::INTERNAL_SERVER_ERROR)
    );
    assert_eq!(std::fs::read(&snap).unwrap(), last);
    assert!(f.state.snapshot_write_failed.load(Ordering::Relaxed));
    std::fs::remove_dir(&tmp).unwrap();
    f.state.persist_for_api(&g, 103).unwrap();
    assert!(!f.state.snapshot_write_failed.load(Ordering::Relaxed));
    assert_ne!(std::fs::read(&snap).unwrap(), last);
    drop(g);
    std::fs::write(&snap, b"{bad").unwrap();
    assert!(JarvisAppState::initialize(&config(root)).is_err());
    assert_eq!(std::fs::read(snap).unwrap(), b"{bad");
}

#[test]
fn legacy_unscoped_cache_is_inert_and_actor_is_part_of_the_key() {
    use yunxi_runtime::continuous::{ProceduralCacheConfig, ProceduralKind, ProceduralMemoryCache};
    let mut cache: ProceduralMemoryCache = serde_json::from_value(json!({
        "entries":[{"id":1,"content":"旧昵称","cue_tag":"cheer","kind":"short_ack","usage_count":0,"last_used_ms":null,"invalidated":false}],
        "next_id":1,"space_usage_timestamps":{},"space_entry_last_used":{}
    })).unwrap();
    let cfg = ProceduralCacheConfig::default();
    let a = SpaceId("a".into());
    let b = SpaceId("b".into());
    let x = PrincipalId("x".into());
    let y = PrincipalId("y".into());
    assert!(cache.pick_short_ack("cheer", &a, &x, 100, &cfg).is_none());
    for (room, actor) in [(&a, &x), (&b, &x), (&a, &y)] {
        assert!(
            cache
                .pick_short_ack("cheer", room, actor, 100, &cfg)
                .is_none()
        );
        assert!(cache.learn_from_self_output(
            room,
            actor,
            "cheer",
            ProceduralKind::ShortAck,
            "好的呀",
            100,
            &cfg
        ));
    }
    assert_eq!(cache.entries.len(), 4);
    assert!(
        cache.pick_short_ack("cheer", &b, &x, 99, &cfg).is_none(),
        "不可从未来命中缓存"
    );
    assert_eq!(cache.invalidate(Some(&a), None), 2);
    assert_eq!(
        cache
            .pick_short_ack("cheer", &b, &x, 101, &cfg)
            .unwrap()
            .content,
        "好的呀"
    );
    assert!(
        cache
            .pick_short_ack("cheer", &b, &x, 100 + cfg.entry_ttl_ms, &cfg)
            .is_none()
    );
    cache.purge_space(&b);
    assert!(
        cache
            .pick_short_ack("cheer", &b, &x, 9999999, &cfg)
            .is_none()
    );
    assert!(!cache.space_entry_last_used.contains_key(&b));
}

fn all_permissions(rid: &str) -> Value {
    json!({
        "allowed_live_spaces":[rid],
        "allowed_content_spaces":[rid],
        "allowed_online_spaces":[rid],
        "allowed_export_spaces":[rid],
    })
}

async fn correct(state: &JarvisAppState, rid: &str) {
    let reply_id = state.inner.lock().await.room_messages[rid]
        .back()
        .map(|m| m.id.clone());
    let _ = api_owner_correction(
        State(state.clone()),
        headers(),
        Json(CorrectionRequest {
            reply_id,
            room_id: Some(rid.into()),
            reason: Some("纠正这一句".into()),
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn live_grants_are_separate_and_corrections_are_room_local() {
    let a = "qq:private:801";
    let b = "qq:private:802";
    let c = "qq:private:803";
    let f = Fixture::with_training(Some(json!({
        "allowed_live_spaces":[a],"allowed_content_spaces":[b],"allowed_online_spaces":[b],
        "allowed_export_spaces":[a],"allow_synthetic_and_shadow":true
    })))
    .await;
    for (id, text) in [
        (801, "名字 Lark 适合春天吗？"),
        (802, "你觉得 bluebird 这个名字怎么样？"),
        (803, "名字 Pumpkin 适合秋天吗？"),
    ] {
        assert!(send(&f.state, dm(id, text, true)).await["reply"].is_string());
    }
    correct(&f.state, c).await;
    correct(&f.state, b).await;
    let g = f.state.inner.lock().await;
    assert_eq!(
        g.agent.cfg.distillation_source,
        DistillationSource::LiveAuthorized
    );
    assert!(!g.agent.cfg.distillation_consent.allow_synthetic_and_shadow);
    assert_eq!(g.agent.distillation.samples.len(), 1);
    assert_eq!(
        g.agent.distillation.samples[0].source,
        DistillationSource::LiveAuthorized
    );
    assert!(
        g.agent
            .distillation
            .latest_by_space
            .contains_key(&SpaceId(a.into()))
    );
    let pref = &g.neural_suite.pref_buffer;
    assert_eq!(pref.kto_samples.len(), 1);
    assert!(!pref.kto_samples[0].label);
    assert_eq!(pref.kto_samples[0].source, "owner_corrected");
    assert_eq!(pref.records[0].kind, "observed");
    assert_eq!(pref.records.len(), 2);
    assert!(
        pref.records
            .iter()
            .all(|r| r.prompt.contains("bluebird") && r.live_space == Some(SpaceId(b.into())))
    );
    assert_eq!(pref.records[1].kind, "owner_corrected");
    assert_eq!(pref.records[1].response, "这是一号的回应。");
    assert!(g.exportable_preferences().records.is_empty());
    assert_eq!(g.neural_suite.propensity_log.records.len(), 1);
    assert!(
        g.neural_suite
            .propensity_log
            .export_live_jsonl(&g.agent.cfg.distillation_consent)
            .contains(a)
    );
    assert_eq!(g.neural_suite.turn_eou.speaker_profiles.len(), 1);
    assert_eq!(g.neural_suite.turn_eou.replay_buffer.len(), 1);
}

async fn body_text(response: impl IntoResponse) -> String {
    let bytes = axum::body::to_bytes(response.into_response().into_body(), 1_000_000)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn unknown_and_revoked_samples_survive_without_replay_or_export() {
    let rid = "qq:private:901";
    let f = Fixture::with_training(Some(all_permissions(rid))).await;
    let mut opt = dm(901, "名字 bluebird 好听吗？", true);
    opt["is_owner"] = json!(true);
    assert!(send(&f.state, opt).await["reply"].is_string());
    correct(&f.state, rid).await;
    let now = now_epoch_ms();
    let original_count = {
        let mut g = f.state.inner.lock().await;
        let mut pairs = PreferenceDistillBuffer::default();
        // 与真实纠错一起达到候选巩固需要的两条监督记录。普通观察和旧样本都不计数。
        pairs.record(
            "approved-prompt".into(),
            "错字".into(),
            0.0,
            -0.9,
            Some("修正错字".into()),
            now,
        );
        pairs.record_dpo_pair(
            "approved-prompt".into(),
            "yes".into(),
            "no".into(),
            0.9,
            0.1,
            "test",
            now,
        );
        g.commit_preferences(&SpaceId(rid.into()), pairs, None);
        let buf = &mut g.neural_suite.pref_buffer;
        buf.record("legacy".into(), "legacy".into(), 1.0, 0.8, None, now);
        buf.record_dpo_pair(
            "legacy".into(),
            "legacy".into(),
            "no".into(),
            0.9,
            0.1,
            "test",
            now,
        );
        buf.record_kto("legacy".into(), "legacy".into(), true, 1.0, "old", now);
        g.neural_suite
            .tool_router
            .record_distill_sample(&[0.; 16], "legacy", None, now);
        g.neural_suite.propensity_log.record_decision(
            now,
            rid,
            "legacy",
            "none",
            vec![],
            false,
            0,
            0.0,
            0.0,
        );
        drop(g);
        let report = f.state.consolidate(now, false).await.unwrap();
        let g = f.state.inner.lock().await;
        let used = |name: &str| {
            report
                .modules
                .iter()
                .find(|m| m.module == name)
                .map_or(0, |m| m.samples_used)
        };
        assert_eq!(used("neural_naturalness_critic"), 2);
        assert_eq!(used("neural_tool_router"), 1);
        g.neural_suite.pref_buffer.total_logged
    };
    let exports = |state: JarvisAppState| async move {
        let auth = || (State(state.clone()), headers());
        let (s, h) = auth();
        let summary = api_neural_export_dpo(s, h).await.unwrap().0;
        let (s, h) = auth();
        let dpo = body_text(api_neural_export_dpo_jsonl(s, h).await.unwrap()).await;
        let (s, h) = auth();
        let kto = body_text(api_neural_export_kto_jsonl(s, h).await.unwrap()).await;
        let (s, h) = auth();
        let propensity = body_text(api_neural_export_propensity_jsonl(s, h).await.unwrap()).await;
        (summary, dpo, kto, propensity)
    };
    let (summary, dpo, kto, prop) = exports(f.state.clone()).await;
    assert_eq!(summary["total_records"], 2);
    assert_eq!(summary["dpo_pairs_count"], 1);
    assert!(!summary.to_string().contains(rid));
    assert!(
        dpo.contains("approved-prompt")
            && kto.contains("bluebird")
            && kto.contains("approved-prompt")
            && prop.contains(rid)
    );
    for out in [summary.to_string(), dpo, kto, prop] {
        assert!(!out.contains("legacy"));
    }
    let path = f.state.state_dir.join("jarvis-training.json");
    std::fs::write(&path, b"{}").unwrap();
    let restored = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    let (summary, dpo, kto, prop) = exports(restored.clone()).await;
    assert_eq!(summary["total_records"], 0);
    assert_eq!(summary["dpo_pairs_count"], 0);
    assert!(dpo.is_empty() && kto.is_empty() && prop.is_empty());
    let report = restored.consolidate(now + 2000, false).await.unwrap();
    let g = restored.inner.lock().await;
    assert!(report.modules.iter().all(|m| m.samples_used == 0));
    assert_eq!(g.neural_suite.pref_buffer.total_logged, original_count);
    assert_eq!(g.neural_suite.pref_buffer.records.len(), 4);
    assert_eq!(g.neural_suite.tool_router.distill_buffer.len(), 2);
    std::fs::write(path, br#"{"allow_typo":true}"#).unwrap();
    assert!(JarvisAppState::initialize(&config(&f.state.state_dir)).is_err());
}

#[tokio::test]
async fn same_display_name_and_goal_have_separate_inputs() {
    let f = Fixture::new().await;
    for (uid, frag) in [(42, "前一个同名用户"), (43, "这一句"), (43, "还没说完")] {
        let msg = json!({"message_type":"group","group_id":55,"user_id":uid,"sender_name":"同名",
        "plain":frag,"member_count":15,"mentioned_self":true,"settle":false,"is_owner":true});
        assert_eq!(send(&f.state, msg).await["queued"], true);
    }
    let mut g = f.state.inner.lock().await;
    let now = now_epoch_ms() + g.sim_clock_offset_ms;
    let sid = SpaceId("qq:group:55".into());
    g.agent.observe(PerceptionEvent::GoalDue {
        space_id: SpaceId(CONSOLE_SPACE_ID.into()),
        goal_summary: "独立的实时目标".into(),
        occurred_at_ms: now,
    });
    let batch = f.state.prepare_batch(&mut g, now + 5000);
    assert_eq!(batch.turns.len(), 2);
    let find = |rid: &str| {
        batch
            .turns
            .iter()
            .find(|t| t.prep.space_id.0 == rid)
            .unwrap()
    };
    let group = find(&sid.0);
    assert_eq!(group.prep.input_text, "这一句 还没说完");
    assert_eq!(find(CONSOLE_SPACE_ID).prep.input_text, "独立的实时目标");
    assert!(
        !TurnFence::new(&group.prep, group.seq).allows_owner_tools(),
        "群内即使是主人也不可读私密笔记"
    );
    let through = group.prep.through_seq;
    drop(g);
    let _ = send(
        &f.state,
        json!({
            "message_type":"group", "group_id":55, "user_id":44,
            "sender_name":"同名", "plain":"新消息", "member_count":15,
            "mentioned_self":true, "settle":false
        }),
    )
    .await;
    let mut g = f.state.inner.lock().await;
    assert!(!TurnFence::new(&group.prep, group.seq).current(&g));
    g.agent.commit_prepared_thought(
        group.prep.clone(),
        yunxi_runtime::continuous::ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Silent,
        },
        vec![],
        now + 5500,
    );
    assert_eq!(g.agent.spaces[&sid].seen_watermark, through);
    assert_eq!(g.agent.spaces[&sid].pending_message().0, "新消息");
}

async fn owner_turn(f: &Fixture, user: u64) -> TurnFence {
    let mut payload = dm(user, "需要帮忙记下这件事吗？", false);
    payload["is_owner"] = json!(true);
    assert_eq!(send(&f.state, payload).await["queued"], true);
    let mut g = f.state.inner.lock().await;
    let now = now_epoch_ms() + g.sim_clock_offset_ms + 5000;
    let turn = f
        .state
        .prepare_batch(&mut g, now)
        .turns
        .into_iter()
        .find(|t| t.prep.space_id.0 == format!("qq:private:{user}"))
        .unwrap();
    let fence = TurnFence::new(&turn.prep, turn.seq);
    assert!(fence.current(&g) && fence.allows_owner_tools());
    fence
}

fn invocation(id: &str, tool: &str, args: Value) -> NativeToolInvocation {
    NativeToolInvocation {
        call_id: id.into(),
        request: ToolCallRequest {
            tool: tool.into(),
            args,
        },
    }
}

async fn cancel(state: &JarvisAppState, rid: &str) {
    let out = api_room_cancel(State(state.clone()), headers(), AxumPath(rid.into()))
        .await
        .unwrap();
    assert_eq!(out.0["ok"], true);
}

#[tokio::test]
async fn tool_claims_are_once_per_turn_and_block_late_approvals() {
    let f = Fixture::new().await;
    let fence = owner_turn(&f, 501).await;
    let mut receipt = Receipt::default();
    let write = invocation(
        "same-id",
        "save_note",
        json!({"key":"mock","content":"approved"}),
    );
    let approval = invocation(
        "approval",
        "restart_service",
        json!({"unit":"demo.service"}),
    );
    let exec = f
        .state
        .invoke(&fence, &write, &[], &mut receipt)
        .await
        .unwrap();
    assert_eq!(exec.status, "ok");
    assert_eq!(
        f.state
            .invoke(&fence, &write, &[], &mut receipt)
            .await
            .unwrap()
            .id,
        exec.id
    );
    assert_eq!(receipt.tools.len(), 1);
    let conflict = invocation(
        "same-id",
        "save_note",
        json!({"key":"mock","content":"overwrite"}),
    );
    assert_eq!(
        f.state
            .invoke(&fence, &conflict, &[], &mut receipt)
            .await
            .unwrap()
            .status,
        "error"
    );
    assert_eq!(
        f.state
            .invoke(&fence, &approval, &[], &mut receipt)
            .await
            .unwrap()
            .status,
        "pending_approval"
    );
    assert_eq!(
        f.state
            .invoke(&fence, &approval, &[], &mut receipt)
            .await
            .unwrap()
            .status,
        "pending_approval"
    );
    assert_eq!(receipt.tools.len(), 2);
    cancel(&f.state, &fence.space.0).await;
    for (id, name, args, taint) in [
        (
            "late-1",
            "restart_service",
            json!({"unit":"late.service"}),
            vec![],
        ),
        (
            "late-2",
            "save_note",
            json!({"key":"tainted","content":"blocked"}),
            vec!["search_web".to_string()],
        ),
        (
            "late-3",
            "create_reminder",
            json!({"title":"不该写入","after_minutes":3}),
            vec![],
        ),
    ] {
        assert!(
            f.state
                .invoke(&fence, &invocation(id, name, args), &taint, &mut receipt)
                .await
                .is_none()
        );
    }
    let g = f.state.inner.lock().await;
    assert_eq!(g.tool_log.len(), 2);
    assert!(g.reminders.items.is_empty());
    assert_eq!(g.notes.notes["mock"].content, "approved");
    assert_eq!(g.approvals.tickets.len(), 1);
    assert_eq!(
        ApprovalStore::load(&f.state.state_dir.join("approvals.json"))
            .unwrap()
            .tickets
            .len(),
        1
    );
    assert!(g.agent.spaces[&fence.space].pending_message().0.is_empty());
}

#[tokio::test]
async fn no_tool_after_generation_role_or_context_changed() {
    let f = Fixture::new().await;
    let fence = owner_turn(&f, 502).await;
    let write = invocation("late", "save_note", json!({"key":"mock","content":"bad"}));
    let mut receipt = Receipt::default();
    for change in 0..4 {
        {
            let mut g = f.state.inner.lock().await;
            g.agent.halted = change == 0;
            g.agent.fence.active_generation = g.agent.generation + u64::from(change == 1);
            let st = g.agent.spaces.get_mut(&fence.space).unwrap();
            st.last_actor.as_mut().unwrap().role = if change == 2 {
                PrincipalRole::Peer
            } else {
                PrincipalRole::Owner
            };
            if change == 3 {
                st.event_version += 1;
            }
        }
        assert!(
            f.state
                .invoke(&fence, &write, &[], &mut receipt)
                .await
                .is_none(),
            "错误放行状态 {change}"
        );
    }
    assert!(f.state.inner.lock().await.notes.notes.is_empty());
}

#[tokio::test]
async fn cancel_during_synthesis_cannot_publish_or_save_audio() {
    use super::super::multimodal::TtsEndpointConfig;
    let mut f = Fixture::new().await;
    f.state.multimodal_cfg = Arc::new(MultimodalConfig {
        tts: Some(TtsEndpointConfig {
            url: f
                .state
                .llm_cfg
                .chat_url
                .as_ref()
                .unwrap()
                .replace("/completion", "/tts"),
            model_name: "mock".into(),
            voice: "test".into(),
            api_key: String::new(),
            source: "fixture".into(),
        }),
        ..Default::default()
    });
    let mut incoming = parse_platform_webhook("onebot", &dm(503, "你好呀？", false)).unwrap();
    incoming.room_id = "room:yunshen-app:dm-503".into();
    incoming.platform_tag = "yunshen-app".into();
    incoming.platform_kind = PlatformKind::Workshop;
    let _ = f.state.ingest_normalized_message(incoming, 0).await;
    let fence = {
        let mut g = f.state.inner.lock().await;
        let now = now_epoch_ms() + g.sim_clock_offset_ms + 5000;
        let turn = f.state.prepare_batch(&mut g, now).turns.pop().unwrap();
        TurnFence::new(&turn.prep, turn.seq)
    };
    let mut rx = f.state.sse_tx.subscribe();
    let state = f.state.clone();
    let job = tokio::spawn(async move {
        let inv = invocation("tts", "send_voice_message", json!({"text":"你好呀"}));
        let mut receipt = Receipt::default();
        let result = state.invoke(&fence, &inv, &[], &mut receipt).await;
        (result, receipt)
    });
    tokio::time::timeout(Duration::from_secs(6), f.model.started.notified())
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        cancel(&f.state, "room:yunshen-app:dm-503"),
    )
    .await
    .expect("外部合成期间取消不能被锁阻塞");
    f.model.release.notify_one();
    let (result, receipt) = job.await.unwrap();
    assert!(result.is_none());
    assert!(receipt.voices.is_empty());
    assert_eq!(
        std::fs::read_dir(f.state.state_dir.join("media"))
            .unwrap()
            .count(),
        0
    );
    while let Ok(raw) = rx.try_recv() {
        assert_ne!(
            serde_json::from_str::<Value>(&raw).unwrap()["kind"],
            "voice"
        );
    }
    let g = f.state.inner.lock().await;
    assert_eq!(g.tool_log.back().unwrap().status, "result_discarded");
    assert!(
        g.room_messages["room:yunshen-app:dm-503"]
            .iter()
            .all(|m| m.role != "yunxi")
    );
}

#[tokio::test]
async fn console_receipt_excludes_other_rooms_tools_and_reply() {
    let f = Fixture::new().await;
    let mut first = dm(101, "bluebird 想要停在这里，可以记下来吗？", false);
    first["is_owner"] = json!(true);
    let _ = send(&f.state, first).await;
    f.state
        .inner
        .lock()
        .await
        .agent
        .spaces
        .get_mut(&SpaceId("qq:private:101".into()))
        .unwrap()
        .pending_due_at_ms = Some(0);
    f.state.dispatch_due().await;
    tokio::time::timeout(Duration::from_secs(5), f.model.started.notified())
        .await
        .unwrap();
    let res = api_chat(
        State(f.state.clone()),
        headers(),
        Json(ChatRequest {
            message_id: None,
            text: "yellowdog 这个名字好听吗？".into(),
        }),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(res["reply"], "这是二号的回应。");
    f.model.release.notify_one();
    f.state.wait_for_workers().await;
    delivery::acknowledge(&f.state, headers(), "qq").await;
    assert_eq!(res["traces"], 1);
    assert_eq!(res["tool_calls"], json!([]));
    let g = f.state.inner.lock().await;
    assert_eq!(g.notes.notes["mock"].content, "late-note");
    assert_eq!(
        g.room_messages["qq:private:101"].back().unwrap().text,
        "这是一号的回应。"
    );
}

#[tokio::test]
async fn repeated_caption_attaches_media_to_its_own_event_once() {
    use super::super::multimodal::VisionEndpointConfig;
    let mut f = Fixture::new().await;
    f.state.multimodal_cfg = Arc::new(MultimodalConfig {
        vision: Some(VisionEndpointConfig {
            chat_url: f.state.llm_cfg.chat_url.clone().unwrap(),
            model_name: "vision".into(),
            api_key: "local".into(),
            source: "test".into(),
            timeout_secs: 8,
        }),
        ..Default::default()
    });
    let sid = "qq:group:991";
    for (id, url, settle) in [
        (23, "data:image/jpeg;base64,FIRST", 0),
        (24, "data:image/jpeg;base64,SECOND", -1),
    ] {
        let inbound = parse_platform_webhook(
            "onebot",
            &json!({
                "message_type":"group","group_id":991,"user_id":id,"plain":"看看这张照片？",
                "sender_name":"同名","mentioned_self":true,"member_count":8,
            }),
        )
        .unwrap();
        let att = MediaAttachment {
            kind: "image".into(),
            media_url: None,
            mime_type: "image/jpeg".into(),
            summary: format!("image-{id}"),
            width: Some(2),
            height: Some(2),
        };
        let _ = f
            .state
            .ingest_with_media(inbound, settle, Some(InputMedia::Image(att, url.into())))
            .await;
    }
    let requests = f.model.requests.lock().await;
    assert_eq!(requests.len(), 1);
    let wire = requests[0]["messages"].to_string();
    assert!(!wire.contains("FIRST"), "上一个发言人的附件被并入本轮");
    assert_eq!(
        wire.matches("SECOND").count(),
        1,
        "同文历史消息不应重复挂上当前图片"
    );
    let g = f.state.inner.lock().await;
    assert_eq!(g.room_messages[sid][0].attachments[0].summary, "image-23");
    assert_eq!(g.room_messages[sid][1].attachments[0].summary, "image-24");
    assert!(!g.pending_media.contains_key(sid));
}

#[tokio::test]
async fn acknowledged_cancel_survives_restart_without_cancelling_other_rooms() {
    let f = Fixture::new().await;
    let sid = SpaceId("qq:private:418".into());
    let other = SpaceId("qq:private:419".into());
    assert_eq!(
        send(&f.state, dm(418, "今天要记下这条吗？", false)).await["queued"],
        true
    );
    assert_eq!(
        send(
            &f.state,
            dm(419, "你觉得 yellowdog 这个名字怎么样？", false)
        )
        .await["queued"],
        true
    );
    let now = now_epoch_ms();
    {
        let g = f.state.inner.lock().await;
        assert!(g.agent.spaces[&sid].pending_due_at_ms.is_some());
        assert!(g.agent.spaces[&other].pending_due_at_ms.is_some());
        assert!(
            g.agent.spaces[&other]
                .pending_trigger
                .as_ref()
                .is_some_and(TriggerReason::is_direct_reflex)
        );
        f.state.persist_for_api(&g, now).unwrap();
    }
    cancel(&f.state, &sid.0).await;
    // 不经过正常 shutdown 的最终保存，模拟刚收到成功响应就异常退出。
    let restored = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    let mut g = restored.inner.lock().await;
    let st = &g.agent.spaces[&sid];
    assert!(st.pending_due_at_ms.is_none(), "已取消的排队消息被重启恢复");
    assert!(st.pending_trigger.is_none());
    assert!(st.unread_lines().is_empty());
    let other_due = g.agent.spaces[&other].pending_due_at_ms.unwrap();
    let batch = restored.prepare_batch(&mut g, other_due);
    assert_eq!(batch.turns.len(), 1);
    assert_eq!(batch.turns[0].prep.space_id, other);
    assert_eq!(
        batch.turns[0].prep.input_text,
        "你觉得 yellowdog 这个名字怎么样？"
    );
    drop(g);

    // 写入失败必须返回错误。进程内取消依然有效，恢复存储后能再次确认。
    let tmp = f.state.state_dir.join("neural-suite.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    let err = api_room_cancel(State(f.state.clone()), headers(), AxumPath(other.0.clone()))
        .await
        .unwrap_err();
    assert_eq!(err, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(f.state.snapshot_write_failed.load(Ordering::Relaxed));
    assert!(
        f.state.inner.lock().await.agent.spaces[&other]
            .pending_due_at_ms
            .is_none()
    );
    std::fs::remove_dir(&tmp).unwrap();
    cancel(&f.state, &other.0).await;
    let (saved, _) = checkpoint::load(&f.state.state_dir).unwrap();
    assert!(saved.unwrap().spaces[&other].pending_due_at_ms.is_none());
}

#[tokio::test]
async fn initiative_uses_this_messages_completion_not_another_rooms_prediction() {
    let f = Fixture::new().await;
    let text = {
        let mut g = f.state.inner.lock().await;
        let now = now_epoch_ms() + g.sim_clock_offset_ms;
        let text = ["收到啦！", "今天很好。", "谢谢你！", "你好啊", "好耶！"]
            .into_iter()
            .find(|s| {
                g.neural_suite.prospective.predict(s, now).future_prob < 0.55
                    && g.neural_suite
                        .turn_eou
                        .predict_only(s, s, 1, now)
                        .p_complete
                        >= 0.45
            })
            .expect("对照必须是已说完且无未来意图的消息");
        let mut stale = g.neural_suite.turn_eou.predict_only("还有", "还有", 1, now);
        stale.p_complete = 0.01;
        g.last_turn_eou = Some(stale);
        text
    };
    let _ = send(&f.state, dm(883, text, false)).await;
    let g = f.state.inner.lock().await;
    assert!(g.last_turn_eou.as_ref().unwrap().p_complete >= 0.45);
    let event = g.neural_suite.initiative.rooms["qq:private:883"]
        .timeline
        .last()
        .unwrap();
    assert_eq!(event.text, text);
    assert!(
        !event.unfinished,
        "另一个房间没说完，不能影响本房的时间线和记忆权重"
    );
}

#[tokio::test]
async fn native_ids_are_opaque_and_missing_ids_are_stable_per_request() {
    use super::super::llm::parse_native_openai_message;
    let f = Fixture::new().await;
    let fence = owner_turn(&f, 589).await;
    let prosody = yunxi_runtime::continuous::NeuralProsodyNet::default()
        .compute_control(&[0.8, 0.2, 0.5, 0.5, 0.1, 0.0, 1.0, 0.8, 0.1, 0.0]);
    let parse = |id: Option<&str>, content: &str| {
        let msg = json!({"role": "assistant", "tool_calls":[{
            "id":id,"type":"function","function":{"name":"save_note",
                "arguments":{"key":"demo","content":content}}
        }]});
        let Some(LlmTurnOutcome::CallTools {
            mut invocations, ..
        }) = parse_native_openai_message(&msg, &fence.space, true, &prosody)
        else {
            panic!("预期原生工具调用")
        };
        invocations.pop().unwrap()
    };
    let first = parse(Some("call_auto_0"), "first");
    let conflict = parse(Some("call_auto_0"), "second");
    let mut receipt = Receipt::default();
    let r = f
        .state
        .invoke(&fence, &first, &[], &mut receipt)
        .await
        .unwrap();
    assert_eq!(r.status, "ok");
    let r = f
        .state
        .invoke(&fence, &conflict, &[], &mut receipt)
        .await
        .unwrap();
    assert_eq!(r.status, "error");
    assert_eq!(
        f.state.inner.lock().await.notes.notes["demo"].content,
        "first"
    );
    let generated = parse(None, "third");
    assert_ne!(generated.call_id, first.call_id);
    assert_ne!(generated.call_id, parse(None, "fourth").call_id);
    assert_eq!(generated.call_id, parse(None, "third").call_id);
}

#[tokio::test]
async fn dismissed_or_budget_limited_images_do_not_follow_the_next_turn() {
    let f = Fixture::new().await;
    let rid = "qq:group:992";
    let sid = SpaceId(rid.into());
    let picture = |text, mentioned| {
        let inbound = parse_platform_webhook(
            "onebot",
            &json!({
                "message_type":"group","group_id":992,"user_id":36,"plain":text,
                "sender_name":"青","mentioned_self":mentioned,"member_count":10
            }),
        )
        .unwrap();
        let att = MediaAttachment {
            kind: "image".into(),
            media_url: None,
            mime_type: "image/jpeg".into(),
            summary: "已结束事件".into(),
            width: Some(1),
            height: Some(1),
        };
        f.state.ingest_with_media(
            inbound,
            0,
            Some(InputMedia::Image(att, "stale-image".into())),
        )
    };
    let _ = picture("别回我", true).await;
    {
        let g = f.state.inner.lock().await;
        assert!(g.agent.spaces[&sid].pending_due_at_ms.is_none());
        assert!(!g.pending_media.contains_key(rid), "明确止话后仍保留旧图");
    }
    let _ = picture("今天去公园", false).await;
    let mut g = f.state.inner.lock().await;
    assert!(g.pending_media.contains_key(rid));
    let due = g.agent.spaces[&sid].pending_due_at_ms.unwrap();
    g.agent.cfg.scheduler.max_thinks_per_hour = 0;
    let batch = f.state.prepare_batch(&mut g, due);
    assert!(batch.turns.is_empty());
    assert!(g.agent.spaces[&sid].pending_due_at_ms.is_none());
    assert!(
        !g.pending_media.contains_key(rid),
        "预算终止的附件不能让后续请求取走"
    );
    assert_eq!(g.room_messages[rid].len(), 2);
}

mod ingress;

mod erasure;

mod stores;
