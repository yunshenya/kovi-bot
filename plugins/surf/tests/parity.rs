// SPDX-License-Identifier: GPL-3.0-only
//! Parity harness: every case in `tests/fixtures/cases.json` is run through
//! the Rust port and compared with `tests/fixtures/expected.json`, which
//! `parity/driver.mjs` produced by running the real surfcore functions
//! (baseline commit recorded in the fixture) with the same virtual clock and
//! fixed RNG sequence.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value as J;
use surf::js::{self, Val};
use surf::rng::SeqRng;
use surf::token_guard::{DEFAULT_TZ, TokenGuard};
use surf::wake_trigger::{AddressMatcher, RateGate};
use surf::*;

#[path = "parity_p2/memory.rs"]
mod p2_memory;
#[path = "parity_p2/purpose.rs"]
mod p2_purpose;

const CASES: &str = include_str!("fixtures/cases.json");
const EXPECTED: &str = include_str!("fixtures/expected.json");

fn ser<T: Serialize>(t: &T) -> Val {
    Val::from_json(&serde_json::to_value(t).expect("serialize"))
}

/// JS default parameter: `undefined` → default, anything else passes through.
fn dflt(v: &Val, d: Val) -> Val {
    if v.is_undefined() { d } else { v.clone() }
}

/// `x ?? undefined` (the driver maps `null` to `undefined` for some args).
fn nn(v: &Val) -> Val {
    if v.is_nullish() {
        Val::Undefined
    } else {
        v.clone()
    }
}

fn strs(v: &Val) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().map(Val::to_js_string).collect())
        .unwrap_or_default()
}

fn rng_of(case: &Val) -> SeqRng {
    let seq = match case.get("rng") {
        Val::Arr(a) => a.clone(),
        _ => match case.get("args").get("rng") {
            Val::Arr(a) => a.clone(),
            _ => Vec::new(),
        },
    };
    SeqRng::new(seq.iter().map(Val::to_number).collect())
}

fn assess(input: &Val, now: f64) -> Option<closure::Assessment> {
    if input.is_nullish() {
        None
    } else {
        Some(closure::assess_conversation_closure(input, now))
    }
}

fn turn_script(a: &Val) -> Val {
    let mut g = turn_guard::TurnGuard::new(turn_guard::TurnGuardConfig::from_val(a.get("options")));
    let mut out = vec![Val::obj().with("config", ser(&g.config))];
    let now = CASE_TABLE_NOW.with(|n| *n.borrow());
    for op in a.get("ops").as_array().unwrap_or_default() {
        let o = op.as_array().unwrap();
        let name = o[0].to_js_string();
        let sid = o[1].to_js_string();
        let arg = |i: usize| o.get(i).cloned().unwrap_or(Val::Undefined);
        let result = match name.as_str() {
            "begin" => {
                let s = g.begin(&sid, "k", now);
                Val::obj()
                    .with("steps", s.steps as f64)
                    .with("stopped", s.stopped)
            }
            "step" => g.note_step(&sid).map_or(Val::Null, |r| ser(&r)),
            "error" => g
                .note_tool_error(
                    &sid,
                    &arg(2).to_string_or_empty(),
                    &arg(3).to_string_or_empty(),
                )
                .map_or(Val::Null, |r| ser(&r)),
            "budget" => g
                .note_budget_exhausted(&sid, arg(2))
                .map_or(Val::Null, |r| ser(&r)),
            "end" => {
                g.end(&sid);
                Val::Null
            }
            other => panic!("unknown op {other}"),
        };
        let s = g.get(&sid);
        out.push(
            Val::obj()
                .with("op", name.as_str())
                .with("result", result)
                .with("steps", s.map_or(Val::Null, |s| Val::Num(s.steps as f64)))
                .with("stopped", s.map_or(Val::Null, |s| Val::Bool(s.stopped))),
        );
    }
    Val::Arr(out)
}

thread_local! {
    static CASE_TABLE_NOW: std::cell::RefCell<f64> = const { std::cell::RefCell::new(0.0) };
}

