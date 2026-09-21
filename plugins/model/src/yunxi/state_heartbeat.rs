//! **"状态没变也要报"那一步**——两处循环共用的一条判据。
//!
//! # 为什么它值得单独一个模块
//!
//! 这条判据是两次踩坑的产物，而它现在被两处用着（自主会话循环、群聊旁听采样），
//! 抄第二份就意味着下一次修只修一处。
//!
//! 坑的形状：**只在变化时打日志**，于是"这个数是 0"与"这个循环死了"产生
//! **完全相同的日志**。§9.51/§9.54 卡在这上面整整两轮：登记表一直是 0，
//! 而没有心跳时无法区分"一直空"与"循环不再 tick"。
//!
//! 反过来"每次都打"也不行：自主循环 3 秒一次、群消息每条一次，那样是每小时
//! 上千行——**那种日志等于没有**。
//!
//! 所以判据是两条一或：**变了就打；没变也每过 `heartbeat` 打一次**。
//!
//! 抽成纯函数（不读进程级静态量）是为了让用例不必碰全局状态——
//! 世界模型那边因为"两个用例抢同一份全局"踩过两次。

use std::time::Duration;

/// 这次要不要打？
///
/// `last_state` 为空串表示"还没打过"（第一次必然要打）。
#[must_use]
pub(crate) fn should_report(
    last_state: &str,
    state: &str,
    since_last: Duration,
    heartbeat: Duration,
) -> bool {
    last_state != state || since_last >= heartbeat
}

#[cfg(test)]
mod tests {
    use super::should_report;
    use std::time::Duration;

    /// **状态变了要打；没变也要有心跳。**
    ///
    /// 四种组合逐条断言，其中"**没变但心跳到了要打**"是关键那一格：
    /// 少了它，"一直空"与"循环死了"在日志里长得一模一样。
    /// 变异：去掉心跳那一项 ⇒ 这条用例红。
    #[test]
    fn the_state_is_reported_on_change_and_on_heartbeat() {
        let beat = Duration::from_secs(600);
        assert!(should_report("", "登记 0 个会话", Duration::ZERO, beat));
        assert!(!should_report(
            "登记 0 个会话",
            "登记 0 个会话",
            Duration::from_secs(9),
            beat
        ));
        assert!(should_report(
            "登记 0 个会话",
            "登记 0 个会话",
            Duration::from_secs(601),
            beat
        ));
        assert!(should_report(
            "登记 0 个会话",
            "登记 2 个会话；到期 1",
            Duration::from_secs(3),
            beat
        ));
    }

    /// 心跳为 0 时每次都打——**这是调用方显式要"每轮都报"的方式**，
    /// 不是"忘了设心跳"。写在这里免得它被当成边界 bug 修掉。
    #[test]
    fn a_zero_heartbeat_means_report_every_time() {
        assert!(should_report(
            "一样",
            "一样",
            Duration::ZERO,
            Duration::ZERO
        ));
    }
}
