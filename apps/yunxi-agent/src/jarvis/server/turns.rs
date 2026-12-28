// SPDX-License-Identifier: GPL-3.0-only
//! 在同一临界区内认领到期工单和输入。同步调用不读全局最后一条消息、工具或决策。
use super::*;
use yunxi_runtime::continuous::loop_engine::{DueOutcome, PreparedThought};

/// 只随认领的工单传递。房间重建、换代、插话、取消或权限改变都会使它失效。
#[derive(Clone)]
pub(super) struct TurnFence {
    pub space: SpaceId,
    seq: u64,
    version: u64,
    generation: u64,
    through_seq: u64,
    kind: SpaceKind,
    actor: Option<Principal>,
    direct: bool,
}

impl TurnFence {
    pub(super) fn new(prep: &PreparedThought, seq: u64) -> Self {
        Self {
            space: prep.space_id.clone(),
            seq,
            version: prep.started_event_version,
            generation: prep.generation,
            through_seq: prep.through_seq,
            kind: prep.space.kind,
            actor: prep.last_actor.clone(),
            direct: prep.trigger.is_direct_reflex(),
        }
    }

    pub(super) fn current(&self, guard: &JarvisInner) -> bool {
        guard.cancel_seq(&self.space.0) == self.seq
            && !guard.agent.halted
            && guard.agent.generation == self.generation
            && guard.agent.fence.verify_write(self.generation).is_ok()
            && guard.agent.spaces.get(&self.space).is_some_and(|st| {
                st.event_version == self.version
                    && st.space.kind == self.kind
                    && st.last_actor == self.actor
            })
    }

    /// 已经交给有副作用的工具，或已经超时的输入，不能随下一句重新合成一条指令。
    /// 显式取消/擦除由调用方先检查。保留本轮开始后新到的未读行。
    pub(super) fn consume_input(&self, guard: &mut JarvisInner) {
        if guard.agent.generation == self.generation
            && let Some(st) = guard.agent.spaces.get_mut(&self.space)
            && st.event_version >= self.version
            && st.next_seq > self.through_seq
        {
            st.seen_watermark = st.seen_watermark.max(self.through_seq);
            guard.release_images_through(&self.space.0, self.through_seq);
        }
    }

    pub(super) fn is_direct_message(&self) -> bool {
        self.kind == SpaceKind::DirectMessage
    }

    pub(super) fn allows_owner_tools(&self) -> bool {
        self.kind == SpaceKind::DirectMessage
            && (self.space.0 == CONSOLE_SPACE_ID
                || self.direct
                    && self
                        .actor
                        .as_ref()
                        .is_some_and(|a| a.role == PrincipalRole::Owner))
    }
}

/// 附件从入口和所属消息一起交给调度器，避免其他请求在两次加锁之间拿走附件。
pub(super) enum InputMedia {
    Image(MediaAttachment, String),
    Voice(MediaAttachment, Option<String>),
}

pub(super) const EXPIRED_IMAGE: &str = "[服务重启，原图已失效，无法识别画面]\n";
// 和最大整轮超时一致。插话、重排期和重复读取都不延长原图寿命。
const IMAGE_TTL_MS: i64 = 120_000;
const MAX_PENDING_IMAGES: usize = 2;

struct PendingImage {
    event_id: String,
    source: Option<ingress::Origin>,
    data: Arc<str>,
    line_seq: u64,
    expires_at_ms: i64,
}

#[derive(Default)]
pub(super) struct PendingMedia {
    sender: String,
    role: String,
    generation: u64,
    images: Vec<PendingImage>,
    voice: bool,
    note: Option<String>,
}

impl PendingMedia {
    fn owned_by(&self, actor: Option<&Principal>, platform: PlatformKind) -> bool {
        actor.is_some_and(|a| {
            a.role == JarvisInner::inbound_role(&self.role)
                && a.bindings.iter().any(|b| {
                    b.external_id == self.sender
                        && b.platform == platform
                        && b.is_active_for(JarvisInner::INBOUND_BINDING_VERSION)
                })
        })
    }
}

#[derive(Serialize)]
pub(super) struct PacingReadout {
    #[serde(flatten)]
    pacing: yunxi_runtime::continuous::turn_completion_net::TurnPacing,
    synchronous: bool,
    scheduled_wait_ms: Option<u64>,
}

pub(super) struct Turn {
    pub prep: PreparedThought,
    pub seq: u64,
    pub dialogue: Vec<DialogueTurn>,
    pub image_deadline_ms: Option<i64>,
    pub voice: bool,
    pub note: Option<String>,
}

