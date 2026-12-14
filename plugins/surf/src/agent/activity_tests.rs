// SPDX-License-Identifier: GPL-3.0-only
//! 用真实调度模式、工具分发和回执结算跑一轮。只替换模型和外部网络。

use super::tests::{empty_completion, host, private_msg};
use super::*;
use crate::{mc, plan, qq_port::NoQq, store::memory::InMemoryMemoryCardStore};
use serde_json::json;

const KEY: &str = "private:10001";
const NOW: f64 = 1_793_000_000_000.0;

fn owner() -> Host {
    let mut host = host();
    host.handle_message(
        &private_msg("私聊里的暗号"),
        &mut InMemoryMemoryCardStore::new(),
        NOW,
    );
    host.conversations
        .get_mut(KEY)
        .unwrap()
        .set("agentToken", Val::str("t"));
    host
}

async fn wake(host: &mut Host, key: &str, mode: TurnMode) -> TurnPrep {
    let options = AgentOptions {
        mode,
        ..Default::default()
    };
    let live = begin_run(host, key, "wake", &mut NoQq, NOW, options).await;
    prep_turn(
        host,
        &mut InMemoryMemoryCardStore::new(),
        &mut NoQq,
        live,
        NOW,
    )
    .await
}

fn request(prep: TurnPrep) -> (CompletionRequest, LiveLoop) {
    let TurnPrep::NeedCompletion { request, live } = prep else {
        panic!("应该进入模型回合");
    };
    (request, *live)
}

fn offered(req: &CompletionRequest) -> Vec<&str> {
    let mut names: Vec<_> = req
        .tools
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    names
}

async fn calls(
    host: &mut Host,
    live: LiveLoop,
    calls: &[(&str, Value)],
) -> (CompletionRequest, LiveLoop) {
    let tool_calls = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| ToolCall {
            id: i.to_string(),
            name: name.to_string(),
            arguments: args.clone(),
        })
        .collect();
    let completion = Completion {
        tool_calls,
        ..empty_completion()
    };
    request(
        absorb_completion(
            host,
            &mut InMemoryMemoryCardStore::new(),
            &mut NoQq,
            live,
            Ok(completion),
            NOW,
        )
        .await,
    )
}

fn replies(req: &CompletionRequest) -> Vec<Value> {
    req.messages
        .iter()
        .filter(|m| m.role == "tool")
        .map(|m| serde_json::from_str(&m.content).unwrap())
        .collect()
}

fn search_plan() -> Value {
    json!({"key":KEY, "token":"t", "action":"add", "title":"观星", "goal":"查月相", "verify":"web_search", "dueInMinutes":5})
}

#[tokio::test]
async fn checkin_can_only_add_verified_one_off_activities() {
    tools::tests::install_fake();
    let mut host = owner();
    host.plans = plan::checkin_rows(KEY, NOW);
    let run = plan::mark_running(&mut host.plans[0], NOW);
    let (req, live) = request(wake(&mut host, KEY, TurnMode::Plan(run)).await);
    assert_eq!(offered(&req), [plan::PLAN_TOOL]);
    let mut command = search_plan();
    command["verify"] = json!("true");
    let (req, _) = calls(
        &mut host,
        live,
        &[
            ("plans", command),
            ("web_search", json!({"query":"天文"})),
            ("plans", search_plan()),
        ],
    )
    .await;
    let results = replies(&req);
    assert!(results[0]["error"].is_string() && results[1]["error"].is_string());
    assert_eq!(results[2]["plan"]["verify"], "web_search");
    let activities: Vec<_> = host.plans.iter().filter(|p| !plan::is_checkin(p)).collect();
    assert_eq!(activities.len(), 1);
    assert!(plan::is_autonomous(activities[0]));
}

