//! # 主动聊天模块
//!
//! 宿主这一侧的主动链路，只有三件事：
//!
//! - **挑人**：谁最近有动静、关系够不够近（候选来自 Core 的作用域投影）；
//! - **取齐读数**：关系等级、记忆锚点、闲了多久、社会电量、系统负载，加上宿主
//!   自己那本限频账（全局冷却 / 当日上限 / 目标冷却 / 好奇子配额）；
//! - **记账与观测**：真的开口之后回填宿主那本账、落一条 `proactive` 记忆、
//!   记指标。
//!
//! **判定不在这里。** 主动开口"要不要说、说什么"发生在 Core 的回合里（私聊那条
//! 提交一条带读数的 tick，见 `docs/proactive-into-expression-plan.md` §2），宿主
//! 只决定"这一轮要不要去问、问谁"——那是它独有的事实：谁最近有动静、它自己的账本
//! 许不许。
//!
//! 群聊那条（[`ProactiveChatManager::initiate_group_chat`]）同样是"问 Core"：它提交的
//! 是一条**会话作用域**的 tick，读数里没有落点人（几条读数都是这个场合的公共事实），
//! 措辞由规划器给。三个开口入口——私聊找人、会话续聊、群里起话头——因此共用同一个
//! 判定点。

use crate::group_access;
use crate::yunxi;
use crate::yunxi::autonomous::AutonomousTickReadings;
use crate::yunxi::bridge::CoreBridge;
use crate::yunxi::peer_context::{
    ACTIVITY_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_3, PeerContext, PeerTarget,
    TRUST_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_2,
};
use anyhow::Result;
use chrono::{Local, Utc};
use kovi::tokio::time::sleep;
use rand::RngExt;
use rand::prelude::IndexedRandom;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use yunxi_core::{
    BehavioralItemId, ConversationId, ConversationKind, ConversationTurnDirective, EventId,
    MemoryStore, PersonId,
};

const MAX_WAKE_REQUESTS_PER_TICK: usize = 4;

/// 解析群会话对应的 QQ 群号；身份映射缺失/数据库失败时返回 None（调用方
/// 必须按"未知"处理，而不是当作未禁言）。
/// 从身份库返回的行里挑出 QQ 群号。
///
/// **2026-10-02 线上事故**：这里原本是 `external_id.parse::<i64>()`，而身份库存的
/// 群键带前缀（`group:641996763`，见 `yunxi::qq::group`），`parse` 必然失败。
/// 后果是每一次群聊自主开口都在取读数这一步被判成 `group_id_unresolved` 跳过——
/// 12 小时 29 次尝试、**0 次开口**，整条主动通道在生产上从未生效过。
///
/// 错误的来源是照抄了私聊那条：人的外部键确实是裸整数（`qq::person`），群的不是。
/// 两者格式不同，所以这里必须走群自己的解析器。
///
/// 拆成纯函数是**为了能被测到**：解析与"只认 Group"这个筛选条件合起来才是缺陷
/// 所在，而它们跟数据库无关；留在 `async` 里就只能靠真库用例去盖，那正是它当初
/// 漏网的原因。
fn group_id_from_external_rows(
    rows: impl IntoIterator<Item = (String, ConversationKind)>,
) -> Option<i64> {
    rows.into_iter().find_map(|(external_id, kind)| {
        (kind == ConversationKind::Group)
            .then(|| crate::yunxi::qq::group_id_from_external(&external_id))
            .flatten()
    })
}

async fn proactive_group_id(conversation_id: ConversationId) -> Option<i64> {
    let store = crate::yunxi::identity_store()?;
    let rows = store
        .qq_external_conversations_for_id(conversation_id)
        .await
        .ok()?;
    group_id_from_external_rows(rows)
}

/// 由 Core 的人拿 QQ 号。
///
/// 主动读数那条路只有 QQ 号入口（`PeerContext` 的关系、互动与记忆锚点都按宿主编号
/// 取），而 tick 那条路手上是 `PersonId`。一个人映射到**恰好一个** QQ 号时才算数：
/// 零个（还没建立外部身份）或多个（换过号、无法判定送给哪个）都返回 `None`——
/// 这正是 `qq_external_identity_for_delivery` 的 `LIMIT 2` 判据。
async fn qq_user_id_for_person(person_id: PersonId) -> Option<i64> {
    let store = crate::yunxi::identity_store()?;
    store
        .qq_external_identity_for_delivery(person_id)
        .await
        .ok()??
        .parse::<i64>()
        .ok()
}

pub(crate) mod calm;
mod observation;
mod speak_gate;
pub mod startup;

/// 一次已经提交给 Core、还没有回音的主动接触。
///
/// 为什么需要它：**投递由 Core 做**，而宿主那本账（全局冷却、目标冷却、当日上限、
/// 动机子配额）与那条 `proactive` 记忆必须按"真的投出去了"来回填——那是并进回合
/// 之前就在的语义。事件 id 是两次之间的唯一关联：提交时登记，回合结束时结算。
struct PendingReachOut {
    /// 这次开口落在哪：私聊的某个人，或者某个群。
    landing: ReachOutLanding,
    /// 对人说的那条：Core 那个人的身份（结算时对拍用）；群聊那条为 `None`。
    person_id: Option<PersonId>,
    /// 主人那条专用的决策键；其余为 `None`。
    decision_key: Option<String>,
    /// 她因为哪个念头开的口（投递成功后标记"用过了"）。
    mind_reference: Option<yunxi::MindProactiveReference>,
    /// Due own-reply promise this reach-out is honoring, if any.
    promise_id: Option<BehavioralItemId>,
    /// Due open thread this reach-out is honoring, if any.
    thread_id: Option<BehavioralItemId>,
    /// Due episode anniversary / callback this reach-out is honoring, if any.
    episode_id: Option<BehavioralItemId>,
}

/// 一次主动开口的落点（宿主侧编号：QQ 号或群号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReachOutLanding {
    Private(i64),
    Group(i64),
}

impl ReachOutLanding {
    /// 限频账本的作用域（与 `target_state_key` 的 `scope` 同一个词）。
    const fn scope(self) -> &'static str {
        match self {
            Self::Private(_) => "private",
            Self::Group(_) => "group",
        }
    }

    const fn subject_id(self) -> i64 {
        match self {
            Self::Private(id) | Self::Group(id) => id,
        }
    }

    /// 观测与日志用的目标标识。
    fn target(self) -> String {
        format!("{}:{}", self.scope(), self.subject_id())
    }
}

/// 还没有回音的主动接触，按事件 id 索引。
///
/// 有界：主动开口是低频的，而一个永远收不到回音的登记（Core 拒收、进程杀掉）
/// 不该无限攒着——到上限就丢一条（`HashMap` 的迭代顺序不保证稳定，所以丢的是
/// "任意一条"而不是"最老的"；代价只是那一次不记账，而它的冷却本来也没发生）。
static PENDING_REACH_OUTS: LazyLock<Mutex<HashMap<EventId, PendingReachOut>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 登记的条数上限。远大于"同时可能在飞"的主动接触数量。
const MAX_PENDING_REACH_OUTS: usize = 64;

/// **读数取不到就跳过这一轮，并按瞬时故障退避重试。**
///
/// 为什么不发一件空读数的 tick：见 `ProactiveChatManager::run_autonomous_conversation_tick`
/// 里那段说明——Core 拿到空读数会绕过表达闸门。
///
/// 这里**不能**用 `finish_claim_token(... Wait)`：那会把本轮写成"已经决定等待"，
/// 群聊因此吃掉本波的唯一开口机会（`ambient_opening_spent` 要等 90 秒后的新一波
/// 才清），私聊还会把模型已经选好的 `Continue` 永久改成 `Wait`。读数缺失是身份映射 /
/// 记忆查询 / 投影的**瞬时**故障，所以走与提交失败相同的 `retry_claim_token`：
/// 释放租约、退避、下一次调度再取读数；连续失败则挂起，直到新的入站重新激活会话。
///
/// 放在模块层而不是 `impl` 上，是因为它**不用 `self`**；这样它对测试直接可见，
/// "跳过之后这一波还能不能再认领"才有一条真能失败的用例（见 `mod tests`）。
fn skip_unjudgeable_tick(claim: &yunxi::autonomous::AutonomousConversationClaim, reason: &str) {
    kovi::log::info!(
        "Yunxi autonomous conversation tick skipped without readings: conversation_id={} kind={:?} reason={reason}",
        claim.conversation_id,
        claim.conversation_kind,
    );
    yunxi::autonomous::retry_claim_token(claim.conversation_id, claim.token);
}

fn remember_pending_reach_out(event_id: EventId, pending: PendingReachOut) {
    let Ok(mut pending_map) = PENDING_REACH_OUTS.lock() else {
        return;
    };
    while pending_map.len() >= MAX_PENDING_REACH_OUTS {
        let Some(oldest) = pending_map.keys().next().copied() else {
            break;
        };
        pending_map.remove(&oldest);
    }
    pending_map.insert(event_id, pending);
}

fn take_pending_reach_out(event_id: EventId) -> Option<PendingReachOut> {
    PENDING_REACH_OUTS.lock().ok()?.remove(&event_id)
}

/// 记一次主动决策和/或成功发送（全局冷却、每日上限、目标冷却的唯一写入口）。
///
/// 它是自由函数而不是方法：写它的有两条路——提交时记"刚决策过"（管理器的循环里），
/// 以及投递成真之后记"刚发过"（[`settle_reach_out_turn`]，在回合结束的回调上）。
async fn record_proactive_event(
    decision_key: Option<&str>,
    sent_keys: &[String],
    occurred_at: chrono::DateTime<Local>,
) -> Result<()> {
    let Some(store) = yunxi::proactive_state_store() else {
        anyhow::bail!("Yunxi proactive state store 尚未初始化，拒绝在没有限频账本时主动开口");
    };
    let decision = decision_key
        .map(|key| {
            yunxi::proactive_state_store::decode_state_key(key)
                .ok_or_else(|| anyhow::anyhow!("无法解析主动状态键: {key}"))
        })
        .transpose()?;
    let mut sent = Vec::with_capacity(sent_keys.len());
    for key in sent_keys {
        sent.push(
            yunxi::proactive_state_store::decode_state_key(key)
                .ok_or_else(|| anyhow::anyhow!("无法解析主动状态键: {key}"))?,
        );
    }
    store.record(decision.as_ref(), &sent, occurred_at).await?;
    Ok(())
}

