// SPDX-License-Identifier: GPL-3.0-only
//! 真实 HTTP 回环。拦截模型响应，不连接外部模型或 QQ，工具落在临时目录。
use super::*;

async fn deepseek() -> Fixture {
    let mut f = Fixture::new().await;
    Arc::make_mut(&mut f.state.llm_cfg).model_name = "deepseek-fixture".into();
    f
}
fn owner(text: &str) -> Value {
    let mut p = dm(880, text, true);
    p["is_owner"] = json!(true);
    p
}
fn content(text: &str) -> Value {
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":text}}]})
}
fn exhausted(tokens: u32) -> Value {
    json!({"choices":[{"finish_reason":"length","message":{
        "role":"assistant","content":"","reasoning_content":"private-synthetic-field"}}],
        "usage":{"completion_tokens":tokens,"completion_tokens_details":{"reasoning_tokens":tokens}}})
}
fn note() -> Value {
    json!({"choices":[{"finish_reason":"tool_calls","message":{
        "role":"assistant","content":null,"tool_calls":[{
            "id":"once","type":"function","function":{"name":"save_note",
            "arguments":json!({"key":"flower","content":"jasmine"}).to_string()}}]}}]})
}
async fn script(f: &Fixture, rows: impl IntoIterator<Item = Value>) {
    f.model
        .responses
        .lock()
        .await
        .extend(rows.into_iter().map(|v| (StatusCode::OK, v)));
}
fn offers_tools(body: &Value) -> bool {
    body["tool_choice"] == "auto"
        && body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|v| v["function"]["name"] == "save_note"))
}

#[tokio::test]
async fn simple_owner_keeps_tools_and_the_followup_can_reason() {
    let f = deepseek().await;
    script(&f, [note(), content("记好啦。")]).await;
    let result = submit(&f.state, owner("记一下，花叫茉莉。")).await;
    assert_eq!(result["delivery_pending"], true);
    let req = f.model.requests.lock().await;
    assert_eq!(req.len(), 2);
    assert!(req.iter().all(offers_tools));
    assert_eq!(req[0]["thinking"]["type"], "disabled");
    assert_eq!(req[0]["max_tokens"], 768);
    assert_eq!(req[1]["thinking"]["type"], "enabled");
    assert_eq!(req[1]["max_tokens"], 2048);
    assert_eq!(
        req[1]["messages"].as_array().unwrap().last().unwrap()["tool_call_id"],
        "once"
    );
    let usage = f.state.usage.summary();
    assert_eq!(usage["totals"]["retries"], 0, "工具续轮不是模型重试");
    assert_eq!(usage["totals"]["empty_content"], 0, "调用工具允许无正文");
    assert_eq!(usage["totals"]["reply_attempts"], 1);
    assert_eq!(usage["totals"]["reasoning_tokens"], Value::Null);
    assert_eq!(usage["totals"]["reasoning_checked"], 0);
    assert_eq!(
        f.state.inner.lock().await.notes.notes["flower"].content,
        "jasmine"
    );
}

#[tokio::test]
async fn complex_turn_preserves_the_receipt_and_never_repeats_a_tool_on_retry() {
    let f = deepseek().await;
    let mut tool = note();
    tool["choices"][0]["message"]["reasoning_content"] = json!("round-private-synthetic");
    script(&f, [tool, exhausted(2048), content("茉莉已记下。")]).await;
    let reply = submit(
        &f.state,
        owner("对比两种花的优缺点，分析后记下合适的花名。"),
    )
    .await;
    assert_eq!(reply["delivery_pending"], true);
    let req = f.model.requests.lock().await;
    assert_eq!(req.len(), 3);
    for request in &req[..2] {
        assert!(offers_tools(request));
        assert_eq!(request["thinking"]["type"], "enabled");
        assert_eq!(request["max_tokens"], 2048);
    }
    assert_eq!(req[2]["thinking"]["type"], "disabled");
    assert_eq!(req[2]["max_tokens"], 2048);
    assert!(req[2].get("tools").is_none() && req[2].get("tool_choice").is_none());
    assert_eq!(req[1]["messages"], req[2]["messages"]);
    let history = req[2]["messages"].as_array().unwrap();
    assert_eq!(
        history[history.len() - 2]["reasoning_content"],
        "round-private-synthetic"
    );
    assert_eq!(history.last().unwrap()["tool_call_id"], "once");
    let u = f.state.usage.summary();
    assert_eq!(u["by_purpose"]["tool_followup"]["retries"], 1);
    assert_eq!(u["by_purpose"]["chat"]["retries"], 0);
    assert!(!u.to_string().contains("round-private-synthetic"));
    let g = f.state.inner.lock().await;
    assert_eq!(
        g.tool_log.iter().filter(|r| r.tool == "save_note").count(),
        1
    );
    assert_eq!(g.notes.notes["flower"].content, "jasmine");
}

