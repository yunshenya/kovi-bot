//! 回复配速的执行侧：入站长度登记 + 第一条气泡前的等待 + 一行读数。
//!
//! 判据只有一处（[`reply_pacing_target_ms`]），两条投递链路共用它：
//!
//! | 链路 | 谁调 | 入站长度从哪来 |
//! |---|---|---|
//! | Core（`yunxi::delivery` 的 `execute_expression`） | 宿主执行 Core 的说话动作 | 入站那一刻登记的（[`note_inbound`]） |
//! | 旧宿主链路（`model::message_actions::execute_reply_plan`） | 群聊接话 / 旧私聊 | 调用方直接传（那条路手里就有对方那句话） |
//!
//! # 为什么入站长度要登记
//!
//! Core 那条链路在投递时手里只有"要说什么"（`SpeakAction`），拿不到"对方说了多长"。
//! 所以在入站收口处记一笔（作用域 + 字数 + 时刻），投递时按**同一个作用域**取回来。
//! 只关心刚刚那条消息，所以有保留期与容量上限：过期即失效，读不到就当"认不出长度"
//! （退化成只算底时 + 打字，而不是把整段停顿砍掉）。

use crate::config::ReplyPacingConfig;
use crate::model::interrupt::ReplyScope;
use crate::yunxi::bot_state::BotPersonality;
use kovi::tokio::sync::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// 入站登记的保留期：超过它就算"这不是刚刚那条消息"。
///
/// 10 分钟远大于任何一次正常回合（模型 p90 是 6.8 秒），但短到不会把一小时前的
/// 长度当成这一轮的读入。
const INBOUND_TTL: Duration = Duration::from_secs(600);

/// 登记表的容量上限。超了就顺手清掉过期的——与 `coalesce` 里那张表同一条纪律：
/// 会话数再多也不能让它无界长。
const INBOUND_MAX_SCOPES: usize = 1_024;

#[derive(Debug, Clone, Copy)]
struct InboundNote {
    chars: usize,
    at: Instant,
}

static INBOUND: LazyLock<Mutex<HashMap<ReplyScope, InboundNote>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 记下"这个会话刚收到一条多长的消息"（入站收口处调用）。
pub(crate) async fn note_inbound(scope: ReplyScope, chars: usize) {
    let now = Instant::now();
    let mut inbound = INBOUND.lock().await;
    if inbound.len() >= INBOUND_MAX_SCOPES {
        inbound.retain(|_, note| now.saturating_duration_since(note.at) < INBOUND_TTL);
    }
    inbound.insert(scope, InboundNote { chars, at: now });
}

/// 取回这个会话刚刚那条消息的长度。`None` = 认不出（没登记过 / 已经过期）。
async fn last_inbound_chars(scope: ReplyScope) -> Option<usize> {
    let now = Instant::now();
    let mut inbound = INBOUND.lock().await;
    let note = inbound.get(&scope).copied()?;
    if now.saturating_duration_since(note.at) >= INBOUND_TTL {
        inbound.remove(&scope);
        return None;
    }
    Some(note.chars)
}

/// **纯函数**：第一条气泡之前该等多久（毫秒）。
///
/// 三段相加再夹到 `[min_ms, max_ms]`：
///
/// 1. **读的底时**：再短的消息也要有"看一眼"这一下；
/// 2. **读的量**：按对方那条消息的长度算（认不出长度时为 0）；
/// 3. **打字**：按她要写的字数算，速度随心情与精力浮动（兴奋时快、疲惫时慢）。
///
/// `jitter_ms` 由调用方摇出来（纯函数才好测）——没有抖动的话，每一条回复都停在
/// 同一个毫秒数上，那比不等还像机器。
///
/// 关掉这一节时返回 **0**（而不是下限）：`enabled = false` 的语义是"完全不配速"，
/// 让调用方少一个分支，也让"关掉"这件事可被纯函数钉住。
#[must_use]
pub(crate) fn reply_pacing_target_ms(
    config: &ReplyPacingConfig,
    personality: &BotPersonality,
    inbound_chars: Option<usize>,
    reply_chars: usize,
    jitter_ms: i64,
) -> u64 {
    if !config.enabled() {
        return 0;
    }
    // **先乘后除**：100 字以内的消息也该按比例算读的时间。写成
    // `per_100 * (chars / 100)` 会让 90 字的消息与 5 字的消息一样快——整数除法
    // 把小数部分整个吃掉，而这正是"我的消息明明很长"最容易被漏掉的那一段。
    let read_ms = config.read_ms().saturating_add(
        config
            .read_ms_per_100_chars()
            .saturating_mul(u64::try_from(inbound_chars.unwrap_or(0)).unwrap_or(u64::MAX))
            .saturating_div(100),
    );
    let typing_ms = config
        .type_ms_per_char()
        .saturating_mul(u64::try_from(reply_chars).unwrap_or(u64::MAX));
    let typed = typing_ms
        .saturating_mul(mood_speed_percent(personality))
        .saturating_div(100);
    let raw = read_ms.saturating_add(typed) as i64 + jitter_ms;
    raw.clamp(config.min_ms() as i64, config.max_ms() as i64) as u64
}