/// **一次主动开口的结算**（Core 的回合把它交回来）。
///
/// 判据分两种落点，因为两件事本来就不同：
///
/// - **对人说的**（私聊主动接触）：Core 报回来一条真的投出去的接触，`Delivered` 与
///   "结果不明"**都算试过了**——后者不吃冷却就会被立刻重放，对方收到两条；但只有
///   送达才落记忆。
/// - **对会话说的一条**（群聊起话头）：它是**这一轮的产出**，所以看"这一轮真的说出去
///   了吗"（`TurnReport::delivered_replies`）。
///
/// 沉默的一轮**不吃冷却也不吃配额**，这与并进回合之前逐字相同。
pub(crate) async fn settle_reach_out_turn(
    event_id: EventId,
    outcome: Option<&yunxi_core::InitiativeTurnOutcome>,
    delivered_replies: &[String],
) {
    let Some(pending) = take_pending_reach_out(event_id) else {
        return;
    };
    let landing = pending.landing;
    let Some((delivery, motive)) = reach_out_delivery(&pending, outcome, delivered_replies) else {
        return;
    };
    let target = landing.target();
    // **两种"试过了"都吃掉冷却与配额**：结果不明的那一次如果放过去，下一次检查会立刻
    // 再来一次，对方可能收到两条。所以账先记，再分"要不要留下痕迹"。
    let target_key = target_state_key(landing.scope(), landing.subject_id());
    let keys = match motive {
        Some(motive) => sent_state_keys(target_key, motive),
        // 群聊那条没有动机归属：与并进回合之前一样只记全局与目标两笔。
        None => vec![GLOBAL_PROACTIVE_STATE_KEY.to_string(), target_key],
    };
    if let Err(error) =
        record_proactive_event(pending.decision_key.as_deref(), &keys, Local::now()).await
    {
        kovi::log::warn!("Yunxi proactive state update failed after a reach-out: {error}");
    }
    let ReachOutDelivery::Delivered(line) = delivery else {
        return;
    };
    crate::proactive_reception::note_reach_out(&target);
    if let Some(motive) = motive {
        ProactiveOutcome::Spoke(motive).record(&target);
    }
    if let Some(reference) = pending.mind_reference {
        yunxi::mark_mind_proactive_used(reference);
    }
    if let Some(promise_id) = pending.promise_id {
        crate::own_promise::mark_followup_delivered(promise_id);
    }
    if let Some(thread_id) = pending.thread_id {
        crate::open_thread::mark_followup_delivered(thread_id);
    }
    if let Some(episode_id) = pending.episode_id {
        crate::episode::mark_followup_delivered(episode_id);
    }
    let Some(context) = PeerContext::from_runtime() else {
        return;
    };
    match (landing, line) {
        // 群聊那条：她自己起的话头，没有动机可归属（观测只按动机分私聊那条）。
        (ReachOutLanding::Group(group_id), Some(line)) => {
            if let Err(error) = context
                .append_proactive_line(PeerTarget::Group(group_id), &line, PROACTIVE_IMPORTANCE)
                .await
            {
                kovi::log::warn!("Yunxi proactive memory line failed: {error}");
            }
        }
        (ReachOutLanding::Private(user_id), Some(line)) => {
            // 主动开口留下的记忆：**低重要度 + `proactive` 标签**。标签是关键——她自己
            // 说过的话不是"新事实"，不能再被拿来当下一轮开口的理由（见 `is_grounded_memory`）。
            if let Err(error) = context
                .append_proactive_line(
                    PeerTarget::User(user_id),
                    &format!("主动关心: {line}"),
                    PROACTIVE_IMPORTANCE,
                )
                .await
            {
                kovi::log::warn!("Yunxi proactive memory line failed: {error}");
            }
        }
        (_, None) => {}
    }
}

/// **这次开口算不算"试过了"**，两种落点的判据不同（结算唯一的分叉处）。
///
/// 抽成纯函数是为了能单测：判错的方向很具体——把群那条按"对人说的接触"判，它就永远
/// 记不上账（群聊那条的回报里没有 `initiative`）；把对人说的那条按"本轮产出"判，
/// 集结果不明的那次就会被立刻重放，对方收到两条。
fn reach_out_delivery(
    pending: &PendingReachOut,
    outcome: Option<&yunxi_core::InitiativeTurnOutcome>,
    delivered_replies: &[String],
) -> Option<(ReachOutDelivery, Option<yunxi_core::ProactiveMotive>)> {
    match (pending.person_id, outcome) {
        (Some(expected), Some(outcome)) => {
            if outcome.person_id != expected {
                // 登记与回报不是同一个人：宁可这一轮不记账，也不能把冷却记到别人头上。
                kovi::log::warn!(
                    "Yunxi proactive reach-out settlement skipped: reported person does not match the submission"
                );
                return None;
            }
            let delivery = if outcome.confirms_delivery() {
                ReachOutDelivery::Delivered(outcome.delivered.clone())
            } else {
                ReachOutDelivery::Indeterminate
            };
            Some((delivery, Some(outcome.motive)))
        }
        // 对人说的那条没有回报 = Core 判了沉默：这一轮什么都没发生。
        (Some(_), None) => None,
        // 对会话说的一条：看"这一轮真的说出去了吗"。
        (None, _) => delivered_replies
            .first()
            .map(|line| (ReachOutDelivery::Delivered(Some(line.clone())), None)),
    }
}

/// 一次主动开口的投递结局（结算内部用）。
enum ReachOutDelivery {
    /// 平台确实收了 → 那句话本身（群聊那条可能拿不到正文）。
    Delivered(Option<String>),
    /// 跨过了不可逆边界，但说不清收没收到。
    Indeterminate,
}

use observation::{ProactiveBlock, ProactiveGate, ProactiveOutcome};

pub(crate) const GLOBAL_PROACTIVE_STATE_KEY: &str = "proactive:global";

/// 她自己主动开口那一条记忆的重要度（Core 的 0..=100 刻度）。
///
/// 取 30 与 legacy 的相近：主动开场白是她的话，但作为"事实依据"比对方的真实发言低
/// 一档（`memory_writeback` 的普通对话是 40，沉默回合更低）。它不该压过真实对话。
/// 主动接触留下的记忆：明显低于 Core 的保护阈值，属于"该自然老去"的那一档。
const PROACTIVE_IMPORTANCE: u8 = yunxi_core::MEMORY_PROTECTED_IMPORTANCE.saturating_sub(40);

fn target_state_key(scope: &str, subject_id: i64) -> String {
    format!("proactive:{scope}:{subject_id}")
}

/// 判定一个群"现在是否有人在聊天"：在场窗口内至少有配置要求的真人消息条数。
///
/// 口径由 `[proactive] group_activity_window_secs / group_activity_min_messages`
/// 决定；主动模块与话题生成器共用这一个函数，避免两处判定漂移。
///
/// "真人消息"的判据是**她没有主动开口**（`proactive` 标签），这比 legacy 的
/// "context 不以 `proactive_` 开头"更精确：她自己发出去的话不算有人在聊天。
pub(crate) async fn group_has_live_conversation(context: &PeerContext, group_id: i64) -> bool {
    let proactive_config = crate::config::get().proactive().clone();
    let since = Local::now()
        - chrono::Duration::seconds(proactive_config.group_activity_window_secs() as i64);
    context
        .group_human_message_count(group_id, since)
        .await
        .is_ok_and(|count| {
            count as usize >= proactive_config.group_activity_min_messages() as usize
        })
}

fn main_admin_state_key(subject_id: i64) -> String {
    target_state_key("main_admin", subject_id)
}

/// "因某个动机开口"的独立配额键（`proactive:motive:<id>`）。
///
/// 与目标/主人键同形，于是复用同一个限频账本与同一套按日计数，不必新表；也不会和
/// 目标冷却的语义搅在一起——它记的是"这类理由今天用掉几次"。
fn motive_state_key(motive: yunxi_core::ProactiveMotive) -> String {
    format!("proactive:motive:{}", motive.ledger_id())
}

/// 一次成功开口要记进账本的键：全局 + 目标，**因好奇开口时再加一个动机键**。
///
/// 动机键是好奇子配额的计数来源（[`ProactiveChatManager::curiosity_quota_available`]
/// 读它）。其余动机暂时没有独立配额，就不记，免得账本里堆没人读的行。
fn sent_state_keys(target_key: String, motive: yunxi_core::ProactiveMotive) -> Vec<String> {
    let mut keys = vec![GLOBAL_PROACTIVE_STATE_KEY.to_string(), target_key];
    if motive == yunxi_core::ProactiveMotive::Curiosity {
        keys.push(motive_state_key(motive));
    }
    keys
}

async fn configured_owner_target() -> Option<i64> {
    match yunxi::canonical_owner_qq_id_authoritative().await {
        Some(route) => route,
        None => crate::config::get().proactive().main_admin(),
    }
}

/// 主动聊天管理器
///
/// 负责挑人、取齐读数、记账与观测（判定不在这里，见模块文档）
pub struct ProactiveChatManager {
    /// Core 的一致性读入口（作用域解析、关系、档案、最近记忆、群活跃度）。
    context: Arc<PeerContext>,
    /// Shared Core bridge used only for best-effort idle observations.
    yunxi_bridge: Option<Arc<CoreBridge>>,
}

impl ProactiveChatManager {
    /// **它不再需要机器人句柄**：主动链路一条消息都不自己发——判定与投递都在 Core
    /// 的回合里（措辞由规划器给、投递走仲裁与宿主投递适配器）。宿主这边只剩读数与账本。
    pub(crate) fn new_with_bridge(
        context: Arc<PeerContext>,
        yunxi_bridge: Option<Arc<CoreBridge>>,
    ) -> Self {
        Self {
            context,
            yunxi_bridge,
        }
    }

    pub async fn start_proactive_chat_loop(&self) {
        let Some(_running) = calm::LoopGuard::acquire(&calm::PROACTIVE_LOOP_RUNNING) else {
            kovi::log::warn!("Yunxi proactive loop already running; duplicate start ignored");
            return;
        };
        // 服务重启后先等待一个检查周期，避免启动瞬间把重启误判成新的主动时机。
        let initial_interval = crate::config::get().proactive().check_interval_secs();
        sleep(Duration::from_secs(initial_interval)).await;
        loop {
            let proactive_config = crate::config::get().proactive().clone();
            if !proactive_config.enabled() {
                sleep(Duration::from_secs(proactive_config.check_interval_secs())).await;
                continue;
            }
            if let Some(bridge) = &self.yunxi_bridge {
                bridge.observe_idle_tick();
            }

            // 最信任用户有独立、严格限额的关心频率，不与群聊随机目标竞争。
            let main_admin_message_sent = match self.try_initiate_main_admin_chat().await {
                Ok(sent) => sent,
                Err(error) => {
                    eprintln!("Failed to initiate main-admin chat: {}", error);
                    false
                }
            };

            // Due own-promises: pick the person even if they have not been
            // recently active. Skip recent-interaction / global-quiet
            // suppression; keep daily limit, per-target cooldown, quiet
            // commitment, and night hours.
            let due_promise_sent = match self.try_follow_due_promises().await {
                Ok(sent) => sent,
                Err(error) => {
                    kovi::log::warn!("Yunxi due-promise follow-up failed: {error}");
                    false
                }
            };

            let due_thread_sent = if due_promise_sent {
                false
            } else {
                match self.try_follow_due_open_threads().await {
                    Ok(sent) => sent,
                    Err(error) => {
                        kovi::log::warn!("Yunxi due-open-thread follow-up failed: {error}");
                        false
                    }
                }
            };

            let due_episode_sent = if due_promise_sent || due_thread_sent {
                false
            } else {
                match self.try_follow_due_episodes().await {
                    Ok(sent) => sent,
                    Err(error) => {
                        kovi::log::warn!("Yunxi due-episode callback failed: {error}");
                        false
                    }
                }
            };

            // 无依据的主动才看开口骰子。峰谷闸门开着时，这一步是本地掷骰，没放行
            // 就不提交回合；关掉闸门才回到固定的 push_probability_percent。
            // 到期承诺、未闭合线索和唤醒在上面已经走完，不进 should_initiate_chat。
            if !main_admin_message_sent
                && !due_promise_sent
                && !due_thread_sent
                && !due_episode_sent
                && self.should_initiate_chat().await
                && let Err(e) = self.try_initiate_chat().await
            {
                eprintln!("Failed to initiate chat: {}", e);
            }

            // 等待一段时间再检查
            sleep(Duration::from_secs(proactive_config.check_interval_secs())).await;
        }
    }

    /// Neuro-sama 风格的自主会话心跳。它和低频随机主动消息分开运行，
    /// 只处理已经有真实对话、且最近收到过芸汐回复的会话。
    pub async fn start_autonomous_conversation_loop(&self) {
        let Some(_running) = calm::LoopGuard::acquire(&calm::AUTONOMOUS_LOOP_RUNNING) else {
            kovi::log::warn!("Yunxi autonomous loop already running; duplicate start ignored");
            return;
        };
        let initial_interval = crate::config::get()
            .proactive()
            .autonomous_conversation_check_interval_secs();
        sleep(Duration::from_secs(initial_interval)).await;
        loop {
            let proactive_config = crate::config::get().proactive().clone();
            if proactive_config.enabled() && proactive_config.autonomous_conversation_enabled() {
                self.run_autonomous_conversation_tick(&proactive_config)
                    .await;
            }
            sleep(Duration::from_secs(
                proactive_config.autonomous_conversation_check_interval_secs(),
            ))
            .await;
        }
    }

