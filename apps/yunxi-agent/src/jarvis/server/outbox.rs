// SPDX-License-Identifier: GPL-3.0-only
//! 与运行时同一检查点的发件箱。SSE 只唤醒消费者，不承载平台投递权限。
//! 领取先落盘再返回动作。领取后的断线、超时和重启只允许补回执或人工对账。
use super::*;
use yunxi_contracts::delivery::{
    DELIVERY_PROTOCOL, Delivery, DeliveryReport, DeliveryState as Status,
};
use yunxi_runtime::continuous::{NATURALNESS_IN_DIM, loop_engine::DeliveryEvidence};

const SUBMITTED_TIMEOUT_MS: i64 = 60_000;
const MAX_ROWS: usize = 1024;
pub(super) const LATE_RECEIPT: &str = "LateReceipt";
pub(super) type InitiativePlan = yunxi_runtime::continuous::PendingOutreachTracker;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Episode {
    pub kind: EpisodicActionKind,
    pub text: String,
}
impl Episode {
    pub fn record(self, g: &mut JarvisInner, space: &SpaceId, now: i64) {
        let aff = g.neural_suite.critic.affect;
        let id = g.neural_suite.hopfield.store_episodic_memory(
            format!("room:{}:ep-{now}", space.0),
            self.text,
            &[0.; HABIT_FEATURE_DIM],
            0.45,
            aff.valence,
            aff.arousal,
            self.kind,
            0.,
            false,
            now,
        );
        if g.allows_text_training(&space.0) {
            g.last_learning_episode.insert(space.clone(), id);
        }
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Pending {
    pub evidence: Option<DeliveryEvidence>,
    pub feedback: Option<PreferenceDistillBuffer>,
    pub rejected: Option<[f64; NATURALNESS_IN_DIM]>,
    pub episode: Option<Episode>,
    pub episode_source: Option<(String, EpisodicActionKind)>,
    initiative: Option<InitiativePlan>,
    entry: Option<LoopTraceEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Row {
    action: Delivery,
    status: Status,
    created_ms: i64,
    changed_ms: i64,
    platform_message_id: Option<i32>,
    detail: String,
    parent: Option<String>,
    pace_ms: i64,
    reminder: Option<String>,
    source_room: String,
    pending: Pending,
    /// 已持久确认的提醒才可回收。重启时必须重新对照独立的提醒文件。
    #[serde(skip)]
    reminder_synced: bool,
    #[serde(default)]
    superseded: bool,
    #[serde(default)]
    event_version: Option<u64>,
}

impl Row {
    fn planned(action: Delivery, now: i64) -> Self {
        Self {
            source_room: action.room_id.clone(),
            action,
            reminder_synced: false,
            superseded: false,
            event_version: None,
            status: Status::Planned,
            created_ms: now,
            changed_ms: now,
            platform_message_id: None,
            detail: String::new(),
            parent: None,
            pace_ms: 0,
            reminder: None,
            pending: Pending::default(),
        }
    }
    fn unresolved(&self) -> bool {
        matches!(
            self.status,
            Status::Planned | Status::Submitted | Status::Unknown
        )
    }
    fn revoke_training(
        &mut self,
        consent: &yunxi_runtime::continuous::DistillationConsent,
    ) -> bool {
        let sid = SpaceId(self.action.room_id.clone());
        let p = &mut self.pending;
        let mut changed = false;
        if !consent.allowed_live_spaces.contains(&sid)
            && let Some(ev) = &mut p.evidence
        {
            changed |= ev.revoke_sample();
        }
        if !consent.allows_content(&sid) {
            changed |= p.feedback.take().is_some();
            changed |= p.episode.take().is_some();
        }
        if !consent.allows_text_training(&sid) {
            changed |= p.rejected.take().is_some();
        }
        if !consent.allows_online(&sid)
            && let Some(plan) = &mut p.initiative
            && plan.training_allowed
        {
            plan.training_allowed = false;
            changed = true;
        }
        changed
    }
    fn cancel(&mut self) {
        if self.status == Status::Planned {
            self.status = Status::Cancelled;
            self.changed_ms = now_epoch_ms();
            self.clear_payload();
        } else if self.unresolved() {
            // 已提交的动作仍可补回执，不能再拿它的反馈覆盖新轮次。
            self.superseded = true;
            self.pending = Pending {
                entry: self.pending.entry.take(),
                ..Default::default()
            };
        }
    }
    fn clear_payload(&mut self) {
        self.pending = Pending::default();
        self.action.text.clear();
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Outbox {
    rows: VecDeque<Row>,
    #[serde(default)]
    reviewed: BTreeMap<String, i64>,
}

impl Outbox {
    fn details(row: &Row) -> Value {
        json!({"id":row.action.id,"room_id":row.action.room_id,"attempt":row.action.attempt,"kind":row.action.kind,
            "created_ms":row.created_ms,"changed_ms":row.changed_ms,"status":row.status,"platform_message_id":row.platform_message_id,
            "reminder_id":row.reminder,"detail":row.detail,"superseded":row.superseded,"account":row.action.account})
    }

    pub(super) fn load(&self) -> Value {
        let count = |status| self.rows.iter().filter(|r| r.status == status).count();
        json!({
            "planned": count(Status::Planned),
            "submitted": count(Status::Submitted),
            "unknown": count(Status::Unknown),
            "capacity": MAX_ROWS
        })
    }

    pub fn issues(&self) -> Vec<Value> {
        self.rows
            .iter()
            .rev()
            .filter(|r| r.status == Status::Unknown)
            .map(Self::details)
            .collect()
    }

    pub fn accept_reviews(&mut self, reminders: &mut ReminderStore, now: i64) {
        for item in &mut reminders.items {
            if !item.fired && item.due_at_ms <= now && is_review(item) {
                self.reviewed.insert(item.id.clone(), now);
                item.fired = true;
                item.fired_at_ms = Some(now);
            }
        }
    }
    pub fn pending_outreach(&self, rid: &str) -> bool {
        self.rows.iter().any(|r| {
            r.action.room_id == rid && r.action.signal_kind == "proactive" && r.unresolved()
        })
    }
    pub fn cancel_room(&mut self, rid: &str) {
        for row in &mut self.rows {
            if row.action.room_id == rid && row.reminder.is_none() {
                row.cancel();
            }
        }
    }
    pub fn erase_room(&mut self, rid: &str) {
        self.rows
            .retain(|r| r.action.room_id != rid && r.source_room != rid);
    }
    pub fn cancel_reminder(&mut self, id: &str) {
        self.reviewed.remove(id);
        for row in &mut self.rows {
            if row.reminder.as_deref() == Some(id) {
                row.cancel();
                row.reminder_synced = true;
            }
        }
    }
    fn reserve(&mut self, n: usize) -> bool {
        while self.rows.len() + n > MAX_ROWS {
            let Some(ix) = self.rows.iter().position(|r| {
                !r.unresolved()
                    && (r.reminder.is_none() || r.reminder_synced)
                    && !self
                        .rows
                        .iter()
                        .any(|p| p.parent.as_ref() == Some(&r.action.id) && p.unresolved())
            }) else {
                return false;
            };
            self.rows.remove(ix);
        }
        true
    }
    fn expire(&mut self, now: i64, restart: bool) -> bool {
        let mut changed = false;
        for row in &mut self.rows {
            if row.status == Status::Submitted
                && (restart || now.saturating_sub(row.changed_ms) >= SUBMITTED_TIMEOUT_MS)
            {
                row.status = Status::Unknown;
                row.detail = if restart {
                    "服务重启，等待平台对账"
                } else {
                    "未收到平台回执，等待对账"
                }
                .into();
                row.changed_ms = now;
                changed = true;
            }
        }
        changed
    }
    fn next(&self, req: &Claim, now: i64) -> Option<usize> {
        // 同房同时最多一个发送授权。等待平台确认或气泡间隔的队头不能被本房后续动作越过。
        let mut blocked = self
            .rows
            .iter()
            .filter(|r| r.status == Status::Submitted)
            .map(|r| r.action.room_id.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        self.rows.iter().position(|row| {
            let action = &row.action;
            let channel = if action.room_id.starts_with("room:yunshen-app:dm-") {
                "yunshen-app"
            } else {
                "qq"
            };
            row.status == Status::Planned
                && req.channel == channel
                && (action.room_id != CONSOLE_SPACE_ID || req.owner_ready)
                && (action.account.is_empty() || action.account == req.account)
                && blocked.insert(action.room_id.as_str())
                && row.parent.as_ref().is_none_or(|id| {
                    self.rows.iter().any(|prev| {
                        &prev.action.id == id
                            && prev.status == Status::Confirmed
                            && now.saturating_sub(prev.changed_ms) >= row.pace_ms
                    })
                })
        })
    }
    fn cancel_followups(&mut self, root: &str) {
        let mut previous = root.to_owned();
        for row in &mut self.rows {
            if row.parent.as_ref() == Some(&previous) {
                row.cancel();
                previous = row.action.id.clone();
            }
        }
    }
}

fn is_review(item: &ReminderItem) -> bool {
    item.review
        .unwrap_or_else(|| item.title.starts_with("[自主复查] "))
}

impl JarvisAppState {
    pub(super) fn recover_deliveries(&self) -> std::io::Result<()> {
        let mut g = self.inner.try_lock().expect("initializing single writer");
        let now = now_epoch_ms();
        let changed = g.outbox.expire(now, true);
        let mut repaired = false;
        let JarvisInner {
            outbox,
            reminders,
            agent,
            ..
        } = &mut *g;
        for item in &mut reminders.items {
            if let Some(&when) = outbox.reviewed.get(&item.id)
                && !item.fired
            {
                item.fired = true;
                item.fired_at_ms = Some(when);
                repaired = true;
            }
        }
        for row in &mut outbox.rows {
            repaired |= row.revoke_training(&agent.cfg.distillation_consent);
            if let Some(id) = &row.reminder {
                if let Some(item) = reminders.items.iter_mut().find(|r| r.id == *id) {
                    if row.status == Status::Confirmed && !item.fired {
                        item.fired = true;
                        item.fired_at_ms = Some(row.changed_ms);
                        repaired = true;
                    } else if row.status == Status::Failed && item.delivery_failed_at_ms.is_none() {
                        item.delivery_failed_at_ms = Some(row.changed_ms);
                        repaired = true;
                    }
                } else if row.unresolved() && !row.superseded {
                    row.cancel();
                    repaired = true;
                }
                row.reminder_synced = !row.unresolved();
            }
        }
        if changed || repaired {
            self.persist_snapshot_and_reminders(&g, now)?;
        }
        Ok(())
    }

    pub(super) fn enqueue_due(&self, g: &mut JarvisInner, now: i64) -> Vec<WorldSignal> {
        let mut reviews = Vec::new();
        let mut added = Vec::new();
        for item in g.reminders.due(now) {
            if is_review(item) {
                reviews.push(WorldSignal {
                    kind: "review_due".into(),
                    summary: item.title.clone(),
                    urgent: false,
                    occurred_at_ms: now,
                });
                continue;
            }
            if g.outbox
                .rows
                .iter()
                .any(|r| r.reminder.as_ref() == Some(&item.id))
            {
                continue;
            }
            if !g.outbox.reserve(1) {
                eprintln!("[yunxi-jarvis] 发件箱已满，提醒保留到期状态");
                continue;
            }
            let action = Delivery {
                id: g.inbox.next_id(),
                attempt: 0,
                room_id: CONSOLE_SPACE_ID.into(),
                kind: "reply".into(),
                signal_kind: "reminder".into(),
                text: item.title.clone(),
                target_message_id: None,
                account: String::new(),
            };
            added.push(action.id.clone());
            let mut row = Row::planned(action, now);
            row.reminder = Some(item.id.clone());
            row.source_room = item
                .room_id
                .clone()
                .unwrap_or_else(|| CONSOLE_SPACE_ID.into());
            g.outbox.rows.push_back(row);
        }
        if !added.is_empty() {
            if self.persist_cancel_for_api(g, now).is_err() {
                g.outbox.rows.retain(|r| !added.contains(&r.action.id));
            } else {
                self.notify_delivery(CONSOLE_SPACE_ID, now);
            }
        }
        reviews
    }

    fn notify_delivery(&self, room: &str, now: i64) {
        self.emit_sse(&SseEventPayload {
            kind: "delivery_ready".into(),
            room_id: room.into(),
            sender_name: String::new(),
            layer: "outbox".into(),
            signal_kind: String::new(),
            text: String::new(),
            at_ms: now,
        });
    }

    pub(super) fn queue_action(
        &self,
        g: &mut JarvisInner,
        r: &mut Receipt,
        entry: &LoopTraceEntry,
    ) {
        let room = &entry.space_id.0;
        let now = now_epoch_ms();
        let proactive = matches!(
            entry.trigger,
            TriggerReason::GoalDue(_) | TriggerReason::IdleOpenGoal
        );
        let (kind, signal, text) = match &entry.outcome.accepted_external {
            ExternalAction::Say { text, .. } => {
                ("reply", if proactive { "proactive" } else { "" }, text)
            }
            ExternalAction::React { detail, .. } => ("react", detail.as_str(), detail),
            _ => return,
        };
        if !g.outbox.reserve(1 + r.extras.len()) {
            r.delivery_failed = true;
            eprintln!("[yunxi-jarvis] 发件箱已满，未提交动作");
            return;
        }
        let origin = g.inbox.targets.get(room).cloned().unwrap_or_default();
        let mut pending = std::mem::take(&mut r.pending);
        if proactive {
            pending.initiative = g.initiative_plans.remove(room);
        }
        let mut frozen = entry.clone();
        frozen.card_preview.clear();
        frozen.evidence_used.clear();
        frozen.outcome.accepted_internal.clear();
        if !frozen.trigger.is_direct_reflex() {
            frozen.trigger = if proactive {
                TriggerReason::GoalDue(String::new())
            } else {
                TriggerReason::GlanceEngaged(String::new())
            };
        }
        pending.entry = Some(frozen);
        let start = g.outbox.rows.len();
        let mut parent = None;
        for (i, bubble) in std::iter::once(text).chain(r.extras.iter()).enumerate() {
            let id = g.inbox.next_id();
            let mut row = Row::planned(
                Delivery {
                    id: id.clone(),
                    attempt: 0,
                    room_id: room.clone(),
                    kind: kind.into(),
                    text: bubble.to_owned(),
                    signal_kind: signal.into(),
                    target_message_id: origin.message_id.as_ref().and_then(|v| v.parse().ok()),
                    account: origin.account.clone(),
                },
                now,
            );
            row.event_version = g
                .agent
                .spaces
                .get(&entry.space_id)
                .map(|st| st.event_version);
            if i == 0 {
                row.pending = std::mem::take(&mut pending);
                r.reply_id = Some(id.clone());
            } else {
                row.parent = parent.take();
                row.pace_ms = r.pace_ms.unwrap_or(900).clamp(250, 10_000) as i64;
            }
            g.outbox.rows.push_back(row);
            parent = Some(id);
        }
        if self.persist_cancel_for_api(g, now).is_err() {
            g.outbox.rows.truncate(start);
            r.reply_id = None;
            r.delivery_failed = true;
            return;
        }
        r.traces += 1;
        r.delivery_pending = true;
        if kind == "reply" {
            r.reply = Some(text.clone());
        } else {
            r.reaction = Some(text.clone());
        }
        self.notify_delivery(room, now);
    }

    fn apply_receipt(&self, g: &mut JarvisInner, row: Row, now: i64) {
        let action = row.action;
        let rid = &action.room_id;
        let Pending {
            evidence,
            feedback,
            rejected,
            episode,
            episode_source,
            initiative,
            entry,
        } = row.pending;
        if let Some(id) = row.reminder.as_ref()
            && let Some(rem) = g.reminders.items.iter_mut().find(|r| &r.id == id)
        {
            rem.fired = true;
            rem.fired_at_ms = Some(now);
        }
        let current = !row.superseded
            && row.event_version.is_none_or(|v| {
                g.agent
                    .spaces
                    .get(&SpaceId(rid.clone()))
                    .is_some_and(|s| s.event_version == v)
            });
        let mut entry = entry;
        let sample = entry.as_mut().and_then(|e| {
            e.at_ms = g.clock(now);
            g.agent.confirm_delivery(e, evidence, current)
        });
        if !current {
            // 对账确认历史事实，不再对着新消息做 ACC、主动跟进、纠正归属或训练。
            g.record_room_message(ChatRecord {
                id: action.id.clone(),
                at_ms: now,
                room_id: rid.clone(),
                role: "yunxi".into(),
                sender_name: "芸汐".into(),
                layer: Some(LATE_RECEIPT.into()),
                text: action.text,
                attachments: vec![],
            });
            self.emit_sse(&SseEventPayload {
                kind: "receipt".into(),
                room_id: rid.clone(),
                sender_name: "芸汐".into(),
                layer: "outbox".into(),
                signal_kind: "late".into(),
                text: String::new(),
                at_ms: now,
            });
            return;
        }
        let Some(entry) = entry else {
            // 追加气泡和原文提醒沿用首条的决策，不重复生成监督标签。
            g.record_room_message(ChatRecord {
                id: action.id.clone(),
                at_ms: now,
                room_id: rid.clone(),
                role: "yunxi".into(),
                sender_name: "芸汐".into(),
                layer: Some(
                    if row.reminder.is_some() {
                        "Reminder"
                    } else {
                        "Bubble"
                    }
                    .into(),
                ),
                text: action.text.clone(),
                attachments: vec![],
            });
            self.emit_wire(
                &SseEventPayload {
                    kind: "reply".into(),
                    room_id: rid.clone(),
                    sender_name: "芸汐".into(),
                    layer: "outbox".into(),
                    signal_kind: action.signal_kind,
                    text: action.text,
                    at_ms: now,
                },
                Some(&action.id),
            );
            return;
        };
        let now = entry.at_ms;
        let mut receipt = Receipt::default();
        receipt.reply_id = Some(action.id.clone());
        receipt.sample = sample;
        if let Some(mut tracker) = initiative {
            tracker.delivery_id = Some(action.id.clone());
            tracker.training_allowed &= g.allows_online(rid);
            if tracker.spark_tag.starts_with("prospective:") {
                g.neural_suite
                    .prospective
                    .mark_followed_up(rid, &tracker.spark_tag, now);
            }
            g.neural_suite.initiative.confirm_outreach(tracker, now);
        }
        let scope = &entry.space_id;
        // 非采集房间沿原有会话记忆路径回查，发件箱只持有事件 ID，不另存用户原文。
        if let Some((event_id, kind)) = episode_source
            && let Some(rec) = g
                .room_messages
                .get(rid)
                .and_then(|q| q.iter().find(|m| m.id == event_id))
        {
            Episode {
                kind,
                text: rec.text.trim().chars().take(96).collect(),
            }
            .record(g, scope, now);
        }
        if g.agent.cfg.distillation_consent.allows_content(scope) {
            if let Some(ep) = episode {
                ep.record(g, scope, now);
            }
            if let Some(feat) = rejected
                && g.allows_text_training(rid)
            {
                g.neural_suite.naturalness.train_step(&feat, 0., 0.15);
            }
            if let Some(buf) = feedback {
                g.commit_preferences(scope, buf, Some(&action.text));
            }
        }
        self.publish_confirmed(g, &mut receipt, &entry);
    }
}

#[derive(Deserialize)]
pub(super) struct Claim {
    pub protocol: u16,
    pub account: String,
    pub channel: String,
    /// 不暴露主人账号。没有有效的主账号时，保留主人提醒，其他房间继续投递。
    #[serde(default)]
    pub owner_ready: bool,
}

pub(super) async fn claim(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<Claim>,
) -> Result<Json<Option<Delivery>>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    if req.protocol != DELIVERY_PROTOCOL
        || req.account.trim().is_empty()
        || !matches!(req.channel.as_str(), "qq" | "yunshen-app")
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut g = state.inner.lock().await;
    let now = now_epoch_ms();
    let changed = g.outbox.expire(now, false);
    let Some(ix) = g.outbox.next(&req, now).filter(|_| !g.agent.halted) else {
        if changed {
            state.persist_cancel_for_api(&g, now)?;
        }
        return Ok(Json(None));
    };
    let row = &mut g.outbox.rows[ix];
    row.status = Status::Submitted;
    row.action.attempt += 1;
    row.changed_ms = now;
    let action = row.action.clone();
    if let Err(err) = state.persist_cancel_for_api(&g, now) {
        // HTTP 尚未把授权交给桥接，只有这种情况可以重新计划。
        g.outbox.rows[ix].status = Status::Planned;
        return Err(err);
    }
    Ok(Json(Some(action)))
}

pub(super) async fn report(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<DeliveryReport>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let mut g = state.inner.lock().await;
    let now = now_epoch_ms();
    let ix = g
        .outbox
        .rows
        .iter()
        .position(|row| row.action.id == req.id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let row = &mut g.outbox.rows[ix];
    if req.attempt == 0
        || row.action.attempt != req.attempt
        || !matches!(
            req.status,
            Status::Confirmed | Status::Unknown | Status::Failed
        )
    {
        return Err(StatusCode::CONFLICT);
    }
    let group_like = row.action.kind == "react" && row.action.room_id.starts_with("qq:group:");
    if (req.status == Status::Confirmed
        && (req.platform_message_id.is_none_or(|id| id == 0)
            || (group_like && req.platform_message_id != row.action.target_message_id)))
        || (req.status != Status::Confirmed && req.platform_message_id.is_some())
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let reminder = row.reminder.clone();
    if row.status == req.status && row.platform_message_id == req.platform_message_id {
        // 幂等重报也要重试可能中断的本地落盘。
    } else {
        if !matches!(row.status, Status::Submitted | Status::Unknown) {
            return Err(StatusCode::CONFLICT);
        }
        row.status = req.status;
        row.changed_ms = now;
        row.detail = req.detail.chars().take(160).collect();
        row.platform_message_id = req.platform_message_id;
        let confirmed = (req.status == Status::Confirmed).then(|| row.clone());
        if req.status != Status::Unknown {
            row.clear_payload();
        }
        if req.status == Status::Failed {
            g.outbox.cancel_followups(&req.id);
        }
        if let Some(row) = confirmed {
            state.apply_receipt(&mut g, row, now);
        }
    }
    // 先保存发件箱和所有学习效果，启动时以确认记录修复独立的提醒文件。
    state.persist_cancel_for_api(&g, now)?;
    if let Some(id) = reminder {
        if req.status == Status::Failed
            && let Some(item) = g.reminders.items.iter_mut().find(|r| r.id == id)
        {
            item.delivery_failed_at_ms.get_or_insert(now);
        }
        g.reminders
            .save(&state.state_dir.join("reminders.json"))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        g.outbox.rows[ix].reminder_synced = !g.outbox.rows[ix].unresolved();
    }
    Ok(Json(json!({"ok":true,"status":req.status})))
}

pub(super) async fn list(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let mut g = state.inner.lock().await;
    let now = now_epoch_ms();
    if g.outbox.expire(now, false) {
        state.persist_cancel_for_api(&g, now)?;
    }
    let rows: Vec<Value> = g.outbox.rows.iter().rev().map(Outbox::details).collect();
    Ok(Json(json!({"protocol":DELIVERY_PROTOCOL,"items":rows})))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_submitted_action_or_paced_bubble_only_blocks_its_own_room() {
        let req = Claim {
            protocol: DELIVERY_PROTOCOL,
            channel: "qq".into(),
            account: "905".into(),
            owner_ready: true,
        };
        let mut out = Outbox::default();
        for (id, room) in [
            ("a", "qq:private:42"),
            ("child", "qq:private:42"),
            ("later", "qq:private:42"),
            ("b", "qq:private:43"),
        ] {
            out.rows.push_back(Row::planned(
                Delivery {
                    id: id.into(),
                    attempt: 0,
                    room_id: room.into(),
                    kind: "reply".into(),
                    text: "ok".into(),
                    signal_kind: String::new(),
                    target_message_id: None,
                    account: "905".into(),
                },
                100,
            ));
        }
        out.rows[0].status = Status::Submitted;
        assert_eq!(out.next(&req, 200), Some(3), "同房授权未结束，不得再领取");
        out.rows[0].status = Status::Confirmed;
        out.rows[1].parent = Some("a".into());
        out.rows[1].pace_ms = 500;
        assert_eq!(out.next(&req, 599), Some(3), "不能越过等待间隔的前一条");
        assert_eq!(out.next(&req, 600), Some(1));
        out.rows[1].status = Status::Unknown;
        assert_eq!(
            out.next(&req, 650),
            Some(2),
            "不重发未知项，新独立动作仍可执行"
        );
        out.rows[2].status = Status::Submitted;
        out.rows[3].status = Status::Confirmed;
        assert_eq!(out.next(&req, 700), None);
    }

    #[test]
    fn full_queue_evicts_only_durably_settled_reminders() {
        let mut out = Outbox::default();
        let action = Delivery {
            id: "first".into(),
            attempt: 1,
            room_id: CONSOLE_SPACE_ID.into(),
            kind: "reply".into(),
            text: "".into(),
            signal_kind: "reminder".into(),
            target_message_id: None,
            account: String::new(),
        };
        let mut row = Row::planned(action, 0);
        row.reminder = Some("first".into());
        row.status = Status::Confirmed;
        out.rows.push_back(row.clone());
        row.status = Status::Unknown;
        row.action.id = "other".into();
        out.rows.resize(MAX_ROWS, row);
        assert!(!out.reserve(1));
        out.rows[0].reminder_synced = true;
        assert!(out.reserve(1));
        assert_eq!(out.rows.len(), MAX_ROWS - 1);
        assert!(out.rows.iter().all(|r| r.status == Status::Unknown));
    }
}
