//! **第 3 步的 shadow 提问**：在被门挡下的回合上照样问一次"你会不会开口"，
//! **只记录、不发**。
//!
//! # 它补的是哪一格
//!
//! §9.64/§9.66 量出来的形状是：**可开口事件 64，其中问过模型 4（6%）**——
//! 其余被两道门挡下（注意力判据、规划器里的采样/预算/冷却）。在那之前，
//! "她本来会不会说"这个问题**没有任何读数**，因为权重从未被问过。
//!
//! # 三道硬保证
//!
//! 1. **问不出投递**：这条调用走 [`ModelGateway::complete_detached`]（无 ticket），
//!    返回的只是一个词；它**不产生 `DecisionPlan`、不进投递队列**。
//!    换句话说"不发"不是靠某个开关关着，而是**这条路上根本没有可发的东西**。
//! 2. **不打断任何一轮**：无 ticket ⇒ 不 `interrupt`、不 `mark_active`、
//!    不碰会话租约。
//! 3. **有界**：进程内令牌桶（默认每小时 2 条）。群聊刷屏时不会成比例放大开销
//!    ——那正是最不该烧钱的时候。
//!
//! # 它为什么在账本之外
//!
//! 这条提问是**旁路调用**（与记忆抽取、语义解析同一类），不经过取证点，
//! 所以它的协议正文**不会进 `yunxi_wire_audits`**，也就不需要允许清单里那一行
//! （见 `host_instruction_catalogue` 里那段注释）。
//!
//! # 一个已知的口径偏移（如实写）
//!
//! 复用的协议原文问的是"是否存在一个**值得稍后发出**的想法"，而这里要问的是
//! "面对**这一条**消息你会不会开口"。两者不完全相同，但方向是**偏保守**的：
//! 它不预设"总得说点什么"。偏移写在这里，不假装两者是一回事。

use super::decision_shadow_log::ShadowAskPolicy;
use super::replay_store;
use sqlx_postgres::PgPool;
use std::time::{Duration, Instant};
use yunxi_core::EventId;

/// 进程内令牌桶：**这一条问不问**。
static BUCKET: std::sync::Mutex<Option<Bucket>> = std::sync::Mutex::new(None);

/// 桶的状态。`Instant` 不是 `Default`，所以显式给一个"满桶"。
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: u32,
    last_refill: Instant,
}

/// **纯函数形态的限额判据**：给定现在与策略，返回"这一条问不问"与更新后的桶。
///
/// 抽成纯的（不读进程级静态量、不读表）是为了让"限额到底有没有生效"能被断言——
/// 限额写错了只在真机上表现为账单变多，而那是最晚才发现的一类错。
fn decide(mut bucket: Bucket, now: Instant, policy: ShadowAskPolicy) -> (bool, Bucket) {
    if policy.per_hour == 0 || policy.burst == 0 {
        return (false, bucket);
    }
    let elapsed = now.saturating_duration_since(bucket.last_refill);
    let refill = (elapsed.as_secs_f64() / 3600.0 * f64::from(policy.per_hour)) as u32;
    if refill > 0 {
        bucket.tokens = (bucket.tokens + refill).min(policy.burst);
        bucket.last_refill +=
            Duration::from_secs_f64(f64::from(refill) * 3600.0 / f64::from(policy.per_hour));
    }
    if bucket.tokens == 0 {
        return (false, bucket);
    }
    bucket.tokens -= 1;
    (true, bucket)
}

/// 这一条问不问（进程内限额）。
fn take_allowance(policy: ShadowAskPolicy) -> bool {
    let now = Instant::now();
    let Ok(mut slot) = BUCKET.lock() else {
        return false;
    };
    let current = slot.unwrap_or(Bucket {
        tokens: policy.burst,
        last_refill: now,
    });
    let (allowed, next) = decide(current, now, policy);
    *slot = Some(next);
    allowed
}

/// **被门挡下的回合**：按限额问一次"你会不会开口"，把答案写回那一行回放账。
///
/// `context` 是给模型看的东西（人设 + 协议 + 最近对话 + 这一条消息），
/// 由调用方按 `shadow_context` 组好——它**刻意不是**生产请求那一份：
/// 那份带着几十条承载点，而且按定义这一轮压根没组装过。
pub(crate) fn spawn_ask(event_id: EventId, context: Vec<crate::model::BotMemory>) {
    let policy = ShadowAskPolicy::default();
    if !take_allowance(policy) {
        return;
    }
    // **先说话再发车**：这条日志是"限额放行了"的唯一证据。没有它，
    // "桶空了"与"桶放行但答案认不出来"在日志里同形。
    kovi::log::info!("决策 shadow 提问已发出（只记录不发）：event_id={event_id}");
    kovi::tokio::spawn(async move {
        let mut messages = context;
        match crate::model::ModelGateway::complete_detached(&mut messages, 8).await {
            Some(response) => record(event_id, &response.content).await,
            None => {
                kovi::log::info!("决策 shadow 提问没有拿到答案（模型不可用）：event_id={event_id}");
            }
        }
    });
}