    async fn run_autonomous_conversation_tick(
        &self,
        proactive_config: &crate::config::ProactiveConfig,
    ) {
        let Some(bridge) = &self.yunxi_bridge else {
            return;
        };
        self.run_wake_requests(bridge, proactive_config).await;
        let Some(claim) =
            yunxi::autonomous::claim_due_with_context(proactive_config, chrono::Utc::now())
        else {
            // **没claim到也要说话。** 这条循环 2026-09-20 被查出"每 3 秒跑一次、
            // 开了几小时一次没触发、日志里一条痕迹都没有"——静默 `return` 是根因。
            // 现在把**状态**报出来，而且**只在状态变化时**报：3 秒一次循环，
            // 每次都打就是每小时 1200 行，那种日志等于没有。
            report_autonomous_state_change(yunxi::autonomous::registry_state_summary(
                proactive_config,
                chrono::Utc::now(),
            ));
            return;
        };
        // 群聊自主续聊与随机主动消息共用同一条"在场"要求：群里确实有人在聊天
        // 才有机会开口，但不要求她必须先回复过谁。活跃群可以在一段安静窗口后
        // 由 Core 自己判断有没有公共价值的话；没有就 Wait，不会逐条跟着群消息回。
        // 群被 #禁言、或解析不出群号（fail-open，不改变既有行为）时的处理见下。
        if claim.conversation_kind == ConversationKind::Group
            && let Some(group_id) = proactive_group_id(claim.conversation_id).await
        {
            let paused = crate::model::utils::is_group_paused(group_id).await;
            let live_conversation = if paused {
                false
            } else {
                group_has_live_conversation(&self.context, group_id).await
            };
            if !live_conversation {
                kovi::log::info!(
                    "Yunxi autonomous conversation tick skipped: conversation_id={} group={group_id} paused={paused} live_conversation={live_conversation}",
                    claim.conversation_id,
                );
                yunxi::autonomous::finish_claim_token(
                    claim.conversation_id,
                    claim.token,
                    chrono::Utc::now(),
                    false,
                    ConversationTurnDirective::Wait,
                    proactive_config,
                );
                return;
            }
        }
        // 续聊也带读数：私聊那条是那个人的读数，群聊那条是这个场合的读数。
        // 于是"没理由就不开口"对三种入口一视同仁——没有有据可依的理由时，那一轮
        // 连模型都不会被叫起来。
        //
        // **读数取不到时不开这一轮，而不是发一件空读数的 tick。** 这条是 2026-10-01
        // 实测出来的：`AutonomousTickReadings::default()` 进 Core 之后，
        // `initiative_expression_gate` 按设计直接返回 `None`（"没有可判的依据，
        // 表达闸门不参与"，见该函数文档），于是那一轮**绕过表达闸门**、只由注意闸门
        // 放行——判据全在 Core 那一侧，而 Core 此时手里什么都没有。旧宿主与群聊续聊
        // 保留 `None` 分支是为了向后兼容，但主动开口这条**新**通道没有任何理由走它：
        // 拿不到"为什么这一轮存在"，正确的动作是这一轮不存在。
        let readings = match claim.conversation_kind {
            ConversationKind::Group => {
                let Some(group_id) = proactive_group_id(claim.conversation_id).await else {
                    skip_unjudgeable_tick(&claim, "group_id_unresolved");
                    return;
                };
                let Some((_, readings)) = self.group_readings_for(group_id).await else {
                    skip_unjudgeable_tick(&claim, "group_readings_unavailable");
                    return;
                };
                readings
            }
            ConversationKind::Direct | ConversationKind::System => {
                let Some(readings) = self.tick_readings(claim.person_id).await else {
                    skip_unjudgeable_tick(&claim, "direct_readings_unavailable");
                    return;
                };
                readings
            }
        };
        match bridge
            .submit_autonomous_conversation_tick(
                claim.conversation_id,
                claim.conversation_kind,
                claim.person_id,
                claim.token,
                readings,
            )
            .await
            .map(|(_event_id, admission)| admission)
        {
            Ok(yunxi_core::Admission::Accepted) => {
                kovi::log::info!(
                    "Yunxi autonomous conversation tick admitted: conversation_id={} kind={:?} person_id={:?}",
                    claim.conversation_id,
                    claim.conversation_kind,
                    claim.person_id,
                );
            }
            Ok(admission) => {
                // A bounded low-priority queue may reject a tick while the
                // bot is busy. Keep the lifecycle retryable, but back off so
                // the 3-second scheduler cannot become a hot loop.
                yunxi::autonomous::retry_claim_token(claim.conversation_id, claim.token);
                kovi::log::debug!(
                    "Yunxi autonomous conversation tick scheduled for retry: conversation_id={} admission={admission:?}",
                    claim.conversation_id,
                );
            }
            Err(error) => {
                yunxi::autonomous::retry_claim_token(claim.conversation_id, claim.token);
                kovi::log::warn!(
                    "Yunxi autonomous conversation tick submission failed; scheduled for retry: conversation_id={} error={error}",
                    claim.conversation_id,
                );
            }
        }
    }

    async fn run_wake_requests(
        &self,
        bridge: &CoreBridge,
        proactive_config: &crate::config::ProactiveConfig,
    ) {
        for request in bridge.drain_wake_requests() {
            if !yunxi::autonomous::enqueue_wake_request(request.clone())
                && !yunxi::autonomous::retry_wake_request(request.clone())
            {
                bridge.acknowledge_wake_request(&request.dedupe_key);
            }
        }

        let requests = yunxi::autonomous::take_due_wake_requests(
            chrono::Utc::now(),
            MAX_WAKE_REQUESTS_PER_TICK,
        );
        for request in requests {
            // 唤醒穿透无依据主动的骰子，但仍受能量、冷却和当日上限约束。
            if !push_dice_allows(OutreachGround::Wake) {
                if !yunxi::autonomous::retry_wake_request(request.clone()) {
                    bridge.acknowledge_wake_request(&request.dedupe_key);
                }
                continue;
            }
            if !self.can_send_within_budget().await.is_allowed() {
                if !yunxi::autonomous::retry_wake_request(request.clone()) {
                    bridge.acknowledge_wake_request(&request.dedupe_key);
                }
                continue;
            }
            let Some(claim) = yunxi::autonomous::claim_wake_with_context(
                request.owner,
                proactive_config,
                chrono::Utc::now(),
            ) else {
                if !yunxi::autonomous::retry_wake_request(request.clone()) {
                    bridge.acknowledge_wake_request(&request.dedupe_key);
                }
                continue;
            };
            if claim.conversation_kind == ConversationKind::Group
                && let Some(group_id) = proactive_group_id(claim.conversation_id).await
            {
                let paused = crate::model::utils::is_group_paused(group_id).await;
                let live_conversation = if paused {
                    false
                } else {
                    group_has_live_conversation(&self.context, group_id).await
                };
                if !live_conversation {
                    yunxi::autonomous::release_claim_token(claim.conversation_id, claim.token);
                    if !yunxi::autonomous::retry_wake_request(request.clone()) {
                        bridge.acknowledge_wake_request(&request.dedupe_key);
                    }
                    continue;
                }
            }
            // 与自主续聊那条同一个判据：**读数取不到就不开这一轮**，不发空读数的
            // tick（空读数进 Core 会绕过表达闸门，见 `run_autonomous_conversation_tick`）。
            //
            // 这条路上"跳过"的含义与那条不同：唤醒请求是 Core 自己想出来的事，
            // 所以这里把它**放回宿主队列**（与上面 `live_conversation` 那支同一形状），
            // 而不是把念头丢掉——读数取不到是宿主这一侧的临时故障。
            let mut readings = match claim.conversation_kind {
                ConversationKind::Group => {
                    let Some(group_id) = proactive_group_id(claim.conversation_id).await else {
                        yunxi::autonomous::release_claim_token(claim.conversation_id, claim.token);
                        if !yunxi::autonomous::retry_wake_request(request.clone()) {
                            bridge.acknowledge_wake_request(&request.dedupe_key);
                        }
                        continue;
                    };
                    let Some((_, readings)) = self.group_readings_for(group_id).await else {
                        yunxi::autonomous::release_claim_token(claim.conversation_id, claim.token);
                        if !yunxi::autonomous::retry_wake_request(request.clone()) {
                            bridge.acknowledge_wake_request(&request.dedupe_key);
                        }
                        continue;
                    };
                    readings
                }
                ConversationKind::Direct | ConversationKind::System => {
                    let Some(readings) = self.tick_readings(claim.person_id).await else {
                        yunxi::autonomous::release_claim_token(claim.conversation_id, claim.token);
                        if !yunxi::autonomous::retry_wake_request(request.clone()) {
                            bridge.acknowledge_wake_request(&request.dedupe_key);
                        }
                        continue;
                    };
                    readings
                }
            };
            if !yunxi::autonomous::claim_is_current(claim.conversation_id, claim.token) {
                bridge.acknowledge_wake_request(&request.dedupe_key);
                continue;
            }
            if readings.activity.is_none() {
                readings.activity = clue_activity(request.subject.as_deref().unwrap_or(""));
            }
            match bridge
                .submit_autonomous_conversation_tick(
                    claim.conversation_id,
                    claim.conversation_kind,
                    claim.person_id,
                    claim.token,
                    readings,
                )
                .await
                .map(|(_event_id, admission)| admission)
            {
                Ok(yunxi_core::Admission::Accepted) => {
                    bridge.acknowledge_wake_request(&request.dedupe_key);
                    kovi::log::info!(
                        "Yunxi thought wake admitted: conversation_id={} kind={:?} owner={:?}",
                        claim.conversation_id,
                        claim.conversation_kind,
                        request.owner,
                    );
                }
                Ok(admission) => {
                    yunxi::autonomous::retry_claim_token(claim.conversation_id, claim.token);
                    if !yunxi::autonomous::retry_wake_request(request.clone()) {
                        bridge.acknowledge_wake_request(&request.dedupe_key);
                    }
                    kovi::log::debug!(
                        "Yunxi thought wake scheduled for retry: conversation_id={} admission={admission:?}",
                        claim.conversation_id,
                    );
                }
                Err(error) => {
                    yunxi::autonomous::retry_claim_token(claim.conversation_id, claim.token);
                    if !yunxi::autonomous::retry_wake_request(request.clone()) {
                        bridge.acknowledge_wake_request(&request.dedupe_key);
                    }
                    kovi::log::warn!(
                        "Yunxi thought wake submission failed; scheduled for retry: conversation_id={} error={error}",
                        claim.conversation_id,
                    );
                }
            }
        }
    }

    async fn should_initiate_chat(&self) -> bool {
        // 预算（精力、全局冷却、当日上限）先于骰子：配额已经用完时不再掷，
        // 也不把「没掷中」的连击往上加。
        if !self.can_send_within_budget().await.is_allowed() {
            return false;
        }
        let gate = crate::config::get().proactive().speak_gate().clone();
        if !gate.enabled() {
            return push_dice_allows(OutreachGround::Ungrounded);
        }
        // 本地闸门先于 `try_initiate_chat`。后者才会挑目标并把 tick 交进 Core，
        // 那一步才会花模型 token。没掷中、试运行、时钟不可用都停在这里。
        let decision = speak_gate::sample(&gate, calm::secs_since_latest_visible_reply());
        let admit = speak_gate::admits_proactive_model_call(&decision);
        speak_gate::record(&decision);
        admit
    }

    /// 全局预算：人设能量、全局冷却与每日上限。它与"群里是不是有人在聊天"
    /// 这类目标相关的时机判断分开，否则群聊的"在场才插话"要求会被"整体最近
    /// 很热闹就别说话"的私聊条件抵消掉。
    async fn can_send_within_budget(&self) -> ProactiveGate {
        let personality = crate::yunxi::bot_state::bot_state().await;

        // 检查基本条件
        if personality.energy_level < 5 || personality.social_confidence < 4 {
            return ProactiveGate::Blocked(ProactiveBlock::Other);
        }

        let readings = self.global_proactive_readings().await;
        if readings.cooldown_active {
            return ProactiveGate::Blocked(ProactiveBlock::Cooldown);
        }
        if readings.daily_limit_reached {
            return ProactiveGate::Blocked(ProactiveBlock::DailyLimit);
        }

        ProactiveGate::Allowed
    }