/// 心情 / 精力对**打字速度**的百分比：100 = 基准，越小越快。
///
/// 与 `message_actions::follow_up_delay_millis` 里那套心情表同一个词汇表（她的情绪
/// 只有那几个词），但标定不同：那边量的是"两条消息之间的间隔"，这里量的是"打字的
/// 手速"，所以幅度收得更窄（75~140），免得一条回复等出两个数量级。
fn mood_speed_percent(personality: &BotPersonality) -> u64 {
    let base = match personality.current_mood.as_str() {
        "excited" => 75,
        "playful" => 85,
        "happy" => 95,
        "curious" | "confident" => 98,
        "neutral" => 100,
        "calm" => 115,
        "angry" => 110,
        "thoughtful" => 130,
        "shy" | "lonely" => 135,
        "sad" => 140,
        _ => 100,
    };
    // 精力与社交信心各给一点：累的时候打字慢，没底的时候也慢。
    let energy = (5_i64 - i64::from(personality.energy_level).clamp(0, 10)) * 3;
    let confidence = (5_i64 - i64::from(personality.social_confidence).clamp(0, 10)) * 2;
    // 情绪越强，越走它自己的方向（兴奋更快、低落更慢）。
    let intensity = match personality.current_mood.as_str() {
        "excited" | "playful" | "happy" | "angry" if personality.mood_intensity >= 7 => -10,
        "sad" | "shy" | "lonely" | "thoughtful" if personality.mood_intensity >= 7 => 12,
        _ => 0,
    };
    (base as i64 + energy + confidence + intensity).clamp(60, 160) as u64
}

/// 第一条气泡之前等一等，并留一行读数。返回实际等了多久（毫秒；0 = 没等）。
///
/// `config` 从调用点传进来（不是在里面读全局）：这一格要能被用例钉住"真的睡了
/// 那么久"，而进程级配置在测试里改不动。`source` 只进日志（`core` / `host`），
/// 用来分辨两条投递链路的读数。
///
/// **没到发送边界就别调它**：这里是真的 `sleep`，不是"记为待办"。调用点必须放在
/// "这条消息确实要发出去"之后（Core 那条在拿到出站票、进入发送前的最后一步）。
pub(crate) async fn pace_first_bubble(
    config: &ReplyPacingConfig,
    scope: ReplyScope,
    reply_chars: usize,
    inbound_chars: Option<usize>,
    source: &'static str,
) -> u64 {
    let inbound_chars = match inbound_chars {
        Some(chars) => Some(chars),
        None => last_inbound_chars(scope).await,
    };
    let personality = crate::yunxi::bot_state::bot_state().await;
    let jitter_ms = {
        use rand::RngExt;
        rand::rng().random_range(-150_i64..=300_i64)
    };
    let wait_ms =
        reply_pacing_target_ms(config, &personality, inbound_chars, reply_chars, jitter_ms);
    if wait_ms == 0 {
        return 0;
    }
    let inbound_label = match inbound_chars {
        Some(chars) => format!("{chars} 字"),
        None => "认不出".to_owned(),
    };
    kovi::log::info!(
        "回复配速：入站 {inbound_label} + 回复 {reply_chars} 字（心情 {} 强度 {} 精力 {}）→ 等 {wait_ms} ms（来源 {source}）",
        personality.current_mood,
        personality.mood_intensity,
        personality.energy_level,
    );
    kovi::tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    wait_ms
}