fn run(fname: &str, a: &Val, case: &Val) -> Result<Val, String> {
    let now = case.get("now").to_number();
    let s = |k: &str| a.get(k).to_string_or_empty();
    let fish_cfg = |v: &Val| fish_guard::normalize_qq_fish_guard(v);
    Ok(match fname {
        "isHardDirectWakeReason" => {
            wake_policy::is_hard_direct_wake_reason(a.get("reason").as_str()).into()
        }
        "hasStrictDirectUnread" => {
            let o = a.get("opts");
            wake_policy::has_strict_direct_unread(
                a.get("unread"),
                &o.get("selfNickname").to_string_or_empty(),
                o.get("includeOwner").truthy(),
            )
            .into()
        }
        "normalizeGroupPolicy" => ser(&group_policy::normalize_group_policy(&nn(a.get("raw")))),
        "groupTier" => ser(&group_policy::group_tier(
            &dflt(a.get("key"), Val::str("")).to_js_string(),
            dflt(a.get("memberCount"), Val::Num(0.0)).to_number(),
            dflt(a.get("activityCount"), Val::Num(0.0)).to_number(),
            a.get("policy"),
        )),
        "shouldSkipTriggerForTier" => {
            group_policy::should_skip_trigger_for_tier(a.get("reason").as_str(), &s("tier")).into()
        }
        "looksLikeUnfinished" => v2_wait::looks_like_unfinished(&s("text")).into(),
        "sensitiveTest" => sensitive::is_sensitive(&a.get("text").to_js_string()).into(),
        "evaluateWakeBudget" => ser(&token_guard::evaluate_wake_budget(
            &dflt(a.get("key"), Val::str("")).to_js_string(),
            &dflt(a.get("wakeTimes"), Val::Arr(vec![])),
            now,
            &TokenGuard::from_val(a.get("guard")),
            &dflt(a.get("cost"), Val::Null),
            a.get("direct").truthy(),
            DEFAULT_TZ,
        )),
        "evaluateOutbound" => ser(&token_guard::evaluate_outbound(
            dflt(a.get("used"), Val::Num(0.0)).to_number(),
            dflt(a.get("count"), Val::Num(1.0)).to_number(),
            &TokenGuard::from_val(a.get("guard")),
        )),
        "localDayStart" => {
            token_guard::local_day_start(a.get("now").to_number(), DEFAULT_TZ).into()
        }
        "msUntilNextLocalDay" => {
            token_guard::ms_until_next_local_day(a.get("now").to_number(), DEFAULT_TZ).into()
        }
        "turnGuardScript" => turn_script(a),
        "isExpectedToolError" => turn_guard::is_expected_tool_error(&s("text")).into(),
        "normalizeQqFishGuard" => fish_cfg(&nn(a.get("raw"))).to_val(),
        "isFishName" => fish_guard::is_fish_name(&s("name"), &fish_cfg(a.get("guard"))).into(),
        "isFishGroupName" => {
            fish_guard::is_fish_group_name(&s("name"), &fish_cfg(a.get("guard"))).into()
        }
        "assessFishDensity" => {
            let o = a.get("opts");
            fish_guard::assess_fish_density(
                a.get("messages"),
                now,
                &fish_cfg(o.get("guard")),
                &dflt(o.get("groupName"), Val::str("")).to_js_string(),
                &dflt(o.get("groupId"), Val::str("")),
            )
            .to_val()
        }
        "fishGuardReasonText" => {
            fish_guard::fish_guard_reason_text(a.get("assessment"), now).into()
        }
        "fishGuardPromptLine" => fish_guard::fish_guard_prompt_line(
            a.get("assessment"),
            a.get("opts").get("bypass").truthy(),
            now,
        )
        .into(),
        "appendFishGuardTrigger" => {
            let o = a.get("opts");
            let mut state = a.get("state").clone();
            fish_guard::append_fish_guard_trigger(
                &mut state,
                &dflt(o.get("key"), Val::str("")).to_js_string(),
                &dflt(o.get("groupName"), Val::str("")).to_js_string(),
                &dflt(o.get("until"), Val::Num(0.0)),
                now,
                &dflt(o.get("assessment"), Val::obj()),
            );
            state
        }
        "normalizeClosureConfig" => ser(&closure::normalize_closure_config(&nn(a.get("raw")))),
        "classifyMessage" => ser(&closure::classify_message(a.get("msg"))),
        "assessConversationClosure" => {
            ser(&closure::assess_conversation_closure(a.get("input"), now))
        }
        "formatClosureRecord" => closure::format_closure_record(a.get("record"), now).into(),
        "closurePromptBlock" => {
            let o = a.get("opts");
            closure::closure_prompt_block(
                assess(a.get("input"), now).as_ref(),
                o.get("record"),
                now,
                o.get("config"),
            )
            .into()
        }
        "makeClosureRecord" => {
            let o = a.get("opts");
            closure::make_closure_record(
                &dflt(o.get("key"), Val::str("")),
                &dflt(o.get("kind"), Val::str("group")),
                assess(a.get("input"), now).as_ref(),
                &dflt(o.get("body"), Val::obj()),
                now,
                o.get("config"),
            )
            .to_val()
        }
        "normalizeClosureRecord" => {
            closure::normalize_closure_record(a.get("raw"), a.get("config"))
                .map_or(Val::Null, |r| r.to_val())
        }
        "closureSuppressesWake" => {
            closure::closure_suppresses_wake(a.get("record"), a.get("reason").as_str(), now).into()
        }
        "reopenClosure" => {
            closure::reopen_closure(a.get("record"), a.get("opts").get("reason"), now)
                .unwrap_or(Val::Null)
        }
        "closeGate" => ser(&closure::close_gate(
            assess(a.get("input"), now).as_ref(),
            a.get("config"),
        )),
        "buildContextSnapshot" => {
            let o = a.get("opts");
            let mut rng = rng_of(case);
            context_snapshot::build_context_snapshot(
                &dflt(o.get("key"), Val::str("")),
                &dflt(o.get("st"), Val::obj()),
                &dflt(o.get("include"), Val::Null),
                &dflt(o.get("caps"), Val::obj()),
                &dflt(o.get("afterSeq"), Val::Num(0.0)),
                dflt(o.get("now"), Val::Num(now)).to_number(),
                &mut rng,
            )
        }
        "jsRadix36" => js::to_radix36(a.get("value").to_number()).into(),
        "compactModelMessage" => model_view::compact_model_message(a.get("message")),
        "compactModelData" => model_view::compact_model_data(a.get("data")),
        "serializeModelData" => model_view::serialize_model_data(a.get("data")).into(),
        "mdToPlain" => md_to_plain::md_to_plain(a.get("md")).into(),
        "splitForQQ" => Val::Arr(
            md_to_plain::split_for_qq(&s("text"), &nn(a.get("max")))
                .into_iter()
                .map(Val::from)
                .collect(),
        ),
        "truncateText" => md_to_plain::truncate_text(a.get("value"), &nn(a.get("max"))).into(),
        "truncateTextTail" => {
            md_to_plain::truncate_text_tail(a.get("value"), &nn(a.get("max"))).into()
        }
        "splitLongSegment" => Val::Arr(
            send::split_long_segment(a.get("segment"), &nn(a.get("max")))
                .into_iter()
                .map(Val::from)
                .collect(),
        ),
        "singleLineForQQ" => send::single_line_for_qq(a.get("text")).into(),
        "computeGapsV2" => {
            let mut rng = rng_of(case);
            let g = send::compute_gaps_v2(
                a.get("messages"),
                a.get("gapMode"),
                a.get("gapMs"),
                a.get("gaps"),
                a.get("sendCfg"),
                &mut rng,
            );
            Val::Arr(g.into_iter().map(Val::from).collect())
        }
        "wakePriorityV2" => wake_trigger::wake_priority_v2(a.get("reason")).into(),
        "isDirectedAtAi" => AddressMatcher::surfcore_default(vec![])
            .is_directed_at_ai(a.get("text"))
            .into(),
        "isDirectAddress" => AddressMatcher::surfcore_default(strs(a.get("mustReplyKeywords")))
            .is_direct_address(
                a.get("text"),
                a.get("selfId"),
                &s("kind"),
                &s("selfNickname"),
            )
            .into(),
        "evaluateWakeTriggerV2" => {
            let mut rng = rng_of(case);
            AddressMatcher::surfcore_default(vec![])
                .evaluate_wake_trigger_v2(
                    a.get("triggers"),
                    a.get("event"),
                    &s("kind"),
                    a.get("plain"),
                    a.get("quoteTargetIsSelf").truthy(),
                    a.get("large").truthy(),
                    &s("selfNickname"),
                    &mut rng,
                )
                .map_or(Val::Null, Val::from)
        }
        "rateLimitGateV2" => {
            let times: Vec<f64> = a
                .get("wakeTimes")
                .as_array()
                .unwrap_or_default()
                .iter()
                .map(Val::to_number)
                .collect();
            let mut tg = Val::obj()
                .with("enabled", true)
                .with("directBypassGap", true);
            if let Val::Obj(m) = a.get("tokenGuard") {
                for (k, v) in m {
                    tg.set(k, v.clone());
                }
            }
            match wake_trigger::rate_limit_gate_v2(
                &times,
                now,
                a.get("maxWakePerMinute"),
                a.get("maxWakePerHour"),
                a.get("directWake").truthy(),
                &tg,
            ) {
                RateGate::Pass => Val::obj().with("deferred", false),
                RateGate::Deferred { retry_in_ms } => Val::obj()
                    .with("deferred", true)
                    .with("retryInMs", retry_in_ms),
            }
        }
        "batchWindowMs" => wake_trigger::batch_window_ms(a.get("batchWindowMs")).into(),
        "personaSceneFromKey" => {
            persona_layers::persona_scene_from_key(&s("key"), &s("platform")).into()
        }
        "composePersonaLayers" => ser(&persona_layers::compose_persona_layers(a.get("opts"))),
        "parseRoleSections" => ser(&role_card::parse_role_sections(&s("text"))),
        "selectRoleText" => role_card::select_role_text(&s("text"), &s("mode")).into(),
        "parseCnyText" => token_budget::parse_cny_text(a.get("input"))
            .ok()
            .flatten()
            .map_or(Val::Null, Val::from),
        "parseTokenText" => token_budget::parse_token_text(a.get("input"))
            .ok()
            .flatten()
            .map_or(Val::Null, Val::from),
        "normalizeLimitPair" => ser(&token_budget::normalize_limit_pair(a.get("input"))?),
        "normalizeLimits" => {
            token_budget::normalize_limits(a.get("input"), &token_budget::default_limits())?
                .to_val()
        }
        "normalizeUsage" => ser(&token_budget::normalize_usage(a.get("input"))),
        "collectHits" => {
            let o = a.get("opts");
            let threshold = dflt(o.get("threshold"), Val::Num(1.0)).to_number();
            let scopes = if o.get("scopes").is_undefined() {
                token_budget::all_scopes()
            } else {
                strs(o.get("scopes"))
            };
            ser(&token_budget::collect_hits(
                a.get("usage"),
                a.get("limits"),
                threshold,
                &scopes,
            )?)
        }
        "evaluateBudget" => {
            let o = a.get("opts");
            let scopes = if o.get("scopes").is_undefined() {
                token_budget::all_scopes()
            } else {
                strs(o.get("scopes"))
            };
            token_budget::evaluate_budget(a.get("usage"), a.get("limits"), &scopes)?.to_val()
        }
        "collectAlerts" => ser(&token_budget::collect_alerts(
            a.get("usage"),
            a.get("limits"),
        )?),
        "formatMoney" => token_budget::format_money(a.get("value")).into(),
        "formatTokens" => token_budget::format_tokens(a.get("value")).into(),
        "blockMessage" => {
            let limits =
                token_budget::normalize_limits(a.get("limits"), &token_budget::default_limits())?
                    .to_val();
            let v = token_budget::evaluate_budget(
                a.get("usage"),
                &limits,
                &token_budget::all_scopes(),
            )?;
            token_budget::block_message(&v.hits, token_budget::BLOCK_MESSAGE_PREFIX).into()
        }
        "localDayKey" => token_budget::local_day_key(a.get("now").to_number(), DEFAULT_TZ).into(),
        "closureStatus" => closure::closure_status(a.get("record"), now).unwrap_or(Val::Null),
        other => p2_memory::run(other, a, case)
            .or_else(|| p2_purpose::run(other, a, case))
            .unwrap_or_else(|| panic!("no Rust handler for {other}"))?,
    })
}