    /// **全局冷却与当日配额的读数**（只读，不改状态）。
    ///
    /// 它有两个读者，而且必须是同一份读数：
    ///
    /// 1. 宿主自己的调度闸门（[`Self::can_send_within_budget`]）——决定"这一轮要
    ///    不要去找人"；
    /// 2. **Core 的回合内判定**（`ProactiveContext`）——决定"她此刻想不想、许不许
    ///    开口"。在把读数送过去之前，那两个字段在生产里永远是 `false`，
    ///    "全局冷却 / 当日配额"这两条沉默理由因此从来没有出现过：理由丢在了
    ///    提前 return 里。
    ///
    /// 全局冷却与每日上限都读**持久化**状态（`yunxi_proactive_states`）。
    ///
    /// legacy 这里还有一条"最近有没有主动记忆"的兜底，那是升级期的兼容口径：
    /// 现在只有一个账本（迁移已把 8 行原值搬进 Core），再看记忆只会把
    /// "她刚刚发过"数两遍。
    async fn global_proactive_readings(&self) -> yunxi::proactive::HostGateReadings {
        let proactive_config = crate::config::get().proactive().clone();
        let now = Local::now();
        let cooldown_boundary =
            now - chrono::Duration::seconds(proactive_config.cooldown_secs() as i64);
        let today = now.format("%Y-%m-%d").to_string();
        let global_state = self.proactive_state(GLOBAL_PROACTIVE_STATE_KEY).await;
        yunxi::proactive::HostGateReadings {
            cooldown_active: global_state
                .as_ref()
                .and_then(|state| state.last_sent_at)
                .is_some_and(|last_sent| last_sent > cooldown_boundary),
            daily_limit_reached: global_state.as_ref().is_some_and(|state| {
                state.daily_count_for(&today) >= proactive_config.daily_limit() as u32
            }),
        }
    }

    /// 读一个主动限频状态键。
    async fn proactive_state(
        &self,
        state_key: &str,
    ) -> Option<crate::yunxi::proactive_state_store::ProactiveState> {
        let store = yunxi::proactive_state_store()?;
        let key = crate::yunxi::proactive_state_store::decode_state_key(state_key)?;
        match store.load(&key).await {
            Ok(state) => state,
            Err(error) => {
                kovi::log::warn!(
                    "读取主动限频状态失败（按无状态处理）: key={state_key} error={error}"
                );
                None
            }
        }
    }

    /// 私聊的"全局空闲"要求：最近整体互动不多时才主动找人说话。群聊不使用
    /// 这条规则——用户要的是"有人聊天时她才接话"，而不是"越安静越要找人说
    /// 话"，所以群聊改由 [`Self::group_has_live_conversation`] 判定。
    async fn global_chat_is_quiet(&self) -> bool {
        let inactivity_boundary = Local::now()
            - chrono::Duration::seconds(
                crate::config::get().proactive().inactivity_threshold_secs() as i64,
            );
        // "整体最近很热闹吗"＝全局作用域里窗口内的真人记忆条数。legacy 是在内存里
        // 数全量记忆；这里只数 `global` 作用域——私聊与群聊各自的作用域记忆不在其中，
        // 所以这个判据的语义变成"有没有跨会话的公共动静"，与"某个会话很热闹"分开。
        self.global_recent_activity_count(inactivity_boundary).await < 3
    }

    /// 全局作用域里窗口内的记忆条数（不含她自己主动发出去的）。
    async fn global_recent_activity_count(&self, since: chrono::DateTime<Local>) -> usize {
        let Some(store) = yunxi::memory_store() else {
            return 0;
        };
        let Ok(query) = yunxi_core::MemoryQuery::new(yunxi_core::MemoryScope::Global, "", 32)
        else {
            return 0;
        };
        match store.recall(&query).await {
            Ok(memories) => memories
                .into_iter()
                .filter(|memory| {
                    memory.occurred_at().with_timezone(&Local) > since
                        && !memory
                            .tags()
                            .iter()
                            .any(|tag| tag == crate::yunxi::peer_context::PROACTIVE_TAG)
                })
                .count(),
            Err(error) => {
                kovi::log::warn!("读取全局活动失败（按安静处理）: {error}");
                0
            }
        }
    }

    async fn can_send_regular_chat(&self) -> ProactiveGate {
        let budget = self.can_send_within_budget().await;
        if !budget.is_allowed() {
            return budget;
        }
        if !self.global_chat_is_quiet().await {
            // "整体最近很热闹"是压制，不是冷却也不是配额——归到 Other。
            return ProactiveGate::Blocked(ProactiveBlock::Other);
        }
        ProactiveGate::Allowed
    }

    /// 群聊主动消息的"在场"要求：窗口内至少要有这么多条真人消息。
    ///
    /// 芸汐不在冷清的群里冷不丁发消息，只在别人正在聊天时插一句。窗口与
    /// 条数由 `[proactive] group_activity_window_secs / group_activity_min_messages`
    /// 控制。
    async fn try_initiate_chat(&self) -> Result<()> {
        // 获取所有群组和用户
        let groups = self.get_active_groups().await;
        let users = self.get_active_users().await;

        // 随机选择一个目标
        let target = self.select_chat_target(groups, users).await;

        match target {
            ChatTarget::Group(group_id) => {
                self.initiate_group_chat(group_id).await?;
            }
            ChatTarget::User(user_id) => {
                self.initiate_private_chat(user_id).await?;
            }
            ChatTarget::None => {
                // 没有合适的目标，跳过这次主动聊天
            }
        }

        Ok(())
    }

    /// 把主动开口要用的**宿主侧读数**取齐（关系、记忆锚点、人设、全局闸门）。
    ///
    /// 抽出来（2026-09-18）是因为它有**两个**使用方，而此前只有私聊那条路能拿到它：
    /// - 私聊主动接触：拿到之后调 Core 的专用判定 API；
    /// - 自主会话回合：读数要**挂在 tick 事件上**送进 Core 的回合（见
    ///   `AutonomousConversationTickEvent`）。
    ///
    /// 返回 `None` 的每一种情况都是"这次不必开口"，理由各不相同，所以各自都打了日志
    /// ——**不要让"为什么不开口"只活在一个 `None` 里**。
    async fn proactive_readings_for(
        &self,
        user_id: i64,
    ) -> Result<
        Option<(
            yunxi::proactive::PrivateReachOutReadings,
            yunxi::MindProactiveSignals,
        )>,
    > {
        let Some(identity_store) = yunxi::identity_store() else {
            kovi::log::warn!("Yunxi proactive identity store is unavailable");
            return Ok(None);
        };
        let external = match yunxi::qq::person(user_id) {
            Ok(external) => external,
            Err(error) => {
                kovi::log::warn!("Yunxi proactive identity reference is invalid: {error}");
                return Ok(None);
            }
        };
        let person_id = match identity_store.resolve_identity(&external).await {
            Ok(person_id) => person_id,
            Err(error) => {
                kovi::log::warn!("Yunxi proactive identity resolution failed: {error}");
                return Ok(None);
            }
        };
        let context = Arc::clone(&self.context);
        let (last_private_interaction, _) =
            context.peer_activity(user_id).await.unwrap_or((None, 0));
        let Some(relation) = context.relation(user_id).await? else {
            // 还没建立关系行 = 她还不认识这个人，没有理由为他挑一个开口方向。
            return Ok(None);
        };
        let peer = yunxi::proactive::PeerSignals::new(relation, last_private_interaction);
        let personality = crate::yunxi::bot_state::bot_state().await;
        let memories = context
            .recent_anchors(PeerTarget::User(user_id), None, 16)
            .await?;
        let mind_signals = yunxi::mind_proactive_signals(person_id).await;
        // 情境好奇在**打分之前**就要算好：它决定"因好奇开口"这一支是否成立，而它自己
        // 来自这个人的 affect（per-person）与他名下的未解问题/好奇记录。
        let situational = yunxi::proactive::situational_curiosity(
            person_id,
            mind_signals.open_curiosity_salience,
        )
        .await;
        let readings = yunxi::proactive::project_private_reach_out(
            person_id,
            &peer,
            &personality,
            &memories,
            mind_signals.salience,
            situational,
            Local::now(),
            crate::model::utils::model_load_percent(),
            // 宿主自己的两道全局闸门：**送进判定**而不是在它之前 return，
            // 这样"为什么这一轮没开口"在 Core 那边是一个结构化理由。
            self.global_proactive_readings().await,
            yunxi::proactive::configured_tuning(),
        )?;
        Ok(Some((readings, mind_signals)))
    }

    /// 这次 tick 要挂在事件上的那份宿主读数。
    ///
    /// 与私聊主动那条**同一份投影**（[`Self::proactive_readings_for`]）：判定在 Core 的
    /// 回合里做，读数就得跟着事件走，否则 Core 手上只有路由、"这一轮为什么存在"它一无所知。
    ///
    /// 取不到读数时返回空的读数而不是失败：群聊 tick 本来就没有"单个人"这个落点，
    /// 私聊里也可能出现没有关系行、身份映射零/多个的人。**空的读数不等于"不许开口"**，
    /// 它只是"这一轮没有可判的依据"——判定那边的行为由 Core 定，这里不替它决定。
    /// 私聊那一轮的读数。**取不到就返回 `None`**，由调用方跳过这一轮。
    ///
    /// 返回 `None` 而不是空读数，理由与群聊那条同源：空读数进 Core 会绕过表达
    /// 闸门（见 `run_autonomous_conversation_tick` 的说明）。三种"取不到"都要
    /// 当成"这一轮不该开"——没有落点人、拿不到 QQ 号、读数投影失败。
    async fn tick_readings(
        &self,
        person_id: Option<PersonId>,
    ) -> Option<yunxi::autonomous::AutonomousTickReadings> {
        let person_id = person_id?;
        let user_id = qq_user_id_for_person(person_id).await?;
        let (readings, _mind_signals) = self.proactive_readings_for(user_id).await.ok()??;
        // 两条路各自解析过一次身份：**同一个人才把读数挂上去**。不一致说明映射在这两次
        // 读取之间变了（或映射本身有歧义），那种时候宁可这一轮没有读数，也不能把
        // 另一个人的关系与记忆当成他的。
        if readings.person_id != person_id {
            kovi::log::warn!(
                "Yunxi autonomous tick readings skipped: person identity changed between lookups"
            );
            return None;
        }
        Some(yunxi::autonomous::AutonomousTickReadings {
            context: Some(readings.context),
            candidate: Some(readings.candidate),
            tuning: Some(readings.tuning),
            activity: None,
        })
    }