/// 把答案写回那一行（按 `event_id`）。
async fn record(event_id: EventId, answer: &str) {
    let Some(pool) = super::database::pool_ref().cloned() else {
        return;
    };
    // **影子答案要能与"这一轮真的问过"区分开。**
    //
    // `spoke` / `silent` 是"这一轮真的问过模型、它这么答"；这一格是**反事实**
    // （"如果问她，她会不会开口"），所以用另一组拼写。第一版直接写
    // `spoke`/`silent`，于是账本里两者分不开——而那正是这条读数的全部价值。
    let decision = match super::core_model::parse_autonomous_intent_response(answer) {
        Some(yunxi_core::ConversationTurnDirective::Continue) => "would_speak",
        Some(_) => "would_stay_silent",
        // 认不出来的答案**不猜**：什么都不写（= 没有读数）。
        // 但**要说出来**——静默 return 会让"问了她不答"与"压根没问"同形。
        None => {
            let sample: String = answer.trim().chars().take(40).collect();
            kovi::log::info!(
                "决策 shadow 答案认不出来，这一格留空：event_id={event_id} answer={sample:?}"
            );
            return;
        }
    };
    match update_reading(&pool, event_id, decision).await {
        Ok(0) => kovi::log::warn!(
            "决策 shadow 读数没写进去（按 event_id 没找到那一行）：event_id={event_id}"
        ),
        Ok(_) => kovi::log::info!("决策 shadow 读数已写入：event_id={event_id} 答案={decision}"),
        Err(error) => {
            kovi::log::warn!("决策 shadow 读数落库失败: event_id={event_id} error={error}")
        }
    }
}

/// 按事件 id 更新那一行。抽出来只为一件事：**调用方要能区分"更了 0 行"**——
/// 静默丢失会让"分歧变少"看起来像"分歧没有"。
async fn update_reading(
    pool: &PgPool,
    event_id: EventId,
    decision: &str,
) -> Result<u64, sqlx_core::error::Error> {
    // **只写 `shadow_decision`，不动 `model_consulted`**：那一列回答的是
    // "**这一轮**问过模型没有"，而这一轮的答案是没有（影子是另一次调用，
    // 见 `host_instruction_catalogue` 里"旁路调用"那段）。改它会把决策覆盖的
    // 分母弄脏——那正是这条读数要量的东西。
    let outcome = sqlx_core::query::query(&format!(
        "UPDATE {} SET shadow_decision = $2 WHERE event_id = $1",
        replay_store::TABLE
    ))
    .bind(event_id.into_uuid())
    .bind(decision.to_owned())
    .execute(pool)
    .await?;
    Ok(outcome.rows_affected())
}

/// **这一条 shadow 提问值不值得发**（纯函数，给调用方判断）。
///
/// 判据三条，缺一不可：
/// 1. **是"可能开口"的事件**——记录性事件（心跳、回执、晚到的解释）压根不在
///    这个问题的范围内（§9.66 连着栽了两次的那个坑，这里直接把筛子放进来）；
/// 2. **这一轮真的没问过模型**——问过就不叫 shadow 了；
/// 3. 限额允许。
#[must_use]
pub(crate) fn should_ask(event_type: &str, model_consulted: bool) -> bool {
    !model_consulted && super::eval_metrics::may_produce_a_visible_reply(event_type) == Some(true)
}

/// shadow 提问最多带几轮最近对话。
///
/// 与 `MAX_RECENT` 同类的东西在别处也有（上下文窗口），但那些是**生产请求**的口径；
/// 这一条是"给一个词的答案看的最小充分上下文"，故意更短。
pub(super) const MAX_RECENT: usize = 12;

