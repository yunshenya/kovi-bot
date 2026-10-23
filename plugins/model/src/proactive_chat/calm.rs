//! 回复后的"缓一缓"窗口与主动循环的唯一性守卫。
//!
//! **calm-down**：她刚在某个会话里正常回过话，这个会话里接下来一段时间
//! （`proactive.post_reply_calm_secs`）不再由她主动开新话题——刚聊完立刻
//! 又凑上来像是没读懂气氛。群聊此前没有对应的抑制（`recent_interaction_cooldown_secs`
//! 只看私聊的对方来话），这里按"她自己最近一次可见回复"统一覆盖两种会话。
//!
//! 记账点在发送层（`MessageTransport`）——平台受理、拿到消息号才算发出，
//! 所以模型失败、被拒、超时的回合天然不会开启窗口。
//!
//! **唯一性守卫**：主动循环与自主会话循环各自持有一个进程级占位，重复启动
//! （重启后的重复初始化、并发事件抢跑）时第二个直接退出，不会出现两条循环并行。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

static LAST_VISIBLE_REPLY: LazyLock<Mutex<HashMap<(&'static str, i64), Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 记录窗口最多保留多久：比任何合理的 calm 配置都长即可，过期就清掉。
const RETENTION: Duration = Duration::from_secs(24 * 3_600);

fn scope_key(scope: &str) -> Option<&'static str> {
    match scope {
        "group" => Some("group"),
        "private" => Some("private"),
        _ => None,
    }
}

/// 她在 `(scope, subject_id)` 发出了一条可见消息。
pub(crate) fn note_visible_reply(scope: &str, subject_id: i64) {
    note_visible_reply_at(scope, subject_id, Instant::now());
}

fn note_visible_reply_at(scope: &str, subject_id: i64, at: Instant) {
    let Some(scope) = scope_key(scope) else {
        return;
    };
    let Ok(mut map) = LAST_VISIBLE_REPLY.lock() else {
        return;
    };
    map.retain(|_, seen| at.saturating_duration_since(*seen) < RETENTION);
    map.insert((scope, subject_id), at);
}

/// 这个会话是否还在回复后的 calm 窗口内。`calm_secs == 0` 表示关闭。
pub(crate) fn in_calm_window(scope: &str, subject_id: i64, calm_secs: u64) -> bool {
    in_calm_window_at(scope, subject_id, calm_secs, Instant::now())
}

/// 距她**任意**会话里最近一次可见回复过了多少秒。
///
/// 峰谷闸门用它做时机因子：刚说过话就压低命中线，冷了很久再抬高。没有记录
/// （进程刚起来，或还没发过可见消息）时返回 `None`，调用方按「不偏不倚」处理，
/// 不把启动当成已经沉默了很久。回复后的硬性缓和窗口仍按会话单独算。
pub(crate) fn secs_since_latest_visible_reply() -> Option<u64> {
    let now = Instant::now();
    let map = LAST_VISIBLE_REPLY.lock().ok()?;
    secs_since_latest_at(map.values().copied(), now)
}

fn secs_since_latest_at(stamps: impl IntoIterator<Item = Instant>, now: Instant) -> Option<u64> {
    stamps
        .into_iter()
        .map(|at| now.saturating_duration_since(at).as_secs())
        .min()
}

fn in_calm_window_at(scope: &str, subject_id: i64, calm_secs: u64, now: Instant) -> bool {
    if calm_secs == 0 {
        return false;
    }
    let Some(scope) = scope_key(scope) else {
        return false;
    };
    LAST_VISIBLE_REPLY
        .lock()
        .ok()
        .and_then(|map| map.get(&(scope, subject_id)).copied())
        .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(calm_secs))
}

/// 进程级的循环占位。持有期间同名循环无法再启动；drop 时释放。
pub(crate) struct LoopGuard(&'static AtomicBool);

impl LoopGuard {
    pub(crate) fn acquire(slot: &'static AtomicBool) -> Option<Self> {
        slot.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(slot))
    }
}

impl Drop for LoopGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) static PROACTIVE_LOOP_RUNNING: AtomicBool = AtomicBool::new(false);
pub(crate) static AUTONOMOUS_LOOP_RUNNING: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calm_window_follows_the_last_visible_reply_and_can_be_disabled() {
        let t0 = Instant::now();
        let id = -987_654_321;
        assert!(!in_calm_window_at("group", id, 600, t0));
        note_visible_reply_at("group", id, t0);
        assert!(in_calm_window_at(
            "group",
            id,
            600,
            t0 + Duration::from_secs(10)
        ));
        assert!(!in_calm_window_at(
            "group",
            id,
            600,
            t0 + Duration::from_secs(601)
        ));
        assert!(!in_calm_window_at("group", id, 0, t0), "0 表示关闭");
        assert!(
            !in_calm_window_at("private", id, 600, t0),
            "群和私聊互不影响"
        );
    }

    #[test]
    fn the_youngest_visible_reply_is_the_silence_the_speak_gate_sees() {
        let now = Instant::now();
        assert_eq!(secs_since_latest_at([], now), None);
        let age = secs_since_latest_at(
            [
                now - Duration::from_secs(100),
                now - Duration::from_secs(10),
            ],
            now,
        );
        assert_eq!(age, Some(10), "刚说过话的那一次才算，不是更早的那次");
    }

    #[test]
    fn loop_guard_admits_only_one_holder_and_releases_on_drop() {
        static SLOT: AtomicBool = AtomicBool::new(false);
        let first = LoopGuard::acquire(&SLOT).expect("first");
        assert!(LoopGuard::acquire(&SLOT).is_none(), "第二个循环必须被拒");
        drop(first);
        assert!(LoopGuard::acquire(&SLOT).is_some());
    }
}
