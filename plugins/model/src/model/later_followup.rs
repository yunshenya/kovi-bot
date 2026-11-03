//! "补一刀"：私聊里发完一轮后，过一会儿低概率再补一句。
//!
//! # 它是什么
//!
//! 模型在本轮正文最后一条气泡之后，单独起一行写 `[[LATER]]`，再在下面写"过一会儿
//! 还想补的那一句"。宿主把这一句剥出来，按 [`LaterFollowupConfig`] 的延迟窗口延时
//! 发出去；对方在这期间说话就取消（她已经在接着聊了，再补就成了抢话）。
//!
//! # 它不是什么
//!
//! - 不是"再问一句"：补的是本轮没说完、又不必马上说的一句，不是新话题。
//! - 不改变本轮：可见气泡仍按 `[[BUBBLE]]` 拆，`[[LATER]]` 只标"本轮之后"。
//! - 群聊不开：群聊行为不变。
//!
//! # 防泄漏
//!
//! `[[LATER]]` 是内部协议标记，绝不能漏到可见正文。它登记在 `leak_scan` 的
//! `INTERNAL_MARKERS` 里；这一侧的 [`split_later_followup`] 在正文进入气泡拆分
//! 之前就把标记与后续内容剥掉，可见气泡里不会留它。

use crate::config::LaterFollowupConfig;
use crate::model::interrupt::ReplyScope;
use kovi::tokio::sync::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// "补一刀"标记。引用 `yunxi` 重新导出的常量，不抄字面量（与 `leak_scan` 同一纪律）。
pub(crate) const LATER_MARKER: &str = crate::yunxi::CORE_LATER_MARKER;

/// 一小时与一天的毫秒数，用于滑动窗口限额。
const HOUR_MS: u128 = 3_600_000;
const DAY_MS: u128 = 86_400_000;

/// 把"本轮可见正文"与"过一会儿才补的那一句"分开。
///
/// `[[LATER]]` 必须独占一行（前后允许空格）；它下面剩下的非空内容就是后续要补的那一句，
/// 会被剥成单独一条气泡。标记上面的是本轮可见正文，原样返回（只去掉与 LATER 之间
/// 多余的空行）。
///
/// 没写标记、或标记下面没有可读内容时，返回 `(原文, None)`——这一轮没有补刀。
#[must_use]
pub(crate) fn split_later_followup(content: &str) -> (String, Option<String>) {
    let Some(idx) = find_later_marker_line(content) else {
        return (content.to_owned(), None);
    };
    let visible = content[..idx]
        .trim_end_matches(['\n', '\r', ' '])
        .to_owned();
    let tail = &content[idx..];
    // 去掉标记那一行本身。
    let after_marker = tail.lines().skip(1).collect::<Vec<_>>().join("\n");
    let later = after_marker.trim().to_owned();
    if later.is_empty() {
        // 标记写了但下面没东西：当成没写，可见正文原样回去。
        return (content.to_owned(), None);
    }
    (visible, Some(later))
}

/// 找到独占一行的 `[[LATER]]` 的起始字节下标；不独占一行（夹在字里）不算。
fn find_later_marker_line(content: &str) -> Option<usize> {
    let mut search_from = 0;
    loop {
        let rest = &content[search_from..];
        let relative = rest.find(LATER_MARKER)?;
        let absolute = search_from + relative;
        // 行首：前一个字符是 '\n'、'\r'，或者就是正文开头。
        let starts_line = absolute == 0
            || content.as_bytes().get(absolute - 1) == Some(&b'\n')
            || content[..absolute].ends_with('\r');
        // 行尾：标记后面是 '\n'、'\r' 或正文结尾；允许跟着空格/制表符。
        let after = &content[absolute + LATER_MARKER.len()..];
        let trimmed = after.trim_start_matches([' ', '\t']);
        let ends_line =
            trimmed.is_empty() || trimmed.starts_with('\n') || trimmed.starts_with('\r');
        if starts_line && ends_line {
            return Some(absolute);
        }
        search_from = absolute + LATER_MARKER.len();
    }
}