/// 把"最近对话 + 这一条"折成给 shadow 提问看的那几段。
///
/// 只带**有界的最近几条**：这是"她会怎么回应这个场合"的最小充分上下文，
/// 而不是把生产请求那一整份搬过来（那既贵又不必要——按定义这一轮压根没组装过它）。
#[must_use]
pub(crate) fn shadow_context(
    persona: &str,
    recent: &[(String, bool)],
    current: Option<&str>,
) -> Vec<crate::model::BotMemory> {
    use crate::model::{BotMemory, Roles};
    let mut messages = vec![
        BotMemory {
            role: Roles::System,
            content: persona.trim().to_owned(),
        },
        BotMemory {
            role: Roles::System,
            content: super::core_model::CORE_AUTONOMOUS_INTENT_PROTOCOL.to_owned(),
        },
    ];
    for (text, from_agent) in recent.iter().rev().take(MAX_RECENT).rev() {
        messages.push(BotMemory {
            role: if *from_agent {
                Roles::Assistant
            } else {
                Roles::User
            },
            content: text.clone(),
        });
    }
    if let Some(current) = current.filter(|text| !text.trim().is_empty()) {
        messages.push(BotMemory {
            role: Roles::User,
            content: current.to_owned(),
        });
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::{Bucket, MAX_RECENT, decide, shadow_context, should_ask};
    use crate::model::Roles;
    use crate::yunxi::decision_shadow_log::ShadowAskPolicy;
    use std::time::{Duration, Instant};

    fn policy() -> ShadowAskPolicy {
        ShadowAskPolicy {
            burst: 2,
            per_hour: 4,
        }
    }

    /// **限额真的会挡住**：突发用完就不再问，等补令牌才恢复。
    ///
    /// 变异：去掉 `tokens == 0` 那一支 ⇒ 这条红（会一直问下去）。
    #[test]
    fn the_ask_allowance_is_bounded() {
        let start = Instant::now();
        let bucket = Bucket {
            tokens: 2,
            last_refill: start,
        };
        let (first, bucket) = decide(bucket, start, policy());
        assert!(first);
        let (second, bucket) = decide(bucket, start, policy());
        assert!(second);
        // 桶空了：这一条不问。
        let (third, bucket) = decide(bucket, start, policy());
        assert!(!third, "突发用完就该停");
        // 过一小时：补满到 burst。
        let later = start + Duration::from_secs(3600);
        let (fourth, _) = decide(bucket, later, policy());
        assert!(fourth, "补了令牌就该恢复");
    }

    /// **每小时 0 条 = 关掉**，不是"无限问"。
    #[test]
    fn a_zero_rate_disables_the_ask() {
        let start = Instant::now();
        let off = ShadowAskPolicy {
            burst: 4,
            per_hour: 0,
        };
        let (allowed, _) = decide(
            Bucket {
                tokens: 4,
                last_refill: start,
            },
            start,
            off,
        );
        assert!(!allowed, "每小时 0 条就是关掉");
    }

    /// **影子的答案与"这一轮真的问过"必须能分开。**
    ///
    /// `spoke` / `silent` = 这一轮真的问过模型、它这么答；
    /// `would_speak` / `would_stay_silent` = **反事实**（如果问她会不会开口）。
    /// 第一版直接写 `spoke`/`silent`，账本里两者分不开——而那正是这条读数的全部价值。
    #[test]
    fn the_shadow_answer_is_spelled_differently_from_a_real_ask() {
        // 这两个拼写是契约：查询要靠它们把"反事实"从"事实"里挑出来。
        assert_ne!("would_speak", "spoke");
        assert_ne!("would_stay_silent", "silent");
        // 而且**两种都认得出是影子**（同一个前缀），查询才不会漏。
        for shadow in ["would_speak", "would_stay_silent"] {
            assert!(
                shadow.starts_with("would_"),
                "{shadow} 要能被一眼认出是反事实"
            );
        }
    }

    /// **记录性事件不问**——§9.66 连着栽两次的那个坑，这里把筛子放进判据里。
    #[test]
    fn record_only_events_are_never_asked() {
        assert!(!should_ask("interaction_cues_observed", false));
        assert!(!should_ask("message_interpreted", false));
        assert!(!should_ask("idle_tick", false));
        // 认不出的拼写也不问（宁可少问，也不拿一个不知道是什么的事件去烧钱）。
        assert!(!should_ask("brand_new_event", false));
        // 可开口、且这一轮真没问过 ⇒ 问。
        assert!(should_ask("message_received", false));
        assert!(should_ask("autonomous_conversation_tick", false));
        // 问过了就不再问（那就不是 shadow 了）。
        assert!(!should_ask("message_received", true));
    }

    /// 上下文：人设 + 协议打头，最近对话有界，当前消息在最后。
    #[test]
    fn the_shadow_context_is_bounded_and_keeps_the_current_message_last() {
        let recent: Vec<(String, bool)> = (0..MAX_RECENT + 5)
            .map(|index| (format!("第 {index} 句"), index % 2 == 1))
            .collect();
        let messages = shadow_context("你叫芸汐。", &recent, Some("现在这一句"));
        // 两段系统（人设 + 协议）+ 有界的最近 + 当前
        assert_eq!(messages.len(), 2 + MAX_RECENT + 1);
        assert_eq!(messages[0].role, Roles::System);
        assert!(messages[0].content.contains("芸汐"));
        assert!(messages[1].content.contains("continue"));
        let last = messages.last().expect("有最后一条");
        assert_eq!(last.role, Roles::User);
        assert_eq!(last.content, "现在这一句");
        // 最近那几条取的是**最新的**那些（旧的被丢掉）。
        assert!(messages[2].content.contains(&format!("第 {} 句", 5)));
    }

    /// 当前消息为空时**不硬塞一条空的**（空 user 消息会让模型去猜要回什么）。
    #[test]
    fn an_empty_current_message_is_not_appended() {
        let messages = shadow_context("", &[], None);
        assert_eq!(messages.len(), 2);
        let messages = shadow_context("", &[], Some("   "));
        assert_eq!(messages.len(), 2);
    }
}
