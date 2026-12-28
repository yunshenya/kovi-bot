// SPDX-License-Identifier: GPL-3.0-only
//! 先检查容量再从房间取工单。排队只占用各空间原有的一个到期时间，
//! 不为等待者分配任务、继续复制附件或提前消耗模型预算。
use super::*;
use std::collections::BTreeSet;
use std::time::Instant;
use tokio::sync::{MutexGuard, Notify};
use yunxi_runtime::continuous::latency::LatencyHistogram;

const MAX_ACTIVE: usize = 4;
const READY_WINDOW: usize = 16;

/// 在获取同一把锁时计量，包含入口、推理、传感器、定时器及后台 API。
pub(super) struct Shared(Mutex<JarvisInner>);

impl Shared {
    pub(super) fn new(inner: JarvisInner) -> Self {
        Self(Mutex::new(inner))
    }
    pub(super) async fn lock(&self) -> MutexGuard<'_, JarvisInner> {
        let start = Instant::now();
        let mut g = self.0.lock().await;
        g.work
            .lock_wait
            .record_us(start.elapsed().as_micros() as u64);
        g
    }
    pub(super) fn try_lock(
        &self,
    ) -> Result<MutexGuard<'_, JarvisInner>, tokio::sync::TryLockError> {
        self.0.try_lock()
    }
}

#[derive(Default)]
pub(super) struct Work {
    // 接收端只归本轮所有。正常返回、显式取消或 panic 都会关闭，下一次派工回收。
    active: BTreeMap<SpaceId, watch::Sender<bool>>,
    // 每种传感器只保留最近一次有变化的扫描。复查仍由提醒表持有。
    pub(super) sensors: Vec<WorldSignal>,
    peak: usize,
    deferred: u64,
    timeouts: u64,
    lock_wait: LatencyHistogram,
    schedule_lag: LatencyHistogram,
}

impl Work {
    pub(super) fn cancel(&self, rid: &str) {
        if let Some(tx) = self.active.get(&SpaceId(rid.into())) {
            tx.send_replace(true);
        }
    }

    fn running(&self) -> usize {
        self.active.values().filter(|tx| !tx.is_closed()).count()
    }

    pub(super) fn full(&self) -> bool {
        self.running() >= MAX_ACTIVE
    }

    fn reap(&mut self) {
        self.active.retain(|_, tx| !tx.is_closed());
    }
}

struct WakeOnDrop(Arc<Notify>);
impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

// 按声明顺序先释放房间，再通知调度器，避免满载时漏掉唯一一次补位。
struct Slot {
    cancel: watch::Receiver<bool>,
    _wake: WakeOnDrop,
}

pub(super) enum Settlement {
    Ready(Box<Receipt>),
    Running(tokio::task::JoinHandle<Receipt>),
}

impl Settlement {
    pub(super) async fn wait(self) -> Receipt {
        match self {
            Self::Ready(receipt) => *receipt,
            Self::Running(task) => task.await.unwrap_or_else(|error| {
                eprintln!("[yunxi-jarvis] 推理任务异常，停止本轮，不重发动作: {error}");
                Receipt::failed()
            }),
        }
    }
}

impl JarvisInner {
    /// 自主目标不能改写尚未领取的对话、复查或正在处理的输入。
    /// 远期的空闲追问没有输入，不应永久挡住新的信号。
    pub(super) fn room_occupied(&self, id: &SpaceId) -> bool {
        self.work.active.get(id).is_some_and(|tx| !tx.is_closed())
            || self.agent.spaces.get(id).is_some_and(|st| {
                st.pending_due_at_ms.is_some()
                    && !matches!(st.pending_trigger, Some(TriggerReason::IdleOpenGoal))
            })
    }

    /// 事件流只提示刷新。以同一把锁下的当前工单和未读行判定，旧轮结束不能清空下一轮的排队提示。
    pub(super) fn room_turn_state(&self, room: &str) -> &'static str {
        let id = SpaceId(room.into());
        if self.agent.spaces.get(&id).is_some_and(|st| {
            st.pending_due_at_ms.is_some()
                && st
                    .recent_lines
                    .iter()
                    .any(|line| !line.is_self && line.seq > st.seen_watermark)
        }) {
            return "queued";
        }
        if self.work.active.get(&id).is_some_and(|tx| !tx.is_closed()) {
            return "running";
        }
        if self
            .brain_log
            .iter()
            .rev()
            .find(|item| item.room_id == room)
            .is_some_and(|item| {
                item.layer == "Scheduler"
                    && self
                        .room_messages
                        .get(room)
                        .and_then(|messages| messages.back())
                        .is_none_or(|m| m.at_ms <= item.at_ms)
            })
        {
            return "timeout";
        }
        "idle"
    }
}

