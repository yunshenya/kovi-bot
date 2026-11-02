// SPDX-License-Identifier: GPL-3.0-only
//! P2 parity handlers for the purpose engine (`plugins/surf/parity/p2-purpose.mjs`).
//! Returns `None` for function names this module does not own.
use surf::js::Val;
use surf::purpose_engine as pe;
use surf::rng::{Rng, SeqRng};

/// Copy of `rng_of` in `tests/parity.rs`.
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

/// `a.now ?? case.now`.
fn now_of(a: &Val, case: &Val) -> f64 {
    if a.get("now").is_undefined() {
        case.get("now").to_number()
    } else {
        a.get("now").to_number()
    }
}

/// JS default: `undefined` → `DEFAULT_PURPOSE_CONFIG`.
fn cfg(a: &Val) -> &Val {
    if a.get("config").is_undefined() {
        pe::default_purpose_config()
    } else {
        a.get("config")
    }
}

/// JS default: `undefined` → `DEFAULT_DRIVES`.
fn drv(a: &Val) -> &Val {
    if a.get("drives").is_undefined() {
        pe::default_drives()
    } else {
        a.get("drives")
    }
}

fn obj() -> Val {
    Val::obj()
}

fn script(a: &Val, rng: &mut dyn Rng) -> Val {
    let now0 = a.get("now").to_number();
    let mut state = if a.get("fresh").truthy() {
        pe::create_purpose_state(now0)
    } else {
        a.get("state").clone()
    };
    let config = cfg(a);
    let env_base = a.get("env").clone();
    let steps = a.get("steps").as_array().unwrap_or(&[]).to_vec();
    let mut out: Vec<Val> = Vec::new();
    for step in steps {
        let parts = step.as_array().unwrap_or(&[]);
        let op = parts
            .first()
            .map(|v| v.to_string_or_empty())
            .unwrap_or_default();
        let rest = if parts.is_empty() {
            &parts[0..0]
        } else {
            &parts[1..]
        };
        let arg = |i: usize| rest.get(i).cloned().unwrap_or(Val::Undefined);
        let mut result = Val::Null;
        match op.as_str() {
            "ensureSchedule" => {
                pe::ensure_purpose_schedule(&mut state, arg(0).to_number(), config, rng);
            }
            "tick" => {
                let mut env = if env_base.is_object() {
                    env_base.clone()
                } else {
                    obj()
                };
                if let Val::Obj(entries) = arg(1) {
                    for (k, v) in entries {
                        env.set(&k, v);
                    }
                }
                result =
                    pe::evaluate_purpose_tick(arg(0).to_number(), config, &mut state, &env, rng);
            }
            "deliver" => {
                pe::mark_purpose_delivered(&mut state, arg(0).to_number(), &arg(1));
            }
            "outcome" => {
                pe::apply_purpose_outcome(
                    &mut state,
                    arg(0).to_number(),
                    config,
                    &arg(1),
                    &arg(2),
                    &arg(3),
                    &arg(4),
                    rng,
                );
            }
            "skip" => {
                pe::mark_purpose_skip(&mut state, arg(0).to_number(), &arg(1), arg(2).to_number());
            }
            other => panic!("unknown script op {other}"),
        }
        out.push(
            obj()
                .with("op", op)
                .with("result", result)
                .with("state", state.clone()),
        );
    }
    Val::Arr(out)
}

/// A panic here (RNG exhaustion, or a JS-shaped `TypeError`) maps to the same
/// `{error: message}` the real surfcore module produces.
pub fn run(fname: &str, a: &Val, case: &Val) -> Option<Result<Val, String>> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_inner(fname, a, case))) {
        Ok(out) => out,
        Err(payload) => Some(Err(panic_message(payload))),
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_string()
    }
}

