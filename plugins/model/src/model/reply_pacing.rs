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