#[derive(Default)]
pub(super) struct Receipt {
    pub queued: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub pending: outbox::Pending,
    pub delivery_pending: bool,
    pub pace_ms: Option<u64>,
    pub delivery_failed: bool,
    pub(super) action_checkpointed: bool,
    pub sample: Option<u64>,
    pub reply: Option<String>,
    pub reply_id: Option<String>,
    pub reaction: Option<String>,
    pub brain: Option<BrainDecisionEntry>,
    pub extras: Vec<String>,
    pub voices: Vec<SentVoiceBubble>,
    pub tools: Vec<ToolExecutionRecord>,
    // 每轮持有唯一的可变回执。模型重试相同调用只读第一次执行的结果。
    claims: BTreeMap<String, (ToolCallRequest, ToolExecutionRecord)>,
    pub traces: usize,
}

impl Receipt {
    pub(super) fn failed() -> Self {
        Self {
            delivery_failed: true,
            ..Self::default()
        }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct Batch {
    pub turns: Vec<Turn>,
    pub receipts: BTreeMap<String, Receipt>,
}

impl JarvisInner {
    pub(super) fn clock(&self, wall: i64) -> i64 {
        #[cfg(test)]
        let wall = wall.saturating_add(self.sim_clock_offset_ms);
        wall
    }

    pub(super) fn apply_pacing(
        &mut self,
        scope: &SpaceId,
        now: i64,
        sync: bool,
        prediction: yunxi_runtime::continuous::TurnCompletionPrediction,
        pacing: yunxi_runtime::continuous::turn_completion_net::TurnPacing,
    ) {
        let Some(st) = self.agent.spaces.get_mut(scope) else {
            return;
        };
        let previous = st.pending_due_at_ms;
        // 只调整已有消息的聚合时间，不重建止话/拒收已清空的排期，也不改变触发器和预算。
        if !sync && let Some(existing) = previous {
            let due = now.saturating_add(pacing.wait_ms as i64);
            let direct = st
                .pending_trigger
                .as_ref()
                .is_some_and(TriggerReason::is_direct_reflex);
            st.pending_due_at_ms = Some(
                if direct || (pacing.complete_direct_message && st.pending_trigger.is_none()) {
                    due
                } else {
                    existing.max(due)
                },
            );
        }
        self.activity.schedule(st.pending_due_at_ms != previous);
        self.last_turn_pacing = Some(PacingReadout {
            pacing,
            synchronous: sync,
            scheduled_wait_ms: st.pending_due_at_ms.map(|due| {
                if sync {
                    0
                } else {
                    due.saturating_sub(now).max(0) as u64
                }
            }),
        });
        self.last_turn_eou = Some(prediction);
    }

    pub(super) fn close_debounce(&mut self, scope: &SpaceId, now: i64) {
        if let Some(st) = self.agent.spaces.get_mut(scope)
            && st.pending_due_at_ms.is_some()
        {
            st.pending_due_at_ms = Some(now);
        }
    }

    pub(super) fn cancel_seq(&self, room: &str) -> u64 {
        self.room_cancel_seq.get(room).copied().unwrap_or_default()
    }

    pub(super) fn record_decision(&mut self, receipt: &mut Receipt, entry: BrainDecisionEntry) {
        self.record_brain(entry.clone());
        receipt.brain = Some(entry);
    }

    pub(super) fn receive_media(
        &mut self,
        inbound: &NormalizedInbound,
        media: Option<InputMedia>,
        event_id: &str,
        now_ms: i64,
        received_at_ms: i64,
    ) -> Vec<MediaAttachment> {
        let rid = &inbound.room_id;
        let was_following = self.recent_images.contains_key(rid);
        let had_pending = self.pending_media.contains_key(rid);
        if visual::changed_topic(&inbound.text) {
            self.clear_pending_media(rid);
        }
        if matches!(media, Some(InputMedia::Image(..))) {
            self.recent_images.remove(rid);
        } else {
            self.request_recent_image(inbound, event_id, now_ms);
        }
        if self.pending_media.get(rid).is_some_and(|m| {
            let space = &self.agent.spaces[&SpaceId(rid.clone())];
            m.sender != inbound.sender_id
                || m.role != inbound.sender_role
                || m.generation != self.agent.generation
                || !m.owned_by(space.last_actor.as_ref(), inbound.platform_kind)
        }) {
            self.clear_pending_media(rid);
        }
        if was_following && !self.recent_images.contains_key(rid)
            || had_pending && !self.pending_media.contains_key(rid)
        {
            // 撤销未读图或已读图时，同步终止仍持有该图的模型请求和重试。
            self.work.cancel(rid);
        }
        let Some(media) = media else {
            return Vec::new();
        };
        let pending = self
            .pending_media
            .entry(rid.clone())
            .or_insert_with(|| PendingMedia {
                sender: inbound.sender_id.clone(),
                role: inbound.sender_role.clone(),
                generation: self.agent.generation,
                ..Default::default()
            });
        let attachment = match media {
            InputMedia::Image(att, data) => {
                if pending.images.len() >= MAX_PENDING_IMAGES {
                    pending.images.remove(0);
                }
                pending.images.push(PendingImage {
                    event_id: event_id.to_owned(),
                    source: self
                        .inbox
                        .targets
                        .get(rid)
                        .filter(|o| {
                            inbound.platform_kind == PlatformKind::Qq
                                && !inbound.is_group
                                && !o.account.is_empty()
                                && o.message_id.is_some()
                        })
                        .cloned(),
                    data: data.into(),
                    expires_at_ms: received_at_ms.min(now_ms).saturating_add(IMAGE_TTL_MS),
                    // observe_input 在同一把锁内紧接着写入这一行。
                    line_seq: self.agent.spaces[&SpaceId(rid.clone())].next_seq,
                });
                att
            }
            InputMedia::Voice(att, note) => {
                pending.voice = true;
                pending.note = note;
                att
            }
        };
        vec![attachment]
    }

    // 附件只在内存中排队。仅改写快照中的对应行，不污染本次进程还能看见的原图。
    pub(super) fn snapshot_with_expired_media(&self, now_ms: i64) -> AgentSnapshot {
        let mut snapshot = self.agent.export_snapshot(now_ms);
        for (room, media) in &self.pending_media {
            if let Some(space) = snapshot.spaces.get_mut(&SpaceId(room.clone())) {
                for line in &mut space.recent_lines {
                    if !line.is_self && media.images.iter().any(|img| img.line_seq == line.seq) {
                        line.text.insert_str(0, EXPIRED_IMAGE);
                    }
                }
            }
        }
        snapshot
    }

    /// 同一房间中，旧轮超时不能清除插话刚带来的新图。
    fn release_images_through(&mut self, rid: &str, through: u64) {
        if self
            .recent_images
            .get(rid)
            .is_some_and(|i| !i.newer_than(through))
        {
            self.recent_images.remove(rid);
        }
        if let Some(media) = self.pending_media.get_mut(rid) {
            media.images.retain(|i| i.line_seq > through);
            if media.images.is_empty() && !media.voice {
                self.clear_pending_media(rid);
            }
        }
    }

    /// 返回最早的剩余截止时间，执行位满时也不能延后清图。
    pub(super) fn expire_images(&mut self, now_ms: i64) -> Option<i64> {
        self.expire_recent_images(now_ms);
        self.pending_media.retain(|rid, media| {
            if media.generation != self.agent.generation
                || !self
                    .agent
                    .spaces
                    .get(&SpaceId(rid.clone()))
                    .is_some_and(|st| media.owned_by(st.last_actor.as_ref(), st.space.platform))
            {
                return false;
            }
            media.images.retain(|i| i.expires_at_ms > now_ms);
            media.voice || !media.images.is_empty()
        });
        self.recent_images
            .values()
            .map(|i| i.expires_at_ms)
            .chain(
                self.pending_media
                    .values()
                    .flat_map(|m| m.images.iter().map(|i| i.expires_at_ms)),
            )
            .min()
    }

    fn take_turn(&mut self, prep: PreparedThought) -> Turn {
        let rid = &prep.space_id.0;
        let space = &self.agent.spaces[&prep.space_id];
        let user_turn = matches!(
            prep.trigger,
            TriggerReason::Reflex(_)
                | TriggerReason::GlanceEngaged(_)
                | TriggerReason::HabitEscalated { .. }
        );
        let mut media = self
            .pending_media
            .remove(rid)
            .filter(|m| {
                user_turn
                    && m.generation == prep.generation
                    && m.owned_by(prep.last_actor.as_ref(), prep.space.platform)
            })
            .unwrap_or_default();
        // 工单只借用原图，不在认领时结案。失效工单不得吞掉下一轮仍然未读的图片。
        media.images.retain(|i| {
            i.expires_at_ms > prep.started_at_ms
                && i.line_seq > space.seen_watermark
                && i.line_seq <= prep.through_seq
                && space.recent_lines.iter().any(|l| {
                    !l.is_self
                        && l.seq == i.line_seq
                        && l.speaker_id.as_ref() == prep.last_actor.as_ref().map(|a| &a.id)
                })
        });
        let follow_up = if user_turn && media.images.is_empty() {
            self.visual_follow_up(&prep)
        } else {
            None
        };
        let mut image_deadline_ms: Option<i64> = None;
        // 模型接口要合并连续 user 消息。私聊末尾只能拼本轮未读片段，
        // 否则超时、工具已提交或迟到确认的旧指令会重新变成待执行输入。
        let mut unread_tail = (prep.space.kind == SpaceKind::DirectMessage
            && !matches!(
                prep.trigger,
                TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
            ))
        .then(|| space.unread_lines().len());
        // 输入窗口固定为八条。先给本轮还在使用的图片及原说明留位，按原顺序补齐最新文字。
        let mut plain_left = super::super::llm::DIALOGUE_WINDOW.saturating_sub(media.images.len());
        let mut dialogue: Vec<_> = self
            .room_messages
            .get(rid)
            .map(|dq| {
                // 迟到的历史回执在控制台可查，不能截断当前输入或让客户端再拼一份正文。
                dq.iter()
                    .rev()
                    .filter(|m| m.layer.as_deref() != Some(outbox::LATE_RECEIPT))
                    .filter(|m| {
                        if m.role == "yunxi" {
                            unread_tail = None;
                        } else if let Some(left) = &mut unread_tail {
                            if *left == 0 {
                                return false;
                            }
                            *left -= 1;
                        }
                        true
                    })
                    .filter_map(|m| {
                        // 已读图只附给新追问，绝不把原图说明重新拼成未读指令。
                        let image = media
                            .images
                            .iter()
                            .find(|i| i.event_id == m.id)
                            .map(|image| (&image.data, image.expires_at_ms))
                            .or_else(|| {
                                follow_up
                                    .filter(|i| i.requested_by(&m.id))
                                    .map(|i| (&i.data, i.expires_at_ms))
                            });
                        if image.is_none() {
                            plain_left = plain_left.checked_sub(1)?;
                        }
                        Some(DialogueTurn {
                            is_self: m.role == "yunxi",
                            speaker: m.sender_name.clone(),
                            image_data_url: image.map(|(data, expires)| {
                                image_deadline_ms =
                                    Some(image_deadline_ms.map_or(expires, |t| t.min(expires)));
                                data.clone()
                            }),
                            text: m.text.clone(),
                        })
                    })
                    .take(super::super::llm::DIALOGUE_WINDOW)
                    .collect()
            })
            .unwrap_or_default();
        dialogue.reverse();
        let voice = std::mem::take(&mut media.voice);
        let note = media.note.take();
        if !media.images.is_empty() {
            self.pending_media.insert(rid.clone(), media);
        }
        Turn {
            seq: self.cancel_seq(rid),
            dialogue,
            image_deadline_ms,
            voice,
            note,
            prep,
        }
    }

    pub(super) fn complete_rhythm(&mut self, space: &SpaceId) {
        if self.allows_text_training(&space.0)
            && let Some(st) = self.agent.spaces.get(space)
            && let Some(account) = st.last_actor.as_ref().and_then(|a| a.bindings.first())
        {
            let key = rhythm_key(&space.0, &account.external_id);
            let net = &mut self.neural_suite.turn_eou;
            let single = net
                .speaker_profiles
                .get(&key)
                .is_some_and(|p| p.burst_chunks.len() <= 1);
            net.confirm_turn_completed(&key, single);
        }
    }

    pub(super) fn advance_cancel(&mut self, rid: &str) -> u64 {
        self.outbox.cancel_room(rid);
        self.initiative_plans.remove(rid);
        let next = self.cancel_seq(rid).wrapping_add(1).max(1);
        self.room_cancel_seq.insert(rid.to_owned(), next);
        next
    }

    pub(super) fn cancel_turn(&mut self, rid: &str) -> u64 {
        self.invalidate_ingress(rid);
        self.cancel_accepted(rid)
    }

    fn cancel_accepted(&mut self, rid: &str) -> u64 {
        self.work.cancel(rid);
        let next = self.advance_cancel(rid);
        let space = SpaceId(rid.to_owned());
        if let Some(st) = self.agent.spaces.get_mut(&space) {
            st.pending_due_at_ms = None;
            st.pending_trigger = None;
            st.advance_watermark();
            if let Some(account) = st.last_actor.as_ref().and_then(|a| a.bindings.first())
                && let Some(profile) = self
                    .neural_suite
                    .turn_eou
                    .speaker_profiles
                    .get_mut(&rhythm_key(rid, &account.external_id))
            {
                profile.pending = None;
                profile.burst_chunks.clear();
            }
        }
        self.clear_pending_media(rid);
        next
    }

    pub(super) fn clear_pending_media(&mut self, rid: &str) {
        self.pending_media.remove(rid);
        self.recent_images.remove(rid);
    }

    /// 仅撤销同账号、同私聊、同平台消息的图片。后续入站的排队凭据仍然有效。
    pub(super) fn withdraw_image(&mut self, rid: &str, target: &ingress::Origin) -> bool {
        if self.recent_images.get(rid).is_some_and(|img| {
            img.source.as_ref() == Some(target)
                || img.has_request() && self.inbox.targets.get(rid) == Some(target)
        }) {
            self.cancel_accepted(rid);
            return true;
        }
        let Some(batch) = self.pending_media.get_mut(rid) else {
            return false;
        };
        let Some(index) = batch
            .images
            .iter()
            .position(|img| img.source.as_ref() == Some(target))
        else {
            return false;
        };
        let withdrawn = batch.images.remove(index);
        if batch.images.is_empty() && !batch.voice {
            self.pending_media.remove(rid);
            if self
                .room_messages
                .get(rid)
                .and_then(|q| q.back())
                .is_some_and(|m| m.id == withdrawn.event_id)
            {
                self.cancel_accepted(rid);
                return true;
            }
        }
        // 同批还有别的图片或后来输入时，保留其原排期，不能把撤回当成整房清空。
        self.work.cancel(rid);
        self.advance_cancel(rid);
        true
    }

    /// 只有本轮已通过围栏且确实送入视觉模型的最近一张私聊图可以留给追问。
    pub(super) fn finish_media(&mut self, rid: &str, keep: bool, dialogue: &[DialogueTurn]) {
        let now = self.clock(now_epoch_ms());
        if !keep {
            self.clear_pending_media(rid);
            return;
        }
        if let Some(mut pending) = self.pending_media.remove(rid)
            && let Some(img) = pending.images.pop()
            && img.expires_at_ms > now
            && dialogue.iter().any(|m| {
                m.image_data_url
                    .as_ref()
                    .is_some_and(|data| Arc::ptr_eq(data, &img.data))
            })
        {
            self.remember_image(
                rid,
                &pending.sender,
                &img.event_id,
                img.source,
                img.data,
                img.expires_at_ms,
            );
        }
    }
}

pub(super) fn rhythm_key(room: &str, speaker: &str) -> String {
    format!("{}:{room}{speaker}", room.len())
}

impl JarvisAppState {
    pub(super) async fn lock_turn(
        &self,
        fence: &TurnFence,
    ) -> Option<tokio::sync::MutexGuard<'_, JarvisInner>> {
        let guard = self.inner.lock().await;
        fence.current(&guard).then_some(guard)
    }

    pub(super) async fn invoke(
        &self,
        fence: &TurnFence,
        inv: &NativeToolInvocation,
        tainted: &[String],
        receipt: &mut Receipt,
    ) -> Option<ToolExecutionRecord> {
        let call = &inv.request;
        let key = inv.call_id.clone();
        if let Some((previous, record)) = receipt.claims.get(&key) {
            let _guard = self.lock_turn(fence).await?;
            if previous.tool == call.tool && previous.args == call.args {
                return Some(record.clone());
            }
            let mut conflict = record.clone();
            conflict.status = "error".into();
            conflict.tool = call.tool.clone();
            conflict.output_summary = "同一调用 ID 的参数发生改变，已拒绝重复执行".into();
            return Some(conflict);
        }
        let record = self
            .execute_for_turn(
                call,
                &fence.space.0,
                tainted,
                fence.allows_owner_tools(),
                receipt,
                Some(fence),
            )
            .await?;
        receipt.claims.insert(key, (call.clone(), record.clone()));
        receipt.tools.push(record.clone());
        Some(record)
    }

    pub(super) fn prepare_signals(
        &self,
        guard: &mut JarvisInner,
        signals: &[WorldSignal],
        now_ms: i64,
    ) {
        let space_id = guard.console_space.id.clone();
        // 传感器是差量，下一次扫描可能为空。忙碌时只合并变化，不复制每两秒重复出现的复查。
        let pending = &mut guard.work.sensors;
        let changes = signals.iter().filter(|s| s.kind != "review_due");
        let kinds: std::collections::BTreeSet<_> =
            changes.clone().map(|s| s.kind.as_str()).collect();
        pending.retain(|old| !kinds.contains(old.kind.as_str()));
        pending.extend(changes.cloned());
        let reviews = signals.iter().filter(|s| s.kind == "review_due");
        let review_cutoff = reviews.clone().map(|s| s.occurred_at_ms).max();
        if (pending.is_empty() && review_cutoff.is_none())
            || guard.agent.halted
            || guard.work.full()
            || guard.room_occupied(&space_id)
        {
            return;
        }
        let summary = guard
            .work
            .sensors
            .iter()
            .chain(reviews)
            .map(|s| s.summary.as_str())
            .collect::<Vec<_>>()
            .join("；");
        guard.work.sensors.clear();
        guard.agent.observe(PerceptionEvent::GoalDue {
            space_id,
            goal_summary: summary,
            occurred_at_ms: now_ms,
        });
        if let Some(cutoff) = review_cutoff {
            // 只确认本次扫描实际取到的复查，不能吞掉探测 URL 期间刚到期的下一条。
            guard.outbox.accept_reviews(&mut guard.reminders, cutoff);
            if self.persist_cancel_for_api(guard, now_ms).is_err() {
                return;
            }
        }
        let room = SpaceId(CONSOLE_SPACE_ID.into());
        guard.close_debounce(&room, now_ms);
        self.ready.notify_one();
    }

    /// 只从已获执行位的房间取输入。排队时不移动触发器、附件或预算。
    pub(super) fn prepare_turn(
        &self,
        guard: &mut JarvisInner,
        space: &SpaceId,
        now_ms: i64,
        receipt: &mut Receipt,
    ) -> Option<Turn> {
        let outcome =
            guard
                .agent
                .prepare_due_space(space, now_ms, &InMemoryCognitiveExecutor::default())?;
        let mut turn = None;
        if matches!(
            outcome,
            DueOutcome::Layer1Executed(_) | DueOutcome::Glance { waiting: false, .. }
        ) {
            guard.complete_rhythm(space);
        }
        match outcome {
            DueOutcome::None => {
                // 预算用尽会结案，最小思考间隔则只是顺延。只保留仍在排队的附件。
                if guard
                    .agent
                    .spaces
                    .get(space)
                    .is_none_or(|st| st.pending_due_at_ms.is_none())
                {
                    guard.clear_pending_media(&space.0);
                }
            }
            DueOutcome::Layer1Executed(e) => {
                let rid = &space.0;
                guard.clear_pending_media(rid);
                self.publish_entry(guard, receipt, &e);
            }
            DueOutcome::Escalate(prep) => turn = Some(guard.take_turn(*prep)),
            DueOutcome::Glance {
                text,
                waiting,
                rationale,
            } => {
                let rid = &space.0;
                if !waiting {
                    guard.clear_pending_media(rid);
                }
                let entry = BrainDecisionEntry {
                    at_ms: now_ms,
                    room_id: rid.clone(),
                    trigger_summary: text.chars().take(32).collect(),
                    decision: if waiting {
                        "先等几秒（碎句未完）"
                    } else {
                        "安静闭嘴（0 token）"
                    }
                    .into(),
                    layer: "Layer1Habit".into(),
                    speak_net_gain: None,
                    crowd_summary: guard.room_atmosphere(rid, now_ms).focus_thread_summary,
                    reason: rationale,
                };
                self.emit_sse(&SseEventPayload {
                    kind: "brain".into(),
                    room_id: rid.clone(),
                    sender_name: "芸汐脑内".into(),
                    layer: entry.layer.clone(),
                    signal_kind: entry.decision.clone(),
                    text: format!("{}（{}）", entry.reason, entry.crowd_summary),
                    at_ms: now_ms,
                });
                guard.record_decision(receipt, entry);
            }
        }
        // 业务提交和事件发布已经结束。复评不等待网络，也不持有业务锁调用模型。
        for sample in guard.agent.take_audits() {
            self.submit_audit(guard, sample);
        }
        turn
    }

    /// 低层用例在持锁状态下检查尚未发给推理器的输入。
    #[cfg(test)]
    pub(super) fn prepare_batch(&self, g: &mut JarvisInner, now: i64) -> Batch {
        let mut batch = Batch::default();
        for id in g.agent.spaces.keys().cloned().collect::<Vec<_>>() {
            if g.agent.spaces[&id]
                .pending_due_at_ms
                .is_some_and(|due| due <= now)
            {
                let receipt = batch.receipts.entry(id.0.clone()).or_default();
                if let Some(turn) = self.prepare_turn(g, &id, now, receipt) {
                    batch.turns.push(turn);
                }
            }
        }
        batch
    }
}

impl JarvisAppState {
    /// 在提交这条决定的同一个临界区落对话、发布 SSE、生成本房回执。
    pub(super) fn publish_entry(
        &self,
        guard: &mut JarvisInner,
        receipt: &mut Receipt,
        entry: &LoopTraceEntry,
    ) {
        if matches!(
            entry.trigger,
            TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
        ) && !matches!(entry.outcome.accepted_external, ExternalAction::Say { .. })
        {
            guard.initiative_plans.remove(&entry.space_id.0);
        }
        if guard
            .agent
            .spaces
            .get(&entry.space_id)
            .is_some_and(|st| guard.agent.awaits_receipt(&st.space, &entry.trigger))
            && matches!(
                entry.outcome.accepted_external,
                ExternalAction::Say { .. } | ExternalAction::React { .. }
            )
        {
            self.queue_action(guard, receipt, entry);
            return;
        }
        receipt.sample = guard
            .agent
            .distillation
            .latest_by_space
            .get(&entry.space_id)
            .filter(|p| p.1 == entry.at_ms)
            .map(|p| p.0);
        self.publish_confirmed(guard, receipt, entry);
    }