/// **纯函数**：两条气泡之间该等多久（毫秒）。
///
/// 与 [`reply_pacing_target_ms`] 同一形状，但**只算打字**——第二条不再"读"一遍对方
/// 那条消息，只按这一条要打多少字来停，再加调用方摇出来的抖动，夹到
/// `[bubble_min_ms, bubble_max_ms]`。
///
/// 只对私聊生效（调用方负责按场景决定调不调它）；群聊气泡之间的间隔仍走
/// `message_actions::follow_up_delay`，群聊行为不变。关掉这一节时返回 0：
/// 与第一条停顿同一语义，`enabled = false` = 完全不配速。
#[must_use]
pub(crate) fn inter_bubble_delay_ms(
    config: &ReplyPacingConfig,
    reply_chars: usize,
    jitter_ms: i64,
) -> u64 {
    if !config.enabled() {
        return 0;
    }
    let typed = config
        .bubble_type_ms_per_char()
        .saturating_mul(u64::try_from(reply_chars).unwrap_or(u64::MAX));
    let raw = typed as i64 + jitter_ms;
    raw.clamp(config.bubble_min_ms() as i64, config.bubble_max_ms() as i64) as u64
}

/// 气泡间延迟的抖动范围（毫秒）。抽成常量是为了让用例能钉住"真的在抖"而不靠魔法数。
const INTER_BUBBLE_JITTER_RANGE_MS: std::ops::RangeInclusive<i64> = -120..=240;

/// 第二条及之后的气泡之前等一等（按字数 + 抖动），并留一行读数。
///
/// 与 [`pace_first_bubble`] 同样是真的 `sleep`，调用点同样要在"这条确实要发"之后。
/// `source` 进日志区分两条链路（`core` / `host`）。
pub(crate) async fn pace_subsequent_bubble(
    config: &ReplyPacingConfig,
    scope: ReplyScope,
    reply_chars: usize,
    source: &'static str,
) -> u64 {
    let jitter_ms = {
        use rand::RngExt;
        rand::rng().random_range(INTER_BUBBLE_JITTER_RANGE_MS)
    };
    let wait_ms = inter_bubble_delay_ms(config, reply_chars, jitter_ms);
    if wait_ms == 0 {
        return 0;
    }
    kovi::log::info!(
        "回复配速（气泡间）：本条 {reply_chars} 字 → 等 {wait_ms} ms（来源 {source}，作用域 {scope:?}）",
    );
    kovi::tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    wait_ms
}

/// "这个会话刚刚发过一条气泡"的登记表：Core 那条链路一次回合里逐条发气泡，
/// 每条都进 `execute_expression`，手里没有"这是第几条"的下标——靠这张表认出
/// "第一条已经发过、这一条是后续"，于是改走气泡间延迟而不是再读一遍。
///
/// 与 `INBOUND` 同一纪律：有保留期与容量上限，过期即失效。
const BUBBLE_SENT_TTL: Duration = Duration::from_secs(120);

static LAST_BUBBLE_SENT: LazyLock<Mutex<HashMap<ReplyScope, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 一条气泡发出之后记一笔（调用点在发送成功之后）。
pub(crate) async fn note_bubble_sent(scope: ReplyScope) {
    let now = Instant::now();
    let mut sent = LAST_BUBBLE_SENT.lock().await;
    if sent.len() >= INBOUND_MAX_SCOPES {
        sent.retain(|_, at| now.saturating_duration_since(*at) < BUBBLE_SENT_TTL);
    }
    sent.insert(scope, now);
}

/// 这个会话在 [`BUBBLE_SENT_TTL`] 内刚发过一条气泡吗？Core 那条链路用它区分第一条
/// 与后续条。入站一条新消息时也要清掉它（见 [`clear_bubble_sent`]），免得下一轮的
/// 第一条被当成上一轮的后续。
pub(crate) async fn recent_bubble_sent(scope: ReplyScope) -> bool {
    let now = Instant::now();
    let mut sent = LAST_BUBBLE_SENT.lock().await;
    let Some(at) = sent.get(&scope).copied() else {
        return false;
    };
    if now.saturating_duration_since(at) >= BUBBLE_SENT_TTL {
        sent.remove(&scope);
        return false;
    }
    true
}