#[tokio::test]
async fn truncated_tool_calls_are_never_executed_even_on_the_last_try() {
    let f = deepseek().await;
    let mut tool = note();
    tool["choices"][0]["finish_reason"] = json!("length");
    script(&f, [tool.clone(), tool]).await;
    let reply = submit(&f.state, owner("存个花名。")).await;
    assert_ne!(reply["delivery_pending"], true);
    assert_eq!(f.model.requests.lock().await.len(), 2);
    let g = f.state.inner.lock().await;
    assert!(!g.notes.notes.contains_key("flower"));
    assert!(!g.tool_log.iter().any(|r| r.tool == "save_note"));
    let u = f.state.usage.summary();
    assert_eq!(u["totals"]["truncated"], 2);
    assert_eq!(u["totals"]["completed"], 0);
}

#[tokio::test]
async fn a_malformed_batch_cannot_execute_its_valid_prefix() {
    let f = deepseek().await;
    let mut tool = note();
    tool["choices"][0]["message"]["tool_calls"].as_array_mut().unwrap().push(
        json!({"id":"broken","type":"function","function":{"name":"save_note","arguments":"{"}}));
    script(&f, [tool, content("可以再确认一下吗？")]).await;
    submit(&f.state, owner("存两个花名。")).await;
    let g = f.state.inner.lock().await;
    assert!(!g.notes.notes.contains_key("flower"));
    assert!(!g.tool_log.iter().any(|r| r.tool == "save_note"));
    let req = f.model.requests.lock().await;
    assert_eq!(req.len(), 2);
    assert!(req.iter().all(offers_tools));
    assert_eq!(req[0]["messages"], req[1]["messages"]);
    let u = f.state.usage.summary();
    assert_eq!(u["recent"][0]["outcome"], "invalid_tools");
    assert_eq!(u["totals"]["empty_content"], 0);
}

#[tokio::test]
async fn empty_length_and_retry_cost_survive_both_status_paths() {
    let f = deepseek().await;
    let s = &f.state;
    let mut recovered = content("你指的是哪一张？");
    recovered["usage"] = json!({"output_tokens":10,"output_tokens_details":{"reasoning_tokens":0}});
    script(&f, [exhausted(768), recovered]).await;
    submit(s, owner("这个图")).await;
    let req = f.model.requests.lock().await;
    assert_eq!(req.len(), 2);
    assert!(req.iter().all(offers_tools));
    assert!(req.iter().all(|r| r["thinking"]["type"] == "disabled"));
    assert_eq!(req[1]["max_tokens"], 1024);
    let status = api_status(
        State(s.clone()),
        headers(),
        Query(TokenQuery {
            token: None,
            room_id: None,
            after: None,
        }),
    )
    .await
    .unwrap()
    .0;
    let neural = api_neural_status(State(s.clone()), headers())
        .await
        .unwrap()
        .0;
    let ledger = &status["model_http"];
    assert_eq!(ledger, &neural["model_http"]);
    let totals = &ledger["totals"];
    assert_eq!(totals, &ledger["by_purpose"]["chat"]);
    assert_eq!(totals["attempts"], 2);
    assert_eq!(totals["reply_attempts"], 2);
    assert_eq!(totals["empty_content"], 1);
    assert_eq!(totals["reasoning_tokens"], 768);
    assert_eq!(totals["reasoning_checked"], 2);
    assert_eq!(totals["reasoning_exhausted"], 1);
    assert_eq!(totals["truncated"], 1);
    assert_eq!(totals["retries"], 1);
    assert_eq!(totals["retry_succeeded"], 1);
    let trace = &ledger["recent"];
    assert_eq!(trace[0]["max_tokens"], 768);
    assert_eq!(trace[0]["thinking"], false);
    assert_eq!(trace[0]["reasoning_exhausted"], true);
    assert_eq!(trace[1]["retry"], true);
    assert_eq!(trace[1]["reasoning_exhausted"], false);
    assert!(totals["retry_duration_ms"].as_u64().unwrap() >= 4);
    assert_eq!(totals["retry_duration_ms"], trace[1]["duration_ms"]);
    assert!(!ledger.to_string().contains("private-synthetic-field"));
    assert!(!ledger.to_string().contains("这个图"));
}

