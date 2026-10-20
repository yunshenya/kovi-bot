//! 暂停中的群不进入 shadow 提问，未投递的回放也不进指标。
//!
//! 暂停群的非管理员消息本来就不会开口，但观察副本仍会走到注意力门，
//! 于是 shadow 提问和决策覆盖把它们算进分母。这里只做两件事：
//! 记下「这一轮来自暂停群」，以及「未投递的那种回放要不要落进指标」。

use std::collections::{HashSet, VecDeque};
use std::sync::{LazyLock, Mutex};
use yunxi_core::EventId;

const EXCLUSION_CAPACITY: usize = 2_048;

static EXCLUDED: LazyLock<Mutex<Exclusion>> = LazyLock::new(|| {
    Mutex::new(Exclusion {
        ids: HashSet::new(),
        order: VecDeque::new(),
    })
});

struct Exclusion {
    ids: HashSet<uuid::Uuid>,
    order: VecDeque<uuid::Uuid>,
}

/// 这一轮来自暂停群。回放落库时再决定要不要把它算进指标。
pub(crate) fn exclude(event_id: EventId) {
    let Ok(mut exclusion) = EXCLUDED.lock() else {
        return;
    };
    let id = event_id.into_uuid();
    if !exclusion.ids.insert(id) {
        return;
    }
    exclusion.order.push_back(id);
    while exclusion.order.len() > EXCLUSION_CAPACITY {
        if let Some(oldest) = exclusion.order.pop_front() {
            exclusion.ids.remove(&oldest);
        }
    }
}

/// 取走「这一轮来自暂停群」的标记。没有标记就是普通回合。
pub(crate) fn take(event_id: EventId) -> bool {
    let Ok(mut exclusion) = EXCLUDED.lock() else {
        return false;
    };
    let id = event_id.into_uuid();
    let present = exclusion.ids.remove(&id);
    if present {
        exclusion.order.retain(|candidate| *candidate != id);
    }
    present
}

/// 暂停群里没有投递出去的回合不进指标。真的发出去的仍要计数。
#[must_use]
pub(crate) fn include_replay_in_metrics(group_paused: bool, delivered: bool) -> bool {
    !group_paused || delivered
}

#[cfg(test)]
mod tests {
    use super::{exclude, include_replay_in_metrics, take};
    use yunxi_core::EventId;

    #[test]
    fn a_paused_undelivered_turn_stays_out_of_the_metrics() {
        assert!(
            !include_replay_in_metrics(true, false),
            "暂停且没发出去：不进覆盖率、不进 shadow 分母"
        );
        assert!(
            include_replay_in_metrics(true, true),
            "暂停期间如果真的发出去了，主动开口仍要算"
        );
        assert!(include_replay_in_metrics(false, false));
        assert!(include_replay_in_metrics(false, true));
    }

    #[test]
    fn the_exclusion_mark_is_consumed_once() {
        let event_id = EventId::new();
        exclude(event_id);
        exclude(event_id);
        assert!(take(event_id), "记下的那一轮要能被回放落库认出来");
        assert!(!take(event_id), "认过一次就清掉，不能把下一轮也当成暂停群");
        assert!(!take(EventId::new()));
    }
}