/// 清掉这个会话"刚发过气泡"的登记。入站一条新消息时调用：新的一轮从第一条起算。
pub(crate) async fn clear_bubble_sent(scope: ReplyScope) {
    LAST_BUBBLE_SENT.lock().await.remove(&scope);
}

/// 私聊里"她正在输入…"：**一个会自己停的刷新器**。
///
/// # 真机实测（2026-09-26，用探针直连 NapCat 验的）
///
/// - `event_type = 1` 能把 QQ 客户端的"对方正在输入…"点亮；
/// - 它是**一次性**信号，客户端几秒后自己淡掉——所以要按间隔反复刷；
/// - **不需要**发"停止"：不发就自己灭。这正好绕开那个已知的坑（停止与"还在输入"
///   在上报侧共用 `event_type = 2`、靠 `status_text` 是否为空区分，漏一次就卡在
///   "输入中"）。我们这一侧没有"停止"这一步，也就没有"卡住"这个状态。
/// - 刷新太密会被丢掉（2 秒一刷实测会一闪一闪），太疏接不上；默认 3 秒。
/// - 只对私聊有效：NapCat 的实现写死了 `KCHATTYPEC2C`。
///
/// # 生命周期
///
/// 只活在**停顿窗口**里：调用方在第一条气泡之前起它、发完就 [`TypingIndicator::stop`]。
/// 窗口有界（最长 [`ReplyPacingConfig::max_ms`]），所以即使忘了停，它也只会多亮几秒，
/// 不会变成一个常驻状态。
pub(crate) struct TypingIndicator {
    task: Option<kovi::tokio::task::JoinHandle<()>>,
    gate: std::sync::Arc<RefreshGate>,
}

/// 刷新器与停止方之间的那道闸。
///
/// 为什么不能只靠 `JoinHandle::abort()`：中止是**异步**的，循环里"发一次、
/// 再睡一会儿"的顺序意味着一次**已经在途**的发送不会被撤销——`stop()` 返回
/// 之后它照样会落到 `sender` 上。`stop() 之后不该再刷`因此不是 abort 能保证的
/// 语义（线上代价很小：多亮一次输入状态；但它让那条回归网变成掷骰子——
/// 2026-10-01 本机一次全量 CI 就在这里偶发红过）。
///
/// 改成显式的停止旗标：`stop()` 先置位再 abort，循环在**每次发送之前**读一次
/// 旗标，于是"停止之后不再调用 sender"成为一条确定的保证，而不是时序上的运气。
#[derive(Default)]
struct RefreshGate {
    stopped: std::sync::atomic::AtomicBool,
}