/// Structural equality: numbers as f64, objects as unordered maps.
fn same(a: &J, b: &J) -> bool {
    match (a, b) {
        (J::Number(x), J::Number(y)) => x.as_f64() == y.as_f64(),
        (J::Array(x), J::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q))
        }
        (J::Object(x), J::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

#[test]
fn surfcore_parity() {
    let cases: J = serde_json::from_str(CASES).unwrap();
    let expected: J = serde_json::from_str(EXPECTED).unwrap();
    assert!(
        expected["surfcoreCommit"]
            .as_str()
            .unwrap()
            .starts_with(cases["surfcoreCommit"].as_str().unwrap())
    );
    CASE_TABLE_NOW.with(|n| *n.borrow_mut() = cases["now"].as_f64().unwrap());
    let results = &expected["results"];
    let mut per_fn: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut failures = Vec::new();
    // Deserialize straight into `Val` so object key order survives
    // (serializeModelData output depends on it).
    let ordered: Val = serde_json::from_str(CASES).unwrap();
    for (c, case) in cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .zip(ordered.get("cases").as_array().unwrap())
    {
        let id = c["id"].as_str().unwrap();
        let fname = c["fn"].as_str().unwrap();
        let got = std::panic::catch_unwind(|| run(fname, case.get("args"), case));
        let want = &results[id];
        let got_j = match got {
            Ok(Ok(v)) => {
                serde_json::json!({ "ok": serde_json::from_str::<J>(&v.to_json_string()).unwrap_or(J::Null) })
            }
            Ok(Err(e)) => serde_json::json!({ "error": e }),
            Err(_) => serde_json::json!({ "panic": true }),
        };
        let e = per_fn.entry(fname.to_string()).or_default();
        e.0 += 1;
        if same(&got_j, want) {
            e.1 += 1;
        } else {
            failures.push(format!("{id} {fname}\n  want {want}\n  got  {got_j}"));
        }
    }
    let total: usize = per_fn.values().map(|v| v.0).sum();
    let passed: usize = per_fn.values().map(|v| v.1).sum();
    for (f, (n, p)) in &per_fn {
        eprintln!("{f:28} {p}/{n}");
    }
    eprintln!("parity: {passed}/{total} cases, {} functions", per_fn.len());
    assert!(
        failures.is_empty(),
        "{} parity failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