    pub(super) fn publish_confirmed(
        &self,
        guard: &mut JarvisInner,
        receipt: &mut Receipt,
        entry: &LoopTraceEntry,
    ) {
        let eval_mood_ms = guard.clock(now_epoch_ms());
        let (mood_label, status_note, _, _, _) = guard.live_mood_snapshot(eval_mood_ms);
        let rid = entry.space_id.0.clone();
        receipt.traces += 1;
        let layer = format!("{:?}", entry.decision_layer);
        let is_proactive = matches!(entry.trigger, TriggerReason::GoalDue(_));
        let has_more_for_room = !receipt.extras.is_empty();
        match &entry.outcome.accepted_external {
            ExternalAction::Say { text, .. } => {
                receipt.reply = Some(text.clone());
                let reply_id = receipt
                    .reply_id
                    .clone()
                    .unwrap_or_else(|| guard.inbox.next_id());
                receipt.reply_id = Some(reply_id.clone());
                guard.inbox.feedback.insert(
                    rid.clone(),
                    ingress::FeedbackTarget {
                        id: reply_id.clone(),
                        preference: guard.last_preference_id.remove(&entry.space_id),
                        sample: receipt.sample,
                    },
                );
                guard.record_room_message(ChatRecord {
                    id: reply_id,
                    at_ms: entry.at_ms,
                    room_id: rid.clone(),
                    role: "yunxi".into(),
                    sender_name: "芸汐".into(),
                    layer: Some(layer.clone()),
                    text: text.clone(),
                    attachments: Vec::new(),
                });
                if rid == CONSOLE_SPACE_ID || rid.starts_with("room:yunshen-app:dm-") {
                    guard.neural_suite.initiative.record_event(
                        &rid,
                        InitiativeTimelineEvent {
                            at_ms: entry.at_ms,
                            kind: InitiativeEventKind::SelfMessage,
                            warmth: 0.35,
                            unfinished: false,
                            response_latency_min: 0.2,
                            text: text.chars().take(48).collect(),
                        },
                    );
                }
                // #28 前扣带回发后快速冲突自省（ACC Post-Send Audit）：评估回复是否答非所问或情绪错位
                let user_last_text = guard
                    .room_messages
                    .get(&rid)
                    .and_then(|dq| dq.iter().rev().find(|m| m.role != "yunxi"))
                    .map(|m| m.text.clone())
                    .unwrap_or_default();
                let sem_align = if user_last_text.is_empty() {
                    0.75
                } else {
                    cosine_sim_16(
                        &text_to_semantic_16(&user_last_text),
                        &text_to_semantic_16(text),
                    )
                    .clamp(0.0, 1.0)
                };
                let tom_sub = guard
                    .neural_suite
                    .theory_of_mind
                    .room_states
                    .get(&rid)
                    .map(|s| s.last_belief.subtext_masking)
                    .unwrap_or(0.15);
                // 复用短句和重采样也以本轮实际发出的文本为准。
                guard.activity.observe(Observed::Naturalness);
                let critic = &guard.neural_suite.naturalness;
                let assessment = critic.assess_text(text);
                guard.last_naturalness = Some(assessment);
                // 对照结论只给诊断，冲突评估与反馈仍严格沿用原通道。
                guard.naturalness_comparison.record(
                    critic.model_version,
                    assessment.abstained,
                    critic.compare_naturalness(text),
                );
                let acc_is_grp = guard.rooms.get(&rid).map(|r| r.is_group).unwrap_or(false);
                let acc_en = guard.agent.self_state.energy_at(entry.at_ms);
                let val_mis = (tom_sub * 0.6 + (1.0 - sem_align) * 0.4).clamp(0.0, 1.0);
                let acc_out = guard.neural_suite.mood_inertia_acc.audit_post_send_texts(
                    &rid,
                    text,
                    &user_last_text,
                    val_mis,
                    tom_sub,
                    assessment.score,
                    sem_align,
                    acc_en,
                    acc_is_grp,
                );
                if acc_out.conflict_prob >= 0.65 {
                    self.emit_sse(&SseEventPayload {
                        kind: "brain".into(),
                        room_id: rid.clone(),
                        sender_name: "芸汐脑内".into(),
                        layer: "Layer2AccAudit".into(),
                        signal_kind: "acc_conflict".into(),
                        text: format!(
                            "ACC 发后自省：冲突={:.0}% 找补冲动={:.0}% 尴尬余震={:.0}%",
                            acc_out.conflict_prob * 100.0,
                            acc_out.repair_impulse_prob * 100.0,
                            acc_out.awkward_residue * 100.0
                        ),
                        at_ms: entry.at_ms,
                    });
                }
                self.emit_rich_id(
                    SseEventPayload {
                        kind: "reply".into(),
                        room_id: rid,
                        sender_name: "芸汐".into(),
                        layer,
                        signal_kind: if is_proactive {
                            "proactive".into()
                        } else {
                            String::new()
                        },
                        text: text.clone(),
                        at_ms: entry.at_ms,
                    },
                    Some(mood_label.clone()),
                    Some(status_note.clone()),
                    Some(has_more_for_room),
                    receipt.reply_id.as_deref(),
                );
            }
            ExternalAction::React { detail, .. } => {
                receipt.reaction = Some(detail.clone());
                let react_text = format!("[轻点表情 {detail}]");
                guard.record_room_message(ChatRecord {
                    id: receipt.reply_id.clone().unwrap_or_default(),
                    at_ms: entry.at_ms,
                    room_id: rid.clone(),
                    role: "yunxi".into(),
                    sender_name: "芸汐".into(),
                    layer: Some(layer.clone()),
                    text: react_text.clone(),
                    attachments: Vec::new(),
                });
                self.emit_sse_rich(
                    SseEventPayload {
                        kind: "react".into(),
                        room_id: rid,
                        sender_name: "芸汐".into(),
                        layer,
                        signal_kind: detail.clone(),
                        text: react_text,
                        at_ms: entry.at_ms,
                    },
                    Some(mood_label.clone()),
                    Some(status_note.clone()),
                    Some(false),
                );
            }
            _ => {}
        }
    }