#[tokio::test]
async fn activity_needs_one_matching_receipt_and_recall_stays_in_its_chat() {
    tools::tests::install_fake();
    let mut host = owner();
    let mut row = plan::build_activity(&Val::from_json(&search_plan()), KEY, NOW).unwrap();
    let run = plan::mark_running(&mut row, NOW);
    let done =
        json!({"key":KEY,"token":"t","action":"done","planId":row.get("id").as_str().unwrap()});
    host.plans.push(row);
    let (req, live) = request(wake(&mut host, KEY, TurnMode::Plan(run)).await);
    assert_eq!(offered(&req), [mc::MC_STATUS_TOOL, "plans", "web_search"]);
    let (req, live) = calls(
        &mut host,
        live,
        &[
            ("plans", done.clone()),
            ("web_search", json!({"query":"天文 初次私密查询"})),
            ("web_search", json!({"query":"摄影 第二次私密查询"})),
        ],
    )
    .await;
    let results = replies(&req);
    assert!(results[0]["error"].is_string());
    assert_eq!(results[1]["ok"], true);
    assert!(results[2]["error"].is_string());
    assert_eq!(offered(&req), [plan::PLAN_TOOL]);
    assert!(host.plans_dirty);
    let (req, _) = calls(&mut host, live, &[("plans", done)]).await;
    assert_eq!(plan::status_of(&host.plans[0]), plan::STATUS_DONE);
    assert!(req.tools.is_empty());
    host.conversations
        .insert("private:10002".into(), Val::obj());
    for key in [KEY, "private:10002"] {
        let (req, _) = request(wake(&mut host, key, TurnMode::Chat).await);
        let has = |s: &str| req.messages.iter().any(|m| m.content.contains(s));
        assert_eq!(has("近期经历·本会话回执"), key == KEY);
        assert_eq!(has("天文"), key == KEY);
        assert!(!has("初次私密查询") && !has("第二次私密查询"));
    }
}

#[tokio::test]
async fn game_guests_cannot_see_private_context_or_take_actions() {
    let mut host = owner();
    let receipt = ToolOutcome::from_parts(Val::obj().with("fished", true), false, false, false);
    crate::experiences::record_tool(
        host.conversations.get_mut(KEY).unwrap(),
        mc::MC_FISH_TOOL,
        &receipt,
        NOW,
    );
    let (req, live) = request(wake(&mut host, KEY, TurnMode::Game { owner: false }).await);
    assert_eq!(offered(&req), [mc::MC_CHAT_TOOL, mc::MC_STATUS_TOOL]);
    for msg in req.messages {
        assert!(
            !msg.content.contains("私聊里的暗号") && !msg.content.contains("近期经历·本会话回执")
        );
    }
    let args = json!({"key":KEY,"token":"t"});
    let (req, _) = calls(&mut host, live, &[(mc::MC_FISH_TOOL, args)]).await;
    assert!(
        replies(&req)[0]["error"]
            .as_str()
            .unwrap()
            .contains("没有这项权限")
    );
    let (req, _) = request(wake(&mut host, KEY, TurnMode::Game { owner: true }).await);
    assert!(offered(&req).contains(&mc::MC_FISH_TOOL));
    assert!(offered(&req).iter().all(|name| name.starts_with("mc_bot_")));
}

#[tokio::test]
async fn background_and_game_never_borrow_the_owner_budget_exemption() {
    let mut host = owner();
    host.cfg.token_guard.enabled = true;
    host.cfg.token_guard.max_daily_cost_cny = 1.0;
    host.cfg.seed_daily_cost(NOW, 1.0);
    host.plans = plan::checkin_rows(KEY, NOW);
    let run = plan::mark_running(&mut host.plans[0], NOW);
    for mode in [
        TurnMode::Plan(run),
        TurnMode::Background,
        TurnMode::Game { owner: true },
        TurnMode::Tick,
    ] {
        let TurnPrep::Done(report) = wake(&mut host, KEY, mode).await else {
            panic!("{mode:?} 超预算仍调用模型");
        };
        assert!(report.stopped.unwrap().contains("额度"));
    }
    request(wake(&mut host, KEY, TurnMode::Chat).await);
}