impl RefreshGate {
    fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn stop(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 发一次的注入点。生产是"走 QQ 的原始 API"，用例注入一个计数器替身——
/// 这样"它真的会反复发、停掉之后不再发"这两件事才**有网**，而不是只能靠真机看。
type InputStatusSender = std::sync::Arc<
    dyn Fn(i64) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

impl TypingIndicator {
    /// 起一个刷新器。配置关掉时返回 `None`（调用方照旧走）。
    pub(crate) fn start(
        bot: &kovi::RuntimeBot,
        user_id: i64,
        config: &ReplyPacingConfig,
    ) -> Option<Self> {
        let bot = bot.clone();
        Self::start_with(
            std::sync::Arc::new(move |user_id| {
                let bot = bot.clone();
                Box::pin(async move { send_input_status(&bot, user_id).await })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            }),
            user_id,
            config,
        )
    }

    fn start_with(
        sender: InputStatusSender,
        user_id: i64,
        config: &ReplyPacingConfig,
    ) -> Option<Self> {
        // 两道门都要过：整节关掉（`enabled = false`）时不该有"正在输入"——
        // 那时候连停顿都没有，亮个输入状态只会是一句假话。
        if !config.enabled() || !config.input_status() {
            return None;
        }
        let interval = Duration::from_millis(config.input_status_refresh_ms());
        let gate = std::sync::Arc::new(RefreshGate::default());
        let worker_gate = std::sync::Arc::clone(&gate);
        let task = kovi::tokio::spawn(async move {
            loop {
                // 先读闸再发：置位之后**一次都不会再发**（见 `RefreshGate` 的说明）。
                if worker_gate.is_stopped() {
                    return;
                }
                sender(user_id).await;
                kovi::tokio::time::sleep(interval).await;
            }
        });
        Some(Self {
            task: Some(task),
            gate,
        })
    }

    /// 停掉刷新（客户端那边会自己淡掉）。
    pub(crate) fn stop(self) {
        self.shutdown();
    }

    /// 置停 + 中止。`stop()` 与 `Drop` 共用同一条收尾路径，免得两处语义漂开。
    fn shutdown(&self) {
        self.gate.stop();
        if let Some(task) = self.task.as_ref() {
            task.abort();
        }
    }
}

impl Drop for TypingIndicator {
    /// 兜底：调用方提前 return 时也不会留下一个一直刷的刷新器。
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 发一次输入状态。失败只记一行 DEBUG——**投递不能因为一个装饰性的状态受影响**。
async fn send_input_status(bot: &kovi::RuntimeBot, user_id: i64) {
    use kovi::bot::runtimebot::CanSendApi;
    if let Err(error) = bot
        .send_api_return("set_input_status", input_status_params(user_id))
        .await
    {
        kovi::log::debug!("私聊输入状态发送失败（不影响本轮回复）: user_id={user_id} {error:?}");
    }
}

/// 请求参数。抽成纯函数是为了把**实测出来的协议契约**钉住：
/// `user_id` 按 NapCat 的 schema 是**字符串**（它内部再 `toString()`），
/// 值是点亮用的 [`INPUT_STATUS_TYPING`]。
#[must_use]
pub(crate) fn input_status_params(user_id: i64) -> serde_json::Value {
    serde_json::json!({
        "user_id": user_id.to_string(),
        "event_type": INPUT_STATUS_TYPING,
    })
}

/// 点亮"对方正在输入…"的那个值。实测 1 = 开始输入；客户端会自己淡掉，不需要停止值。
const INPUT_STATUS_TYPING: i64 = 1;

#[cfg(test)]
mod tests {
    use super::{INBOUND, last_inbound_chars, note_inbound, reply_pacing_target_ms};
    use crate::config::ReplyPacingConfig;
    use crate::model::interrupt::ReplyScope;
    use crate::yunxi::bot_state::BotPersonality;

    fn personality(mood: &str) -> BotPersonality {
        BotPersonality {
            current_mood: mood.to_owned(),
            mood_intensity: 5,
            energy_level: 5,
            social_confidence: 5,
            ..BotPersonality::default()
        }
    }

    /// **三段各归其位**：读的底时、读的量（按入站长度）、打字的量（按回复长度）。
    ///
    /// 标定值直接写死在断言里（不是拿配置去比自己）：这一格是**观感契约**——
    /// 它一变，用户感觉到的节奏就变了，值得让改的人停下来看一眼。
    #[test]
    fn the_pause_grows_with_both_sides_of_the_conversation() {
        let config = ReplyPacingConfig::default();
        let neutral = personality("neutral");
        // 10 字消息 + 22 字回复：0.5 + 0.04 + 0.99 ≈ 1530ms
        assert_eq!(
            reply_pacing_target_ms(&config, &neutral, Some(10), 22, 0),
            1_530
        );
        // 读的量：同样 22 字回复，入站从 10 字涨到 200 字 ⇒ 多 760ms（400ms/100 字）
        assert_eq!(
            reply_pacing_target_ms(&config, &neutral, Some(200), 22, 0),
            2_290
        );
        // 打字的量：同样入站，回复从 22 字涨到 60 字 ⇒ 多 1710ms（45ms/字）
        assert_eq!(
            reply_pacing_target_ms(&config, &neutral, Some(10), 60, 0),
            3_240
        );
        // 认不出入站长度：只少掉"读的量"，底时与打字照旧（不是整段砍掉）
        assert_eq!(
            reply_pacing_target_ms(&config, &neutral, None, 22, 0),
            1_490
        );
    }

    /// 心情真的改**手速**，而且方向是对的；夹取也要真的生效。
    #[test]
    fn mood_moves_the_typing_speed_and_the_clamp_holds() {
        let config = ReplyPacingConfig::default();
        let calm = reply_pacing_target_ms(&config, &personality("excited"), Some(10), 100, 0);
        let slow = reply_pacing_target_ms(&config, &personality("sad"), Some(10), 100, 0);
        assert!(
            calm < slow,
            "兴奋时该比低落时快（兴奋 {calm}ms vs 低落 {slow}ms）"
        );

        // 极长回复被上限截住，极短回复被下限托住。
        assert_eq!(
            reply_pacing_target_ms(&config, &personality("neutral"), Some(100_000), 10_000, 0),
            config.max_ms()
        );
        assert_eq!(
            reply_pacing_target_ms(&config, &personality("neutral"), Some(0), 0, 0),
            config.min_ms()
        );
    }

    /// 登记的是**这个作用域**刚刚那条消息：别的会话读不到，过期也读不到。
    #[test]
    fn inbound_notes_are_scoped_and_expire() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                note_inbound(ReplyScope::Group(9_001), 137).await;
                assert_eq!(
                    last_inbound_chars(ReplyScope::Group(9_001)).await,
                    Some(137)
                );
                assert_eq!(
                    last_inbound_chars(ReplyScope::Group(9_002)).await,
                    None,
                    "别的会话不许借到这条长度"
                );

                // 过期的登记＝认不出（而不是把一小时前的长度当成这一轮的读入）。
                {
                    let mut inbound = INBOUND.lock().await;
                    let note = inbound.get_mut(&ReplyScope::Group(9_001)).expect("刚记的");
                    note.at = std::time::Instant::now() - std::time::Duration::from_secs(601);
                }
                assert_eq!(last_inbound_chars(ReplyScope::Group(9_001)).await, None);
                assert!(
                    !INBOUND.lock().await.contains_key(&ReplyScope::Group(9_001)),
                    "过期的那条要被顺手清掉，不留着占位"
                );
            });
    }