/// 这一轮要不要补刀：摇一个 0..=100 的骰子，小于概率就放行。
#[must_use]
pub(crate) fn should_fire(config: &LaterFollowupConfig, roll_percent: u8) -> bool {
    config.enabled() && roll_percent < config.probability_percent()
}

/// 补发的延迟（毫秒）：在 `[min, max]` 之间按 `jitter_01`（0..=1）线性取。
///
/// `jitter_01` 由调用方摇出来（纯函数才好测）；超出 [0,1] 会夹回去。
#[must_use]
pub(crate) fn delay_ms(config: &LaterFollowupConfig, jitter_01: f64) -> u64 {
    let min = config.min_delay_secs() * 1_000;
    let max = config.max_delay_secs() * 1_000;
    let jitter = jitter_01.clamp(0.0, 1.0);
    min + ((max - min) as f64 * jitter).round() as u64
}

#[derive(Debug, Default)]
struct FireRecord {
    /// 最近一天内的发送时刻（滑动窗口）。
    stamps: Vec<Instant>,
}

impl FireRecord {
    fn prune(&mut self, now: Instant) {
        self.stamps.retain(|stamp| {
            now.saturating_duration_since(*stamp) < Duration::from_millis(DAY_MS as u64)
        });
    }

    fn under_caps(&self, config: &LaterFollowupConfig, now: Instant) -> bool {
        let hourly = self
            .stamps
            .iter()
            .filter(|stamp| {
                now.saturating_duration_since(**stamp) < Duration::from_millis(HOUR_MS as u64)
            })
            .count() as u32;
        let daily = self.stamps.len() as u32;
        hourly < config.hourly_cap() && daily < config.daily_cap()
    }
}

static FIRE_RECORDS: LazyLock<Mutex<HashMap<ReplyScope, FireRecord>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 这个会话现在还在线额内吗？（不记账，只查。）
async fn under_caps(config: &LaterFollowupConfig, scope: ReplyScope, now: Instant) -> bool {
    let mut records = FIRE_RECORDS.lock().await;
    let record = records.entry(scope).or_default();
    record.prune(now);
    record.under_caps(config, now)
}

/// 记一笔补刀已发出。
async fn record_fire(scope: ReplyScope, now: Instant) {
    let mut records = FIRE_RECORDS.lock().await;
    let record = records.entry(scope).or_default();
    record.prune(now);
    record.stamps.push(now);
}

/// 每个会话一个"取消旗标"：对方在窗口里说话时置位，待发的补刀就此作罢。
static CANCEL_FLAGS: LazyLock<Mutex<HashMap<ReplyScope, Arc<std::sync::atomic::AtomicBool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 发送一句补刀的注入点。生产是"走 MessageTransport 发到私聊"，用例注入计数器替身。
pub(crate) type LaterSender = Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

/// 安排一次延时补刀。
///
/// 调用方负责：已经判定 `should_fire` 与 `under_caps` 都通过、且 `content` 非空。
/// 这里只做"起 task → 到点检查取消旗标 → 调 sender"。
pub(crate) async fn schedule(
    scope: ReplyScope,
    content: String,
    delay_ms: u64,
    sender: LaterSender,
) {
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let mut flags = CANCEL_FLAGS.lock().await;
        flags.insert(scope, Arc::clone(&flag));
    }
    let sender = Arc::clone(&sender);
    kovi::tokio::spawn(async move {
        kovi::tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        if flag.load(std::sync::atomic::Ordering::SeqCst) {
            kovi::log::info!("补一刀已取消（对方在窗口内说话）: scope={scope:?}");
            return;
        }
        kovi::log::info!(
            "补刀发出: scope={scope:?} chars={}",
            content.chars().count()
        );
        sender(content).await;
    });
}

