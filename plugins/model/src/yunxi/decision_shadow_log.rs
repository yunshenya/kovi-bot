//! **第 3 步（决策皮层）的 shadow 账本**：这一轮"问过模型没有"、"权重那边写没写"。
//!
//! # 它为什么是一个进程内的暂存表
//!
//! 读数的**产生**在模型后端那一边（`core_model::plan` 的边界——每一条 return
//! 都从那里过），而行**落库**在宿主这一边（`record_turn_replay`，由 runtime
//! 的报告驱动）。两处之间只隔着一个事件 id，所以这里用事件 id 做一次交接。
//!
//! **不做推断**：不在这边重算"这一轮问过模型没有"（那需要把 `plan()` 里十几条
//! 返回路径的判据抄一遍，抄一遍就会漂开）。谁产生谁写，这边只负责递。
//!
//! # 有界
//!
//! 交接窗口只有"这一轮跑完并落到回放"那么长。理论上不会积压，但**不设界就是
//! 一个无界缓存**（这个仓库的门禁明确盯这一类）。所以按 FIFO 定长：装满了丢最旧的，
//! 并**记一条 warn**——静默丢弃会让"读数变少"看起来像"分歧变少"。

use std::collections::VecDeque;
use std::sync::Mutex;
use yunxi_core::EventId;

/// 交接表最多存多少条。远大于"同时在飞的回合数"，又小到不可能吃内存。
const MAX_PENDING: usize = 256;

/// 一次交接的内容。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShadowRecord {
    /// 这一轮**问过模型没有**（`plan()` 走到 `parsed_response` 那一步就算问过）。
    pub(crate) consulted: bool,
    /// 权重那一侧写没写一条能当正文用的句子（`spoke` / `silent`）。
    /// `None` = **没有读数**（这一轮没走到能判的地方）。
    pub(crate) decision: Option<&'static str>,
}

/// **造一条读数**：`consulted` 为假时，权重那一侧**没有读数**。
///
/// 抽成生产函数而不是在调用点就地拼，是为了让用例**盯得住生产代码**——
/// 第一版把这条规则写在测试的夹具里，于是"把生产代码改回一律写 `silent`"
/// 这个变异**测出来是绿的**：夹具自证，代码没人管。这正是 §1.2 说的"假测试"。
#[must_use]
pub(crate) fn reading(consulted: bool, model_decision: &'static str) -> ShadowRecord {
    ShadowRecord {
        consulted,
        decision: consulted.then_some(model_decision),
    }
}

static PENDING: Mutex<VecDeque<(EventId, ShadowRecord)>> = Mutex::new(VecDeque::new());

/// 记下这一轮的读数，等回放落库时取走。
pub(crate) fn remember(event_id: EventId, record: ShadowRecord) {
    let Ok(mut pending) = PENDING.lock() else {
        return;
    };
    if pending.len() >= MAX_PENDING
        && let Some(dropped) = pending.pop_front()
    {
        kovi::log::warn!(
            "决策 shadow 交接表满了，丢掉最旧的一条：event_id={}（读数变少不等于分歧变少）",
            dropped.0
        );
    }
    pending.push_back((event_id, record));
}

/// 取走这一轮的读数（取走即删：同一个事件只该有一条回放行）。
pub(crate) fn take(event_id: EventId) -> Option<ShadowRecord> {
    let mut pending = PENDING.lock().ok()?;
    let index = pending.iter().position(|(id, _)| *id == event_id)?;
    pending.remove(index).map(|(_, record)| record)
}

/// **shadow 提问的限额**：被门挡下的回合很多（近 7 天可开口事件里 94% 没问过），
/// 每次都问一遍就是每次一条模型调用。
///
/// 令牌桶而不是"每 N 条抽一条"：后者在**消息密集时**会成比例放大开销
/// （群里刷屏时她问得最凶，而那正是最不该烧钱的时候）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShadowAskPolicy {
    /// 桶容量（一次最多连着问几条）。
    pub(crate) burst: u32,
    /// 每小时补几个令牌。
    pub(crate) per_hour: u32,
}

impl Default for ShadowAskPolicy {
    fn default() -> Self {
        // 每小时 2 条、突发 1。这个数是**保守的起点**：一条 shadow 提问要带
        // 人设 + 最近对话（几千 token），而它换来的只是一个词的读数。
        // 先按这个跑一周看分布，再决定要不要提高——提高只改这一个数。
        Self {
            burst: 1,
            per_hour: 2,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_PENDING, ShadowRecord, reading, remember, take};
    use yunxi_core::EventId;

    fn record(consulted: bool) -> ShadowRecord {
        ShadowRecord {
            consulted,
            decision: consulted.then_some("silent"),
        }
    }

    /// 取走即删：同一个事件只该有一条回放行，留着会让**下一个**同 id 的回合
    /// 捡到上一条的读数。
    #[test]
    fn taking_a_reading_removes_it() {
        let id = EventId::new();
        remember(id, record(true));
        assert_eq!(take(id), Some(record(true)));
        assert_eq!(take(id), None, "取过就不该再有");
    }

    /// **没问过就不能有"权重那一侧"的读数。**
    ///
    /// 这一条钉的是部署当天在库里看到的 2 行假读数：被门挡下、模型压根没被叫起来
    /// 的回合，账本上写着 `shadow_decision='silent'`——读起来像"权重选择了沉默"，
    /// 而真相是**没人问过它**。`consulted=false` 时这一格必须是 `None`（= 没有读数）。
    ///
    /// 变异：把 `consulted.then_some(...)` 改回一律 `Some(...)` ⇒ 这条红。
    #[test]
    fn an_unconsulted_turn_has_no_model_side_reading() {
        assert_eq!(reading(true, "silent").decision, Some("silent"));
        assert_eq!(reading(true, "spoke").decision, Some("spoke"));
        assert_eq!(
            reading(false, "silent").decision,
            None,
            "没问过模型时不许写一个'她说沉默'的读数"
        );
        assert!(!reading(false, "spoke").consulted);
    }

    /// 没记过的事件拿不到东西——**不许凭空造一个读数**。
    #[test]
    fn an_unknown_event_has_no_reading() {
        assert_eq!(take(EventId::new()), None);
    }

    /// **满了丢最旧的，而不是无界增长。**
    ///
    /// 变异：把 `pop_front` 去掉 ⇒ 这条红（长度会涨到 MAX_PENDING + 1）。
    #[test]
    fn the_handoff_table_is_bounded() {
        let ids: Vec<EventId> = (0..MAX_PENDING + 8).map(|_| EventId::new()).collect();
        for id in &ids {
            remember(*id, record(false));
        }
        // 最旧的 8 条被挤掉了。
        for id in ids.iter().take(8) {
            assert_eq!(take(*id), None, "最旧的应当被挤掉");
        }
        // 最新的还在。
        for id in ids.iter().skip(8) {
            assert_eq!(take(*id), Some(record(false)));
        }
    }
}