impl JarvisAppState {
    pub(super) fn emit_settled(&self, room: &SpaceId) {
        self.emit_sse(&SseEventPayload {
            kind: "turn_settled".into(),
            room_id: room.0.clone(),
            sender_name: "芸汐".into(),
            layer: "Scheduler".into(),
            signal_kind: "refresh".into(),
            text: String::new(),
            at_ms: now_epoch_ms(),
        });
    }

    pub(super) fn runtime_load(&self, g: &JarvisInner, now: i64) -> Value {
        let work = &g.work;
        let pending = g
            .agent
            .spaces
            .values()
            .filter_map(|st| st.pending_due_at_ms);
        let due = pending.clone().filter(|at| *at <= now);
        json!({
            "active": work.running(),
            "active_limit": MAX_ACTIVE,
            "peak_active": work.peak,
            "ready_window": READY_WINDOW,
            "pending_rooms": pending.count(),
            "due_rooms": due.clone().count(),
            "oldest_due_ms": due.min().map(|at| now.saturating_sub(at)),
            "deferred_sync": work.deferred,
            "turn_deadline_ms": self.turn_timeout.as_millis() as u64,
            "timeouts": work.timeouts,
            "trace_len": g.agent.trace.len(),
            "first_reply":g.agent.metrics.reflex_latency.summary(),
            "schedule_lag": work.schedule_lag.summary(),
            "lock_wait": work.lock_wait.summary(),
            "outbox":g.outbox.load(),
            "snapshots": self.snapshots.load(),
            "training": self.trainer.load(),
        })
    }

    pub(super) fn prepare_now(&self, g: &mut JarvisInner, id: &SpaceId, now: i64) -> Settlement {
        g.close_debounce(id, now);
        self.dispatch_room(g, id, now)
    }

    fn dispatch_room(&self, g: &mut JarvisInner, id: &SpaceId, now: i64) -> Settlement {
        let mut receipt = Box::<Receipt>::default();
        let Some(due) = g.agent.spaces.get(id).and_then(|s| s.pending_due_at_ms) else {
            return Settlement::Ready(receipt);
        };
        g.work.reap();
        if g.work.active.contains_key(id)
            || g.work.active.len() >= MAX_ACTIVE
            || *self.shutdown_tx.borrow()
        {
            g.work.deferred = g.work.deferred.saturating_add(1);
            receipt.queued = true;
            return Settlement::Ready(receipt);
        }

        let start = tokio::time::Instant::now();
        let lag = now.saturating_sub(due).max(0) as u64;
        g.work.schedule_lag.record_us(lag.saturating_mul(1_000));
        let Some(turn) = self.prepare_turn(g, id, now, &mut receipt) else {
            receipt.queued = g
                .agent
                .spaces
                .get(id)
                .is_some_and(|s| s.pending_due_at_ms.is_some());
            if !receipt.queued {
                self.emit_settled(id);
            }
            return Settlement::Ready(receipt);
        };

        let (tx, cancel) = watch::channel(false);
        let slot = Slot {
            cancel,
            _wake: WakeOnDrop(self.ready.clone()),
        };
        g.work.active.insert(id.clone(), tx);
        g.work.peak = g.work.peak.max(g.work.active.len());
        let brief = format_world_brief(g);
        let state = self.clone();
        // 即使同步请求断开，已经接收的工单仍由服务管理，结果走持久发件箱和 SSE。
        Settlement::Running(tokio::spawn(async move {
            state.run_owned(turn, now, brief, slot, start).await
        }))
    }

    async fn run_owned(
        &self,
        turn: Turn,
        now: i64,
        brief: String,
        mut slot: Slot,
        start: tokio::time::Instant,
    ) -> Receipt {
        let mut receipt = Receipt::default();
        let fence = TurnFence::new(&turn.prep, turn.seq);
        // 缓存到期也要结束正在持有原图的请求，不能让重试再延长一轮。
        let timeout = turn
            .image_deadline_ms
            .map_or(self.turn_timeout, |deadline| {
                self.turn_timeout.min(Duration::from_millis(
                    deadline.saturating_sub(now).max(0) as u64
                ))
            });
        let mut shutdown = self.shutdown_tx.subscribe();
        // 只丢弃未完成的 future。已经发出的动作、工具记录和提交后的回执都不能撤回或重做。
        let expired = tokio::select! {
            biased;
            _ = slot.cancel.changed() => { receipt.cancelled = true; false }
            _ = shutdown.wait_for(|stop| *stop) => { receipt.cancelled = true; false }
            _ = tokio::time::sleep_until(start + timeout) => true,
            () = self.execute_turn(turn, &mut receipt, now, brief) => false,
        };
        if expired {
            self.expire_turn(&fence, &slot, &mut receipt).await;
        } else if !receipt.cancelled
            && receipt.brain.is_none()
            && receipt.traces == 0
            && !receipt.delivery_pending
            && self.lock_turn(&fence).await.is_none()
        {
            receipt.cancelled = true;
        }
        // 通知发出时，订阅者已经可以读到当前状态。取消和擦除由发起方通知。
        let notify = !receipt.cancelled && !*slot.cancel.borrow();
        drop(slot);
        if notify {
            self.emit_settled(&fence.space);
        }
        receipt
    }