    /// **把一次主动接触交给 Core**：读数取齐 → 带读数的人作用域 tick。
    ///
    /// 这一步不做判定，也不再自己组织措辞：Core 在回合里用这些读数判一次（要不要
    /// 开口），判"说"才轮到规划器措辞（见 `docs/proactive-into-expression-plan.md` §2）。
    /// 宿主留下的只有它独有的事实与它自己的账本。
    ///
    /// 返回 `Ok(true)` = 这一轮真的提交出去了（**不是**"她开口了"）：开口与否的结果
    /// 由回合结束时的 [`settle_reach_out_turn`] 结算。
    async fn submit_private_reach_out(
        &self,
        user_id: i64,
        decision_key: Option<String>,
    ) -> Result<bool> {
        if crate::quiet_commitment::qq_person_is_quiet(None, user_id) {
            return Ok(false);
        }
        let Some((readings, mind_signals)) = self.proactive_readings_for(user_id).await? else {
            return Ok(false);
        };
        let target = ReachOutLanding::Private(user_id).target();
        // 好奇子配额：它按**动机**分配，而动机只有投影完才知道。这一步是纯投影
        // （`project_motive` 只回答"哪条理由成立"），判定仍然在 Core 的回合里。
        if yunxi_core::proactive::project_motive(readings.candidate, readings.tuning)
            == Some(yunxi_core::ProactiveMotive::Curiosity)
            && !self.curiosity_quota_available().await
        {
            ProactiveOutcome::Blocked {
                motive: Some(yunxi_core::ProactiveMotive::Curiosity),
                reason: ProactiveBlock::CuriosityQuota,
            }
            .record(&target);
            return Ok(false);
        }
        // 这个念头还成立吗（还在、没被擦除）：不成立就不开口。以前这一步是"握着
        // 屏障跨过投递"，投递搬进 Core 之后它只判在提交这一侧——被擦除的念头不该
        // 成为这一轮的理由，而这一轮之后的事由 Core 的回合负责。
        if !yunxi::mind_proactive_reference_is_current(mind_signals.reference).await {
            kovi::log::debug!("Yunxi proactive reach-out skipped: the mind reference is gone");
            return Ok(false);
        }
        let Some(bridge) = &self.yunxi_bridge else {
            kovi::log::debug!("Yunxi proactive reach-out skipped: Core bridge is unavailable");
            return Ok(false);
        };
        let tick_readings = AutonomousTickReadings {
            context: Some(readings.context),
            candidate: Some(readings.candidate),
            tuning: Some(readings.tuning),
            activity: None,
        };
        match bridge
            .submit_private_reach_out_tick(readings.person_id, tick_readings)
            .await
        {
            Ok((event_id, _admission)) => {
                remember_pending_reach_out(
                    event_id,
                    PendingReachOut {
                        landing: ReachOutLanding::Private(user_id),
                        person_id: Some(readings.person_id),
                        decision_key,
                        mind_reference: mind_signals.reference,
                        promise_id: None,
                        thread_id: None,
                        episode_id: None,
                    },
                );
                Ok(true)
            }
            Err(error) => {
                kovi::log::warn!(
                    "Yunxi proactive reach-out submission failed: user={user_id} error={error}"
                );
                Ok(false)
            }
        }
    }

    /// 主动关心最信任用户：**问 Core** 要不要、说什么。
    ///
    /// 宿主在这里留下的只有它独有的东西：主人那条专用的冷却与决策间隔（它自己的
    /// 账本）、"这个人还是不是主人"这条授权判据，以及"这一轮要不要去问"。判定与
    /// 措辞都在 Core 的回合里（见 [`Self::submit_private_reach_out`]）。
    ///
    /// "模型生成可能久到让状态翻面，所以两道门再各判一次"那一段**跟着模型调用一起
    /// 搬走了**：宿主这边提交不再花模型调用，而 Core 手里的裁决读的就是提交时的读数
    /// 与它自己那一刻的账本——同一个判据不需要在两个地方各判一次。
    async fn try_initiate_main_admin_chat(&self) -> Result<bool> {
        let Some(main_admin) = configured_owner_target().await else {
            return Ok(false);
        };
        let gate = self.can_send_main_admin(main_admin).await;
        if let Some(reason) = gate.block() {
            // 观测：门禁跑在动机之前，被拦的这一次在现有顺序里没有动机，所以补一次
            // 只读投影（纯函数，不写状态、不发模型），否则"好奇被挡了几次"永远数不出来。
            let motive = self.projected_motive(main_admin).await;
            ProactiveOutcome::Blocked { motive, reason }.record(&format!("private:{main_admin}"));
            return Ok(false);
        }
        if !self.should_decide_main_admin_chat(main_admin).await {
            return Ok(false);
        }
        // 授权判据：提交之前再确认一次他还是权威主人（名单可能在两次读取之间变过）。
        if yunxi::canonical_owner_matches_authoritative(main_admin).await != Some(true) {
            return Ok(false);
        }
        let decision_key = main_admin_state_key(main_admin);
        record_proactive_event(Some(&decision_key), &[], Local::now()).await?;
        self.submit_private_reach_out(main_admin, Some(decision_key))
            .await
    }

    async fn can_send_main_admin(&self, main_admin: i64) -> ProactiveGate {
        let proactive_config = crate::config::get().proactive().clone();
        let now = Local::now();
        let today = now.format("%Y-%m-%d").to_string();
        let reception_target = crate::proactive_reception::private_target(main_admin);
        let boundary = now
            - chrono::Duration::seconds(crate::proactive_reception::scaled_cooldown_secs(
                &reception_target,
                proactive_config.main_admin_cooldown_secs(),
            ) as i64);
        let target_boundary = now
            - chrono::Duration::seconds(crate::proactive_reception::scaled_cooldown_secs(
                &reception_target,
                proactive_config.target_cooldown_secs(),
            ) as i64);
        let global_boundary =
            now - chrono::Duration::seconds(proactive_config.cooldown_secs() as i64);
        let main_key = main_admin_state_key(main_admin);
        let target_key = target_state_key("private", main_admin);
        let main_state = self.proactive_state(&main_key).await;
        let target_state = self.proactive_state(&target_key).await;
        let global_state = self.proactive_state(GLOBAL_PROACTIVE_STATE_KEY).await;

        if main_state
            .as_ref()
            .and_then(|state| state.last_sent_at)
            .is_some_and(|last_sent| last_sent > boundary)
            || target_state
                .as_ref()
                .and_then(|state| state.last_sent_at)
                .is_some_and(|last_sent| last_sent > target_boundary)
            || global_state
                .as_ref()
                .and_then(|state| state.last_sent_at)
                .is_some_and(|last_sent| last_sent > global_boundary)
        {
            return ProactiveGate::Blocked(ProactiveBlock::Cooldown);
        }
        if main_state.as_ref().is_some_and(|state| {
            state.daily_count_for(&today) >= proactive_config.main_admin_daily_limit() as u32
        }) || global_state.as_ref().is_some_and(|state| {
            state.daily_count_for(&today) >= proactive_config.daily_limit() as u32
        }) {
            return ProactiveGate::Blocked(ProactiveBlock::DailyLimit);
        }

        if calm::in_calm_window(
            "private",
            main_admin,
            proactive_config.post_reply_calm_secs(),
        ) {
            return ProactiveGate::Blocked(ProactiveBlock::Other);
        }

        // "最近刚私聊过就先别主动"——从事实推导（person 作用域最近一条对话记忆），
        // 不再读一个会被别处写歪的档案字段。
        let interaction_boundary = now
            - chrono::Duration::seconds(proactive_config.recent_interaction_cooldown_secs() as i64);
        if self
            .context
            .peer_activity(main_admin)
            .await
            .is_ok_and(|(last_private, _)| {
                last_private.is_some_and(|last_private| last_private > interaction_boundary)
            })
        {
            return ProactiveGate::Blocked(ProactiveBlock::Other);
        }

        ProactiveGate::Allowed
    }

    /// 主人专属的"该不该花一次模型决策"判据。
    ///
    /// 只看持久化的 `last_decision_at`。legacy 这里还扫一遍旧的
    /// `proactive_main_admin_decision` 记忆作为升级期兜底——那张表归档后那批行不存在，
    /// 留着它只会每次多查一次库然后永远为假。
    async fn should_decide_main_admin_chat(&self, main_admin: i64) -> bool {
        let proactive_config = crate::config::get().proactive().clone();
        let decision_key = main_admin_state_key(main_admin);
        let decision_boundary = Local::now()
            - chrono::Duration::seconds(proactive_config.main_admin_decision_interval_secs() as i64);
        !self
            .proactive_state(&decision_key)
            .await
            .and_then(|state| state.last_decision_at)
            .is_some_and(|last_decision| last_decision > decision_boundary)
    }

    async fn get_active_groups(&self) -> Vec<i64> {
        let one_day_ago = Local::now() - chrono::Duration::days(1);
        // 候选来自 Core 的 world scene：`activity_level > 等价于 legacy 等级 3 的阈值`
        // 且场景在一天内更新过。**语义变化是有意的**：legacy 的 `activity_level` 是单调
        // 累加（"曾经活跃过几次"），world scene 是此刻的活跃度且会衰减——对"现在群里有人
        // 在聊才插话"这个判据来说，后者才是对的问题。
        let candidates = self
            .context
            .active_group_candidates(
                one_day_ago,
                ACTIVITY_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_3,
                32,
            )
            .await
            .unwrap_or_else(|error| {
                kovi::log::warn!("读取群活跃候选失败，本次不选群: {error}");
                Vec::new()
            });
        let mut authorized = Vec::with_capacity(candidates.len());
        for group_id in candidates {
            if group_access::is_authorized_group(group_id)
                .await
                .unwrap_or(false)
            {
                authorized.push(group_id);
            }
        }
        if authorized.is_empty() {
            return authorized;
        }
        // 只在"现在真的有人在聊"的群里选目标；冷清的群不进候选，避免随机
        // 选中之后才在发送前被否掉、白白浪费一次主动时机。
        let proactive_config = crate::config::get().proactive().clone();
        let since = Local::now()
            - chrono::Duration::seconds(proactive_config.group_activity_window_secs() as i64);
        let mut live = Vec::with_capacity(authorized.len());
        for group_id in authorized {
            if self.context.group_has_live_conversation(group_id).await {
                live.push(group_id);
            }
        }
        let _ = since;
        live
    }

    async fn get_active_users(&self) -> Vec<i64> {
        let three_days_ago = Local::now() - chrono::Duration::days(3);
        let main_admin = configured_owner_target().await;
        self.context
            .active_user_candidates(
                three_days_ago,
                main_admin,
                TRUST_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_2,
                32,
            )
            .await
            .unwrap_or_else(|error| {
                kovi::log::warn!("读取主动私聊候选失败，本次不选私聊对象: {error}");
                Vec::new()
            })
    }

    async fn select_chat_target(&self, groups: Vec<i64>, users: Vec<i64>) -> ChatTarget {
        let personality = crate::yunxi::bot_state::bot_state().await;

        let mut targets = Vec::new();
        if personality.social_confidence >= 5 {
            targets.extend(groups.into_iter().map(ChatTarget::Group));
        }
        targets.extend(users.into_iter().map(ChatTarget::User));

        if targets.is_empty() {
            return ChatTarget::None;
        }
        let night = crate::own_promise::in_night_hours(Local::now());
        let weights: Vec<f32> = targets
            .iter()
            .map(|target| match target {
                ChatTarget::User(user_id) => {
                    crate::feeling::proactive_multiplier(Some(*user_id), None, night)
                }
                ChatTarget::Group(group_id) => {
                    crate::feeling::proactive_multiplier(None, Some(*group_id), night)
                }
                ChatTarget::None => 1.0,
            })
            .collect();
        let mut rng = rand::rng();
        if let Ok(index) = rand::distr::weighted::WeightedIndex::new(weights) {
            use rand::distr::Distribution;
            return targets[index.sample(&mut rng)].clone();
        }
        targets
            .choose(&mut rng)
            .cloned()
            .unwrap_or(ChatTarget::None)
    }

    fn feeling_allows_reach_out(user_id: Option<i64>, group_id: Option<i64>) -> bool {
        let night = crate::own_promise::in_night_hours(Local::now());
        let scale = crate::feeling::proactive_multiplier(user_id, group_id, night);
        if scale >= 1.0 {
            return true;
        }
        rand::rng().random_bool(f64::from(scale.clamp(0.0, 1.0)))
    }