    /// 每个房间单独排发送节奏，等待期间不持有锁。
    pub(super) fn spawn_bubbles(
        &self,
        fence: TurnFence,
        bubbles: Vec<String>,
        prosody: yunxi_runtime::continuous::ProsodyControl,
        paced_ms: Option<u64>,
    ) {
        let state = self.clone();
        tokio::spawn(async move {
            let seed_base = now_epoch_ms() as u64;
            let rid = &fence.space.0;
            for (idx, bubble) in bubbles.iter().enumerate() {
                // 由 #26 NeuralCerebellarTimingNet（小脑节拍与异方差生物计时网）联合昼夜生理精力/唤醒度、
                // #10 语速、#24 熟人亲密度、文本长度与拍次实时前向推理采样拟人间隔（绝非死板秒表）
                let (x_cb, timing_out) = {
                    let Some(mut guard) = state.lock_turn(&fence).await else {
                        return;
                    };
                    let now_s = guard.clock(now_epoch_ms());
                    let (_, _, energy, _, arousal) = guard.live_mood_snapshot(now_s);
                    let is_group = guard.rooms.get(rid).map(|r| r.is_group).unwrap_or(false);
                    let familiarity = guard
                        .neural_suite
                        .relational_schema
                        .room_schemas
                        .get(rid)
                        .map(|s| s.familiarity_score.clamp(0.0, 1.0))
                        .unwrap_or_default();
                    let x_cb = build_cerebellar_timing_features(
                        paced_ms,
                        prosody.typing_pace,
                        energy,
                        arousal,
                        bubble.chars().count(),
                        idx,
                        familiarity,
                        is_group,
                    );
                    let out = guard
                        .neural_suite
                        .cerebellar_timing
                        .sample_delay(&x_cb, seed_base.wrapping_add(idx as u64 * 97));
                    guard.last_cerebellar_timing = Some(out);
                    (x_cb, out)
                };
                tokio::time::sleep(Duration::from_millis(timing_out.delay_ms)).await;
                let emit_ms = now_epoch_ms();
                let has_more_after = idx + 1 < bubbles.len();
                let Some(mut guard) = state.lock_turn(&fence).await else {
                    return;
                };
                let (m_label, m_note, _, _, _) = guard.live_mood_snapshot(emit_ms);
                let id = guard.inbox.next_id();
                guard.record_room_message(ChatRecord {
                    id: id.clone(),
                    at_ms: emit_ms,
                    room_id: rid.clone(),
                    role: "yunxi".into(),
                    sender_name: "芸汐".into(),
                    layer: Some("Bubble".into()),
                    text: bubble.clone(),
                    attachments: Vec::new(),
                });
                // 整段显式控时连发顺利无打断播完，小脑巩固当前自然节奏锚点
                if !has_more_after && paced_ms.is_some() && guard.allows_online(rid) {
                    let settled_secs = timing_out.predicted_median_ms as f64 / 1000.0;
                    guard
                        .neural_suite
                        .cerebellar_timing
                        .record_online_timing_feedback(
                            x_cb,
                            settled_secs,
                            timing_out.predicted_sigma_log,
                        );
                }
                state.emit_rich_id(
                    SseEventPayload {
                        kind: "reply".into(),
                        room_id: rid.clone(),
                        sender_name: "芸汐".into(),
                        layer: "Layer2Deliberation".into(),
                        signal_kind: "bubble".into(),
                        text: bubble.clone(),
                        at_ms: emit_ms,
                    },
                    Some(m_label),
                    Some(m_note),
                    Some(has_more_after),
                    Some(&id),
                );
            }
        });
    }
}
