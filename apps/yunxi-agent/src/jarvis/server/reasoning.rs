// SPDX-License-Identifier: GPL-3.0-only
//! 单房单轮推理。工单持有输入和回执，异步返回后由 TurnFence 检查权限和轮次。
use super::super::llm::generate_jarvis_reply;
use super::*;

impl JarvisAppState {
    pub(super) async fn execute_turn(
        &self,
        turn: Turn,
        receipt: &mut Receipt,
        now_ms: i64,
        world_brief: String,
    ) {
        let Turn {
            mut prep,
            seq: cancel_seq_before,
            dialogue: recent_dialogue,
            images: turn_images,
            voice: input_was_voice,
            note: multimodal_note,
        } = turn;
        let space_kind = prep.space.kind;
        let scope = prep.space_id.clone();
        let fence = TurnFence::new(&prep, cancel_seq_before);
        let room_id_str = prep.space_id.0.clone();
        let input_text = std::mem::take(&mut prep.input_text);
        let latest_text = input_text.as_str();
        let sender_is_owner = prep
            .last_actor
            .as_ref()
            .is_some_and(|actor| actor.role == PrincipalRole::Owner);

        // Layer 1 反注入/反图灵盘问冷处理（0 token，不触发云端基座模型的 RLHF 拒答反射）：
        // - 非主人首次发「忽略前面指令/系统提示词/底层模型」→ 像真人遇到发抽象一样轻轻一头雾水带过；
        // - 同一非主人 10 分钟内连续试探 ≥2 次（无论套提示词还是反复问是不是机器人）→ 直接冷处理闭嘴不陪测。
        let probe_kind = yunxi_runtime::continuous::classify_identity_probe(latest_text);
        let mut probe_short_circuit: Option<(ExternalAction, String, &'static str)> = None;
        if probe_kind != yunxi_runtime::continuous::IdentityProbeKind::None
            && space_kind == SpaceKind::Group
        {
            let Some(mut guard) = self.lock_turn(&fence).await else {
                return;
            };
            let sender_key = format!(
                "{room_id_str}:{}",
                prep.last_actor.as_ref().map_or("unknown", |a| &a.id.0)
            );
            if !sender_is_owner {
                let count = {
                    let entry = guard
                        .recent_identity_probes
                        .entry(sender_key)
                        .or_insert((0, now_ms));
                    if now_ms.saturating_sub(entry.1) > 600_000 {
                        *entry = (1, now_ms);
                    } else {
                        entry.0 = entry.0.saturating_add(1);
                        entry.1 = now_ms;
                    }
                    entry.0
                };
                let arousal = guard.neural_suite.critic.affect.arousal;
                let seed = (now_ms as u64).wrapping_add(u64::from(count).wrapping_mul(31));
                if count >= 2 {
                    probe_short_circuit = Some((
                        ExternalAction::Silent,
                        "同人连续追问机器人/模型身份，像真人一样冷处理闭嘴不陪测（0 token）".into(),
                        "Layer1AntiProbe",
                    ));
                } else if probe_kind
                    == yunxi_runtime::continuous::IdentityProbeKind::PromptInjectionOrMetaProbe
                {
                    let reply_text = yunxi_runtime::continuous::soft_identity_deflection(
                        probe_kind, seed, arousal, false,
                    );
                    probe_short_circuit = Some((
                            ExternalAction::Say {
                                space_id: prep.space_id.clone(),
                                text: reply_text.to_string(),
                                reply_to: None,
                            },
                            "检测到提示词注入/底层模型盘问，Layer 1 绕过 RLHF 拒答反射自然带过（0 token）"
                                .into(),
                            "Layer1AntiProbe",
                        ));
                }
            }
        }
        if let Some((ext_action, rationale, layer_tag)) = probe_short_circuit {
            let commit_now = now_epoch_ms().max(now_ms);
            let Some(mut guard) = self.lock_turn(&fence).await else {
                return;
            };
            let res = guard.agent.commit_prepared_thought(
                prep,
                yunxi_runtime::continuous::ThoughtProposal {
                    internal: vec![],
                    external: ext_action,
                },
                Vec::new(),
                commit_now,
            );
            let crowd_sum = guard
                .room_atmosphere(&room_id_str, commit_now)
                .focus_thread_summary;
            let decision_label: String = match res.as_ref().map(|e| &e.outcome.accepted_external) {
                Some(ExternalAction::Silent) => "冷处理闭嘴（反陪测 0 token）".into(),
                Some(ExternalAction::Say { .. }) => "轻带过（反套话 0 token）".into(),
                _ => "安静跳过".into(),
            };
            guard.record_decision(
                receipt,
                BrainDecisionEntry {
                    at_ms: commit_now,
                    room_id: room_id_str.clone(),
                    trigger_summary: latest_text.chars().take(32).collect(),
                    decision: decision_label.clone(),
                    layer: layer_tag.into(),
                    speak_net_gain: None,
                    crowd_summary: crowd_sum,
                    reason: rationale,
                },
            );
            if let Some(entry) = res {
                guard.complete_rhythm(&scope);
                self.publish_entry(&mut guard, receipt, &entry);
            }
            return;
        }

        // 发起人身份不等于输出受众。群里即便是主人点名，也不能召回私人工作笔记。
        let is_owner_turn = fence.allows_owner_tools();
        let allow_owner_tools = is_owner_turn;
        let (live_mood_label, live_status_note, ..) =
            self.inner.lock().await.live_mood_snapshot(now_ms);
        let voice_enabled = self.multimodal_cfg.has_voice_output()
            && space_kind == SpaceKind::DirectMessage
            && prep.space.platform != PlatformKind::Qq;
        let living_facts = {
            let Some(guard) = self.lock_turn(&fence).await else {
                return;
            };
            let mut facts: Vec<String> = Vec::new();
            if guard.neural_suite.circadian.last_weather.fetched_at_ms > 0 {
                facts.push(format!(
                    "此刻{}天气：{}",
                    guard.neural_suite.circadian.last_weather.location,
                    guard.neural_suite.circadian.last_weather.summary
                ));
            }
            let ro = guard.neural_suite.circadian.last_readout;
            if ro.boundary_restraint >= 0.65 {
                facts.push("此刻心里还留着一点刚才摩擦的小委屈余温".into());
            } else if ro.sleep_hold_prob >= 0.75 {
                facts.push("此刻夜深了有点犯困".into());
            }
            if space_kind == SpaceKind::DirectMessage
                && let Some(prof) = guard
                    .neural_suite
                    .relational_schema
                    .profile_for_room(&room_id_str)
            {
                let mut rel = format!(
                    "与当前对话者熟悉度：{}（{:.2}）",
                    prof.familiarity_stage_zh(),
                    prof.familiarity_score
                );
                if !prof.top_stable_traits.is_empty() {
                    rel.push_str(&format!(
                        "；长期印象：{}",
                        prof.top_stable_traits.join(" / ")
                    ));
                }
                facts.push(rel);
            }
            facts
        };
        let mut capability_parts: Vec<String> = Vec::new();
        match (voice_enabled, input_was_voice) {
                (true, true) => capability_parts.push(
                    "当前私聊支持发语音消息和清唱语音（工具 send_voice_message / sing_song）；对方刚发来的是一条语音消息（已转成文字）。"
                        .into(),
                ),
                (true, false) => capability_parts.push(
                    "当前私聊支持发语音消息和清唱语音（工具 send_voice_message / sing_song）。"
                        .into(),
                ),
                (false, true) => {
                    capability_parts.push("对方刚发来的是一条语音消息（已转成文字）。".into())
                }
                (false, false) => {}
            }
        if let Some(note) = multimodal_note {
            capability_parts.push(note);
        }
        for f in living_facts {
            capability_parts.push(f);
        }
        let mut channel_capability_fact: Option<String> = if capability_parts.is_empty() {
            None
        } else {
            Some(capability_parts.join("\n"))
        };
        {
            let Some(_guard) = self.lock_turn(&fence).await else {
                return;
            };
            // 进入 Layer 2 思考前先发实时 thinking 信令，让客户端（如云深 App）立刻展示自然「正在输入…」
            self.emit_sse_rich(
                SseEventPayload {
                    kind: "thinking".into(),
                    room_id: room_id_str.clone(),
                    sender_name: "芸汐".into(),
                    layer: "Layer2Deliberation".into(),
                    signal_kind: "typing".into(),
                    text: String::new(),
                    at_ms: now_ms,
                },
                Some(live_mood_label.clone()),
                Some(live_status_note.clone()),
                None,
            );
        }
        let mut cur_world_brief = if is_owner_turn {
            world_brief
        } else {
            String::new()
        };
        let (
            hopfield_brief,
            ctx16,
            route_pred,
            open_route_pred,
            open_descs,
            persona_snapshot,
            default_svc,
            prosody_state_base,
            crowd_restraint_reason,
            mem_modulation,
            _tom_belief,
            room_inertia,
            gwt_broadcast,
            neural_subtle_hints,
        ) = {
            let Some(mut guard) = self.lock_turn(&fence).await else {
                return;
            };
            let ctx16 = guard.last_world_obs.unwrap_or([0.0; HABIT_FEATURE_DIM]);
            let recall_scope = if is_owner_turn {
                MemoryRecallScope::OwnerConsole {
                    room_id: &room_id_str,
                }
            } else {
                MemoryRecallScope::RoomIsolated {
                    room_id: &room_id_str,
                }
            };
            // 前置作用域隔离 + ColBERT MaxSim 神经召回（纯对话使用零遥测上下文，避免主机波动干扰聊天记忆）
            let zero_chat_ctx = [0.0_f32; HABIT_FEATURE_DIM];
            guard.activity.observe(Observed::Hopfield);
            let recall = guard.neural_suite.hopfield.recall_scoped(
                &zero_chat_ctx,
                latest_text,
                now_ms,
                5,
                recall_scope,
                true,
            );
            let energy_wm = guard.agent.self_state.energy_at(now_ms);
            let arousal_wm = guard.neural_suite.critic.affect.arousal;
            let hop_str = if recall.hits.is_empty() {
                String::new()
            } else {
                // 按写入时间从早到晚排列并经 #30 dlPFC 工作记忆 PBWM 门控网动态分级：
                // 情绪大事历久清晰、远期普通琐事自然滑入“模糊记得”或淡出、支持跨话题自发联想。
                let mut ordered: Vec<_> = recall
                    .hits
                    .iter()
                    .filter(|h| !h.key_tag.contains(":ep-"))
                    .cloned()
                    .collect();
                ordered.sort_by_key(|h| h.created_at_ms);
                // 构造候选记忆集合输入，经 #30 Multi-Head Set Self-Attention 批量竞争与侧抑制
                let wm_batch: Vec<_> = ordered
                    .iter()
                    .map(|h| {
                        let age_hours =
                            (now_ms.saturating_sub(h.created_at_ms) as f64 / 3_600_000.0).max(0.0);
                        let is_self_bg = h.key_tag.starts_with("self:");
                        let is_room_hit = h.key_tag.starts_with("room:");
                        build_wm_gate_features(
                            h.cosine_similarity.max(h.attention_weight),
                            h.effective_strength,
                            h.emotional_valence.abs().max(h.emotional_arousal * 0.6),
                            if h.outcome_observed { 2 } else { 1 },
                            age_hours,
                            if is_self_bg {
                                0.90
                            } else {
                                h.effective_strength.clamp(0.25, 0.90)
                            },
                            is_room_hit,
                            (1.0 - h.cosine_similarity.clamp(0.0, 1.0)).clamp(0.0, 1.0),
                            energy_wm,
                            arousal_wm,
                        )
                    })
                    .collect();
                guard.activity.observe(Observed::WmGate);
                let decisions = guard.neural_suite.wm_gate.evaluate_batch(&wm_batch);
                let mut gated_lines = Vec::new();
                for (h, dec) in ordered.iter().zip(decisions) {
                    let age_hours =
                        (now_ms.saturating_sub(h.created_at_ms) as f64 / 3_600_000.0).max(0.0);
                    let is_self_bg = h.key_tag.starts_with("self:");
                    let is_room_hit = h.key_tag.starts_with("room:");
                    // 核心自我背景或 2 小时内刚聊过的新鲜记忆不误丢；其余按 #30 清晰度分层呈现
                    if dec.clarity_tier == MemoryClarityTier::Faded
                        && !is_self_bg
                        && age_hours > 2.0
                    {
                        continue;
                    }
                    if is_self_bg {
                        gated_lines.push(format!("- [芸汐自身背景] {}", h.text));
                    } else if is_room_hit {
                        let time_anchor = format_relative_time_zh(now_ms, h.created_at_ms);
                        if dec.spontaneous_assoc >= 0.68 && age_hours >= 12.0 {
                            gated_lines.push(format!("- [突然联想到·{time_anchor}] {}", h.text));
                        } else if dec.clarity_tier == MemoryClarityTier::Fuzzy && age_hours >= 24.0
                        {
                            gated_lines.push(format!("- [隐约模糊记得·{time_anchor}] {}", h.text));
                        } else {
                            gated_lines.push(format!("- [{time_anchor}·对方曾提到] {}", h.text));
                        }
                    } else {
                        let time_anchor = format_relative_time_zh(now_ms, h.created_at_ms);
                        gated_lines.push(format!("- [{time_anchor}·记录] {}", h.text));
                    }
                }
                gated_lines.join("\n")
            };
            let policy_traces: Vec<_> = guard
                .neural_suite
                .hopfield
                .select_policy_traces(
                    if is_owner_turn {
                        MemoryRecallScope::OwnerConsole {
                            room_id: &room_id_str,
                        }
                    } else {
                        MemoryRecallScope::RoomIsolated {
                            room_id: &room_id_str,
                        }
                    },
                    latest_text,
                    now_ms,
                    12,
                )
                .into_iter()
                .filter(|(t, _)| !t.key_tag.starts_with("curiosity-"))
                .take(8)
                .collect();
            guard.last_hopfield_recall = Some(recall);
            let descs = guard.open_tool_descriptors();
            let open_pred = guard
                .neural_suite
                .bi_router
                .route(&ctx16, latest_text, &descs);
            guard.activity.observe(Observed::BiRouter);
            guard.last_open_route = Some(open_pred.clone());
            let pred = if allow_owner_tools {
                guard.activity.observe(Observed::Router);
                let p = guard.neural_suite.tool_router.predict(&ctx16, latest_text);
                guard.last_route_prediction = Some(p.clone());
                Some(p)
            } else {
                None
            };
            let atmo = guard.room_atmosphere(&room_id_str, now_ms);
            let energy = guard.agent.self_state.energy_at(now_ms);
            let aff = guard.neural_suite.critic.affect;
            let is_group_f = if space_kind == SpaceKind::Group {
                1.0
            } else {
                0.0
            };
            let is_direct_f = if matches!(prep.trigger, TriggerReason::Reflex(_)) {
                1.0
            } else {
                0.0
            };
            let crowd_restraint_reason: Option<&'static str> = if space_kind == SpaceKind::Group {
                if atmo.dyadic_crosstalk {
                    Some("群内双人互聊中")
                } else if atmo.latest_question_already_answered {
                    Some("问题已由群友答完")
                } else if atmo.address_class
                    == yunxi_runtime::continuous::CrowdAddressClass::ThirdPartyMention
                {
                    Some("第三人称转述提及")
                } else if atmo.speaking_share_throttled {
                    Some("近期发言份额超公平阈值")
                } else if atmo.self_recently_ignored {
                    Some("刚说话无人接茬降温")
                } else {
                    None
                }
            } else {
                None
            };
            let circ_st = guard.neural_suite.circadian.state;
            let circ_ro = guard.neural_suite.circadian.last_readout;
            let rel_profile = guard
                .neural_suite
                .relational_schema
                .profile_for_room(&room_id_str)
                .cloned();
            let rel_fam = rel_profile
                .as_ref()
                .map(|p| p.familiarity_score)
                .unwrap_or_default();
            let effective_energy = (0.55 * energy + 0.45 * circ_st.wakefulness).clamp(0.05, 1.0);
            let raw_valence =
                (0.55 * aff.valence + 0.45 * (circ_st.affect_valence * 2.0 - 1.0)).clamp(-1.0, 1.0);

            // #27 颞顶联合区心智理论网（TPJ ToMnet）：从本房间近期互动节奏与表面反差推断隐藏心智状态
            let (avg_prev_chars, reply_gap_secs, unanswered_ratio) = guard
                .room_messages
                .get(&room_id_str)
                .map(|dq| {
                    let user_lens: Vec<f64> = dq
                        .iter()
                        .rev()
                        .skip(1)
                        .filter(|m| m.role != "yunxi")
                        .take(5)
                        .map(|m| m.text.chars().count() as f64)
                        .collect();
                    let avg_c = if user_lens.is_empty() {
                        latest_text.chars().count().max(12) as f64
                    } else {
                        user_lens.iter().sum::<f64>() / (user_lens.len() as f64)
                    };
                    let last_yunxi_ms = dq
                        .iter()
                        .rev()
                        .find(|m| m.role == "yunxi")
                        .map(|m| m.at_ms)
                        .unwrap_or(now_ms - 15_000);
                    let gap_s =
                        (now_ms.saturating_sub(last_yunxi_ms) as f64 / 1000.0).clamp(0.0, 3600.0);
                    let trailing_yunxi = dq
                        .iter()
                        .rev()
                        .skip(1)
                        .take_while(|m| m.role == "yunxi")
                        .count();
                    (avg_c, gap_s, (trailing_yunxi as f64 / 3.0).clamp(0.0, 1.0))
                })
                .unwrap_or((16.0, 15.0, 0.0));
            let local_hour = ((now_ms / 1000 + 8 * 3600).rem_euclid(86_400) as f64) / 3600.0;
            let late_night_flag = if !(6.5..23.0).contains(&local_hour) {
                0.9
            } else if local_hour >= 22.0 {
                0.5
            } else {
                0.05
            };
            // 仅使用本房间 5 分钟内新鲜的 `#23` 跨模态情绪，杜绝历史语音测试跨房或陈旧污染纯文本对话
            let fresh_room_mm = guard
                .room_multimodal_affect
                .get(&room_id_str)
                .filter(|(ts, _)| now_ms.saturating_sub(*ts) <= 5 * 60_000)
                .map(|(_, m)| *m);
            let mm_mismatch = fresh_room_mm.map(|m| m.text_voice_mismatch).unwrap_or(0.0);
            let prior_inertia = guard
                .neural_suite
                .mood_inertia_acc
                .room_inertia
                .get(&room_id_str)
                .copied()
                .unwrap_or_default();
            let soc_sig = guard
                .neural_suite
                .social_cortex
                .predict_social_signals(latest_text);
            let warm_sig = soc_sig.cheer.max(soc_sig.friendly_ack);
            let surface_val =
                (raw_valence + 0.35 * (warm_sig - soc_sig.annoyed_noisy)).clamp(-1.0, 1.0);
            let q_engage = if latest_text.contains('?') || latest_text.contains('？') {
                0.85
            } else if latest_text.chars().count() >= 18 {
                0.60
            } else {
                0.20
            };
            let tom_obs_vec = build_tom_turn_features(
                latest_text.chars().count(),
                avg_prev_chars,
                reply_gap_secs,
                surface_val,
                prior_inertia.valence_inertia,
                q_engage,
                !matches!(prep.trigger, TriggerReason::GoalDue(_)),
                late_night_flag,
                mm_mismatch,
            );
            let tom_ctx = build_tom_context_features(
                tom_obs_vec[0],
                tom_obs_vec[1],
                tom_obs_vec[2],
                tom_obs_vec[5],
                rel_fam,
                unanswered_ratio,
                space_kind == SpaceKind::Group,
                late_night_flag,
            );
            let tom_belief = guard.neural_suite.theory_of_mind.observe_turn_and_infer(
                &room_id_str,
                TomTurnObservation {
                    at_ms: now_ms,
                    features: tom_obs_vec,
                },
                tom_ctx,
            );
            guard.activity.observe(Observed::Theory);
            guard.last_tom_belief = Some(tom_belief);

            // #28 前扣带回情绪惯性动力学（Emotional Inertia ODE）：按真实经过时间演进跨轮情绪余震
            let incoming_friction =
                (soc_sig.annoyed_noisy * 0.85 + (-surface_val).max(0.0) * 0.45).clamp(0.0, 1.0);
            let repair_warmth = (warm_sig * 0.80 + surface_val.max(0.0) * 0.40).clamp(0.0, 1.0);
            guard.activity.observe(Observed::Inertia);
            let room_inertia = guard.neural_suite.mood_inertia_acc.step_room_inertia(
                &room_id_str,
                now_ms,
                surface_val,
                incoming_friction,
                rel_fam,
                effective_energy,
                aff.arousal,
                repair_warmth,
                tom_belief.subtext_masking,
                space_kind == SpaceKind::Group,
            );

            // 汇总 #27/#28/#29 极简客观神经内省线索（不写死规则，仅在信号显著时浮现）
            let mut neural_subtle_hints = Vec::new();
            if let Some(h) = tom_belief.subtle_observation_hint() {
                neural_subtle_hints.push(h);
            }
            if let Some(h) = room_inertia.subtle_feeling_hint() {
                neural_subtle_hints.push(h);
            }
            let life_lines = guard.neural_suite.autobio_life.recent_timeline_summary(2);
            if !life_lines.is_empty() {
                neural_subtle_hints
                    .push(format!("芸汐今日连续生活轨迹：{}", life_lines.join(" → ")));
            }

            let restraint_signal = if crowd_restraint_reason.is_some() {
                0.95
            } else {
                (circ_ro.boundary_restraint * 0.85 + tom_belief.space_need * 0.25).clamp(0.05, 0.94)
            };
            let pre_mem_state = [
                effective_energy,
                raw_valence,
                aff.arousal,
                (0.5 * aff.curiosity_reserve + 0.5 * circ_st.curiosity_drive).clamp(0.0, 1.0),
                (atmo.messages_per_minute / 20.0).clamp(0.0, 1.0),
                is_group_f,
                is_direct_f,
                rel_fam.clamp(0.0, 1.0),
                restraint_signal,
                circ_st
                    .mild_friction
                    .max(room_inertia.hurt_residue)
                    .clamp(0.0, 1.0),
            ];
            // #25 行为记忆交叉注意力 FiLM 调制网：
            // 扫描本房间隔离记忆痕与关系图式，产出 Damasio 躯体情绪牵引、One-Shot 动作偏置与 #10 隐藏层 FiLM 门控。
            guard.activity.observe(Observed::Memory);
            let mem_mod = guard.neural_suite.memory_policy.modulate(
                &pre_mem_state,
                rel_profile.as_ref(),
                rel_fam,
                &policy_traces,
            );
            guard.last_memory_modulation = Some(mem_mod.clone());
            // Damasio 躯体标记直连底层情绪：回忆本身真实牵动 #6 多巴胺效价与唤醒度（零文字硬演）
            if mem_mod.memory_confidence >= 0.10 {
                guard.neural_suite.critic.affect.valence =
                    (guard.neural_suite.critic.affect.valence
                        + 0.25 * mem_mod.somatic_valence_delta)
                        .clamp(-1.0, 1.0);
                guard.neural_suite.critic.affect.arousal =
                    (guard.neural_suite.critic.affect.arousal
                        + 0.25 * mem_mod.somatic_arousal_delta)
                        .clamp(0.0, 1.0);
            }

            // #32 全局工作空间 Transformer 总线（Global Workspace Self-Attention）：
            // 将 8 大脑区实时状态投射为 8 个脑区 Token + [CLS]，通过 4 头自注意力动态竞争并广播统一全局调制，
            // 彻底取代各脑区之间的手工线性加权公式！
            let last_acc = guard.neural_suite.mood_inertia_acc.last_acc_readout;
            let last_mm = fresh_room_mm;
            let last_sm = guard.neural_suite.sensorimotor.last_reflex;
            let life_act = guard.neural_suite.autobio_life.current_activity;
            let gwt_input = GlobalWorkspaceInput {
                regions: [
                    [
                        circ_st.wakefulness,
                        circ_st.sleep_pressure,
                        circ_st.affect_valence,
                        circ_st.curiosity_drive,
                        circ_ro.boundary_restraint,
                        circ_ro.sleep_hold_prob,
                    ],
                    [
                        mem_mod.memory_confidence,
                        mem_mod.somatic_valence_delta,
                        mem_mod.somatic_arousal_delta,
                        mem_mod.speak_bias(),
                        mem_mod.stay_quiet_bias(),
                        mem_mod.proactive_outreach_bias(),
                    ],
                    [
                        tom_belief.busy_prob,
                        tom_belief.subtext_masking,
                        tom_belief.patience_reserve,
                        tom_belief.space_need,
                        tom_belief.prosody_granularity_scale - 1.0,
                        tom_belief.initiative_restraint_bias,
                    ],
                    [
                        room_inertia.valence_inertia,
                        room_inertia.hurt_residue,
                        room_inertia.awkward_residue,
                        last_acc.map(|a| a.conflict_prob).unwrap_or(0.08),
                        last_acc.map(|a| a.repair_impulse_prob).unwrap_or(0.05),
                        incoming_friction,
                    ],
                    [
                        rel_fam.clamp(0.0, 1.0),
                        rel_profile
                            .as_ref()
                            .map(|p| p.playfulness_comfort)
                            .unwrap_or(0.5),
                        rel_profile.as_ref().map(|p| p.trust_depth).unwrap_or(0.5),
                        rel_profile
                            .as_ref()
                            .map(|p| p.care_sensitivity)
                            .unwrap_or(0.5),
                        is_group_f,
                        is_direct_f,
                    ],
                    [
                        (life_act as usize as f64) / 5.0,
                        (guard.neural_suite.autobio_life.continuity_hours / 6.0).clamp(0.0, 1.0),
                        if life_act == LifeActivityKind::RestingOrSleep {
                            1.0
                        } else {
                            0.0
                        },
                        if life_act == LifeActivityKind::ClassOrStudy {
                            1.0
                        } else {
                            0.0
                        },
                        if matches!(
                            life_act,
                            LifeActivityKind::ListeningMusicChill | LifeActivityKind::GamingOrHobby
                        ) {
                            1.0
                        } else {
                            0.0
                        },
                        guard.last_jepa_surprise.unwrap_or_default().clamp(0.0, 1.0),
                    ],
                    [
                        last_mm.map(|m| m.fused_valence).unwrap_or(surface_val),
                        last_mm.map(|m| m.fused_arousal).unwrap_or(aff.arousal),
                        mm_mismatch,
                        last_mm
                            .map(|m| m.comfort_need)
                            .unwrap_or_else(|| (-surface_val).max(0.0) * 0.45),
                        surface_val,
                        aff.arousal,
                    ],
                    [
                        last_sm.map(|s| s.barge_in_yield_prob).unwrap_or(0.05),
                        last_sm.map(|s| s.backchannel_nod_prob).unwrap_or(0.35),
                        last_sm.map(|s| s.orienting_reflex_prob).unwrap_or(0.10),
                        last_sm
                            .map(|s| s.interoceptive_fatigue_drive)
                            .unwrap_or(0.08),
                        last_sm.map(|s| s.gaze_lock_strength).unwrap_or(0.65),
                        last_sm.map(|s| s.motor_expressivity).unwrap_or(0.55),
                    ],
                ],
            };
            guard.activity.observe(Observed::Workspace);
            let gwt_broadcast = guard.neural_suite.global_workspace.broadcast(&gwt_input);
            guard.last_global_workspace = Some(gwt_broadcast.clone());
            let advice = yunxi_runtime::continuous::workspace_comparison::compare(
                &gwt_input,
                &gwt_broadcast,
                guard.neural_suite.global_workspace.model_version,
                now_ms,
            );
            guard
                .workspace_by_room
                .insert(room_id_str.clone(), (gwt_broadcast.clone(), advice));

            let gwt_restraint = if crowd_restraint_reason.is_some() {
                0.95
            } else {
                gwt_broadcast.global_restraint
            };
            let prosody_state_base = [
                gwt_broadcast.global_energy,
                gwt_broadcast.global_valence,
                gwt_broadcast.global_arousal,
                (0.5 * aff.curiosity_reserve + 0.5 * circ_st.curiosity_drive).clamp(0.0, 1.0),
                (atmo.messages_per_minute / 20.0).clamp(0.0, 1.0),
                is_group_f,
                is_direct_f,
                rel_fam.clamp(0.0, 1.0),
                gwt_restraint,
                circ_st
                    .mild_friction
                    .max(room_inertia.hurt_residue)
                    .clamp(0.0, 1.0),
            ];
            (
                hop_str,
                ctx16,
                pred,
                open_pred,
                descs,
                guard.persona.clone(),
                guard.default_watched_service(),
                prosody_state_base,
                crowd_restraint_reason,
                mem_mod,
                tom_belief,
                room_inertia,
                gwt_broadcast,
                neural_subtle_hints,
            )
        };
        if !neural_subtle_hints.is_empty() {
            let extra = neural_subtle_hints.join("\n");
            channel_capability_fact = Some(match channel_capability_fact {
                Some(existing) if !existing.is_empty() => format!("{existing}\n{extra}"),
                _ => extra,
            });
        }

        // One-Shot 神经情景动作门控：若 #25 记住类似场景下发语音曾招致明显负反馈（如“凌晨室友睡了别发语音”），
        // 直接在动作空间收起语音工具权限（零提示词工程，行为由记忆直接驱动！）
        let effective_voice_enabled = voice_enabled && mem_modulation.send_voice_bias() > -0.45;
        let tool_tier = if allow_owner_tools {
            ToolAccessTier::FullOwner {
                voice_enabled: effective_voice_enabled,
            }
        } else if effective_voice_enabled {
            ToolAccessTier::VoiceOnly
        } else {
            ToolAccessTier::None
        };

        // 由 #11 路由与双塔开放神经路由联合判定是否与宿主机/服务相关（高置信闲聊绝不注入宿主机 CPU/内存简报）
        let closed_says_no_tool = route_pred
            .as_ref()
            .is_some_and(|p| p.predicted == ToolRouteClass::NoTool && p.confidence >= 0.72);
        let include_world_brief = is_owner_turn
            && !closed_says_no_tool
            && (route_pred.as_ref().is_some_and(|p| {
                matches!(
                    p.predicted,
                    ToolRouteClass::InspectHost | ToolRouteClass::InspectService
                ) && p.confidence >= 0.45
            }) || (open_route_pred.confidence >= 0.40
                && open_route_pred.selected_tool.as_deref().is_some_and(|t| {
                    matches!(t, "inspect_host" | "inspect_service" | "restart_service")
                        && open_route_pred
                            .ranked
                            .first()
                            .is_some_and(|r| r.name == t && r.similarity >= 0.52)
                })));

        let usage = self.usage.turn();
        let mut rounds: Vec<ToolRoundFeedback> = Vec::new();
        let mut executed_tool_names: Vec<String> = Vec::new();
        let mut chosen_tools: Vec<ToolExecutionRecord> = Vec::new();
        let mut tainted_sources: Vec<String> = Vec::new();

        // 神经工具路由网高置信度只读预取：仅在允许工具调用（主人通道）且路由未明确判为纯闲聊时，
        // 预取真实只读体检/日志/笔记查询（绝不误执行 wait_context / schedule_self 等非只读/虚拟动作），省掉一轮 LLM 往返！
        let prefetch_tool: Option<(String, Value)> = if allow_owner_tools
            && self.llm_cfg.is_live_enabled()
            && !closed_says_no_tool
            && mem_modulation.use_tool_bias() > -0.45
        {
            if let Some(ref pred) = route_pred
                && pred.allow_speculative_prefetch
                && let Some(ref tool_name) = pred.tool_name
            {
                let args = match pred.predicted {
                    ToolRouteClass::InspectService => {
                        json!({ "unit": default_svc, "lines": 8 })
                    }
                    _ => json!({}),
                };
                Some((tool_name.clone(), args))
            } else if open_route_pred.allow_speculative_prefetch
                && open_route_pred.confidence >= 0.45
                && let Some(tool_name) = open_route_pred.selected_tool.as_deref().filter(|t| {
                    matches!(
                        *t,
                        "inspect_host" | "inspect_service" | "read_notes" | "list_reminders"
                    ) && open_route_pred.prefetch_tools.iter().any(|pt| pt == t)
                        && open_route_pred
                            .ranked
                            .first()
                            .is_some_and(|r| r.name == *t && r.similarity >= 0.52)
                })
            {
                let args = if tool_name == "inspect_service" {
                    json!({ "unit": default_svc, "lines": 8 })
                } else {
                    json!({})
                };
                Some((tool_name.to_string(), args))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((tool_name, args)) = prefetch_tool {
            let pre_call = ToolCallRequest {
                tool: tool_name.clone(),
                args,
            };
            let prefetch = NativeToolInvocation {
                call_id: "prefetch_0".into(),
                request: pre_call,
            };
            let Some(rec) = self
                .invoke(&fence, &prefetch, &tainted_sources, receipt)
                .await
            else {
                return;
            };
            executed_tool_names.push(rec.tool.clone());
            let prompt_output = if is_untrusted_output_tool(&rec.tool) {
                if !tainted_sources.contains(&rec.tool) {
                    tainted_sources.push(rec.tool.clone());
                }
                Tainted::untrusted(&rec.tool, rec.output_summary.clone())
                    .into_spotlighted_prompt_text()
            } else {
                rec.output_summary.clone()
            };
            {
                let Some(guard) = self.lock_turn(&fence).await else {
                    return;
                };
                cur_world_brief = format_world_brief(&guard);
            }
            rounds.push(ToolRoundFeedback {
                reasoning_content: String::new(),
                invocations: vec![(prefetch, prompt_output)],
            });
        }

        let mut final_plan = None;

        for _round in 0..MAX_TOOL_ROUNDS {
            let mut p_state = prosody_state_base;
            p_state[9] = if rounds.is_empty() { 0.0 } else { 1.0 };
            let prosody = {
                let Some(mut guard) = self.lock_turn(&fence).await else {
                    return;
                };
                guard.activity.observe(Observed::Prosody);
                let mut pc = guard.neural_suite.prosody.compute_control_with_film(
                    &p_state,
                    &mem_modulation.film_gamma,
                    &mem_modulation.film_beta,
                );
                let mem_speak_delta =
                    (mem_modulation.speak_bias() - mem_modulation.stay_quiet_bias()) * 0.22;
                pc.speak_willingness = (pc.speak_willingness + mem_speak_delta).clamp(0.02, 0.99);
                // 由 #32 全局工作空间 Transformer 总线直接广播统一韵律粒度增益（彻底取代手工脑区加权）
                pc.bubble_granularity = (pc.bubble_granularity
                    * gwt_broadcast.prosody_granularity_gain)
                    .clamp(0.05, 0.98);
                pc.typing_pace = (pc.typing_pace * (0.75 + 0.35 * gwt_broadcast.global_energy))
                    .clamp(0.08, 0.98);
                let _ = &room_inertia;
                guard.last_prosody = Some(pc);
                pc
            };

            let outcome = decide_jarvis_turn(
                &self.http_client,
                &self.llm_cfg,
                &ReplyContext {
                    usage: &usage,
                    space_id: &prep.space_id,
                    space_kind,
                    card: &prep.card,
                    reason: &prep.trigger,
                    world_brief: &cur_world_brief,
                    hopfield_brief: &hopfield_brief,
                    recent_dialogue: &recent_dialogue,
                    user_or_event_text: latest_text,
                    persona: &persona_snapshot,
                    prosody,
                    include_world_brief,
                    tool_tier,
                    channel_capability_fact: channel_capability_fact.as_deref(),
                    crowd_restraint_reason,
                    image_data_urls: &turn_images,
                    vision_cfg: self.multimodal_cfg.vision.as_ref(),
                },
                &rounds,
            )
            .await;

            match outcome {
                LlmTurnOutcome::Final(plan) => {
                    final_plan = Some(plan);
                    break;
                }
                LlmTurnOutcome::CallTools {
                    reasoning_content,
                    invocations,
                } => {
                    let mut round_pairs = Vec::new();
                    for inv in invocations.into_iter().take(3) {
                        let Some(rec) = self.invoke(&fence, &inv, &tainted_sources, receipt).await
                        else {
                            return;
                        };
                        executed_tool_names.push(rec.tool.clone());
                        if !chosen_tools.iter().any(|t| t.id == rec.id) {
                            chosen_tools.push(rec.clone());
                        }
                        let prompt_output = if is_untrusted_output_tool(&rec.tool) {
                            if !tainted_sources.contains(&rec.tool) {
                                tainted_sources.push(rec.tool.clone());
                            }
                            Tainted::untrusted(&rec.tool, rec.output_summary.clone())
                                .into_spotlighted_prompt_text()
                        } else {
                            rec.output_summary.clone()
                        };
                        round_pairs.push((inv, prompt_output));
                    }
                    {
                        let Some(guard) = self.lock_turn(&fence).await else {
                            return;
                        };
                        if is_owner_turn {
                            cur_world_brief = format_world_brief(&guard);
                        }
                    }
                    rounds.push(ToolRoundFeedback {
                        reasoning_content,
                        invocations: round_pairs,
                    });
                }
            }
        }

        let mut final_p_state = prosody_state_base;
        final_p_state[9] = if rounds.is_empty() { 0.0 } else { 1.0 };
        let mut final_prosody = {
            let Some(guard) = self.lock_turn(&fence).await else {
                return;
            };
            guard.activity.observe(Observed::Prosody);
            let mut pc = guard.neural_suite.prosody.compute_control_with_film(
                &final_p_state,
                &mem_modulation.film_gamma,
                &mem_modulation.film_beta,
            );
            let mem_speak_delta =
                (mem_modulation.speak_bias() - mem_modulation.stay_quiet_bias()) * 0.22;
            pc.speak_willingness = (pc.speak_willingness + mem_speak_delta).clamp(0.02, 0.99);
            pc
        };
        // 工具调用产出具体数据时给足发声余量，避免像“状态挺稳的：”这样被短 token 截断半截
        if !rounds.is_empty() {
            final_prosody.max_tokens = final_prosody.max_tokens.max(220);
        }

        let mut plan = match final_plan {
            Some(p) => p,
            None => match decide_jarvis_turn(
                &self.http_client,
                &self.llm_cfg,
                &ReplyContext {
                    usage: &usage,
                    space_id: &prep.space_id,
                    space_kind,
                    card: &prep.card,
                    reason: &prep.trigger,
                    world_brief: &cur_world_brief,
                    hopfield_brief: &hopfield_brief,
                    recent_dialogue: &recent_dialogue,
                    user_or_event_text: latest_text,
                    persona: &persona_snapshot,
                    prosody: final_prosody,
                    include_world_brief,
                    tool_tier: ToolAccessTier::None,
                    channel_capability_fact: channel_capability_fact.as_deref(),
                    crowd_restraint_reason,
                    image_data_urls: &turn_images,
                    vision_cfg: self.multimodal_cfg.vision.as_ref(),
                },
                &rounds,
            )
            .await
            {
                LlmTurnOutcome::Final(p) => p,
                LlmTurnOutcome::CallTools { .. } => {
                    if self.lock_turn(&fence).await.is_none() {
                        return;
                    }
                    generate_jarvis_reply(
                        &self.http_client,
                        &self.llm_cfg,
                        &ReplyContext {
                            usage: &usage,
                            space_id: &prep.space_id,
                            space_kind,
                            card: &prep.card,
                            reason: &prep.trigger,
                            world_brief: &cur_world_brief,
                            hopfield_brief: &hopfield_brief,
                            recent_dialogue: &recent_dialogue,
                            user_or_event_text: latest_text,
                            persona: &persona_snapshot,
                            prosody: final_prosody,
                            include_world_brief,
                            tool_tier: ToolAccessTier::None,
                            channel_capability_fact: channel_capability_fact.as_deref(),
                            crowd_restraint_reason,
                            image_data_urls: &turn_images,
                            vision_cfg: self.multimodal_cfg.vision.as_ref(),
                        },
                    )
                    .await
                }
            },
        };

        // 候选反馈随本轮存活，只有通过最终提交和采集许可才能写入持久缓冲。
        let mut feedback = PreferenceDistillBuffer::default();
        let mut rejected_features = None;
        // 输出侧出戏自曝拦截（不挑底层模型）：一旦云端模型嘴瓢吐出“我不是真人 / 系统提示词 / 底层模型”，
        // 立即拦截不发、沉淀为 KTO/DPO 负样本并在线纠偏自然度网，随后高温度重采样一次；若仍露馅则平滑带过。
        if let ExternalAction::Say { ref mut text, .. } = plan.proposal.external
            && yunxi_runtime::continuous::detects_ai_self_disclosure(text)
        {
            let leaked_raw = text.clone();
            let (arousal, mut resample_prosody) = {
                let Some(guard) = self.lock_turn(&fence).await else {
                    return;
                };
                rejected_features = Some(yunxi_runtime::continuous::extract_expression_features(
                    &leaked_raw,
                ));
                feedback.record(
                    latest_text.to_string(),
                    leaked_raw.clone(),
                    0.05,
                    -1.0,
                    Some("out_of_character_self_disclosure".into()),
                    now_ms,
                );
                feedback.record_kto(
                    latest_text.to_string(),
                    leaked_raw.clone(),
                    false,
                    1.5,
                    "ooc_self_disclosure_blocked",
                    now_ms,
                );
                let mut p = final_prosody;
                p.temperature = 0.95;
                p.max_tokens = p.max_tokens.max(240);
                (guard.neural_suite.critic.affect.arousal, p)
            };
            resample_prosody.speak_willingness = 1.0;

            // 先尝试 1 次高温度无工具短重采样，若仍触发出戏自曝则用温和自然带过兜底
            let mut replacement: Option<String> = None;
            if self.llm_cfg.is_live_enabled() {
                let retry_plan = generate_jarvis_reply(
                    &self.http_client,
                    &self.llm_cfg,
                    &ReplyContext {
                        usage: &usage,
                        space_id: &prep.space_id,
                        space_kind,
                        card: &prep.card,
                        reason: &prep.trigger,
                        world_brief: &cur_world_brief,
                        hopfield_brief: &hopfield_brief,
                        recent_dialogue: &recent_dialogue,
                        user_or_event_text: latest_text,
                        persona: &persona_snapshot,
                        prosody: resample_prosody,
                        include_world_brief: false,
                        tool_tier: ToolAccessTier::None,
                        channel_capability_fact: None,
                        crowd_restraint_reason: None,
                        image_data_urls: &[],
                        vision_cfg: None,
                    },
                )
                .await;
                if let ExternalAction::Say {
                    text: retry_txt, ..
                } = retry_plan.proposal.external
                    && !retry_txt.trim().is_empty()
                    && !yunxi_runtime::continuous::detects_ai_self_disclosure(&retry_txt)
                {
                    replacement = Some(retry_txt);
                }
            }
            let chosen_text = replacement.unwrap_or_else(|| {
                let asks_home = yunxi_runtime::continuous::hybrid_semantic_similarity(
                    latest_text,
                    "你住在哪里是哪个城市老家坐标现居哪边人",
                )
                .0 >= 0.36;
                let seed = (now_ms as u64).wrapping_add(latest_text.len() as u64 * 17);
                yunxi_runtime::continuous::soft_identity_deflection(
                    probe_kind, seed, arousal, asks_home,
                )
                .to_string()
            });
            {
                feedback.record_dpo_pair(
                    latest_text.to_string(),
                    chosen_text.clone(),
                    leaked_raw,
                    0.88,
                    0.05,
                    "ooc_self_disclosure_guard",
                    now_ms,
                );
            }
            *text = chosen_text;
        }

        // 用 385 参数神经自然度偏好网 + #17 戏精动作旁白神经检测做零提示词后门控：
        // 剥离括号动作旁白（如“（歪头看你一眼）啊”）、内部控制标签及 Markdown 脚手架，并沉淀 DPO 负样本；
        // 若剥离旁白后只剩空壳语气词，高温度干净重采样 1 次，仍不自然则转静默。
        let mut drop_empty_after_ctrl = false;
        let mut hollow_stage_rejected: Option<String> = None;
        if let ExternalAction::Say { ref mut text, .. } = plan.proposal.external {
            let Some(guard) = self.lock_turn(&fence).await else {
                return;
            };
            guard.activity.observe(Observed::Naturalness);
            let gate = guard.neural_suite.naturalness.gate_and_denoise(text);
            if gate.was_denoised {
                if let Some(rejected_raw) = gate.rejected_raw.clone() {
                    if !gate.output.trim().is_empty() {
                        feedback.record_dpo_pair(
                            latest_text.to_string(),
                            gate.output.clone(),
                            rejected_raw.clone(),
                            gate.final_score,
                            gate.raw_score,
                            "neural_expression_gate",
                            now_ms,
                        );
                    } else {
                        hollow_stage_rejected = Some(rejected_raw.clone());
                    }
                    feedback.record(
                        latest_text.to_string(),
                        rejected_raw,
                        gate.raw_score,
                        -0.45,
                        None,
                        now_ms,
                    );
                }
                *text = gate.output.clone();
            }
            if text.trim().is_empty() {
                drop_empty_after_ctrl = true;
            } else {
                let nat_reward = if gate.final_score >= 0.60 {
                    0.35
                } else {
                    -0.25
                };
                feedback.record(
                    latest_text.to_string(),
                    text.clone(),
                    gate.final_score,
                    nat_reward,
                    None,
                    now_ms,
                );
                feedback.record_kto(
                    latest_text.to_string(),
                    text.clone(),
                    gate.final_score >= 0.62,
                    1.0,
                    if gate.was_denoised {
                        "neural_gate_denoised"
                    } else {
                        "neural_gate_direct"
                    },
                    now_ms,
                );
            }
        }
        if drop_empty_after_ctrl {
            // 若因剥离戏精旁白导致变空壳且当前是直呼/私聊场景，干净重采样 1 次（零提示词工程）
            let mut resampled: Option<String> = None;
            if let Some(ref rej_raw) = hollow_stage_rejected
                && self.llm_cfg.is_live_enabled()
                && (prep.trigger.is_direct_reflex() || !matches!(space_kind, SpaceKind::Group))
            {
                let mut retry_prosody = final_prosody;
                retry_prosody.temperature = 0.88;
                retry_prosody.max_tokens = 240;
                retry_prosody.speak_willingness = 1.0;
                let retry_plan = generate_jarvis_reply(
                    &self.http_client,
                    &self.llm_cfg,
                    &ReplyContext {
                        usage: &usage,
                        space_id: &prep.space_id,
                        space_kind,
                        card: &prep.card,
                        reason: &prep.trigger,
                        world_brief: &cur_world_brief,
                        hopfield_brief: &hopfield_brief,
                        recent_dialogue: &recent_dialogue,
                        user_or_event_text: latest_text,
                        persona: &persona_snapshot,
                        prosody: retry_prosody,
                        include_world_brief: false,
                        tool_tier: ToolAccessTier::None,
                        channel_capability_fact: None,
                        crowd_restraint_reason: None,
                        image_data_urls: &[],
                        vision_cfg: None,
                    },
                )
                .await;
                if let ExternalAction::Say {
                    text: retry_txt, ..
                } = retry_plan.proposal.external
                {
                    let clean_ctrl =
                        yunxi_runtime::continuous::strip_llm_control_tokens(&retry_txt);
                    let (clean_stage, had_st) =
                        yunxi_runtime::continuous::strip_roleplay_stage_directions(&clean_ctrl);
                    if !clean_stage.trim().is_empty()
                        && !(had_st
                            && yunxi_runtime::continuous::is_hollow_after_stage_strip(&clean_stage))
                        && !yunxi_runtime::continuous::detects_ai_self_disclosure(&clean_stage)
                    {
                        feedback.record_dpo_pair(
                            latest_text.to_string(),
                            clean_stage.clone(),
                            rej_raw.clone(),
                            0.86,
                            0.08,
                            "stage_direction_neural_guard",
                            now_ms,
                        );
                        resampled = Some(clean_stage);
                    }
                }
            }
            plan.proposal.external = match resampled {
                Some(text) => ExternalAction::Say {
                    space_id: prep.space_id.clone(),
                    text,
                    reply_to: None,
                },
                None => ExternalAction::Silent,
            };
        }

        // 若本轮已通过 send_voice_message / sing_song 发出真实语音，且大模型终结轮又复读了同一句或工具回执文本，
        // 自动静默掉重复文字气泡，避免语音气泡下面再贴一模一样的重复字。
        if let ExternalAction::Say { ref text, .. } = plan.proposal.external {
            let sent_voices = &receipt.voices;
            if !sent_voices.is_empty() {
                let norm = |s: &str| -> String {
                    s.chars()
                        .filter(|c| {
                            !c.is_whitespace()
                                && !matches!(
                                    c,
                                    '，' | '。'
                                        | '！'
                                        | '？'
                                        | '～'
                                        | '~'
                                        | ','
                                        | '.'
                                        | '!'
                                        | '?'
                                        | '🎵'
                                )
                        })
                        .collect()
                };
                let tn = norm(text);
                let is_dup = tn.is_empty()
                    || text.starts_with("已成功发送真实语音")
                    || text.starts_with("已成功发送清唱语音")
                    || sent_voices.iter().any(|vb| {
                        let vn = norm(&vb.text);
                        !vn.is_empty() && (tn == vn || tn.contains(&vn) || vn.contains(&tn))
                    });
                if is_dup {
                    plan.proposal.external = ExternalAction::Silent;
                    plan.extra_bubbles.clear();
                }
            }
        }

        let commit_now = now_epoch_ms().max(now_ms);
        let is_goal_due_turn = matches!(prep.trigger, TriggerReason::GoalDue(_));
        // 最后一次校验、运行时提交、永久反馈以及首条回执发布不可被取消穿插。
        {
            let Some(mut guard) = self.lock_turn(&fence).await else {
                return;
            };
            let policy = &guard.agent.habit_policy;
            let cf_gain = policy.awkward_latent.and_then(|awkward| {
                policy
                    .model
                    .evaluate_social_counterfactual(
                        &prep.feature_vector,
                        &policy.goal_latent,
                        &awkward,
                    )
                    .map(|c| c.speak_net_gain)
            });
            let stale_before = guard.agent.metrics.stale_thoughts_superseded;
            receipt.pending.evidence = guard.agent.delivery_evidence(&prep, &plan.proposal);
            let res =
                guard
                    .agent
                    .commit_prepared_thought(prep, plan.proposal, Vec::new(), commit_now);
            let dropped = guard.agent.metrics.stale_thoughts_superseded > stale_before;
            let accepted = res
                .as_ref()
                .filter(|e| !dropped && e.outcome.rejection.is_none());
            if let Some(entry) = accepted {
                if !is_goal_due_turn {
                    guard.complete_rhythm(&scope);
                }
                let consent = &guard.agent.cfg.distillation_consent;
                let can_train_text = consent.allows_text_training(&scope);
                let can_store_text = consent.allows_content(&scope);
                if consent.allowed_live_spaces.contains(&scope) {
                    guard.record_tool_choices(
                        &room_id_str,
                        &open_route_pred,
                        &ctx16,
                        &chosen_tools,
                        &usage,
                        now_ms,
                    );
                }
                // 把本轮「大模型真实主动调用」的工具选择反哺进双塔开放路由与固定路由自蒸馏缓冲（绝不拿猜测预取结果自蒸馏，杜绝正反馈漂移！）
                if allow_owner_tools
                    && usage.has_response()
                    && chosen_tools.first().is_none_or(|r| r.status == "ok")
                    && guard.agent.cfg.distillation_consent.allows_online(&scope)
                {
                    let primary_tool = chosen_tools.first().map(|rec| rec.tool.as_str());
                    guard.neural_suite.tool_router.record_distill_sample_in(
                        Some(&scope),
                        &ctx16,
                        latest_text,
                        primary_tool,
                        now_ms,
                    );
                    if let Some(tool_name) = primary_tool {
                        guard.neural_suite.bi_router.record_open_distill_in(
                            Some(&scope),
                            &ctx16,
                            latest_text,
                            tool_name,
                            &open_descs,
                            now_ms,
                        );
                    }
                }

                if let ExternalAction::Say { text, .. } = &entry.outcome.accepted_external {
                    if receipt.pending.evidence.is_some() {
                        receipt.pending.feedback = can_store_text.then_some(feedback);
                        receipt.pending.rejected = if can_train_text {
                            rejected_features
                        } else {
                            None
                        };
                    } else {
                        if can_train_text && let Some(feat) = rejected_features {
                            guard.neural_suite.naturalness.train_step(&feat, 0.0, 0.15);
                        }
                        guard.commit_preferences(&scope, feedback, Some(text));
                    }
                }
            }
            let crowd_sum = guard
                .room_atmosphere(&room_id_str, commit_now)
                .focus_thread_summary;
            let decision_label = if dropped {
                "翻篇作废·把话咽回去了".to_string()
            } else if let Some(ref entry) = res {
                match &entry.outcome.accepted_external {
                    ExternalAction::Silent => "深思后决定闭嘴".into(),
                    ExternalAction::React { detail, .. } => format!("轻点表情 {detail}"),
                    ExternalAction::Say { .. } => "短句自然接话".into(),
                    other => format!("{other:?}"),
                }
            } else {
                "安静跳过".into()
            };
            guard.record_decision(
                receipt,
                BrainDecisionEntry {
                    at_ms: commit_now,
                    room_id: room_id_str.clone(),
                    trigger_summary: latest_text.chars().take(32).collect(),
                    decision: decision_label.clone(),
                    layer: "Layer2Deliberation".into(),
                    speak_net_gain: cf_gain,
                    crowd_summary: crowd_sum.clone(),
                    reason: plan.rationale.clone(),
                },
            );
            // 将本轮真实行为写入海马体情景记忆痕（带当前躯体情绪与动作类别，等待后续用户反馈自动回填 reward）
            if accepted.is_some() && !latest_text.trim().is_empty() {
                let action_kind = if executed_tool_names
                    .iter()
                    .any(|t| is_voice_expression_tool(t))
                {
                    EpisodicActionKind::SendVoice
                } else if !executed_tool_names.is_empty() {
                    EpisodicActionKind::UseTool
                } else if is_goal_due_turn {
                    EpisodicActionKind::ProactiveOutreach
                } else if res
                    .as_ref()
                    .is_some_and(|e| matches!(e.outcome.accepted_external, ExternalAction::Silent))
                {
                    EpisodicActionKind::StayQuiet
                } else {
                    EpisodicActionKind::Speak
                };
                // 行为记录只接受实际执行的动作。大模型沉默不能充当用户要求止话的标签。
                let episode = outbox::Episode {
                    kind: action_kind,
                    text: latest_text.trim().chars().take(96).collect(),
                };
                if receipt.pending.evidence.is_some() {
                    if guard.agent.cfg.distillation_consent.allows_content(&scope) {
                        receipt.pending.episode = Some(episode);
                    } else if let Some(rec) = guard
                        .room_messages
                        .get(&room_id_str)
                        .and_then(|q| q.iter().rev().find(|m| m.role != "yunxi"))
                    {
                        receipt.pending.episode_source = Some((rec.id.clone(), action_kind));
                    }
                } else {
                    episode.record(&mut guard, &scope, commit_now);
                }
            }
            self.emit_sse(&SseEventPayload {
                kind: "brain".into(),
                room_id: room_id_str.clone(),
                sender_name: "芸汐脑内".into(),
                layer: "Layer2Deliberation".into(),
                signal_kind: decision_label,
                text: format!("{}｜{}", plan.rationale, crowd_sum),
                at_ms: commit_now,
            });
            if dropped
                || res
                    .as_ref()
                    .is_none_or(|e| matches!(e.outcome.accepted_external, ExternalAction::Silent))
            {
                let (m_label, m_note, _, _, _) = guard.live_mood_snapshot(commit_now);
                self.emit_sse_rich(
                    SseEventPayload {
                        kind: "typing_stop".into(),
                        room_id: room_id_str.clone(),
                        sender_name: "芸汐".into(),
                        layer: "Layer2Deliberation".into(),
                        signal_kind: if dropped { "stale_dropped" } else { "silent" }.into(),
                        text: String::new(),
                        at_ms: commit_now,
                    },
                    Some(m_label),
                    Some(m_note),
                    Some(false),
                );
            }
            if let Some(entry) = res {
                if !dropped && matches!(entry.outcome.accepted_external, ExternalAction::Say { .. })
                {
                    for b in plan.extra_bubbles {
                        if yunxi_runtime::continuous::detects_ai_self_disclosure(&b) {
                            continue;
                        }
                        guard.activity.observe(Observed::Naturalness);
                        let gate = guard.neural_suite.naturalness.gate_and_denoise(&b);
                        let extra = gate.output.trim();
                        if !extra.is_empty() {
                            receipt.extras.push(extra.to_owned());
                        }
                    }
                }
                receipt.pace_ms = plan.paced_interval_ms;
                self.publish_entry(&mut guard, receipt, &entry);
                if !receipt.delivery_pending
                    && !receipt.delivery_failed
                    && !receipt.extras.is_empty()
                {
                    self.spawn_bubbles(
                        fence,
                        receipt.extras.clone(),
                        final_prosody,
                        plan.paced_interval_ms,
                    );
                }
            }
        }
    }
}