    /// **群聊那条主动开口：问 Core** 要不要在这个群里起个话头、说什么。
    ///
    /// 与私聊主动接触同一个形状（提交带读数的 tick），差的是**落点**：私聊落在一个人
    /// 身上，群聊落在**这段会话**上。所以读数里的候选没有落点人（`person_id` 为 `None`）
    /// ——几条读数都是这个场合的公共事实：群最近的锚点、这个群闲了多久、以及"打扰这个群
    /// 要付多少代价"（世界模型给的场合读数）。
    ///
    /// 宿主留下的仍然只有它独有的事实：挑哪个群、群里此刻是否真的有人在聊、它自己那本
    /// 限频账、以及授权。措辞不再由宿主生成（以前那次 `topic_generator` 的模型调用）：
    /// 群 tick 的规划提示词分支本来就写着"看看此刻是否有一句对整个群都自然且有公共价值
    /// 的话"。
    async fn initiate_group_chat(&self, group_id: i64) -> Result<bool> {
        // 授权会被撤销，而档案可能活得比它久：做任何事之前先看当前的允许名单。
        if !group_access::is_authorized_group(group_id)
            .await
            .unwrap_or(false)
        {
            return Ok(false);
        }
        if !self.can_send_within_budget().await.is_allowed() {
            return Ok(false);
        }
        // 冷清的群不打扰：只有窗口内确实有人聊天时才考虑插话。
        if !group_has_live_conversation(&self.context, group_id).await {
            kovi::log::debug!(
                "Yunxi proactive group chat skipped: group {group_id} has no live conversation"
            );
            return Ok(false);
        }
        let gate = self.can_send_to_target("group", group_id).await;
        if let Some(reason) = gate.block() {
            ProactiveOutcome::Blocked {
                motive: None,
                reason,
            }
            .record(&format!("group:{group_id}"));
            return Ok(false);
        }
        if crate::quiet_commitment::qq_group_is_quiet(group_id) {
            return Ok(false);
        }
        if !Self::feeling_allows_reach_out(None, Some(group_id)) {
            return Ok(false);
        }
        self.submit_group_reach_out(group_id).await
    }

    /// 把一次群聊开口交给 Core：读数取齐 → 带读数、**会话作用域**的 tick。
    ///
    /// 与私聊那条共用同一个登记表与同一套结算；群聊那条没有"对某个人说的接触"这个
    /// 动作，所以结算看的是"这一轮真的说出去了吗"（见 [`settle_reach_out_turn`]）。
    async fn submit_group_reach_out(&self, group_id: i64) -> Result<bool> {
        let Some(bridge) = &self.yunxi_bridge else {
            kovi::log::debug!("Yunxi proactive group chat skipped: Core bridge is unavailable");
            return Ok(false);
        };
        let Some((conversation_id, readings)) = self.group_readings_for(group_id).await else {
            kovi::log::debug!(
                "Yunxi proactive group chat skipped: no readings for group {group_id}"
            );
            return Ok(false);
        };
        match bridge
            .submit_group_reach_out_tick(conversation_id, readings)
            .await
        {
            Ok((event_id, _admission)) => {
                remember_pending_reach_out(
                    event_id,
                    PendingReachOut {
                        landing: ReachOutLanding::Group(group_id),
                        // 群聊那条没有落点人：结算只认"这一轮说出去了吗"。
                        person_id: None,
                        decision_key: None,
                        mind_reference: None,
                        promise_id: None,
                        thread_id: None,
                        episode_id: None,
                    },
                );
                Ok(true)
            }
            Err(error) => {
                kovi::log::warn!(
                    "Yunxi proactive group chat submission failed: group={group_id} error={error}"
                );
                Ok(false)
            }
        }
    }

    /// 群聊那条的读数：**这个场合的公共事实**。
    ///
    /// - 记忆锚点取**群作用域**的（公开事实：群里最近发生了什么）；
    /// - "闲了多久"就是群里上一条真人消息到现在；
    /// - 熟悉度与"公开场合自不自在"取**同一份宿主读数**：世界模型的"打扰这个场合要付
    ///   多少代价"的反面（见 `yunxi::world_model::interruption_guard`）。对一段会话说，
    ///   "跟她熟不熟"与"这地方好不好插话"本来就是同一份事实的两个名字；世界模型没开、
    ///   或没有这个群的场景行时按"不好插话"算（保守的那一侧）。
    ///
    /// 读不到群会话 id 或读不到锚点时返回 `None`：没有落点/没有读数就没有这一轮
    /// ——**不要编一个空候选出来**，它会被判定读成"这个人名下没有任何理由"。
    async fn group_readings_for(
        &self,
        group_id: i64,
    ) -> Option<(ConversationId, AutonomousTickReadings)> {
        let identity_store = yunxi::identity_store()?;
        let conversation_id = identity_store
            .qq_group_conversation_id(group_id)
            .await
            .ok()
            .flatten()?;
        let memories = self
            .context
            .recent_anchors(PeerTarget::Group(group_id), None, 16)
            .await
            .ok()?;
        let personality = crate::yunxi::bot_state::bot_state().await;
        let comfort = ((1.0 - crate::yunxi::world_model::interruption_guard(conversation_id))
            .clamp(0.0, 1.0)
            * 100.0)
            .round() as u8;
        let readings = match yunxi::proactive::project_group_reach_out(
            &personality,
            &memories,
            Local::now(),
            crate::model::utils::model_load_percent(),
            self.global_proactive_readings().await,
            comfort,
            yunxi::proactive::configured_tuning(),
        ) {
            Ok(readings) => readings,
            Err(error) => {
                kovi::log::warn!("Yunxi group reach-out projection rejected: {error}");
                return None;
            }
        };
        Some((
            conversation_id,
            AutonomousTickReadings {
                context: Some(readings.context),
                candidate: Some(readings.candidate),
                tuning: Some(readings.tuning),
                activity: None,
            },
        ))
    }

    /// 常规私聊主动接触（不带主人那条专用额度）：**问 Core** 要不要、说什么。
    ///
    /// 顺序与并进回合之前逐字相同——先过宿主自己的目标冷却与"整体最近很热闹"，
    /// 再过好奇子配额（在 [`Self::submit_private_reach_out`] 里），最后才提交。
    /// 不同的是提交之后发生的事：判定与措辞在 Core 的回合里，宿主只在投递成真时结算。
    async fn initiate_private_chat(&self, user_id: i64) -> Result<bool> {
        let target = ReachOutLanding::Private(user_id).target();
        let gate = self.can_send_to_target("private", user_id).await;
        if let Some(reason) = gate.block() {
            let motive = self.projected_motive(user_id).await;
            ProactiveOutcome::Blocked { motive, reason }.record(&target);
            return Ok(false);
        }
        // "整体最近很热闹"是压制，不是冷却也不是配额——归到 Other。
        let gate = self.can_send_regular_chat().await;
        if let Some(reason) = gate.block() {
            let motive = self.projected_motive(user_id).await;
            ProactiveOutcome::Blocked { motive, reason }.record(&target);
            return Ok(false);
        }
        if crate::quiet_commitment::qq_person_is_quiet(None, user_id) {
            return Ok(false);
        }
        if !Self::feeling_allows_reach_out(Some(user_id), None) {
            return Ok(false);
        }
        self.submit_private_reach_out(user_id, None).await
    }

    /// 被拦下时补算"本来会是哪个动机"（只读投影）。
    ///
    /// 它只回答"哪条理由成立"，**不是判定**：判定在 Core 的回合里，而观测要的是
    /// "被冷却/日上限挡下的好奇有几次"——没有归属就数不出来（见 `observation` 模块）。
    /// 读不到就按"未归属"处理：观测不该把主动链路带崩。
    async fn projected_motive(&self, user_id: i64) -> Option<yunxi_core::ProactiveMotive> {
        match self.proactive_readings_for(user_id).await {
            Ok(Some((readings, _))) => {
                yunxi_core::proactive::project_motive(readings.candidate, readings.tuning)
            }
            Ok(None) => None,
            Err(error) => {
                kovi::log::debug!(
                    "Yunxi proactive observation could not project a motive: user={user_id} error={error}"
                );
                None
            }
        }
    }

    /// "因好奇开口"今天还够不够子配额。
    ///
    /// 判据放在**计划之后**：动机只有算完才知道，而子配额是按动机分的。额度 = 当日主动
    /// 总量上限 × `[proactive] curiosity_share_percent`（默认一半）。
    ///
    /// 读不到账本时放行（fail-open）：硬保证是全局日上限，子配额只是**分配策略**，
    /// 不该因为一次读取失败就永久关掉她这一支。
    async fn curiosity_quota_available(&self) -> bool {
        let config = crate::config::get().proactive().clone();
        let cap =
            (u32::from(config.daily_limit()) * u32::from(config.curiosity_share_percent())) / 100;
        if cap == 0 {
            // 0% = 明确关掉"因好奇开口"这一支，而不是"随便发"。
            return false;
        }
        let today = Local::now().format("%Y-%m-%d").to_string();
        self.proactive_state(&motive_state_key(yunxi_core::ProactiveMotive::Curiosity))
            .await
            .map(|state| state.daily_count_for(&today) < cap)
            .unwrap_or(true)
    }

    async fn can_send_to_target(&self, scope: &str, subject_id: i64) -> ProactiveGate {
        self.can_send_to_target_gated(scope, subject_id, true).await
    }

    async fn can_send_to_target_gated(
        &self,
        scope: &str,
        subject_id: i64,
        suppress_recent_interaction: bool,
    ) -> ProactiveGate {
        let proactive_config = crate::config::get().proactive().clone();
        let now = Local::now();
        // 目标冷却按这个目标最近的"反响"连续调制（没人接 → 变长，刚被接住 → 短暂变短）。
        let reception_target = format!("{scope}:{subject_id}");
        let boundary = now
            - chrono::Duration::seconds(crate::proactive_reception::scaled_cooldown_secs(
                &reception_target,
                proactive_config.target_cooldown_secs(),
            ) as i64);
        let state_key = target_state_key(scope, subject_id);
        if self
            .proactive_state(&state_key)
            .await
            .and_then(|state| state.last_sent_at)
            .is_some_and(|last_sent| last_sent > boundary)
        {
            return ProactiveGate::Blocked(ProactiveBlock::Cooldown);
        }

        if !suppress_recent_interaction {
            return ProactiveGate::Allowed;
        }

        // 刚在这里正常回过话：calm 窗口内不主动开新话题（群聊、私聊都算）。
        if calm::in_calm_window(scope, subject_id, proactive_config.post_reply_calm_secs()) {
            return ProactiveGate::Blocked(ProactiveBlock::Other);
        }

        let interaction_boundary = now
            - chrono::Duration::seconds(proactive_config.recent_interaction_cooldown_secs() as i64);
        if scope == "private"
            && self
                .context
                .peer_activity(subject_id)
                .await
                .is_ok_and(|(last_private, _)| {
                    last_private.is_some_and(|last_private| last_private > interaction_boundary)
                })
        {
            return ProactiveGate::Blocked(ProactiveBlock::Other);
        }
        // 群聊不再用"最近有过互动"来抑制主动消息：现在的要求正好相反——只有
        // 群里刚刚有人在聊天时才会插话，是否够"热"由
        // `group_has_live_conversation` 判断，这里只保留目标冷却。
        ProactiveGate::Allowed
    }

    /// Daily cap and energy only. Due promises skip global cooldown and the
    /// "chat is busy" quiet-suppression used for ordinary reach-outs.
    async fn can_send_due_promise(&self) -> bool {
        let personality = crate::yunxi::bot_state::bot_state().await;
        if personality.energy_level < 5 || personality.social_confidence < 4 {
            return false;
        }
        !self.global_proactive_readings().await.daily_limit_reached
    }