/// 对方在窗口里说话时调用：取消这个会话待发的补刀。
pub(crate) async fn cancel(scope: ReplyScope) {
    let mut flags = CANCEL_FLAGS.lock().await;
    if let Some(flag) = flags.get(&scope) {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    flags.remove(&scope);
}

/// 私聊一轮发完之后的入口：看配置、概率、限额，决定要不要补一刀；要就安排一次。
///
/// 返回是否安排了补刀（用于日志/测试）。`roll_percent` 与 `jitter_01` 由调用方摇，
/// 好让这一格能被纯函数钉住。`sender` 是真正发出去的注入点。
pub(crate) async fn try_schedule_private(
    config: &LaterFollowupConfig,
    scope: ReplyScope,
    content: &str,
    roll_percent: u8,
    jitter_01: f64,
    now: Instant,
    sender: LaterSender,
) -> bool {
    let content = content.trim();
    if !config.enabled() || content.is_empty() {
        return false;
    }
    if !should_fire(config, roll_percent) {
        return false;
    }
    if !under_caps(config, scope, now).await {
        kovi::log::info!("补刀未发：会话已达限额: scope={scope:?}");
        return false;
    }
    let delay = delay_ms(config, jitter_01);
    record_fire(scope, now).await;
    schedule(scope, content.to_owned(), delay, sender).await;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LaterFollowupConfig;
    use crate::model::interrupt::ReplyScope;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn config() -> LaterFollowupConfig {
        LaterFollowupConfig::default()
    }

    fn sender(counter: Arc<AtomicUsize>) -> super::LaterSender {
        Arc::new(move |content| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = content;
            })
        })
    }

    #[test]
    fn splits_a_later_followup_off_the_visible_reply() {
        let raw =
            "先接住你。\n[[BUBBLE]]\n我今晚也有点闷。\n[[LATER]]\n对了，你那件事后来怎么样了？";
        let (visible, later) = split_later_followup(raw);
        assert_eq!(visible, "先接住你。\n[[BUBBLE]]\n我今晚也有点闷。");
        assert_eq!(later.as_deref(), Some("对了，你那件事后来怎么样了？"));
    }

    #[test]
    fn a_marker_not_on_its_own_line_is_left_untouched() {
        let raw = "我说一句[[LATER]]夹在中间";
        let (visible, later) = split_later_followup(raw);
        assert_eq!(visible, raw);
        assert!(later.is_none());
    }

    #[test]
    fn a_marker_with_nothing_after_it_is_ignored() {
        let raw = "先接住你。\n[[LATER]]\n   \n";
        let (visible, later) = split_later_followup(raw);
        assert_eq!(visible, raw);
        assert!(later.is_none());
    }

    #[test]
    fn no_marker_means_no_followup() {
        let raw = "普通一条回复。";
        let (visible, later) = split_later_followup(raw);
        assert_eq!(visible, raw);
        assert!(later.is_none());
    }

    /// `[[LATER]]` 是登记在 `leak_scan::INTERNAL_MARKERS` 里的内部协议标记，
    /// 绝不能漏进可见正文。这一格钉住：剥出来的可见部分里不得出现 `[[LATER]]`，
    /// 后续那一句里也不得残留它（后续是要发出去的话，不是协议）。
    #[test]
    fn the_later_marker_never_leaks_into_the_visible_reply() {
        let raw =
            "先接住你。\n[[BUBBLE]]\n我今晚也有点闷。\n[[LATER]]\n对了，你那件事后来怎么样了？";
        let (visible, later) = split_later_followup(raw);
        assert!(later.is_some(), "这一格的前提是确实剥出了后续");
        assert!(
            !visible.contains(LATER_MARKER),
            "可见正文里残留了 [[LATER]]：{visible}"
        );
        if let Some(later) = &later {
            assert!(
                !later.contains(LATER_MARKER),
                "后续那一句里不该残留 [[LATER]]"
            );
        }
        // 顺手对齐 leak_scan 的标记词表：[[LATER]] 必须在已登记清单里，
        // 否则防泄漏那一侧根本不会扫它。
        assert!(
            crate::yunxi::INTERNAL_MARKERS.contains(&LATER_MARKER),
            "[[LATER]] 必须登记在 leak_scan 的 INTERNAL_MARKERS 里"
        );
    }

    #[test]
    fn should_fire_respects_probability_and_enabled() {
        let cfg = LaterFollowupConfig::testing_probability(20);
        assert!(should_fire(&cfg, 0));
        assert!(should_fire(&cfg, 19));
        assert!(!should_fire(&cfg, 20));
        assert!(!should_fire(&cfg, 21));

        let off = LaterFollowupConfig::testing_disabled();
        assert!(!should_fire(&off, 0), "关掉时哪怕摇到 0 也不发");
    }

    #[test]
    fn delay_ms_stays_in_range_and_follows_jitter() {
        let cfg = config();
        let min = cfg.min_delay_secs() * 1_000;
        let max = cfg.max_delay_secs() * 1_000;
        assert_eq!(delay_ms(&cfg, 0.0), min);
        assert_eq!(delay_ms(&cfg, 1.0), max);
        let mid = delay_ms(&cfg, 0.5);
        assert!(mid > min && mid < max, "中点要落在开区间里: {mid}");
        assert_eq!(delay_ms(&cfg, -1.0), min);
        assert_eq!(delay_ms(&cfg, 2.0), max);
    }

    #[test]
    fn try_schedule_fires_only_when_enabled_probable_and_under_caps() {
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                let scope = ReplyScope::Private(9_201);
                let counter = Arc::new(AtomicUsize::new(0));
                let sender = sender(Arc::clone(&counter));
                let now = Instant::now();

                // 概率没中：不安排。
                assert!(
                    !try_schedule_private(
                        &config(),
                        scope,
                        "补一句",
                        100,
                        0.5,
                        now,
                        Arc::clone(&sender)
                    )
                    .await
                );
                // 关掉：不安排。
                let off = LaterFollowupConfig::testing_disabled();
                assert!(
                    !try_schedule_private(&off, scope, "补一句", 0, 0.5, now, Arc::clone(&sender))
                        .await
                );
                // 命中且在线额内：安排。
                assert!(
                    try_schedule_private(
                        &config(),
                        scope,
                        "补一句",
                        0,
                        0.0,
                        now,
                        Arc::clone(&sender)
                    )
                    .await
                );
            });
    }

    #[test]
    fn an_inbound_message_cancels_a_pending_followup() {
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                let scope = ReplyScope::Private(9_202);
                let counter = Arc::new(AtomicUsize::new(0));
                let sender = sender(Arc::clone(&counter));
                let now = Instant::now();
                // 用一个极短延迟的配置替身，让到点很快。
                let fast = LaterFollowupConfig::testing_fast_delays();
                assert!(
                    try_schedule_private(&fast, scope, "补一句", 0, 0.0, now, Arc::clone(&sender))
                        .await
                );
                // 对方在窗口里说话：取消。
                cancel(scope).await;
                // 等到点之后：sender 不该被调用。
                kovi::tokio::time::sleep(Duration::from_millis(1_200)).await;
                kovi::tokio::task::yield_now().await;
                assert_eq!(counter.load(Ordering::SeqCst), 0, "取消之后不该再发出");
            });
    }

    #[test]
    fn caps_block_further_followups_until_the_window_clears() {
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                let scope = ReplyScope::Private(9_203);
                let counter = Arc::new(AtomicUsize::new(0));
                let sender = sender(Arc::clone(&counter));
                let now = Instant::now();
                // 每小时上限 2、每日上限 8（默认）。
                let cfg = config();
                assert!(
                    try_schedule_private(&cfg, scope, "一", 0, 0.0, now, Arc::clone(&sender)).await
                );
                assert!(
                    try_schedule_private(&cfg, scope, "二", 0, 0.0, now, Arc::clone(&sender)).await
                );
                // 第三次：小时额度用完，不再安排。
                assert!(
                    !try_schedule_private(&cfg, scope, "三", 0, 0.0, now, Arc::clone(&sender))
                        .await,
                    "小时额度用完就该拦下"
                );
            });
    }
}
