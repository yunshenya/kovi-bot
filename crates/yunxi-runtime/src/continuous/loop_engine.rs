// SPDX-License-Identifier: GPL-3.0-only
//! 连续感知行动环主引擎（`ContinuousAgent`）。
//!
//! 将观测事件、三类反射、快瞥一眼、全局自我状态、固定六段情境卡、
//! 双层动作模型、程序硬约束分发器与代次围栏串成一条可确定性回放的闭环。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use yunxi_contracts::identity::{
    AgentId, GenerationFence, GrantLedger, PlatformKind, PrincipalRole, RelationshipStore, Space,
    SpaceId, SpaceKind,
};

use super::action::{
    DispatchContext, DispatchOutcome, DispatchRejection, ExternalAction, HardConstraintConfig,
    HardConstraintDispatcher, InternalAction, ThoughtProposal,
};
use super::scheduler::{
    GlanceGate, GlanceVerdict, PerceptionEvent, ReflexKind, SchedulerConfig, SemanticRuleGlance,
    SpaceRuntimeState, TriggerReason,
};
use super::self_state::{AttentionFocus, GlobalSelfState, SelfEvent};
use super::situation_card::{CardInput, MemoryBlurb, SituationCard, render_situation_card};

/// 思考器接口：生产由大模型实现，回放与测试由确定性脚本/启发式实现。
pub trait Thinker {
    fn think(
        &mut self,
        card: &SituationCard,
        space: &Space,
        trigger: &TriggerReason,
    ) -> ThoughtProposal;
}

/// 测试与回放用脚本化思考器：按顺序返回预设提案，用完默认沉默。
#[derive(Default)]
pub struct ScriptedThinker {
    queue: VecDeque<ThoughtProposal>,
}

impl ScriptedThinker {
    pub fn new(proposals: Vec<ThoughtProposal>) -> Self {
        Self {
            queue: proposals.into(),
        }
    }

    pub fn push(&mut self, proposal: ThoughtProposal) {
        self.queue.push_back(proposal);
    }
}