    async fn try_follow_due_promises(&self) -> Result<bool> {
        if !self.can_send_due_promise().await {
            return Ok(false);
        }
        for followup in crate::own_promise::followups_ready(Utc::now()) {
            let Some(user_id) = followup.qq_user_id else {
                continue;
            };
            if crate::quiet_commitment::qq_person_is_quiet(followup.qq_group_id, user_id)
                || followup
                    .qq_group_id
                    .is_some_and(crate::quiet_commitment::qq_group_is_quiet)
            {
                continue;
            }
            if self
                .can_send_to_target_gated("private", user_id, false)
                .await
                .block()
                .is_some()
            {
                continue;
            }
            if self
                .submit_due_promise_reach_out(user_id, followup.brief.id, &followup.brief.summary)
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn due_promise_readings_for(
        &self,
        user_id: i64,
    ) -> Result<Option<yunxi::proactive::PrivateReachOutReadings>> {
        let Some(identity_store) = yunxi::identity_store() else {
            return Ok(None);
        };
        let external = match yunxi::qq::person(user_id) {
            Ok(external) => external,
            Err(_) => return Ok(None),
        };
        let person_id = match identity_store.resolve_identity(&external).await {
            Ok(person_id) => person_id,
            Err(error) => {
                kovi::log::warn!("Yunxi due-promise identity resolution failed: {error}");
                return Ok(None);
            }
        };
        let (last_private_interaction, _) = self
            .context
            .peer_activity(user_id)
            .await
            .unwrap_or((None, 0));
        let peer = match self.context.relation(user_id).await? {
            Some(relation) => {
                yunxi::proactive::PeerSignals::new(relation, last_private_interaction)
            }
            None => yunxi::proactive::PeerSignals {
                relationship_level: 0,
                last_private_interaction,
            },
        };
        let personality = crate::yunxi::bot_state::bot_state().await;
        let memories = self
            .context
            .recent_anchors(PeerTarget::User(user_id), None, 16)
            .await
            .unwrap_or_default();
        let mind_signals = yunxi::mind_proactive_signals(person_id).await;
        let situational = yunxi::proactive::situational_curiosity(
            person_id,
            mind_signals.open_curiosity_salience,
        )
        .await;
        let mut gates = self.global_proactive_readings().await;
        gates.cooldown_active = false;
        let mut readings = yunxi::proactive::project_private_reach_out(
            person_id,
            &peer,
            &personality,
            &memories,
            mind_signals.salience,
            situational,
            Local::now(),
            crate::model::utils::model_load_percent(),
            gates,
            yunxi::proactive::configured_tuning(),
        )?;
        readings.candidate = readings.candidate.with_due_promise(true);
        Ok(Some(readings))
    }

    async fn submit_due_promise_reach_out(
        &self,
        user_id: i64,
        promise_id: BehavioralItemId,
        summary: &str,
    ) -> Result<bool> {
        if !push_dice_allows(OutreachGround::DuePromise) {
            return Ok(false);
        }
        if crate::quiet_commitment::qq_person_is_quiet(None, user_id) {
            return Ok(false);
        }
        let Some(readings) = self.due_promise_readings_for(user_id).await? else {
            return Ok(false);
        };
        let Some(bridge) = &self.yunxi_bridge else {
            return Ok(false);
        };
        let tick_readings = AutonomousTickReadings {
            context: Some(readings.context),
            candidate: Some(readings.candidate),
            tuning: Some(readings.tuning),
            activity: clue_activity(summary),
        };
        crate::own_promise::mark_followup_attempted(promise_id);
        match bridge
            .submit_private_reach_out_tick(readings.person_id, tick_readings)
            .await
        {
            Ok((event_id, _admission)) => {
                remember_pending_reach_out(
                    event_id,
                    PendingReachOut {
                        landing: ReachOutLanding::Private(user_id),
                        person_id: Some(readings.person_id),
                        decision_key: None,
                        mind_reference: None,
                        promise_id: Some(promise_id),
                        thread_id: None,
                        episode_id: None,
                    },
                );
                Ok(true)
            }
            Err(error) => {
                kovi::log::warn!(
                    "Yunxi due-promise reach-out submission failed: user={user_id} error={error}"
                );
                Ok(false)
            }
        }
    }

    async fn try_follow_due_open_threads(&self) -> Result<bool> {
        if !self.can_send_due_promise().await {
            return Ok(false);
        }
        let policy = crate::open_thread::OpenThreadPolicy::from_config();
        if !policy.enabled {
            return Ok(false);
        }
        let night = crate::own_promise::in_night_hours(Local::now());
        let daily_limit_reached = self.global_proactive_readings().await.daily_limit_reached;
        for followup in crate::open_thread::followups_ready(Utc::now()) {
            let Some(user_id) = followup.qq_user_id else {
                continue;
            };
            let quiet = crate::quiet_commitment::qq_person_is_quiet(followup.qq_group_id, user_id)
                || followup
                    .qq_group_id
                    .is_some_and(crate::quiet_commitment::qq_group_is_quiet);
            let cooldown_active = self
                .can_send_to_target_gated("private", user_id, false)
                .await
                .block()
                .is_some();
            let relation = self.context.relation(user_id).await.ok().flatten();
            let relationship_level = relation
                .as_ref()
                .map(|relation| relation.relationship_level)
                .unwrap_or(0);
            let affinity_ok = relation
                .is_some_and(|relation| relation.affinity.is_finite() && relation.affinity >= 0.0);
            let gates = crate::open_thread::OpenThreadFollowUpGates {
                enabled: policy.enabled,
                quiet,
                night,
                daily_limit_reached,
                cooldown_active,
                relationship_level,
                min_relationship_level: policy.min_relationship_level,
                affinity_ok,
            };
            if !gates.allow() {
                continue;
            }
            if self
                .submit_due_open_thread_reach_out(
                    user_id,
                    followup.brief.id,
                    &followup.brief.summary,
                )
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn submit_due_open_thread_reach_out(
        &self,
        user_id: i64,
        thread_id: BehavioralItemId,
        summary: &str,
    ) -> Result<bool> {
        if !push_dice_allows(OutreachGround::DueOpenThread) {
            return Ok(false);
        }
        if crate::quiet_commitment::qq_person_is_quiet(None, user_id) {
            return Ok(false);
        }
        let Some(mut readings) = self.due_promise_readings_for(user_id).await? else {
            return Ok(false);
        };
        readings.candidate = readings
            .candidate
            .with_due_promise(false)
            .with_due_open_thread(true);
        let Some(bridge) = &self.yunxi_bridge else {
            return Ok(false);
        };
        let tick_readings = AutonomousTickReadings {
            context: Some(readings.context),
            candidate: Some(readings.candidate),
            tuning: Some(readings.tuning),
            activity: clue_activity(summary),
        };
        crate::open_thread::mark_followup_attempted(thread_id);
        match bridge
            .submit_private_reach_out_tick(readings.person_id, tick_readings)
            .await
        {
            Ok((event_id, _admission)) => {
                remember_pending_reach_out(
                    event_id,
                    PendingReachOut {
                        landing: ReachOutLanding::Private(user_id),
                        person_id: Some(readings.person_id),
                        decision_key: None,
                        mind_reference: None,
                        promise_id: None,
                        thread_id: Some(thread_id),
                        episode_id: None,
                    },
                );
                Ok(true)
            }
            Err(error) => {
                kovi::log::warn!(
                    "Yunxi due-open-thread reach-out submission failed: user={user_id} error={error}"
                );
                Ok(false)
            }
        }
    }

    async fn try_follow_due_episodes(&self) -> Result<bool> {
        if !self.can_send_due_promise().await {
            return Ok(false);
        }
        let policy = crate::episode::EpisodePolicy::from_config();
        if !policy.enabled || !policy.callback_enabled {
            return Ok(false);
        }
        let night = crate::own_promise::in_night_hours(Local::now());
        let daily_limit_reached = self.global_proactive_readings().await.daily_limit_reached;
        for followup in crate::episode::followups_ready(Utc::now()) {
            let Some(user_id) = followup.qq_user_id else {
                continue;
            };
            let quiet = crate::quiet_commitment::qq_person_is_quiet(followup.qq_group_id, user_id)
                || followup
                    .qq_group_id
                    .is_some_and(crate::quiet_commitment::qq_group_is_quiet);
            let cooldown_active = self
                .can_send_to_target_gated("private", user_id, false)
                .await
                .block()
                .is_some();
            let relation = self.context.relation(user_id).await.ok().flatten();
            let relationship_level = relation
                .as_ref()
                .map(|relation| relation.relationship_level)
                .unwrap_or(0);
            let affinity_ok = relation
                .is_some_and(|relation| relation.affinity.is_finite() && relation.affinity >= 0.0);
            let gates = crate::episode::EpisodeCallbackGates {
                enabled: policy.enabled,
                callback_enabled: policy.callback_enabled,
                quiet,
                night,
                daily_limit_reached,
                cooldown_active,
                relationship_level,
                min_relationship_level: policy.callback_min_relationship_level,
                affinity_ok,
            };
            if !gates.allow() {
                continue;
            }
            if self
                .submit_due_episode_reach_out(user_id, followup.brief.id, &followup.brief.summary)
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn submit_due_episode_reach_out(
        &self,
        user_id: i64,
        episode_id: BehavioralItemId,
        summary: &str,
    ) -> Result<bool> {
        if !push_dice_allows(OutreachGround::DueEpisode) {
            return Ok(false);
        }
        if crate::quiet_commitment::qq_person_is_quiet(None, user_id) {
            return Ok(false);
        }
        let Some(mut readings) = self.due_promise_readings_for(user_id).await? else {
            return Ok(false);
        };
        readings.candidate = readings
            .candidate
            .with_due_promise(false)
            .with_due_open_thread(false)
            .with_due_episode(true);
        let Some(bridge) = &self.yunxi_bridge else {
            return Ok(false);
        };
        let tick_readings = AutonomousTickReadings {
            context: Some(readings.context),
            candidate: Some(readings.candidate),
            tuning: Some(readings.tuning),
            activity: clue_activity(summary),
        };
        crate::episode::mark_followup_attempted(episode_id);
        match bridge
            .submit_private_reach_out_tick(readings.person_id, tick_readings)
            .await
        {
            Ok((event_id, _admission)) => {
                remember_pending_reach_out(
                    event_id,
                    PendingReachOut {
                        landing: ReachOutLanding::Private(user_id),
                        person_id: Some(readings.person_id),
                        decision_key: None,
                        mind_reference: None,
                        promise_id: None,
                        thread_id: None,
                        episode_id: Some(episode_id),
                    },
                );
                Ok(true)
            }
            Err(error) => {
                kovi::log::warn!(
                    "Yunxi due-episode reach-out submission failed: user={user_id} error={error}"
                );
                Ok(false)
            }
        }
    }
}

#[derive(Debug, Clone)]
enum ChatTarget {
    Group(i64),
    User(i64),
    None,
}

/// 上一次报过的自主循环状态，以及那是什么时候。
/// `Option`：第一次还没有"上一次"，`Instant::now()` 不是 const，静态量里造不出来。
static LAST_AUTONOMOUS_STATE: std::sync::Mutex<Option<(String, std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// **状态变了就打；没变也每隔一会儿打一次。**
///
/// # 为什么不能只在变化时打（2026-09-21 踩到）
///
/// 第一版只在变化时打，于是"**登记表一直是 0**"与"**这个循环已经死了**"
/// 产生**完全相同**的日志：两边都是"一条新行都没有"。
/// 我当时正拿着它判断"她为什么不主动开口"，卡在这两种解释之间出不来。
///
/// 所以补一个心跳：状态没变也每 [`AUTONOMOUS_HEARTBEAT`] 打一次。
/// 频次仍远低于"每次 tick 都打"（3 秒一次 ⇒ 每小时 1200 行），
/// 10 分钟一次是每小时 6 行。
fn report_autonomous_state_change(state: String) {
    let mut last = LAST_AUTONOMOUS_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (previous, since) = match last.as_ref() {
        Some((text, at)) => (text.as_str(), at.elapsed()),
        None => ("", std::time::Duration::ZERO),
    };
    if crate::yunxi::state_heartbeat::should_report(previous, &state, since, AUTONOMOUS_HEARTBEAT) {
        kovi::log::info!("{state}");
        *last = Some((state, std::time::Instant::now()));
    }
}

/// 这一次开口有没有现成的由头。只有无依据的主动掷 `push_probability_percent`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutreachGround {
    Ungrounded,
    DuePromise,
    DueOpenThread,
    DueEpisode,
    Wake,
}

fn outreach_rolls_push_dice(ground: OutreachGround) -> bool {
    matches!(ground, OutreachGround::Ungrounded)
}

fn ungrounded_push_dice_allows(percent: u8, roll_hit: bool) -> bool {
    percent > 0 && roll_hit
}

fn push_dice_blocks(ground: OutreachGround, percent: u8, roll_hit: bool) -> bool {
    outreach_rolls_push_dice(ground) && !ungrounded_push_dice_allows(percent, roll_hit)
}

/// 只有无依据主动才读概率、才消耗随机数。到期承诺、未闭合线索和唤醒直接放行。
fn push_dice_allows(ground: OutreachGround) -> bool {
    if !outreach_rolls_push_dice(ground) {
        return true;
    }
    let percent = crate::config::get().proactive().push_probability_percent();
    let roll_hit = rand::rng().random_ratio(u32::from(percent), 100);
    !push_dice_blocks(ground, percent, roll_hit)
}

fn clue_activity(summary: &str) -> Option<String> {
    let summary = summary.trim();
    if summary.is_empty() {
        None
    } else {
        Some(summary.to_owned())
    }
}

/// 心跳间隔：状态没变也至少这么久报一次。
const AUTONOMOUS_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(600);

#[cfg(test)]
mod tests {

    use super::{
        MAX_PENDING_REACH_OUTS, OutreachGround, PENDING_REACH_OUTS, PendingReachOut,
        ReachOutDelivery, ReachOutLanding, group_id_from_external_rows, push_dice_blocks,
        reach_out_delivery, remember_pending_reach_out, skip_unjudgeable_tick,
        take_pending_reach_out,
    };
    use yunxi_core::{EventId, PersonId};

    /// 峰谷闸门关掉时，无依据主动仍看 35% 骰子。闸门开着时不走这里
    /// （见 `speak_gate`）。到期承诺、未闭合线索、唤醒不看这枚骰子。
    #[test]
    fn ungrounded_outreach_keeps_the_push_dice_and_grounded_work_pierces_it() {
        assert_eq!(
            crate::config::ProactiveConfig::default().push_probability_percent(),
            35
        );
        assert_eq!(
            crate::config::get().proactive().push_probability_percent(),
            35,
            "生产配置的无依据主动概率仍是 35"
        );
        assert!(push_dice_blocks(OutreachGround::Ungrounded, 35, false));
        assert!(!push_dice_blocks(OutreachGround::Ungrounded, 35, true));
        assert!(
            push_dice_blocks(OutreachGround::Ungrounded, 0, true),
            "概率为 0 时无依据主动不发出去"
        );
        for ground in [
            OutreachGround::DuePromise,
            OutreachGround::DueOpenThread,
            OutreachGround::DueEpisode,
            OutreachGround::Wake,
        ] {
            assert!(
                !push_dice_blocks(ground, 35, false),
                "{ground:?} 不该被没掷中的骰子挡住"
            );
            assert!(!push_dice_blocks(ground, 0, false));
        }
    }

    /// **身份库里那行长什么样，就得能解出群号。**
    ///
    /// 用的是 2026-10-02 生产库里那两行的**原样取值**（带 `group:` 前缀）。这条
    /// 对准的正是让整条群聊主动通道失效的那一处：把它改回
    /// `external_id.parse::<i64>()` 立刻红。
    ///
    /// 为什么当初没人发现：解析藏在 `async fn proactive_group_id` 里，只有真库
    /// 用例盖得到，而那条路上它一直"安静地返回 None"——失败长得像"这个群没动静"。
    #[test]
    fn the_production_identity_rows_resolve_to_group_ids() {
        use yunxi_core::ConversationKind;

        // 生产库实测：conversation 93f80489… 映射到 group:641996763（kind=group）
        assert_eq!(
            group_id_from_external_rows(vec![(
                "group:641996763".to_owned(),
                ConversationKind::Group
            )]),
            Some(641_996_763)
        );
        assert_eq!(
            group_id_from_external_rows(vec![(
                "group:751966140".to_owned(),
                ConversationKind::Group
            )]),
            Some(751_966_140)
        );

        // 只认 Group：私聊键（裸整数、或 `direct:` 前缀）不能被当成群号。
        assert_eq!(
            group_id_from_external_rows(vec![("641996763".to_owned(), ConversationKind::Direct)]),
            None
        );
        assert_eq!(
            group_id_from_external_rows(vec![(
                "direct:3115024431:641996763".to_owned(),
                ConversationKind::Direct
            )]),
            None
        );
        // 一行都不是群时不能瞎猜。
        assert_eq!(group_id_from_external_rows(Vec::new()), None);
    }

    /// **读数取不到时，这一轮必须是"退避重试"，不是"结案成等待"。**
    ///
    /// 这条直接调生产那个函数（它不用 `self`，所以测得进去），钉住的是**调用本身**：
    /// 把它换回 `finish_claim_token(... Wait)`，群聊那一波会被 `ambient_opening_spent`
    /// 吃掉、90 秒内不再有机会，私聊则会把 `Continue` 永久改写成 `Wait`——
    /// 两种都会让"读数这一侧抖了一下"变成"她自己决定不说话了"。
    ///
    /// 为什么值得一条专门的用例：这个接缝上"租约还回来了"本身观察不到
    /// （`claim_due_with_context` 每次都先跑按墙钟判过期的 `recover_stale_claims`，
    /// 用例里几毫秒就过去了），所以只能钉**结算方式**这一层。
    #[test]
    fn a_skipped_tick_retries_instead_of_settling_as_wait() {
        use crate::yunxi::autonomous;
        use yunxi_core::ConversationId;

        let _guard = autonomous::REGISTRY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        autonomous::clear_registry();

        let now = chrono::Utc::now();
        let config = crate::config::ProactiveConfig::default();
        let conversation_id = ConversationId::new();

        // 一波群聊动静换来一次开口，宿主把它认领下来。
        autonomous::observe_group_activity(conversation_id, now - chrono::Duration::minutes(5));
        let claim = autonomous::claim_due_with_context(&config, now).expect("群聊开口该被认领");

        // 读数取不到 ⇒ 走的就是这一条。
        skip_unjudgeable_tick(&claim, "test_readings_unavailable");

        // 退避结束、且**同一波**仍然能再认领一次：这正是 `retry` 与 `Wait` 的区别。
        autonomous::make_retry_due_for_test(conversation_id);
        assert_eq!(
            autonomous::claim_due_with_context(&config, now).map(|claim| claim.conversation_id),
            Some(conversation_id),
            "跳过必须是退避重试；结案成 Wait 会把这一波唯一的开口机会吃掉"
        );

        autonomous::clear_registry();
    }

    /// **两种落点的"算不算试过了"，判据不同，而且各自都对。**
    ///
    /// 对人说的那条按 Core 报回来的投递结局判：送达与"结果不明"都算试过了（后者不吃
    /// 冷却就会被立刻重放，对方收到两条），沉默则什么都不记。对会话说的一条按"这一轮
    /// 真的说出去了吗"判——它在回报里没有 `initiative`。两处判反了都不会报错，只会让
    /// 账本悄悄错（群聊永远记不上 / 私聊重复发送）。
    #[test]
    fn each_landing_judges_its_own_delivery_signal() {
        let person = PersonId::new();
        let private = PendingReachOut {
            landing: ReachOutLanding::Private(42),
            person_id: Some(person),
            decision_key: None,
            mind_reference: None,
            promise_id: None,
            thread_id: None,
            episode_id: None,
        };
        let group = PendingReachOut {
            landing: ReachOutLanding::Group(7),
            person_id: None,
            decision_key: None,
            mind_reference: None,
            promise_id: None,
            thread_id: None,
            episode_id: None,
        };
        let outcome =
            |person_id: PersonId, delivered: Option<&str>| yunxi_core::InitiativeTurnOutcome {
                person_id,
                motive: yunxi_core::ProactiveMotive::CheckIn,
                delivered: delivered.map(str::to_owned),
            };

        // 对人说的：送达 ⇒ 记账 + 落记忆；结果不明 ⇒ 记账但不落记忆；沉默 ⇒ 什么都不记。
        let delivered = outcome(person, Some("在吗"));
        assert!(matches!(
            reach_out_delivery(&private, Some(&delivered), &[]),
            Some((ReachOutDelivery::Delivered(Some(line)), Some(_))) if line == "在吗"
        ));
        let indeterminate = outcome(person, None);
        assert!(matches!(
            reach_out_delivery(&private, Some(&indeterminate), &[]),
            Some((ReachOutDelivery::Indeterminate, Some(_)))
        ));
        assert!(
            reach_out_delivery(&private, None, &["群里的话".to_owned()]).is_none(),
            "对人说的那条判了沉默，就不该拿别处的产出给它记账"
        );
        assert!(
            reach_out_delivery(
                &private,
                Some(&outcome(PersonId::new(), Some("别人的话"))),
                &[]
            )
            .is_none(),
            "回报的落点不是登记的那个人：宁可这一轮不记账"
        );

        // 对会话说的一条：只有"这一轮真的说出去了"才算，而且不按动机记账。
        assert!(matches!(
            reach_out_delivery(&group, None, &["群里的话".to_owned()]),
            Some((ReachOutDelivery::Delivered(Some(line)), None)) if line == "群里的话"
        ));
        assert!(reach_out_delivery(&group, None, &[]).is_none());
        assert!(
            reach_out_delivery(&group, Some(&delivered), &[]).is_none(),
            "群聊那条没有落点人，别人的接触回报不该给它记账"
        );
    }

    /// 登记表的两条性质：**取一次就没了**（同一条回合不会被结算两次）、**有上界**
    /// （一条收不到回音的登记不该无限攒着）。
    ///
    /// 它是"投递在 Core、记账在宿主"之间唯一的关联物：结算时取不到登记，这一轮就
    /// 什么都不记——所以"取走"这件事本身是判据，不是实现细节。
    #[test]
    fn pending_reach_outs_are_taken_exactly_once_and_stay_bounded() {
        let _serial = crate::config::config_test_lock();
        PENDING_REACH_OUTS.lock().expect("pending lock").clear();

        let entry = |user_id: i64| PendingReachOut {
            landing: ReachOutLanding::Private(user_id),
            person_id: Some(PersonId::new()),
            decision_key: None,
            mind_reference: None,
            promise_id: None,
            thread_id: None,
            episode_id: None,
        };
        let event_id = EventId::new();
        remember_pending_reach_out(event_id, entry(42));
        assert!(take_pending_reach_out(event_id).is_some());
        assert!(
            take_pending_reach_out(event_id).is_none(),
            "同一条回合不能结算两次（账本会被记两遍）"
        );

        for user_id in 0..(MAX_PENDING_REACH_OUTS as i64 + 8) {
            remember_pending_reach_out(EventId::new(), entry(user_id));
        }
        assert_eq!(
            PENDING_REACH_OUTS.lock().expect("pending lock").len(),
            MAX_PENDING_REACH_OUTS,
            "登记表必须有上界"
        );
        PENDING_REACH_OUTS.lock().expect("pending lock").clear();
    }

    /// 还没回音的登记不会因为"别人结算了"被顺手拿走：键是事件 id，不是人。
    #[test]
    fn settling_one_turn_does_not_consume_another_reach_out() {
        let _serial = crate::config::config_test_lock();
        PENDING_REACH_OUTS.lock().expect("pending lock").clear();

        let first = EventId::new();
        let second = EventId::new();
        let entry = |user_id: i64| PendingReachOut {
            landing: ReachOutLanding::Private(user_id),
            person_id: Some(PersonId::new()),
            decision_key: None,
            mind_reference: None,
            promise_id: None,
            thread_id: None,
            episode_id: None,
        };
        remember_pending_reach_out(first, entry(1));
        remember_pending_reach_out(second, entry(2));

        assert_eq!(
            take_pending_reach_out(first).expect("first").landing,
            ReachOutLanding::Private(1),
            "取到的必须是自己那一条"
        );
        assert!(
            take_pending_reach_out(second).is_some(),
            "另一条还在原地等它的回合"
        );
        PENDING_REACH_OUTS.lock().expect("pending lock").clear();
    }
}