    async fn expire_turn(&self, fence: &TurnFence, slot: &Slot, receipt: &mut Receipt) {
        let mut g = self.inner.lock().await;
        g.work.timeouts = g.work.timeouts.saturating_add(1);
        receipt.timed_out = true;
        if *slot.cancel.borrow() {
            receipt.cancelled = true;
            return;
        }
        fence.consume_input(&mut g);
        if !fence.current(&g) {
            // 新轮仍可派工，不覆盖其触发器、决策或停播状态。
            receipt.cancelled = true;
            receipt.delivery_failed = self.persist_cancel_for_api(&g, now_epoch_ms()).is_err();
            return;
        }
        let rid = &fence.space.0;
        let now = g.clock(now_epoch_ms());
        g.initiative_plans.remove(rid);
        g.record_decision(
            receipt,
            BrainDecisionEntry {
                at_ms: now,
                room_id: rid.clone(),
                trigger_summary: String::new(),
                decision: "整轮推理超时".into(),
                layer: "Scheduler".into(),
                speak_net_gain: None,
                crowd_summary: String::new(),
                reason: "已停止未完成的推理，等待新输入，已提交动作继续对账".into(),
            },
        );
        self.emit_sse(&SseEventPayload {
            kind: "typing_stop".into(),
            room_id: rid.clone(),
            sender_name: "芸汐".into(),
            layer: "Scheduler".into(),
            signal_kind: "timeout".into(),
            text: String::new(),
            at_ms: now,
        });
        if self.persist_cancel_for_api(&g, now_epoch_ms()).is_err() {
            receipt.delivery_failed = true;
        }
    }

    /// 按到期时间选择一个有界窗口。窗口外或忙碌房间仍保留原标记，下一轮继续。
    pub(super) async fn dispatch_due(&self) -> Duration {
        let mut g = self.inner.lock().await;
        let start = Instant::now();
        let now = g.clock(now_epoch_ms());
        self.dispatch_due_at(&mut g, now)
            .saturating_sub(start.elapsed())
    }

    pub(super) fn dispatch_due_at(&self, g: &mut JarvisInner, now: i64) -> Duration {
        const IDLE_POLL: Duration = Duration::from_millis(400);
        let poll = g.expire_images(now).map_or(IDLE_POLL, |t| {
            IDLE_POLL.min(Duration::from_millis(t.saturating_sub(now) as u64))
        });
        if g.agent.halted || *self.shutdown_tx.borrow() {
            return poll;
        }
        g.work.reap();
        if g.work.active.len() >= MAX_ACTIVE {
            return poll;
        }
        let JarvisInner { work, agent, .. } = g;
        let mut window = BTreeSet::new();
        let mut next = poll;
        for (id, st) in &mut agent.spaces {
            let Some(due) = st.pending_due_at_ms else {
                continue;
            };
            if work.active.contains_key(id) {
                continue;
            }
            // 一次扫描同时找出下个到期房间。忙房间由工单释放唤醒，绝不零延迟空转。
            if due > now {
                next = next.min(Duration::from_millis(due.saturating_sub(now) as u64));
                continue;
            }
            if matches!(st.pending_trigger, Some(TriggerReason::IdleOpenGoal))
                && st.unread_lines().is_empty()
                && (st.unanswered_outreach_streak >= 1 || st.open_goal.is_none())
            {
                st.pending_due_at_ms = None;
                st.pending_trigger = None;
                st.open_goal = None;
                continue;
            }
            window.insert((due, id));
            if window.len() > READY_WINDOW {
                window.pop_last();
            }
        }
        let ready: Vec<_> = window.into_iter().map(|(_, id)| id.clone()).collect();
        let full = ready.len() == READY_WINDOW;
        for id in ready {
            if g.work.active.len() >= MAX_ACTIVE {
                return poll;
            }
            drop(self.dispatch_room(g, &id, now));
        }
        if full {
            self.ready.notify_one();
        }
        next
    }

    pub(super) async fn wait_for_workers(&self) {
        let workers: Vec<_> = self
            .inner
            .lock()
            .await
            .work
            .active
            .values()
            .cloned()
            .collect();
        for worker in workers {
            worker.closed().await;
        }
    }
}