impl Thinker for ScriptedThinker {
    fn think(
        &mut self,
        _card: &SituationCard,
        _space: &Space,
        _trigger: &TriggerReason,
    ) -> ThoughtProposal {
        self.queue.pop_front().unwrap_or_default()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuousConfig {
    pub scheduler: SchedulerConfig,
    pub constraints: HardConstraintConfig,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoopTraceEntry {
    pub at_ms: i64,
    pub space_id: SpaceId,
    pub trigger: TriggerReason,
    pub card_chars: usize,
    pub card_preview: String,
    pub outcome: DispatchOutcome,
    pub reflex_latency_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LoopMetrics {
    pub events_observed: u64,
    pub glances_ignored: u64,
    pub glances_waited: u64,
    pub thoughts_run: u64,
    pub external_speaks: u64,
    pub external_reacts: u64,
    pub external_domain_tools: u64,
    pub internal_actions_executed: u64,
    pub hard_rejections: u64,
    pub max_card_chars: usize,
    pub reflex_latencies_ms: Vec<i64>,
}

pub struct ContinuousAgent<G: GlanceGate = SemanticRuleGlance> {
    pub agent_id: AgentId,
    pub generation: u64,
    pub fence: GenerationFence,
    pub grants: GrantLedger,
    pub self_state: GlobalSelfState,
    pub relationships: RelationshipStore,
    pub spaces: BTreeMap<SpaceId, SpaceRuntimeState>,
    pub memories: BTreeMap<SpaceId, Vec<MemoryBlurb>>,
    pub cfg: ContinuousConfig,
    pub dispatcher: HardConstraintDispatcher,
    pub glance_gate: G,
    pub halted: bool,
    pub halt_reason: Option<String>,
    pub trace: Vec<LoopTraceEntry>,
    pub metrics: LoopMetrics,
    /// 记录最后一次直呼事件的时间，用于统计反射首答时延。
    last_reflex_event_ms: BTreeMap<SpaceId, i64>,
}

impl ContinuousAgent<SemanticRuleGlance> {
    pub fn new(agent_id: AgentId, generation: u64, now_ms: i64, cfg: ContinuousConfig) -> Self {
        Self::with_glance(agent_id, generation, now_ms, cfg, SemanticRuleGlance)
    }
}

impl<G: GlanceGate> ContinuousAgent<G> {
    pub fn with_glance(
        agent_id: AgentId,
        generation: u64,
        now_ms: i64,
        cfg: ContinuousConfig,
        glance_gate: G,
    ) -> Self {
        let fence = GenerationFence::new(agent_id.clone(), generation);
        let dispatcher = HardConstraintDispatcher::new(cfg.constraints.clone());
        Self {
            agent_id,
            generation,
            fence,
            grants: GrantLedger::default(),
            self_state: GlobalSelfState::new(now_ms),
            relationships: RelationshipStore::default(),
            spaces: BTreeMap::new(),
            memories: BTreeMap::new(),
            cfg,
            dispatcher,
            glance_gate,
            halted: false,
            halt_reason: None,
            trace: Vec::new(),
            metrics: LoopMetrics::default(),
            last_reflex_event_ms: BTreeMap::new(),
        }
    }

    pub fn register_space(&mut self, space: Space) {
        self.spaces
            .entry(space.id.clone())
            .or_insert_with(|| SpaceRuntimeState::new(space));
    }

    pub fn add_memory(&mut self, space_id: SpaceId, blurb: MemoryBlurb) {
        self.memories.entry(space_id).or_default().push(blurb);
    }

    pub fn set_open_goal(&mut self, space_id: &SpaceId, goal: Option<String>, now_ms: i64) {
        if let Some(st) = self.spaces.get_mut(space_id) {
            st.open_goal = goal.clone();
            if goal.is_some() && st.pending_due_at_ms.is_none() {
                st.pending_due_at_ms = Some(now_ms + st.next_idle_gap_ms(&self.cfg.scheduler));
                st.pending_trigger = Some(TriggerReason::IdleOpenGoal);
            }
        }
    }

    /// 吸收一条世界观测事件，仅更新状态并按规则排期；第三类反射立即生效不经模型。
    pub fn observe(&mut self, event: PerceptionEvent) {
        self.metrics.events_observed += 1;
        let now_ms = event.occurred_at_ms();
        self.self_state.prune_notes(now_ms);

        match event {
            PerceptionEvent::EmergencyStop { reason, .. } => {
                // 第三类反射：即时路径，不经模型，立即清空所有待执行排期。
                self.halted = true;
                self.halt_reason = Some(reason);
                for st in self.spaces.values_mut() {
                    st.pending_due_at_ms = None;
                    st.pending_trigger = None;
                }
            }
            PerceptionEvent::RevokeGrant {
                grant_id,
                occurred_at_ms,
            } => {
                self.grants.revoke(&grant_id, occurred_at_ms);
            }
            PerceptionEvent::Message {
                space_id,
                principal,
                text,
                mentioned_self,
                quoted_self,
                has_media,
                occurred_at_ms,
            } => {
                if self.halted {
                    return;
                }
                let Some(st) = self.spaces.get_mut(&space_id) else {
                    return;
                };
                st.quiet_streak = 0;
                st.push_line(
                    principal.callable_name.clone(),
                    principal.role == PrincipalRole::SelfActor,
                    text.clone(),
                    occurred_at_ms,
                );
                if principal.role == PrincipalRole::SelfActor {
                    return;
                }
                st.note_peer(principal.clone());

                // 主人发来消息：清零主动私聊连续未回复计数，刷新全局注意力焦点。
                let is_owner_dm = st.space.kind == SpaceKind::DirectMessage
                    && principal.role == PrincipalRole::Owner;
                if is_owner_dm {
                    st.unanswered_outreach_streak = 0;
                    self.self_state.focus = AttentionFocus::OwnerDm {
                        until_ms: occurred_at_ms + 3 * 60_000,
                    };
                    self.self_state.apply_event(
                        SelfEvent::OwnerWarmReply,
                        PlatformKind::Qq,
                        occurred_at_ms,
                    );
                }

                // 检测双向接话并更新跨空间关系熟络度。
                if st.waiting_reply_from.as_ref() == Some(&principal.id)
                    && st
                        .last_self_speak_ms
                        .is_some_and(|t| occurred_at_ms - t <= 5 * 60_000)
                {
                    let short = !has_media && text.chars().count() <= 12;
                    let rel = self
                        .relationships
                        .get_or_create(principal.id.clone(), occurred_at_ms);
                    rel.record_reciprocal_exchange(&space_id, short, 0.14, occurred_at_ms);
                    st.waiting_reply_from = None;
                    if !is_owner_dm {
                        self.self_state.apply_event(
                            SelfEvent::FriendlyExchange,
                            st.space.platform,
                            occurred_at_ms,
                        );
                    }
                }

                // 被明确嫌吵 → 更新情绪惯性与关系降温。
                if text.contains("好吵") || text.contains("别刷屏") || text.contains("闭嘴")
                {
                    self.self_state.apply_event(
                        SelfEvent::ToldTooNoisy,
                        st.space.platform,
                        occurred_at_ms,
                    );
                    let rel = self
                        .relationships
                        .get_or_create(principal.id.clone(), occurred_at_ms);
                    rel.record_cold_shoulder(0.45, occurred_at_ms);
                }

                // 排期：前两类反射绕过最小间隔（≤1s）；普通消息走防抖静默窗。
                if is_owner_dm {
                    let due = occurred_at_ms + self.cfg.scheduler.reflex_delay_ms;
                    st.pending_due_at_ms = Some(due);
                    st.pending_trigger =
                        Some(TriggerReason::Reflex(ReflexKind::OwnerDirectMessage));
                    self.last_reflex_event_ms.insert(space_id, occurred_at_ms);
                } else if mentioned_self || quoted_self {
                    let due = occurred_at_ms + self.cfg.scheduler.reflex_delay_ms;
                    st.pending_due_at_ms = Some(due);
                    st.pending_trigger = Some(TriggerReason::Reflex(ReflexKind::DirectAddress));
                    self.last_reflex_event_ms.insert(space_id, occurred_at_ms);
                } else {
                    // 若已经有更急的反射待发，不降级覆盖。
                    let already_reflex = st
                        .pending_trigger
                        .as_ref()
                        .is_some_and(TriggerReason::is_direct_reflex);
                    if !already_reflex {
                        let recent_burst = st.unread_lines().len() >= 3;
                        let debounce = if recent_burst {
                            self.cfg.scheduler.active_debounce_ms
                        } else {
                            self.cfg.scheduler.quiet_debounce_ms
                        };
                        st.pending_due_at_ms = Some(occurred_at_ms + debounce);
                        st.pending_trigger = None; // 到点先走 FastGlance
                    }
                }
            }
            PerceptionEvent::McTick {
                space_id,
                hp,
                food,
                danger,
                summary,
                goal_progress,
                occurred_at_ms,
            } => {
                if self.halted {
                    return;
                }
                self.self_state.apply_event(
                    SelfEvent::McIncident {
                        summary: summary.clone(),
                        scary: danger || hp <= 8,
                    },
                    PlatformKind::Minecraft,
                    occurred_at_ms,
                );
                if let Some(st) = self.spaces.get_mut(&space_id) {
                    st.push_line(
                        "MC状态".into(),
                        false,
                        format!("血{hp}/20 饿{food}/20｜{summary}"),
                        occurred_at_ms,
                    );
                    if let Some(gp) = goal_progress {
                        st.open_goal = Some(gp);
                    }
                    let delay = if danger { 300 } else { 1_000 };
                    st.pending_due_at_ms = Some(occurred_at_ms + delay);
                    st.pending_trigger = Some(TriggerReason::McStateDiff(summary));
                }
            }
            PerceptionEvent::PresenceChanged {
                space_id,
                summary,
                occurred_at_ms,
            } => {
                if let Some(st) = self.spaces.get_mut(&space_id) {
                    st.push_line("系统".into(), false, summary, occurred_at_ms);
                }
            }
            PerceptionEvent::ActionReceipt {
                space_id,
                detail,
                ok,
                occurred_at_ms,
                ..
            } => {
                if !ok {
                    self.self_state.apply_event(
                        SelfEvent::ColdShouldered,
                        PlatformKind::Qq,
                        occurred_at_ms,
                    );
                }
                if let Some(st) = self.spaces.get_mut(&space_id) {
                    st.push_line("回执".into(), false, detail.clone(), occurred_at_ms);
                    if !self.halted {
                        st.pending_due_at_ms = Some(occurred_at_ms + 1_000);
                        st.pending_trigger = Some(TriggerReason::ActionReceipt(detail));
                    }
                }
            }
            PerceptionEvent::GoalDue {
                space_id,
                goal_summary,
                occurred_at_ms,
            } => {
                if let Some(st) = self.spaces.get_mut(&space_id) {
                    st.open_goal = Some(goal_summary.clone());
                    if !self.halted {
                        st.pending_due_at_ms = Some(occurred_at_ms);
                        st.pending_trigger = Some(TriggerReason::GoalDue(goal_summary));
                    }
                }
            }
        }
    }

    /// 将虚拟/真实时钟推进到 `now_ms`，触发所有到点的反射、快瞥一眼或慢思考。
    pub fn advance_to<T: Thinker>(&mut self, now_ms: i64, thinker: &mut T) -> Vec<LoopTraceEntry> {
        if self.halted {
            return Vec::new();
        }
        self.self_state.prune_notes(now_ms);
        let due_spaces: Vec<SpaceId> = self
            .spaces
            .iter()
            .filter_map(|(id, st)| {
                st.pending_due_at_ms
                    .filter(|&due| due <= now_ms)
                    .map(|_| id.clone())
            })
            .collect();

        let mut produced = Vec::new();
        for space_id in due_spaces {
            if let Some(entry) = self.process_due_space(&space_id, now_ms, thinker) {
                produced.push(entry);
            }
        }
        produced
    }

    fn process_due_space<T: Thinker>(
        &mut self,
        space_id: &SpaceId,
        now_ms: i64,
        thinker: &mut T,
    ) -> Option<LoopTraceEntry> {
        let st = self.spaces.get_mut(space_id)?;
        st.prune_hourly(now_ms);
        let explicit_trigger = st.pending_trigger.take();
        st.pending_due_at_ms = None;

        let is_reflex = explicit_trigger
            .as_ref()
            .is_some_and(TriggerReason::is_direct_reflex);

        // 非反射检查：每小时思考上限 + 最小思考间隔（含全局注意力焦点的群聊阻尼）。
        if !is_reflex {
            if st.thinks_last_hour() >= self.cfg.scheduler.max_thinks_per_hour {
                st.advance_watermark();
                return None;
            }
            let (gap_mult, _) = if st.space.kind == SpaceKind::Group {
                self.self_state.focus.casual_group_damping(now_ms)
            } else {
                (1.0, 0.0)
            };
            let min_gap = (self.cfg.scheduler.min_think_gap_ms as f64 * gap_mult) as i64;
            if let Some(last) = st.last_think_at_ms
                && now_ms - last < min_gap
            {
                // 延迟到最小间隔结束后再瞥一眼。
                st.pending_due_at_ms = Some(last + min_gap);
                st.pending_trigger = explicit_trigger;
                return None;
            }
        }

        // 若没有显式触发（即普通群聊消息静默收敛），先走「快瞥一眼（Fast Glance）」。
        let trigger = match explicit_trigger {
            Some(t) => t,
            None => match self
                .glance_gate
                .glance(st, &self.self_state, &self.relationships, now_ms)
            {
                GlanceVerdict::Ignore { .. } => {
                    self.metrics.glances_ignored += 1;
                    st.advance_watermark();
                    return None;
                }
                GlanceVerdict::WaitMore { wait_ms, .. } => {
                    self.metrics.glances_waited += 1;
                    st.pending_due_at_ms = Some(now_ms + wait_ms);
                    st.pending_trigger = None;
                    return None;
                }
                GlanceVerdict::Engage { reason, .. } => TriggerReason::GlanceEngaged(reason),
            },
        };

        // 渲染固定六段极简情境卡（严格有界）。
        let remaining_thinks = self
            .cfg
            .scheduler
            .max_thinks_per_hour
            .saturating_sub(st.thinks_last_hour());
        let space = st.space.clone();
        let visible_peers = st.visible_peers.clone();
        let last_actor = st.last_actor.clone();
        let memories = self.memories.get(space_id).map_or(&[][..], Vec::as_slice);
        let card = render_situation_card(&CardInput {
            space: &space,
            space_state: st,
            self_state: &self.self_state,
            relationships: &self.relationships,
            visible_peers: &visible_peers,
            memories,
            trigger: &trigger,
            remaining_hourly_thinks: remaining_thinks,
            now_ms,
        });
        self.metrics.max_card_chars = self.metrics.max_card_chars.max(card.char_count);

        // 调用慢沉浸思考器。
        let proposal = thinker.think(&card, &space, &trigger);
        self.metrics.thoughts_run += 1;

        // 程序分发层硬约束核查（含 WP-C 代次围栏）。
        let is_proactive_outreach = matches!(
            trigger,
            TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
        ) && space.kind == SpaceKind::DirectMessage;
        let ctx = DispatchContext {
            generation: self.generation,
            halted: self.halted,
            space: &space,
            actor: last_actor.as_ref(),
            is_direct_reflex: trigger.is_direct_reflex(),
            is_proactive_outreach,
            unaddressed_speaks_last_hour: st.unaddressed_speaks_last_hour(),
            unanswered_outreach_streak: st.unanswered_outreach_streak,
            now_ms,
        };
        let outcome = self
            .dispatcher
            .validate(proposal, &ctx, &self.fence, &self.grants);

        // 统计与状态落账（旧代次拒绝时不写入业务状态）。
        let mut reflex_latency_ms = None;
        if outcome.rejection.is_some() {
            self.metrics.hard_rejections += 1;
        }
        let stale = matches!(
            outcome.rejection,
            Some(DispatchRejection::StaleGeneration { .. })
        );
        if !stale {
            for internal in &outcome.accepted_internal {
                self.metrics.internal_actions_executed += 1;
                match internal {
                    InternalAction::JotNote {
                        text,
                        space_scoped,
                        ttl_ms,
                    } => {
                        let target = space_scoped.then(|| space_id.clone());
                        self.self_state.jot_note(target, text, *ttl_ms, now_ms);
                    }
                    InternalAction::ResolveNote { note_id } => {
                        self.self_state.resolve_note(*note_id);
                    }
                    InternalAction::RecallMemory { .. } | InternalAction::SearchInfo { .. } => {}
                }
            }

            let st = self.spaces.get_mut(space_id)?;
            st.last_think_at_ms = Some(now_ms);
            st.think_timestamps.push_back(now_ms);
            st.advance_watermark();

            match &outcome.accepted_external {
                ExternalAction::Say { text, .. } => {
                    self.metrics.external_speaks += 1;
                    st.push_line("芸汐".into(), true, text.clone(), now_ms);
                    st.last_self_speak_ms = Some(now_ms);
                    st.quiet_streak = 0;
                    if let Some(actor) = &last_actor {
                        st.waiting_reply_from = Some(actor.id.clone());
                    }
                    if space.kind == SpaceKind::Group && !trigger.is_direct_reflex() {
                        st.unaddressed_speak_timestamps.push_back(now_ms);
                    }
                    if is_proactive_outreach {
                        st.unanswered_outreach_streak =
                            st.unanswered_outreach_streak.saturating_add(1);
                    }
                    self.self_state.apply_event(
                        SelfEvent::SpokeExternally {
                            chars: text.chars().count(),
                        },
                        space.platform,
                        now_ms,
                    );
                    if trigger.is_direct_reflex()
                        && let Some(ev_ms) = self.last_reflex_event_ms.remove(space_id)
                    {
                        let lat = now_ms - ev_ms;
                        reflex_latency_ms = Some(lat);
                        self.metrics.reflex_latencies_ms.push(lat);
                    }
                }
                ExternalAction::React { detail, .. } => {
                    self.metrics.external_reacts += 1;
                    st.push_line("芸汐".into(), true, format!("[互动:{detail}]"), now_ms);
                    st.last_self_speak_ms = Some(now_ms);
                    if space.kind == SpaceKind::Group && !trigger.is_direct_reflex() {
                        st.unaddressed_speak_timestamps.push_back(now_ms);
                    }
                }
                ExternalAction::Wait { wait_ms, .. } => {
                    st.pending_due_at_ms = Some(now_ms + (*wait_ms as i64));
                    st.pending_trigger = None;
                }
                ExternalAction::DomainTool { tool, .. } => {
                    self.metrics.external_domain_tools += 1;
                    st.push_line("芸汐".into(), true, format!("[动作:{tool}]"), now_ms);
                }
                ExternalAction::Silent => {
                    if matches!(trigger, TriggerReason::IdleOpenGoal) {
                        st.quiet_streak = st.quiet_streak.saturating_add(1);
                    }
                }
            }

            // 如果该空间仍有未结目标且没有新排期，自动续排下一次空闲推进。
            if st.open_goal.is_some() && st.pending_due_at_ms.is_none() {
                let gap = st.next_idle_gap_ms(&self.cfg.scheduler);
                st.pending_due_at_ms = Some(now_ms + gap);
                st.pending_trigger = Some(TriggerReason::IdleOpenGoal);
            }
        }

        let entry = LoopTraceEntry {
            at_ms: now_ms,
            space_id: space_id.clone(),
            trigger,
            card_chars: card.char_count,
            card_preview: card.text,
            outcome,
            reflex_latency_ms,
        };
        self.trace.push(entry.clone());
        Some(entry)
    }
}