    /// **关掉就是真的不等**：纯函数返回 0，而不是被下限托到 min_ms。
    ///
    /// 这一格是给人用的开关（"今天先别配速"），所以它必须是 0 而不是"小一点的停顿"。
    #[test]
    fn disabling_the_section_removes_the_pause_entirely() {
        let off = ReplyPacingConfig::testing_disabled();
        assert_eq!(
            reply_pacing_target_ms(&off, &personality("neutral"), Some(500), 60, 0),
            0
        );
        assert_eq!(
            super::inter_bubble_delay_ms(&off, 60, 0),
            0,
            "关掉配速时气泡间延迟也要是 0"
        );
    }

    /// 气泡间延迟按"这一条要打多少字"算，且夹在上下限之间。
    #[test]
    fn inter_bubble_delay_grows_with_this_bubble_and_clamps() {
        let config = ReplyPacingConfig::default();
        // 20 字 → 20 × 35 = 700ms，落在 [500, 4000] 中间。
        assert_eq!(super::inter_bubble_delay_ms(&config, 20, 0), 700);
        // 10 字 → 350ms，被下限 500 托住。
        assert_eq!(super::inter_bubble_delay_ms(&config, 10, 0), 500);
        // 200 字 → 7000ms，被上限 4000 截住。
        assert_eq!(super::inter_bubble_delay_ms(&config, 200, 0), 4_000);
        // 抖动真的参与：同样 20 字，+200ms 抖动落到 900。
        assert_eq!(super::inter_bubble_delay_ms(&config, 20, 200), 900);
        // 抖动也不会把结果推出上下限。
        assert_eq!(super::inter_bubble_delay_ms(&config, 10, -10_000), 500);
        assert_eq!(super::inter_bubble_delay_ms(&config, 200, 10_000), 4_000);
    }

