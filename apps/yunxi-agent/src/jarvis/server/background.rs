// SPDX-License-Identifier: GPL-3.0-only
//! 每种后台任务只有一个定时器和一个执行者。错过周期直接跳过，不攒补跑任务。
use super::*;
use tokio::{
    task::JoinSet,
    time::{Interval, MissedTickBehavior},
};

enum Job {
    Sensors,
    Reminders,
    Snapshot,
    Sleep,
    Initiative,
}

fn clock(period: Duration, immediate: bool) -> Interval {
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    if !immediate {
        tick.reset();
    }
    tick
}

impl JarvisAppState {
    pub(super) async fn pump(&self) {
        let mut tick = clock(Duration::from_millis(400), true);
        loop {
            tokio::select! {
                _ = tick.tick() => {},
                _ = self.ready.notified() => {},
            }
            self.dispatch_due().await;
        }
    }

    pub(super) async fn poll_reminders(&self) {
        let mut guard = self.inner.lock().await;
        let wall = now_epoch_ms();
        let now = guard.clock(wall);
        let due = self.enqueue_due(&mut guard, wall);
        self.prepare_signals(&mut guard, &due, now);
    }

    async fn periodic_snapshot(&self) {
        let guard = self.inner.lock().await;
        if let Err(e) = self.persist_snapshot_and_reminders(&guard, now_epoch_ms()) {
            eprintln!("[yunxi-jarvis] 周期快照写入失败: {e}");
        }
    }

    async fn sleep_if_idle(&self) {
        let now = now_epoch_ms();
        let report = {
            let mut guard = self.inner.lock().await;
            if now.saturating_sub(guard.last_owner_active_ms) < 300_000 {
                return;
            }
            let report = guard.sleep(now);
            if self.persist_snapshot_and_reminders(&guard, now).is_err() {
                return;
            }
            report
        };
        self.emit_sse(&SseEventPayload {
            kind: "sleep".into(),
            room_id: CONSOLE_SPACE_ID.into(),
            sender_name: "睡眠巩固".into(),
            layer: "SleepConsolidation".into(),
            signal_kind: format!("cycle-{}", report.cycle_index),
            text: report.summary,
            at_ms: now,
        });
    }

    async fn check_initiative(&self) {
        if let Err(code) = self
            .run_spontaneous_initiative(None, false, None, 0.30)
            .await
        {
            eprintln!("[yunxi-jarvis] 主动发言调度失败: {code}");
        }
    }

    pub(super) fn start_background(
        &self,
        poll_secs: u64,
    ) -> tokio::task::JoinHandle<std::io::Result<()>> {
        let state = self.clone();
        tokio::spawn(async move {
            let mut stop = state.shutdown_tx.subscribe();
            let mut tasks = JoinSet::new();
            let dispatcher = state.clone();
            tasks.spawn(async move { dispatcher.pump().await });
            let mut periodic = |seconds, immediate, job: Job| {
                let s = state.clone();
                tasks.spawn(async move {
                    let mut tick = clock(Duration::from_secs(seconds), immediate);
                    loop {
                        tick.tick().await;
                        match job {
                            Job::Sensors => s.poll_world_once().await,
                            Job::Reminders => s.poll_reminders().await,
                            Job::Snapshot => s.periodic_snapshot().await,
                            Job::Sleep => s.sleep_if_idle().await,
                            Job::Initiative => s.check_initiative().await,
                        }
                    }
                });
            };
            periodic(poll_secs, true, Job::Sensors);
            periodic(2, true, Job::Reminders);
            periodic(60, false, Job::Snapshot);
            periodic(900, false, Job::Sleep);
            periodic(1_080, false, Job::Initiative);
            let outcome = tokio::select! {
                _ = stop.wait_for(|x| *x) => Ok(()),
                result = tasks.join_next() => {
                    // 不能让失去派工能力的服务继续报告就绪。
                    state.shutdown_tx.send_replace(true);
                    Err(std::io::Error::other(format!("后台调度器异常退出: {result:?}")))
                }
            };
            tasks.shutdown().await;
            outcome
        })
    }
}