fn run_inner(fname: &str, a: &Val, case: &Val) -> Option<Result<Val, String>> {
    let now = now_of(a, case);
    let result = match fname {
        "pe.localDateKey" => Val::Str(pe::local_date_key(now)),
        "pe.parseClock" => {
            let fallback = if a.get("fallback").is_undefined() {
                "08:00".to_string()
            } else {
                a.get("fallback").to_string_or_empty()
            };
            pe::parse_clock(a.get("value"), &fallback)
        }
        "pe.inQuietHours" => pe::in_quiet_hours(now, cfg(a)).into(),
        "pe.quietEndAfter" => pe::quiet_end_after(now, cfg(a)).into(),
        "pe.nextDayStartAfter" => pe::next_day_start_after(now, cfg(a)).into(),
        "pe.normalizePurposeConfig" => pe::normalize_purpose_config(
            a.get("input"),
            &obj().with("ownerQQ", a.get("ownerQQ").clone()),
        ),
        "pe.createPurposeState" => pe::create_purpose_state(now),
        "pe.normalizePurposeState" => {
            // Pending entries default `createdAt` from the ambient clock
            // (`Date.now()`, pinned to `case.now`), not the passed-in `now`.
            pe::normalize_purpose_state(a.get("raw"), case.get("now").to_number())
        }
        "pe.ensurePurposeDay" => {
            let mut state = a.get("state").clone();
            pe::ensure_purpose_day(&mut state, now);
            state
        }
        "pe.ensurePurposeSchedule" => {
            let mut state = a.get("state").clone();
            let mut rng = rng_of(case);
            pe::ensure_purpose_schedule(&mut state, now, cfg(a), &mut rng);
            state
        }
        "pe.planNextFire" => {
            let mut rng = rng_of(case);
            pe::plan_next_fire(
                now,
                cfg(a),
                a.get("lastRunAt").to_number(),
                a.get("countToday").to_number(),
                &mut rng,
            )
            .into()
        }
        "pe.evaluatePurposeTick" => {
            let mut state = a.get("state").clone();
            let mut rng = rng_of(case);
            let env = if a.get("env").is_undefined() {
                obj()
            } else {
                a.get("env").clone()
            };
            pe::evaluate_purpose_tick(now, cfg(a), &mut state, &env, &mut rng)
        }
        "pe.markPurposeDelivered" => {
            let mut state = a.get("state").clone();
            pe::mark_purpose_delivered(&mut state, now, a.get("planned"));
            state
        }
        "pe.markPurposeSkip" => {
            let mut state = a.get("state").clone();
            pe::mark_purpose_skip(
                &mut state,
                now,
                a.get("reason"),
                a.get("nextFireAt").to_number(),
            );
            state
        }
        "pe.applyPurposeOutcome" => {
            let mut state = a.get("state").clone();
            let mut rng = rng_of(case);
            pe::apply_purpose_outcome(
                &mut state,
                now,
                cfg(a),
                a.get("outcome"),
                a.get("text"),
                a.get("memo"),
                a.get("planned"),
                &mut rng,
            );
            state
        }
        "pe.prunePurposeState" => {
            let mut state = a.get("state").clone();
            pe::prune_purpose_state(&mut state, now, cfg(a));
            state
        }
        "pe.collectMaterials" => pe::collect_materials(
            now,
            cfg(a),
            a.get("ownerUin"),
            &a.get("roleName").to_string_or_empty(),
            a.get("conversations"),
            a.get("biliEntries"),
            a.get("memoryRecords"),
        ),
        "pe.textSimilarity" => pe::text_similarity(a.get("a"), a.get("b")).into(),
        "pe.isDuplicateText" => {
            let threshold = a.get("threshold").to_number();
            let threshold = if threshold.is_finite() {
                threshold
            } else {
                0.55
            };
            pe::is_duplicate_text(a.get("text"), a.get("history"), threshold).into()
        }
        "pe.normalizeDrives" => pe::normalize_drives(a.get("input")),
        "pe.needAffinity" => pe::need_affinity(a.get("text")),
        "pe.analyzePersona" => pe::analyze_persona(a.get("text")),
        "pe.appraiseMaterial" => pe::appraise_material(
            a.get("material"),
            &a.get("need").to_string_or_empty(),
            now,
            a.get("lastMasterAt").to_number(),
        )
        .into(),
        "pe.satisfyDrives" => {
            let outcome = if a.get("outcome").is_undefined() {
                "sent".to_string()
            } else {
                a.get("outcome").to_string_or_empty()
            };
            pe::satisfy_drives(
                a.get("drives"),
                &a.get("need").to_string_or_empty(),
                &a.get("action").to_string_or_empty(),
                &outcome,
            )
        }
        "pe.deriveDrives" => pe::derive_drives(
            drv(a),
            a.get("drivesAt").to_number(),
            a.get("materials"),
            now,
            a.get("lastMasterAt").to_number(),
            a.get("personaBias"),
        ),
        "pe.updateObservations" => Val::Arr(pe::update_observations(
            a.get("observations"),
            a.get("materials"),
            now,
            drv(a),
        )),
        "pe.normalizeGoals" => Val::Arr(pe::normalize_goals(a.get("goals"), now)),
        "pe.applyGoalFeedback" => {
            if let Some(goals) = a.get("goals").as_array() {
                let mut list = goals.to_vec();
                pe::apply_goal_feedback(&mut list, a.get("materials"), now);
                Val::Arr(list)
            } else {
                a.get("goals").clone()
            }
        }
        "pe.pruneGoals" => Val::Arr(pe::prune_goals(a.get("goals"), now)),
        "pe.formGoalHypotheses" => pe::form_goal_hypotheses(
            a.get("materials"),
            a.get("goals"),
            a.get("observations"),
            drv(a),
            now,
            a.get("lastMasterAt").to_number(),
            cfg(a),
            &a.get("roleName").to_string_or_empty(),
            a.get("persona"),
        ),
        "pe.goalToCandidate" => pe::goal_to_candidate(a.get("goal")).unwrap_or(Val::Null),
        "pe.minePurposeSeeds" => Val::Arr(pe::mine_purpose_seeds(
            a.get("materials"),
            now,
            &a.get("roleName").to_string_or_empty(),
            cfg(a),
            drv(a),
            a.get("history"),
            a.get("lastMasterAt").to_number(),
        )),
        "pe.selectPurpose" => {
            let mut rng = rng_of(case);
            pe::select_purpose(
                a.get("seeds"),
                a.get("goals"),
                a.get("pending"),
                a.get("history"),
                cfg(a),
                drv(a),
                now,
                a.get("lastMasterAt").to_number(),
                &mut rng,
            )
        }
        "pe.formatMaterialLine" => pe::format_material_line(a.get("material"), now).into(),
        "pe.buildPurposePrompt" => {
            let mut o = a.clone();
            o.set("now", Val::Num(now));
            Val::Str(pe::build_purpose_prompt(&o))
        }
        "pe.parsePurposeMemo" => pe::parse_purpose_memo(a.get("text")).unwrap_or(Val::Null),
        "pe.addPendingPurpose" => {
            let mut state = a.get("state").clone();
            let entry = pe::add_pending_purpose(
                &mut state,
                a.get("text"),
                &a.get("kind").to_string_or_empty(),
                &a.get("need").to_string_or_empty(),
                &a.get("action").to_string_or_empty(),
                &a.get("emotion").to_string_or_empty(),
                now,
                cfg(a),
            );
            obj()
                .with("entry", entry.unwrap_or(Val::Null))
                .with("pending", state.get("pending").clone())
        }
        "pe.resolvePendingPurpose" => {
            let mut state = a.get("state").clone();
            let removed =
                pe::resolve_pending_purpose(&mut state, &a.get("text").to_string_or_empty());
            obj()
                .with("removed", removed.unwrap_or(Val::Null))
                .with("pending", state.get("pending").clone())
        }
        "pe.summarizePurposeState" => pe::summarize_purpose_state(a.get("state"), cfg(a), now),
        "pe.purposeScript" => {
            let mut rng = rng_of(case);
            script(a, &mut rng)
        }
        _ => return None,
    };
    Some(Ok(result))
}