#[tokio::test]
async fn an_unsupported_switch_is_not_reintroduced_on_retry() {
    let f = deepseek().await;
    f.model
        .responses
        .lock()
        .await
        .push_back((StatusCode::BAD_REQUEST, json!({})));
    script(&f, [content("好呀。")]).await;
    submit(&f.state, owner("早啊。")).await;
    let req = f.model.requests.lock().await;
    assert_eq!(req.len(), 2);
    assert_eq!(req[0]["thinking"]["type"], "disabled");
    assert!(req[1].get("thinking").is_none());
    assert_eq!(req[0]["tools"], req[1]["tools"]);
    assert_eq!(f.state.usage.summary()["totals"]["reply_attempts"], 1);
}

#[tokio::test]
async fn a_non_deepseek_model_keeps_its_native_payload() {
    let f = Fixture::new().await;
    submit(&f.state, owner("帮我分析下这两段代码的复杂度。")).await;
    let req = f.model.requests.lock().await;
    assert_eq!(req.len(), 1);
    assert!(offers_tools(&req[0]) && req[0].get("thinking").is_none());
    assert_eq!(req[0]["max_tokens"], 768);
}

#[tokio::test]
async fn a_visual_owner_turn_cannot_prefetch_working_notes() {
    let f = vision::fixture().await;
    let inbound = parse_platform_webhook("onebot", &owner("记一下，花叫茉莉。")).unwrap();
    let img = MediaAttachment {
        kind: "image".into(),
        media_url: None,
        mime_type: "image/jpeg".into(),
        summary: "图".into(),
        width: None,
        height: None,
    };
    f.state
        .ingest_with_media(
            inbound,
            -1,
            Some(InputMedia::Image(
                img,
                "data:image/jpeg;base64,FLOWER".into(),
            )),
        )
        .await;
    let req = f.model.requests.lock().await;
    assert_eq!(req.len(), 1);
    assert_eq!(req[0]["model"], "vision");
    assert!(req[0].get("tools").is_none());
    assert!(
        req[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["role"] != "tool")
    );
    assert!(f.state.inner.lock().await.tool_log.is_empty());
}

#[tokio::test]
async fn a_complex_question_without_permissions_can_reason_but_never_gains_tools() {
    let f = deepseek().await;
    let mut unfinished = content("这句还没有");
    unfinished["choices"][0]["finish_reason"] = json!("length");
    script(&f, [unfinished.clone(), unfinished]).await;
    let result = submit(&f.state, dm(881, "帮我分析这两种算法的复杂度。", true)).await;
    assert_ne!(result["delivery_pending"], true);
    assert!(
        delivery::claim(&f.state, headers(), "qq", "905")
            .await
            .is_none()
    );
    let req = f.model.requests.lock().await;
    assert_eq!(req.len(), 2);
    assert!(req.iter().all(|r| r.get("tools").is_none()));
    assert_eq!(req[0]["thinking"]["type"], "enabled");
    assert_eq!(req[1]["thinking"]["type"], "disabled");
    assert!(req.iter().all(|r| r["max_tokens"] == 2048));
}