    /// "刚发过一条气泡"的登记按作用域隔离、过期即失效，新一轮入站要清掉。
    #[test]
    fn bubble_sent_registry_is_scoped_expires_and_clears() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                use super::{clear_bubble_sent, note_bubble_sent, recent_bubble_sent};
                assert!(!recent_bubble_sent(ReplyScope::Private(9_101)).await);
                note_bubble_sent(ReplyScope::Private(9_101)).await;
                assert!(recent_bubble_sent(ReplyScope::Private(9_101)).await);
                // 别的会话不许借到这条登记。
                assert!(!recent_bubble_sent(ReplyScope::Private(9_102)).await);
                // 新一轮入站清掉它：下一条该被当成第一条。
                clear_bubble_sent(ReplyScope::Private(9_101)).await;
                assert!(!recent_bubble_sent(ReplyScope::Private(9_101)).await);
            });
    }

    /// **协议契约**：点亮的那个值、以及 `user_id` 是字符串。
    ///
    /// 这两个字段是 2026-09-26 用探针直连 NapCat 实测出来的（`event_type = 1` 亮、
    /// 客户端自己淡）。写成断言是为了让"哪天顺手改成数字/改成别的值"必须面对它。
    #[test]
    fn the_input_status_request_keeps_the_measured_wire_shape() {
        let params = super::input_status_params(30_5240_5886);
        assert_eq!(params["user_id"], "3052405886", "NapCat 的 schema 要字符串");
        assert_eq!(params["event_type"], 1, "1 = 点亮；实测没有「停止」这一步");
        assert!(params["user_id"].is_string(), "别改成数字");
    }

    /// **刷新器真的在刷，而且停得掉。**
    ///
    /// 判据用注入的替身数次数（不连 QQ）：起一个 20ms 间隔的刷新器 → 睡 90ms
    /// ⇒ 至少响了 3 次；`stop()` 之后再睡 90ms ⇒ 次数不再增长。
    ///
    /// 变异：把 `stop` 里的 `abort` 去掉、或把任务写成只发一次，这条就红。
    #[test]
    fn the_typing_refresher_repeats_and_stops() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_for_sender = Arc::clone(&counter);
        let sender: super::InputStatusSender = Arc::new(move |_user_id| {
            let counter = Arc::clone(&counter_for_sender);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
            })
        });
        let config = ReplyPacingConfig::testing_typing_refresh();
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let indicator =
                    super::TypingIndicator::start_with(Arc::clone(&sender), 3052405886, &config)
                        .expect("配置开着就该起刷新器");
                kovi::tokio::time::sleep(std::time::Duration::from_millis(90)).await;
                let while_running = counter.load(Ordering::SeqCst);
                assert!(
                    while_running >= 3,
                    "90ms / 20ms 至少该刷 3 次，实际 {while_running} 次"
                );
                indicator.stop();
                kovi::tokio::time::sleep(std::time::Duration::from_millis(90)).await;
                assert_eq!(
                    counter.load(Ordering::SeqCst),
                    while_running,
                    "stop() 之后不该再刷"
                );
            });
    }

    /// **两道"关"都要真的关掉它**：整节关掉（`enabled = false`）、以及只关输入状态。
    #[test]
    fn the_typing_refresher_is_not_started_when_disabled() {
        use std::sync::Arc;
        let sender: super::InputStatusSender = Arc::new(|_user_id| Box::pin(async {}));
        assert!(
            super::TypingIndicator::start_with(
                Arc::clone(&sender),
                3052405886,
                &ReplyPacingConfig::testing_disabled(),
            )
            .is_none(),
            "整节关掉时不该有「正在输入」——那时连停顿都没有，亮着就是假话"
        );
        assert!(
            super::TypingIndicator::start_with(
                sender,
                3052405886,
                &ReplyPacingConfig::testing_short_pause(),
            )
            .is_none(),
            "只关 input_status 也不该起"
        );
    }

    /// **等待是真的等**：不是"算了一个数就返回"。
    ///
    /// 判据写成"实际耗时 ≥ 它自己报出来的毫秒数"（不是拿配置去比自己）：
    /// 把 `sleep` 去掉、或者把返回值写成常量，这条就红。
    #[test]
    fn the_pause_is_actually_awaited() {
        let config = ReplyPacingConfig::testing_short_pause();
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let started = std::time::Instant::now();
                let waited =
                    super::pace_first_bubble(&config, ReplyScope::Group(9_003), 5, Some(5), "test")
                        .await;
                let elapsed = started.elapsed();
                assert!(
                    waited >= config.min_ms(),
                    "报出来的等待时间不该小于下限：{waited}ms"
                );
                assert!(
                    elapsed >= std::time::Duration::from_millis(waited),
                    "说等 {waited}ms，实际只花了 {elapsed:?}——sleep 没了"
                );
            });
    }
}
