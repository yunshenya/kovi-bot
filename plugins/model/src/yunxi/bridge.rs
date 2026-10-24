//! Bounded QQ -> Yunxi Core bridge.
//!
//! The bridge deliberately sits beside the existing Kovi handlers. It copies
//! only the small set of fields needed by Core, then resolves platform
//! identities on a single background worker. Core owns admitted supported
//! messages; Host handlers remain responsible for specialized capabilities.

use super::qq;
use crate::model::{
    IncomingAdmission, ReplyScope, is_recent_bot_message, restore_message_collisions,
    take_message_collisions,
};
use anyhow::Context;
use chrono::{DateTime, TimeZone, Utc};
use kovi::RuntimeBot;
use kovi::bot::message::Message;
use kovi::event::{GroupMsgEvent, PrivateMsgEvent};
use kovi::tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, mpsc, oneshot};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::pin::Pin;
#[cfg(test)]
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
#[cfg(test)]
use yunxi_core::{ActOutcome, ProposedAction};
use yunxi_core::{
    ActionArbiter, ActionArbiterConfig, ActionPort, ActionResult, Admission, Attachment,
    AttachmentKind, ChannelAdapter, CognitiveIntent, CognitiveRuntime, CognitiveTurnObserver,
    ConversationId, ConversationKind, ConversationMemberStore, CoreServices, EventPriority,
    EventScope, ExpressionOutcome, ExternalConversation, IdentityStore, InterpretationEvidence,
    InterpretationTarget, InterpretedMessage, MessageCollisionDetectedEvent, MessageContent,
    MessageId, MessageReceivedEvent, ModelBackend, OpenLoopStore, PersonId, RelationStore,
    RuntimeConfig, RuntimeIngress, SpeechAct, TurnHook, TurnReport, WorldEvent, WorldEventKind,
};

/// 控制面命令判断:以 # 开头的文本(禁言/授权/删除数据/状态命令等)永远
/// 属于 Host 控制面,Core 只观察不决策(即使被接续通道宽松采样)。
fn is_host_command_text(text: &str) -> bool {
    text.trim_start().starts_with('#')
}

pub(crate) const CORE_INGRESS_CAPACITY: usize = 256;
pub(crate) const MESSAGE_REFERENCE_CAPACITY: usize = 4_096;
/// Upper bound for a visible host callback waiting for Core ingress space.
///
/// The queue is intentionally bounded, but an unbounded `send().await` here
/// would let a stalled identity/runtime worker pin every Kovi message handler.
const CORE_RELIABLE_INGRESS_TIMEOUT: Duration = Duration::from_secs(5);
/// Total budget for one message on the serialized ingress worker. This covers
/// identity resolution, durable quote checks, and runtime admission; a slow
/// database must not hold every later reply behind it indefinitely.
const CORE_INGRESS_PROCESSING_TIMEOUT: Duration = Duration::from_secs(10);
/// Commands that require an ingress acknowledgement must not wait forever for
/// either queue capacity or a stalled worker. An acknowledgement timeout is
/// intentionally reported as indeterminate because the command was accepted.
const CORE_INGRESS_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
/// An admitted action must not hold the serialized ingress worker while a
/// host adapter waits forever on a database, authorization, or platform API.
/// The arbiter marks an admitted reservation indeterminate if this future is
/// cancelled, so the timeout cannot make a later retry duplicate a send.
/// Keep this above the transport's bounded enqueue + response waits so the
/// adapter can persist its own definite or indeterminate terminal outcome.
#[cfg(test)]
const CORE_ACTION_DISPATCH_TIMEOUT: Duration = Duration::from_secs(30);
/// First action acknowledgement deadline after the command has entered ingress.
/// A command that is still pending at this boundary is atomically cancelled;
/// one already claimed by the worker receives a separate completion grace.
#[cfg(test)]
const CORE_ACTION_INITIAL_ACKNOWLEDGEMENT_TIMEOUT: Duration = Duration::from_secs(50);
/// Once the ingress worker has claimed an action, leave enough time for its
/// complete bounded dispatch even if it started just before the initial
/// acknowledgement deadline, including bounded runtime feedback admission.
#[cfg(test)]
const CORE_ACTION_COMPLETION_GRACE: Duration =
    CORE_ACTION_DISPATCH_TIMEOUT.saturating_add(Duration::from_secs(10));
/// High-priority runtime events use backpressure in `RuntimeIngress::submit`.
/// Keep that wait finite so one unhealthy runtime cannot stop the ingress loop.
const CORE_RUNTIME_SUBMIT_TIMEOUT: Duration = Duration::from_secs(5);
/// A durable reply mapping is authoritative, but it must not turn a transient
/// database outage into a permanently blocked Core ingress worker.
const CORE_REPLY_MAPPING_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_TRACKED_USERS: usize = 256;
const MAX_TRACKED_DIRECT_CONVERSATIONS_PER_USER: usize = 256;
const MAX_BLOCKED_USERS: usize = 256;
const MAX_BLOCKED_GROUPS: usize = 256;
const MAX_PRIVATE_HANDLER_GATES: usize = 1_024;
// 与 Core 的入站内容边界同源：这里写小会让超长消息被她**静默截断**（丢数据、无报错），
// 写大则会在 Core 那边炸成校验失败。出处只能是 Core。
const MAX_MESSAGE_CHARS: usize = yunxi_core::MAX_MESSAGE_CONTENT_CHARS;
const MAX_MESSAGE_BYTES: usize = yunxi_core::MAX_MESSAGE_CONTENT_BYTES;
const MAX_AMBIENT_ATTENTION_GATES: usize = 256;
/// 群成员熟悉度缓存的单条记录过期时间（秒）。由 ingress worker 在解析
/// 身份后异步刷新，同步的 classify 门只读缓存，避免每消息查库。
const FAMILIARITY_CACHE_TTL: Duration = Duration::from_secs(3600);
/// 群成员熟悉度缓存最大条目数。
const MAX_FAMILIARITY_ENTRIES: usize = 256;
/// 一次熟悉度刷新的最长等待；超时按无缓存处理（fail-soft）。
const FAMILIARITY_REFRESH_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
struct AmbientAttentionGate {
    eligible_messages_since_sample: u32,
    last_candidate: Option<Instant>,
    decision_attempts: VecDeque<Instant>,
    /// 熟人确定性放行的限流记录（有界窗口）。
    familiar_attempts: VecDeque<Instant>,
    /// 本群近因窗口(最近若干条未点名消息文本),用于软注意力相关度。
    recent_messages: VecDeque<String>,
}

impl AmbientAttentionGate {
    fn remember(&mut self, text: &str) {
        let tracked = crate::model::relevance::tracked_message(text);
        if tracked.is_empty() {
            return;
        }
        self.recent_messages.push_back(tracked);
        while self.recent_messages.len() > AMBIENT_PRIOR_MESSAGES {
            self.recent_messages.pop_front();
        }
    }
}

/// 未点名消息能否进入采样:长度门槛在"接续对话"窗口或"熟人放行"内
/// 放宽到 2 字(芸汐刚在本群回复过、或说话人是熟人时,对方一句短话也
/// 可能值得接);窗口外保持严格阈值,纯图片不受限。
/// **旁听采样为什么没把这条消息交给模型**——一个可读的原因。
///
/// # 为什么要有它
///
/// 这条通路此前**一个日志都不打**：`should_request` 返回 `bool`，谁也不知道
/// 是"消息太短"还是"还没攒够 4 条"还是"冷却里"还是"掷骰子没中"。
/// 真机的后果是可观测的：2026-09-21 连续 8 小时 27 条群消息、
/// **0 次 `purpose=core_reply`**——而"她没开口"到底是被门限挡住、还是这条通路
/// 根本没接线，从日志里**分不出来**。这与 §9.50/§9.54/§9.56 是同一种病：
/// **只在有结论时留痕，于是"没结论"与"没运行"长得一样。**
///
/// 所以把 `bool` 换成一个带原因的枚举：调用方拿它去报状态，人拿它去决定
/// 要不要调门限——**在不知道哪道门在挡着之前，调门限就是猜**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AmbientDecision {
    /// 交给语义评估（真的走到模型那一步）。
    Request { percent: u32 },
    /// 总开关关着。
    Disabled,
    /// 消息太短（纯图片那条路另有判据，在调用方）。
    TooShort {
        chars: usize,
        required: usize,
        lenient: bool,
    },
    /// 本群可见回复预算已用完（限频/间隔）。
    BudgetExhausted,
    /// 接续窗口内，但决策频率上限用满了。
    ContinuationRateLimited,
    /// 熟人放行的独立窗口用满了。
    FamiliarRateLimited,
    /// 窗口外：还没攒够 `min_eligible_messages` 条。
    WaitingForMoreMessages { have: u32, need: u32 },
    /// 距上一次候选太近。
    CandidateCooldown { remaining_secs: u64 },
    /// 决策频率上限用满（每个窗口最多给模型看几次）。
    DecisionRateLimited,
    /// 掷骰子没中——**这一条是概率，不是拦截**。
    NotSampled { percent: u32 },
}

impl AmbientDecision {
    /// 交不交给模型。
    #[must_use]
    pub(super) const fn requests(self) -> bool {
        matches!(self, Self::Request { .. })
    }

    /// 报警用的**短名**：它是"状态变了吗"的比较键，所以**不带数字**
    /// ——带数字的话每来一条消息都算"变了"，日志又会变成每消息一行。
    #[must_use]
    pub(super) const fn kind(self) -> &'static str {
        match self {
            Self::Request { .. } => "request",
            Self::Disabled => "disabled",
            Self::TooShort { .. } => "too_short",
            Self::BudgetExhausted => "budget_exhausted",
            Self::ContinuationRateLimited => "continuation_rate_limited",
            Self::FamiliarRateLimited => "familiar_rate_limited",
            Self::WaitingForMoreMessages { .. } => "waiting_for_more_messages",
            Self::CandidateCooldown { .. } => "candidate_cooldown",
            Self::DecisionRateLimited => "decision_rate_limited",
            Self::NotSampled { .. } => "not_sampled",
        }
    }

    /// 一行给人读的话（带数字的那一份）。
    #[must_use]
    pub(super) fn describe(self) -> String {
        match self {
            Self::Request { percent } => format!("交给语义评估（调制后概率 {percent}%）"),
            Self::Disabled => "旁听接话总开关关着".to_owned(),
            Self::TooShort {
                chars,
                required,
                lenient,
            } => format!(
                "消息太短（{chars} 字，需要 {required}{}）",
                if lenient {
                    "，接续/熟人窗口内放宽到 2"
                } else {
                    ""
                }
            ),
            Self::BudgetExhausted => "本群可见回复预算用完了（限频或回复间隔）".to_owned(),
            Self::ContinuationRateLimited => "接续窗口内，但决策频率上限用满了".to_owned(),
            Self::FamiliarRateLimited => "熟人放行的独立窗口用满了".to_owned(),
            Self::WaitingForMoreMessages { have, need } => {
                format!("等更多群消息（{have}/{need}）")
            }
            Self::CandidateCooldown { remaining_secs } => {
                format!("距上次候选还差 {remaining_secs} 秒")
            }
            Self::DecisionRateLimited => {
                "决策频率上限用满（这一窗口给模型看的次数到了）".to_owned()
            }
            Self::NotSampled { percent } => {
                format!("掷骰子没中（调制后概率 {percent}%）——这是概率，不是拦截")
            }
        }
    }
}

fn message_length_passable(
    text_chars: usize,
    has_image: bool,
    min_message_chars: usize,
    lenient_active: bool,
) -> bool {
    has_image || text_chars >= min_message_chars || (lenient_active && text_chars >= 2)
}

const AMBIENT_PRIOR_MESSAGES: usize = 12;

#[derive(Debug, Clone, Copy)]
struct AmbientAttentionPolicy {
    enabled: bool,
    min_eligible_messages: u32,
    candidate_cooldown_secs: u64,
    response_probability_percent: u8,
    min_message_chars: usize,
    decision_rate_window_secs: u64,
    decision_rate_limit: usize,
    familiar_enabled: bool,
    familiar_rate_window_secs: u64,
    familiar_rate_limit: usize,
    /// 1.0 = no relationship cooling. Tension / group pressure scale this
    /// for unsolicited and continuation only; `@` never consults it.
    interjection_scale: f32,
}

/// 旁听采样上一次报出来的**种类**（不带数字，见 [`AmbientDecision::kind`]）。
static LAST_AMBIENT_DECISION: std::sync::Mutex<Option<(&'static str, std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// 心跳间隔：状态没变也至少这么久报一次。
const AMBIENT_DECISION_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(1800);

/// **每一条**采样结论的累计计数（本进程内）。
///
/// # 为什么日志不够，非要另加一个计数器
///
/// 下面那行日志**只在结论变化时报**（外加 30 分钟心跳），所以
/// "`waiting_for_more_messages` 11 次"说的是"报了 11 次"，**不是"挡下 11 条"**。
/// 而第 3 步要判的恰恰是"这条公式到底挡下了多少条、各挡在哪个理由上"——
/// 例如"掷骰子没中"与"额度用完了"是两件完全不同的事：前者是"她本来就可能接，
/// 但这次没轮到"，后者是"她今天已经说得够多了"。
///
/// 真机上反事实读数出现分歧（她说会开口、而代码沉默）时，**没有这一格就解释不了**：
/// 分不清是"骰子没中"还是"额度用完"。所以这一格不是"多记一个数"，
/// 它是"分歧逐条可解释"的前置条件（§9.72 第三节把它列为没做的事）。
static AMBIENT_TALLY: std::sync::Mutex<Option<std::collections::BTreeMap<&'static str, u64>>> =
    std::sync::Mutex::new(None);

/// 记一条采样结论。**锁失败直接返回**：这是旁路读数，绝不该影响入站处理。
fn tally_ambient_decision(decision: AmbientDecision) {
    let Ok(mut slot) = AMBIENT_TALLY.lock() else {
        return;
    };
    *slot
        .get_or_insert_with(std::collections::BTreeMap::new)
        .entry(decision.kind())
        .or_default() += 1;
}

/// **仅供测试**：把计数器清零。它在一个测试进程里是共享的，用例之间会互相污染。
#[cfg(test)]
pub(super) fn reset_ambient_tally() {
    if let Ok(mut slot) = AMBIENT_TALLY.lock() {
        *slot = None;
    }
}

/// 本进程累计的采样结论分布，**一行给人读的摘要**。
///
/// 两个读者共用它：变化/心跳那一行采样日志，以及维护轮那一行。抽出来是因为
/// 两处的口径必须逐字相同——否则"报 11 次"与"挡下 11 条"那类误读又会回来。
#[must_use]
pub(crate) fn ambient_tally_summary() -> String {
    let tally = ambient_tally_snapshot();
    if tally.is_empty() {
        return "本进程累计：还没有采过样（重启即清零）".to_owned();
    }
    let total: u64 = tally.iter().map(|(_, count)| *count).sum();
    let detail: Vec<String> = tally
        .iter()
        .map(|(kind, count)| format!("{kind} {count}"))
        .collect();
    format!("本进程累计 共 {total} 条——{}", detail.join("、"))
}

/// 本进程累计的采样结论分布（给维护轮读）。**只读**。
#[must_use]
pub(crate) fn ambient_tally_snapshot() -> Vec<(&'static str, u64)> {
    AMBIENT_TALLY
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(|tally| tally.clone()))
        .map(|tally| tally.into_iter().collect())
        .unwrap_or_default()
}

/// **延后晋升**：判断类规则挡下的一条消息，等反事实提问的答案回来再决定要不要补交。
///
/// # 为什么必须是"延后"
///
/// 采样器跑在**入站路径上、同步**（`classify_group` → `should_request` → 当场决定给不给
/// Core 决策权），而权重的答案是**旁路、异步**的：真机 14 次往返实测中位 2 秒、最大 8 秒。
/// 所以"把判断交给权重"没法就地替换——只能**先挡下、答案回来再补**（§9.81）。
///
/// # 三条边界，写在这里而不是靠记性
///
/// 1. **有界**：最多留 `MAX_SHADOW_PROMOTIONS` 条，满了丢最旧的。丢得起——
///    它只是读数的一次机会，而入站队列丢不起；
/// 2. **新鲜**：超过 `SHADOW_PROMOTION_WINDOW` 不再补交。晚两秒补一句与晚两分钟
///    补一句是两件事；
/// 3. **不追话**：她期间已经在同一个群里说过话（接续窗口开着）就不补——
///    否则会变成"追着同一群人再说一句"。
///
/// 默认**关**（`[group_interjection] promote_shadow_candidates`）：打开了才留、才补。
const MAX_SHADOW_PROMOTIONS: usize = 32;
const SHADOW_PROMOTION_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

struct ShadowPromotion {
    /// 平台消息号：留住时就有（它本来就在入站消息上）。
    external_message_id: i32,
    /// **这条消息对应的 `EventId`**（见 `stamp_shadow_promotion_event`）。
    ///
    /// 留住发生在 `try_enqueue`（那时还没有事件），而答案回来时手上只有 `EventId`
    /// ——所以事件一铸出来就回来盖上这一格。**不能改成"答案回来时按 `EventId`
    /// 反查平台号"**：那张登记表（`recall::CORE_TURN_SOURCES`）在**回合结束时会被
    /// 取走**，而旁路提问要 1~2 秒才回来，回合早就结束了——2026-09-22 真机两条
    /// 读数都是这个下场（`反查不到平台消息号（补不了）`），也就是说
    /// **`dice` 打开之后一条都补不出去，症状正是"开关开了却什么都没发生"**。
    event_id: Option<yunxi_core::EventId>,
    retained_at: std::time::Instant,
    group_id: i64,
    ingress: mpsc::Sender<IngressCommand>,
    message: InboundMessage,
}

static SHADOW_PROMOTIONS: StdMutex<Option<std::collections::VecDeque<ShadowPromotion>>> =
    StdMutex::new(None);

/// 本进程累计留住了多少条候选（干跑与真补都算）。
///
/// **为什么要有这个数**：留住那一步是"无声"的——开关关着时不发任何东西，
/// 于是"管子还活着吗"在生产上**没有任何读数**。真等开关打开那天才发现它早就断了，
/// 是这类机制最典型的失败方式（本仓库叫"没有生产者"）。
static SHADOW_RETENTIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 延后晋升的当前状态：`(本进程累计留住, 当前持有)`。
#[must_use]
pub(crate) fn shadow_promotion_snapshot() -> (u64, usize) {
    let retained = SHADOW_RETENTIONS.load(std::sync::atomic::Ordering::Relaxed);
    let held = SHADOW_PROMOTIONS
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(std::collections::VecDeque::len))
        .unwrap_or(0);
    (retained, held)
}

/// **晋升这条路走到哪一步断的**——本进程累计，重启清零。
///
/// # 为什么留住数还不够
///
/// `SHADOW_RETENTIONS` 只回答"有没有留住候选"。可从"留住"到"真的补交出去"之间
/// 还有**五个各自无声的出口**：反查不到平台消息号、保留队列里没有这条、档位不允许、
/// 四个事实里有一条不满足、投递失败。开关打开之后"什么都没发生"这句话，在这五处
/// 任何一处断掉时都成立——而那正是 §9.81 自己写下的最难查的一类症状。
///
/// 所以每一个出口都要有自己的计数，并且**挂在提问那一行上打出来**（≈12 条/小时，
/// 于是它 5 分钟就有一次心跳；挂维护轮不行——那一轮 12 小时才转一圈，进程重启即清零）。
///
/// 变异：把任一个出口的 `bump` 删掉 ⇒ 对应那条断言红。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PromotionTally {
    /// 她本来就不会开口（`would_stay_silent` 那 12/13）⇒ 没什么可补的，只做链路体检。
    pub(crate) not_diverged: u64,
    /// 有分歧，但保留队列里没有这条原消息（链子第二段断了：多半是没被留住）。
    pub(crate) queue_miss: u64,
    /// 档位不允许补这条规则挡下的（`dice` 档下 `not_sampled` 以外的都落这里；
    /// 开关是 `off` 时也落这里——**关着就是"这一档谁都不补"**）。
    pub(crate) scope_blocked: u64,
    /// 档位放行、但四个事实里有一条不满足（过期 / 她刚说过话 / 已经答过 / 预算不够）。
    pub(crate) fact_blocked: u64,
    /// 六件事都过，但投递进站队列失败。
    pub(crate) send_failed: u64,
    /// **真的把这条补交给 Core 了**（这一格在真机上出现，才叫"管子通了"）。
    pub(crate) promoted: u64,
}

impl PromotionTally {
    /// 一行人读摘要（挂在提问那一行后面）。
    #[must_use]
    pub(crate) fn describe(&self) -> String {
        format!(
            "晋升账本（本进程）：读到分歧 {} 条——补交 {}／档位挡下 {}／事实挡下 {}／\
             没留住 {}／投递失败 {}；另有 {} 条读数\"她本就不开口\"",
            self.queue_miss
                + self.scope_blocked
                + self.fact_blocked
                + self.send_failed
                + self.promoted,
            self.promoted,
            self.scope_blocked,
            self.fact_blocked,
            self.queue_miss,
            self.send_failed,
            self.not_diverged,
        )
    }
}

/// 记一格。调用点写 `bump_promotion(|tally| &mut tally.promoted)`。
///
/// **为什么是"传一个字段选择器"而不是七个函数**：字段名只在结构体里写一次，
/// 调用点选错了格子编译就过不去；七个手写函数里，复制粘贴很容易让两个出口
/// 记进同一个格子——那种错在读数上完全看不出来（总数照样对，只是分布错了）。
///
/// **锁只在这一次自增里持有**（`promote_shadow_candidate` 是 async 的，
/// `StdMutexGuard` 跨 await 会让 future 不再是 `Send`）。
fn bump_promotion(pick: impl FnOnce(&mut PromotionTally) -> &mut u64) {
    if let Ok(mut tally) = PROMOTION_TALLY.lock() {
        *pick(&mut tally) += 1;
    }
}

static PROMOTION_TALLY: StdMutex<PromotionTally> = StdMutex::new(PromotionTally {
    not_diverged: 0,
    queue_miss: 0,
    scope_blocked: 0,
    fact_blocked: 0,
    send_failed: 0,
    promoted: 0,
});

/// 本进程的晋升账本快照。
#[must_use]
pub(crate) fn promotion_tally() -> PromotionTally {
    PROMOTION_TALLY
        .lock()
        .map(|tally| *tally)
        .unwrap_or_default()
}

/// **补交之前要问的六件事**（一次问完，判据是纯函数）。
///
/// 分开成结构体而不是六个参数，是因为每一条都是一次"差点没想到"：
/// 前三条来自 §9.81（开关／新鲜／不追话），后两条是补交**绕过采样器**之后
/// 必须自己补回来的——采样器里原本还替它挡着两道：
///
/// - `already_answered`：这条消息**已经被答过**（她回过它，或回过同一批源消息里的一条）。
///   没有这一条，补交就会让她把同一句话答第二遍——而"她答过了"这件事在召回联动
///   那份账里本来就有（`source_messages_already_answered`），第一版只靠"接续窗口"
///   近似，抓不到"她答的是别人那条"的情形；
/// - `budget_available`：这个群的**可见回复预算**还够不够。补交走的是"直接给 Core
///   决策权"，绕过了采样器里那道 `group_reply_budget_available_now` 查询——
///   不补回来的话，预算用完时还会白花一次 Core 回合。
#[derive(Debug, Clone, Copy)]
struct PromotionGate {
    /// 开到哪一档（`Off` / `Dice` / `All`）。
    scope: crate::config::ShadowPromotionScope,
    /// **这一条当初是被哪条规则挡下的**（入站行里那一格 `ambient=`）。
    /// `Dice` 那一档只补 `not_sampled`——§9.76 建议的第一步：那里本来就没有判据。
    blocked_by: Option<&'static str>,
    age: std::time::Duration,
    window: std::time::Duration,
    continuation_active: bool,
    already_answered: bool,
    budget_available: bool,
}

/// **这一条要不要补交**（纯判据，给调用方与用例共用）。
///
/// 变异：把 `age <= window` 取反 ⇒ 红；去掉 `!continuation_active` ⇒ 红；
/// 去掉 `!already_answered` ⇒ 红；去掉 `budget_available` ⇒ 红；去掉 `enabled` ⇒ 红。
#[must_use]
fn should_promote(gate: PromotionGate) -> bool {
    scope_allows(gate.scope, gate.blocked_by) && facts_clear(gate)
}

/// 这一档要不要补**这条规则挡下的**消息。
#[must_use]
fn scope_allows(
    scope: crate::config::ShadowPromotionScope,
    blocked_by: Option<&'static str>,
) -> bool {
    use crate::config::ShadowPromotionScope;
    match scope {
        ShadowPromotionScope::Off => false,
        ShadowPromotionScope::Dice => blocked_by == Some("not_sampled"),
        ShadowPromotionScope::All => true,
    }
}

/// **不补的时候，这一条该记进哪一格**（账本用）。
///
/// 抽成纯函数只为一件事：这个分支决定的是"读数里那两个数哪个涨"，
/// 而它判反的症状是**分布错了、总数照样对**——真机上看起来只是"档位挡下的特别多"，
/// 没人能从数上发现。调用点在 `promote_shadow_candidate` 里，那里要跑完整条链子
/// （留住、登记表、两个查询）才到得了，所以规则不能留在那儿。
///
/// 变异：两个分支对调 ⇒ `the_blocked_bucket_separates_scope_from_facts` 红。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromotionBlock {
    /// 档位不允许补这条规则挡下的（`dice` 档下 `not_sampled` 以外的）。
    Scope,
    /// 档位允许，是某个事实不满足。
    Fact,
}

#[must_use]
fn promotion_block(gate: PromotionGate) -> PromotionBlock {
    if scope_allows(gate.scope, gate.blocked_by) {
        PromotionBlock::Fact
    } else {
        PromotionBlock::Scope
    }
}

/// 与档位无关的四个事实：新鲜、没在追话、没答过、预算够。
///
/// 拆出来是为了**干跑**：开关关着时也要能回答"如果开着，这一条会不会被补交、
/// 卡在哪一条"——那个答案就是"打开之前唯一的真机证据"。
#[must_use]
fn facts_clear(gate: PromotionGate) -> bool {
    gate.age <= gate.window
        && !gate.continuation_active
        && !gate.already_answered
        && gate.budget_available
}

/// 干跑那一行怎么读：卡在哪一条（都过就是"会补交"）。
#[must_use]
fn describe_promotion_facts(gate: PromotionGate) -> &'static str {
    if gate.age > gate.window {
        "消息已经过期"
    } else if gate.continuation_active {
        "她刚在这个群里说过话"
    } else if gate.already_answered {
        "这条已经答过了"
    } else if !gate.budget_available {
        "这个群的可见回复预算用完了"
    } else {
        "会补交"
    }
}

/// **把"补交"这件事标在事件上**（两件事：跳过 Core 的减量、登记这个回合的结局）。
///
/// 抽成函数是为了它**能被用例盯住**：写在提交那条长函数里的话，"登记"这一步漏了
/// 也不会有任何测试红（跑变异时发现的——去掉登记那行，1422 条用例全绿）。
#[must_use]
fn apply_promotion_marker(event: WorldEvent, message: &InboundMessage) -> WorldEvent {
    if !message.already_observed {
        return event;
    }
    remember_promoted_turn(event.id());
    event.mark_already_observed()
}

/// **补交出去的回合**（`EventId`）：开关打开之后，"补交到底有没有变成一次真的开口"
/// 只有走完那一轮才知道。
///
/// 为什么值得单独记：补交那条路的日志到"已把这条补交给 Core 当候选"就断了——
/// 而**候选不等于开口**（Core 还要判一次、模型还要写一条正文）。翻开开关之后
/// 最该看的正是"补了几条、其中几条真的发出去了"，这一格不给出来，就只能靠
/// 覆盖率读数间接推断。
static SHADOW_PROMOTED_TURNS: StdMutex<Option<std::collections::VecDeque<yunxi_core::EventId>>> =
    StdMutex::new(None);

/// 补交的回合有界表：满了丢最旧的（丢的是"这一轮的结局"，不影响她说话）。
const MAX_SHADOW_PROMOTED_TURNS: usize = 64;

/// 记下"这一轮是补交来的"（在事件提交时调）。
fn remember_promoted_turn(event_id: yunxi_core::EventId) {
    let Ok(mut slot) = SHADOW_PROMOTED_TURNS.lock() else {
        return;
    };
    let queue = slot.get_or_insert_with(std::collections::VecDeque::new);
    queue.push_back(event_id);
    while queue.len() > MAX_SHADOW_PROMOTED_TURNS {
        queue.pop_front();
    }
}

/// **这一轮是不是补交来的**：是就取走（同一轮只会结束一次，留着会让下一轮误报）。
#[must_use]
fn take_promoted_turn(event_id: yunxi_core::EventId) -> bool {
    let Ok(mut slot) = SHADOW_PROMOTED_TURNS.lock() else {
        return false;
    };
    let Some(queue) = slot.as_mut() else {
        return false;
    };
    let Some(index) = queue.iter().position(|candidate| *candidate == event_id) else {
        return false;
    };
    queue.remove(index).is_some()
}

/// 队列里还有没有这条消息（**只查不取**）。
///
/// 给"这一条读数本来就不会开口"那一支做链路体检用：查不到就说明留住那一步没覆盖到它
/// （例如未点名的纯图片没有采样结论），而那种洞只有在打开开关之后才会变成
/// "说好的补交没发生"。
/// **事件一铸出来就回来盖上事件号**（留住发生在入队那一刻，那时还没有事件）。
///
/// 为什么必须有这一步：旁路提问的答案按 `EventId` 回来，而保留队列按平台消息号存。
/// 两者之间**不能**去借 `recall::CORE_TURN_SOURCES` 那张登记表——它在回合结束时
/// 会被 `take_core_turn_sources` 取走，而提问要 1~2 秒才回来。2026-09-22 真机
/// 两条读数都是这个下场（`这条读数反查不到平台消息号（补不了）`），
/// 也就是 **`dice` 打开之后一条都补不出去**——症状"开关开了却什么都没发生"。
///
/// 这一步在事件提交时跑，**一定早于**闸门上的那次提问（提问发生在规划阶段），
/// 所以这场竞态从结构上没有了。
///
/// 没留住的消息（没采样结论、不是群观察副本）在这里是**空操作**：读数回来时会
/// 记进"没留住"那一格，而不是被静默丢掉。
fn stamp_shadow_promotion_event(external_message_id: i32, event_id: yunxi_core::EventId) {
    let Ok(mut slot) = SHADOW_PROMOTIONS.lock() else {
        return;
    };
    let Some(queue) = slot.as_mut() else {
        return;
    };
    if let Some(entry) = queue
        .iter_mut()
        .find(|entry| entry.external_message_id == external_message_id)
    {
        entry.event_id = Some(event_id);
    }
}

/// **这一轮的"号"一次登记齐**：给留住的那条盖上事件号 ＋ 登记源消息。
///
/// 为什么合成一处：两件事都要求"事件刚铸出来"这个时机，而它们各自无声——
/// 少登记源消息的症状是"撤回联动失灵"，少盖号那一边的症状是
/// **"开关打开了一条都补不出去"且不报任何错**（2026-09-22 真机坐实）。
/// 分开写就有漏掉一边的可能，而**漏掉哪一边都不会让测试变红**：
/// 用例若自己分别调用这两个函数，它测的就只是"两个函数各自能跑"，
/// 而不是"生产那一步真的登记了"——我跑变异时正是这样：把生产调用删掉，
/// 三条用例全绿。
pub(crate) async fn register_turn_sources(
    event_id: yunxi_core::EventId,
    scope: crate::model::ReplyScope,
    external_message_id: i32,
) {
    stamp_shadow_promotion_event(external_message_id, event_id);
    crate::model::remember_core_turn_sources(event_id, scope, vec![external_message_id]).await;
}

/// 按事件号取出留住的那条（**取走**）——补交用它，不再反查平台号。
fn take_shadow_promotion_for_event(event_id: yunxi_core::EventId) -> Option<ShadowPromotion> {
    let Ok(mut slot) = SHADOW_PROMOTIONS.lock() else {
        return None;
    };
    let queue = slot.as_mut()?;
    let index = queue
        .iter()
        .position(|entry| entry.event_id == Some(event_id))?;
    queue.remove(index)
}

/// 队列里有没有这条读数对应的候选（**只查不取**，链路体检用）。
#[must_use]
fn shadow_promotion_present_for_event(event_id: yunxi_core::EventId) -> bool {
    SHADOW_PROMOTIONS
        .lock()
        .ok()
        .and_then(|slot| {
            slot.as_ref()
                .map(|queue| queue.iter().any(|entry| entry.event_id == Some(event_id)))
        })
        .unwrap_or(false)
}

/// 留住一条**可能被补交**的消息。不是"被挡下的可开口群消息"时什么都不做。
///
/// **不再看开关**：开关关着时它是**干跑**的依据——"如果开着，这一条会不会被补交"
/// 要能回答，否则那个开关在打开之前没有任何真机证据。代价是一次 clone + 一个有界
/// push（最多 32 条），入站路径上可以忽略。
fn retain_shadow_promotion(ingress: &mpsc::Sender<IngressCommand>, message: &InboundMessage) {
    // 只留"本来可能开口、却被挡下"的那一批：观察副本 + 有采样结论。
    // 点名/引用走的不是这条路（`visible_reply_allowed` 为真），不需要补。
    if message.visible_reply_allowed || message.ambient_kind.is_none() {
        return;
    }
    let Some(external_message_id) = message
        .external_message_id
        .and_then(|value| i32::try_from(value).ok())
    else {
        return;
    };
    let Some(group_id) = (match message.address {
        ConversationAddress::Group { group_id } => Some(group_id),
        ConversationAddress::Direct { .. } => None,
    }) else {
        return;
    };
    let Ok(mut slot) = SHADOW_PROMOTIONS.lock() else {
        return;
    };
    let queue = slot.get_or_insert_with(std::collections::VecDeque::new);
    SHADOW_RETENTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    queue.push_back(ShadowPromotion {
        // 事件还没铸出来（留住发生在入队那一刻），盖上它的是
        // `stamp_shadow_promotion_event`——那一步在事件提交时跑。
        event_id: None,
        external_message_id,
        retained_at: std::time::Instant::now(),
        group_id,
        ingress: ingress.clone(),
        message: message.clone(),
    });
    while queue.len() > MAX_SHADOW_PROMOTIONS {
        queue.pop_front();
    }
}

/// **答案回来了：这一条要补交吗。** 返回是否真的补交出去了（给日志用）。
///
/// 同步函数：它只做三件本地的判断 + 一次 `try_send`，不等待模型、不落库。
/// 补交出去的是一条**新的**入站事件（`planner_attention_requested = true`），
/// 与原来那条观察副本各自独立——原来的门该怎么判还怎么判。
/// **每一条读数都从这里过一遍**（不只是分歧）：先看那条链子的前两段还在不在，
/// 是分歧才继续判四个事实、才可能真的补交。
///
/// 为什么要在没有分歧时也走：链子有三段（`EventId → 平台消息号` → 保留队列里的
/// 原消息 → 四个事实），而"取不回原消息"只有走一遍才知道（纯图片那条压根没被留住）。
/// 只在分歧时走的话，这条链子一天只被验证几次；它一旦断了，症状是
/// "打开了开关却什么都没发生"——那是最难查的一类。
pub(crate) async fn note_shadow_reading(event_id: yunxi_core::EventId, decision: &str) -> bool {
    let would_speak = crate::yunxi::eval_metrics::is_counterfactual_divergence(decision, false);
    promote_shadow_candidate(event_id, would_speak).await
}

/// 真正判"要不要补交"的那一段。`would_speak` 为假时只做链路体检，不补。
async fn promote_shadow_candidate(event_id: yunxi_core::EventId, would_speak: bool) -> bool {
    let scope = crate::config::promote_shadow_candidates_scope();
    // **按事件号找留住的那条**（`stamp_shadow_promotion_event` 在事件提交时盖的号）。
    //
    // 以前这里是"按 `EventId` 去 `recall` 那张登记表反查平台消息号"，而那张表
    // **在回合结束就被取走**——提问要 1~2 秒才回来，回合早就结束了，
    // 于是这条链子在真机上一次都走不通（2026-09-22 两条读数的日志
    // `反查不到平台消息号（补不了）` 就是它）。现在两边的号都在同一处登记，
    // 竞态从结构上没有了。**那一步是 async 的，这里不再需要任何 await 前的查询。**
    if !would_speak {
        // **她本来就不会开口 ⇒ 没什么可补的。** 但链路体检照样做一遍：
        // 确认"这条读数的候选还在队列里"（只查不取，取了就会让后面真的分歧时
        // 找不到它）。绝大多数读数是这一支（真机 11:1），
        // 所以这里**刻意不打成功日志**，只在查不到时说一句。
        if !shadow_promotion_present_for_event(event_id) {
            bump_promotion(|tally| &mut tally.queue_miss);
            kovi::log::info!(
                "决策 shadow 延后晋升：保留队列里没有这条读数对应的消息（多半是没被留住）：event_id={event_id}"
            );
        }
        bump_promotion(|tally| &mut tally.not_diverged);
        return false;
    }
    // **锁在这一段里就放掉**：下面要 await（两个 tokio 锁保护的账），
    // 而 `std::sync::MutexGuard` 跨 await 会让整个 future 不再是 `Send`
    // ——`spawn_ask` 里那个 spawn 会直接编译不过（第一版就是这么被挡下的）。
    let entry = take_shadow_promotion_for_event(event_id);
    let Some(entry) = entry else {
        // 走到这里说明这条消息**没被留住**（例如未点名的纯图片：采样器不适用，
        // 也就没有采样结论，因此不进保留队列）。它不影响读数，但会影响"打开开关之后
        // 这条能不能补"——所以要说出来，而不是静默返回。
        bump_promotion(|tally| &mut tally.queue_miss);
        kovi::log::info!(
            "决策 shadow 延后晋升：保留队列里没有这条消息（多半是没被留住）：event_id={event_id}"
        );
        return false;
    };
    // 五个事实一次问完（都不是阻塞调用：两个本地查询 + 一份内存账）。
    let reply_scope = entry.message.address.reply_scope();
    let already_answered =
        crate::model::source_messages_already_answered(reply_scope, &[entry.external_message_id])
            .await;
    let gate = PromotionGate {
        scope,
        blocked_by: entry.message.ambient_kind,
        age: entry.retained_at.elapsed(),
        window: SHADOW_PROMOTION_WINDOW,
        continuation_active: crate::model::conversation_continuation_active_now(entry.group_id),
        already_answered,
        budget_available: crate::model::group_reply_budget_available_now(entry.group_id),
    };
    if scope == crate::config::ShadowPromotionScope::Off {
        // **干跑**：不发，只把"如果开着会怎样"记下来。开关打开之前，这一行是唯一的
        // 真机证据——"会不会补、卡在哪一条、几小时一次"都能从它数出来。
        bump_promotion(|tally| &mut tally.scope_blocked);
        kovi::log::info!(
            "决策 shadow 延后晋升[干跑·开关是 off]：{}（挡下它的规则={:?} 新鲜度={:?}）",
            describe_promotion_facts(gate),
            gate.blocked_by,
            gate.age,
        );
        return false;
    }
    if !should_promote(gate) {
        // **两种"不补"分得开**：档位不允许（dice 档下 not_sampled 以外的）与
        // 档位允许但某个事实不满足。合成一个数的话，`dice` 档下看到的"一条都没补"
        // 就分不清是"没轮到这一档"还是"轮到了一条都过不了四个事实"。
        match promotion_block(gate) {
            PromotionBlock::Scope => bump_promotion(|tally| &mut tally.scope_blocked),
            PromotionBlock::Fact => bump_promotion(|tally| &mut tally.fact_blocked),
        }
        kovi::log::info!(
            "决策 shadow 延后晋升跳过：event_id={event_id} 原因={}（已答过={} 接续开着={} 预算够={}）",
            describe_promotion_facts(gate),
            gate.already_answered,
            gate.continuation_active,
            gate.budget_available,
        );
        return false;
    }
    let mut promoted = entry.message;
    // **补交的是一条"候选"，不是一条"必须回"**：给 Core 决策权，正文仍由它决定。
    promoted.visible_reply_allowed = true;
    promoted.planner_attention_requested = true;
    // **已经观察过**：这条消息当初作为观察进过感知层，减量不能跑第二遍（§9.87）。
    promoted.already_observed = true;
    // 入站许可（`incoming_admission`）已经被第一次提交消费掉了，补交不能再带一份。
    promoted.incoming_admission = None;
    match entry.ingress.try_send(IngressCommand::Message(promoted)) {
        Ok(()) => {
            bump_promotion(|tally| &mut tally.promoted);
            true
        }
        Err(_) => {
            // 队列满或接收端没了。**这一格必须与"没够格"分开**：前者是机器的事，
            // 后者是判据的事，混在一起会让人去调判据。
            bump_promotion(|tally| &mut tally.send_failed);
            false
        }
    }
}

/// 把这一轮旁听采样的结论报成一行（变化即报，没变按心跳报）。
///
/// 静态量取锁失败时**直接返回**：这是旁路日志，绝不该因为它影响入站处理
/// （同一份纪律写在 `wire_audit` 上：审计是旁路，写不成也不影响这一轮）。
fn report_ambient_decision(group_id: i64, decision: AmbientDecision) {
    // **先计数再判要不要报**：计数是"每一条"，报是"变化才报"。
    // 顺序反过来的话，被 `should_report` 挡掉的那些就永远数不到。
    tally_ambient_decision(decision);
    let Ok(mut last) = LAST_AMBIENT_DECISION.lock() else {
        return;
    };
    let (previous, since) = match last.as_ref() {
        Some((kind, at)) => (*kind, at.elapsed()),
        None => ("", std::time::Duration::ZERO),
    };
    if !crate::yunxi::state_heartbeat::should_report(
        previous,
        decision.kind(),
        since,
        AMBIENT_DECISION_HEARTBEAT,
    ) {
        return;
    }
    // **把累计分布挂在同一行上。** 只在维护轮打是不够的：维护轮 12 小时才转一圈，
    // 而进程重启即清零——部署一频繁，那一行永远打在"还没采过样"的那一刻。
    // 挂在变化/心跳这一行上，它至少每 30 分钟（有群聊流量时）出现一次。
    kovi::log::info!(
        "Yunxi 群聊旁听采样：group_id={group_id} 结论={} {}；{}",
        decision.kind(),
        decision.describe(),
        ambient_tally_summary()
    );
    *last = Some((decision.kind(), std::time::Instant::now()));
}

#[derive(Debug)]
struct AmbientAttentionRegistry {
    entries: HashMap<i64, AmbientAttentionGate>,
    order: VecDeque<i64>,
}

impl AmbientAttentionRegistry {
    fn new() -> Self {
        Self {
            entries: HashMap::with_capacity(MAX_AMBIENT_ATTENTION_GATES),
            order: VecDeque::with_capacity(MAX_AMBIENT_ATTENTION_GATES),
        }
    }

    fn gate_mut(&mut self, group_id: i64) -> &mut AmbientAttentionGate {
        if !self.entries.contains_key(&group_id) {
            if self.entries.len() >= MAX_AMBIENT_ATTENTION_GATES
                && let Some(evicted) = self.order.pop_front()
            {
                self.entries.remove(&evicted);
            }
            self.order.push_back(group_id);
            self.entries
                .insert(group_id, AmbientAttentionGate::default());
        }
        self.entries
            .get_mut(&group_id)
            .expect("ambient attention gate was inserted above")
    }

    #[allow(clippy::too_many_arguments)]
    fn should_request(
        &mut self,
        group_id: i64,
        message_id: i32,
        text: &str,
        has_image: bool,
        continuation_active: bool,
        familiar_active: bool,
        policy: AmbientAttentionPolicy,
    ) -> AmbientDecision {
        let lenient_active = continuation_active || familiar_active;
        if !policy.enabled {
            return AmbientDecision::Disabled;
        }
        if !message_length_passable(
            text.chars().count(),
            has_image,
            policy.min_message_chars,
            lenient_active,
        ) {
            return AmbientDecision::TooShort {
                chars: text.chars().count(),
                required: if lenient_active {
                    2
                } else {
                    policy.min_message_chars
                },
                lenient: lenient_active,
            };
        }
        let now = Instant::now();
        let gate = self.gate_mut(group_id);
        // 无论本轮是否采样,都把消息文本纳入本群近因窗口(有界),为后续
        // 的软注意力相关度提供"本群近况"。
        gate.remember(text);
        // 群聊可见回复预算耗尽时不进入模型决策:保持纯观察,避免刷新
        // 接续窗口、"每句话都回"。这是查询(不消耗名额),与 Host/Core
        // 生成路径在 `reserve_group_chat_reply` 的原子预留保持一致。
        //
        // 间隔必须是这一条真正会走的那一档。焦点里的下一句若仍拿未点名的
        // `reply_gap_secs` 来问，整段对话都坐在防刷屏墙里，接续豁免到不了。
        let budget_gap_secs = if continuation_active {
            crate::config::get()
                .group_interjection()
                .effective_continuation_reply_gap_secs()
        } else {
            crate::config::get().group_interjection().reply_gap_secs()
        };
        if !crate::model::group_reply_budget_available_for(group_id, budget_gap_secs) {
            return AmbientDecision::BudgetExhausted;
        }
        // 接续对话窗口内(芸汐刚在本群发过可见消息):放行到语义评估。
        // 说不说由模型决定，不再掷一枚张力骰子把已经在聊的下一句丢掉。
        //
        // 它**不豁免频率**：窗口内每条都进模型，就是线上「每句话都接」。
        // 接续看的额度是 `decision_rate_limit` 和 `reply_rate_limit` 里更宽的
        // 那一份，旁听仍用更紧的 `decision_rate_limit`。间隔本身保持正数，
        // 不回到 0。
        if continuation_active {
            if !decision_allowance_available(
                gate,
                now,
                &policy,
                continuation_decision_limit(&policy),
            ) {
                return AmbientDecision::ContinuationRateLimited;
            }
            gate.decision_attempts.push_back(now);
            gate.last_candidate = Some(now);
            return AmbientDecision::Request { percent: 100 };
        }
        // 熟人（熟悉度已到阈值、且开启熟人放行）的未点名消息同样确定性
        // 进入语义评估：人对熟人的话更容易接住。这里用独立的限流窗口
        // 保护模型成本，不消耗窗口外的采样频率预算。
        if policy.familiar_enabled && familiar_active {
            let familiar_rate_window = Duration::from_secs(policy.familiar_rate_window_secs);
            while gate
                .familiar_attempts
                .front()
                .is_some_and(|attempt| now.duration_since(*attempt) >= familiar_rate_window)
            {
                gate.familiar_attempts.pop_front();
            }
            if gate.familiar_attempts.len() >= policy.familiar_rate_limit {
                return AmbientDecision::FamiliarRateLimited;
            }
            let percent = 100.0 * policy.interjection_scale.clamp(0.0, 1.0);
            if !crate::interjection_modulation::hash_allows(group_id, message_id, percent) {
                return AmbientDecision::NotSampled {
                    percent: percent.round() as u32,
                };
            }
            gate.familiar_attempts.push_back(now);
            gate.last_candidate = Some(now);
            return AmbientDecision::Request {
                percent: percent.round() as u32,
            };
        }
        // 窗口外:仍要求足够多的群聊消息后再采样,避免高频插话。
        gate.eligible_messages_since_sample = gate.eligible_messages_since_sample.saturating_add(1);
        if gate.eligible_messages_since_sample < policy.min_eligible_messages {
            return AmbientDecision::WaitingForMoreMessages {
                have: gate.eligible_messages_since_sample,
                need: policy.min_eligible_messages,
            };
        }
        // 攒够了：**先把计数清零再判冷却**，与原来一致——冷却里被挡下的那些
        // 消息不该让计数一直挂着（下一轮要重新攒）。
        gate.eligible_messages_since_sample = 0;
        if let Some(last) = gate.last_candidate
            && let Some(remaining) = Duration::from_secs(policy.candidate_cooldown_secs)
                .checked_sub(now.duration_since(last))
        {
            return AmbientDecision::CandidateCooldown {
                remaining_secs: remaining.as_secs(),
            };
        }
        if !decision_allowance_available(gate, now, &policy, policy.decision_rate_limit) {
            return AmbientDecision::DecisionRateLimited;
        }

        // 软注意力:与"本群近况"的相关性调制采样概率。同等条件下,还在
        // 延续的话题更可能获得一次语义评估;完全无关的消息保留低基数
        // 概率,避免漏掉话题突变但值得接的发言。
        let relevance = crate::model::relevance::message_context_relevance(
            text,
            gate.recent_messages.iter().map(String::as_str),
        );
        let boost = (0.5 + 1.6 * relevance).clamp(0.5, 1.0);
        let boosted_percent = f32::from(policy.response_probability_percent)
            * boost
            * policy.interjection_scale.clamp(0.0, 1.0);
        let mut hasher = DefaultHasher::new();
        group_id.hash(&mut hasher);
        message_id.hash(&mut hasher);
        let sample = hasher.finish() % 1000;
        if sample as f32 >= boosted_percent * 10.0 {
            return AmbientDecision::NotSampled {
                percent: boosted_percent.round() as u32,
            };
        }

        gate.last_candidate = Some(now);
        gate.decision_attempts.push_back(now);
        AmbientDecision::Request {
            percent: boosted_percent.round() as u32,
        }
    }

    fn clear(&mut self, group_id: i64) {
        self.entries.remove(&group_id);
        self.order.retain(|candidate| *candidate != group_id);
    }
}

impl Default for AmbientAttentionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// 本群"未点名消息进入语义评估"的模型成本护栏：按窗口裁剪历史记录，并
/// 回答现在是否还有额度。
///
/// 只查询、不消费：真正进入语义评估的那一步才 `push_back`。采样分支必须
/// 等到概率抽样通过之后再消费，否则一次没抽中的消息会白白吃掉额度；接续
/// 窗口分支是确定性放行，先查后记紧挨着执行。
fn continuation_decision_limit(policy: &AmbientAttentionPolicy) -> usize {
    policy
        .decision_rate_limit
        .max(crate::config::get().group_interjection().reply_rate_limit())
}

fn decision_allowance_available(
    gate: &mut AmbientAttentionGate,
    now: Instant,
    policy: &AmbientAttentionPolicy,
    limit: usize,
) -> bool {
    let rate_window = Duration::from_secs(policy.decision_rate_window_secs);
    while gate
        .decision_attempts
        .front()
        .is_some_and(|attempt| now.duration_since(*attempt) >= rate_window)
    {
        gate.decision_attempts.pop_front();
    }
    gate.decision_attempts.len() < limit
}

/// 群成员关系温度的有界缓存：熟悉度、好感与张力。
///
/// 同步的 `classify_group` 无法安全查库，因此由 ingress worker 在解析
/// 身份后按 TTL 异步刷新；读不到时按"不认识"处理（fail-soft）。
#[derive(Debug, Default)]
struct FamiliarityCache {
    entries: HashMap<i64, (RelationWarmth, Instant)>,
    order: VecDeque<i64>,
}

/// 一次关系读取里路由决策真正需要的三个数。
///
/// 张力也在缓存里：被点名时的回复概率要用它减权——正在闹别扭时"不想理"
/// 最该起作用，而张力是唯一能表达这件事的维度。
#[derive(Debug, Clone, Copy, PartialEq)]
struct RelationWarmth {
    familiarity: f32,
    affinity: f32,
    tension: f32,
}

impl FamiliarityCache {
    fn should_refresh(&self, user_id: i64) -> bool {
        self.entries
            .get(&user_id)
            .is_none_or(|(_, recorded_at)| recorded_at.elapsed() >= FAMILIARITY_CACHE_TTL)
    }

    fn record(&mut self, user_id: i64, warmth: RelationWarmth) {
        if !self.entries.contains_key(&user_id) {
            if self.entries.len() >= MAX_FAMILIARITY_ENTRIES
                && let Some(evicted) = self.order.pop_front()
            {
                self.entries.remove(&evicted);
            }
            self.order.push_back(user_id);
        }
        self.entries.insert(user_id, (warmth, Instant::now()));
        crate::interjection_modulation::note_tension(user_id, warmth.tension);
    }

    fn warmth(&self, user_id: i64) -> Option<RelationWarmth> {
        self.entries.get(&user_id).map(|(value, _)| *value)
    }

    /// 这个人算不算"自己人"：熟悉度过线，**或**好感到线。
    ///
    /// 两维任一过线都放行未点名消息进入语义评估（是否真的回复仍由评估模型与 Core
    /// 决定）。用"或"而不是加权求和，是因为它们各自都足以说明"这条值得听"：
    /// 熟人是老邻居，有好感的是她喜欢的人，两种都不该被抽样概率挡在门外。
    fn admits_sampling(
        &self,
        user_id: i64,
        familiarity_threshold: f64,
        affinity_threshold: f64,
    ) -> bool {
        self.warmth(user_id).is_some_and(|warmth| {
            f64::from(warmth.familiarity) >= familiarity_threshold
                || f64::from(warmth.affinity) >= affinity_threshold
        })
    }
}

/// 携带熟悉度缓存与其数据源的手柄，供 ingress worker 刷新使用。
#[derive(Clone)]
struct FamiliarityRefresh {
    cache: Arc<StdMutex<FamiliarityCache>>,
    relations: Arc<super::relation_store::PostgresRelationStore>,
}

/// The result of the synchronous, non-blocking ingress operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnqueueOutcome {
    Accepted,
    DroppedAtCapacity,
    Blocked,
    SkippedInvalid,
}

/// The Core-owned handling mode selected before conversation admission.
/// Observation-only group chatter must never interrupt an in-flight reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupCoreHandling {
    Unsupported,
    Observe,
    Decide,
    /// 暂停群里的非管理员普通消息：记下观察，不生成可见回复。
    Silent,
}

/// 分类之后入站该把这条消息交给谁。
///
/// `Silent` 不能并进 `Host`：那条路会进旧聊天路径。也不能并进 `Core`：
/// Core 的可见回复不看群暂停，送进去就会在禁言期间开口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupIngressRoute {
    Host,
    Core,
    IntentionalSilence,
}

impl GroupCoreHandling {
    pub(crate) fn ingress_route(self) -> GroupIngressRoute {
        match self {
            Self::Decide => GroupIngressRoute::Core,
            Self::Silent => GroupIngressRoute::IntentionalSilence,
            Self::Observe | Self::Unsupported => GroupIngressRoute::Host,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GroupHandlingDecision {
    pub(crate) handling: GroupCoreHandling,
    /// True only for a locally sampled ambient turn. Quote candidates cross
    /// ingress first and receive visible permission only after their durable
    /// target mapping is resolved by the worker.
    pub(crate) planner_attention_requested: bool,
    /// True for an explicit message-count command that should remain Core-owned
    /// even while another reply is active. This includes @self/reply candidates;
    /// the worker still resolves whether a reply target is actually Yunxi.
    pub(crate) explicit_batch_request: bool,
    /// **这一条为什么进/没进采样**（`AmbientDecision::kind()` 的短名）。
    /// `None` = 采样器压根不适用（点名/引用/纯图片那些早返回的分支）。
    ///
    /// 为什么要一路带到入站日志：第 3 步的验收是"shadow 分歧逐条可解释"，
    /// 而分歧是"权重说会开口、代码沉默"——要解释它就得知道**当时是哪条规则挡下的**。
    /// 账本那一行只有 `attention_reason = background_observation`，看不出是骰子没中
    /// 还是"还没攒够 4 条"；以前只能拿时间戳去猜（§9.75 就是这么读出来的），
    /// 有了这一格才能**按 event_id 精确对**——而且不用加列。
    pub(crate) ambient_kind: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[cfg(test)]
enum ActionCommandState {
    Pending = 0,
    Running = 1,
    Finished = 2,
    Cancelled = 3,
}

#[derive(Debug)]
#[cfg(test)]
struct ActionCommandControl {
    state: AtomicU8,
}

#[cfg(test)]
impl ActionCommandControl {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(ActionCommandState::Pending as u8),
        }
    }

    fn state(&self) -> ActionCommandState {
        match self.state.load(Ordering::Acquire) {
            value if value == ActionCommandState::Pending as u8 => ActionCommandState::Pending,
            value if value == ActionCommandState::Running as u8 => ActionCommandState::Running,
            value if value == ActionCommandState::Finished as u8 => ActionCommandState::Finished,
            value if value == ActionCommandState::Cancelled as u8 => ActionCommandState::Cancelled,
            _ => unreachable!("action command state is always written by this type"),
        }
    }

    fn claim(&self) -> bool {
        self.state
            .compare_exchange(
                ActionCommandState::Pending as u8,
                ActionCommandState::Running as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn cancel_pending(&self) -> bool {
        self.state
            .compare_exchange(
                ActionCommandState::Pending as u8,
                ActionCommandState::Cancelled as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn finish(&self) {
        let transitioned = self.state.compare_exchange(
            ActionCommandState::Running as u8,
            ActionCommandState::Finished as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        debug_assert_eq!(transitioned, Ok(ActionCommandState::Running as u8));
    }
}

#[cfg(test)]
struct PendingActionCommandCancellation<'a> {
    control: &'a ActionCommandControl,
}

#[cfg(test)]
impl Drop for PendingActionCommandCancellation<'_> {
    fn drop(&mut self) {
        self.control.cancel_pending();
    }
}

enum IngressCommand {
    Message(InboundMessage),
    ProjectDestination {
        destination: crate::model::MessageDestination,
        priority: EventPriority,
        kind: WorldEventKind,
        acknowledge: oneshot::Sender<Result<Admission, String>>,
    },
    FlushMessageCollisions {
        sender_user_id: i64,
        address: ConversationAddress,
        acknowledge: oneshot::Sender<anyhow::Result<usize>>,
    },
    /// 宿主私聊路径自己发出去的回复，作为一条 `MessageSent` 记进 Core 的私聊会话。
    RecordHostPrivateReply {
        self_id: i64,
        user_id: i64,
        text: String,
        acknowledge: oneshot::Sender<Result<Admission, String>>,
    },
    #[cfg(test)]
    DispatchAction {
        user_id: i64,
        action: ProposedAction,
        control: Arc<ActionCommandControl>,
        acknowledge: oneshot::Sender<Result<Option<ActionResult>, IngressCommandError>>,
    },
    BeginDataErasure {
        user_id: i64,
        acknowledge: oneshot::Sender<anyhow::Result<DataErasureAck>>,
    },
    EndDataErasure {
        user_id: i64,
        blocked_user_ids: Vec<i64>,
        runtime_barrier_person_id: yunxi_core::PersonId,
        acknowledge: oneshot::Sender<anyhow::Result<()>>,
    },
    BeginGroupDataErasure {
        group_id: i64,
        acknowledge: oneshot::Sender<anyhow::Result<GroupDataErasureAck>>,
    },
    EndGroupDataErasure {
        group_id: i64,
        conversation_ids: Vec<ConversationId>,
        acknowledge: oneshot::Sender<anyhow::Result<()>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IngressCommandError {
    message: String,
    indeterminate: bool,
}

impl IngressCommandError {
    fn definite(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            indeterminate: false,
        }
    }

    fn indeterminate(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            indeterminate: true,
        }
    }

    /// 这次派发是不是"跨过了边界却说不清"（取消 / 应答丢失）。
    ///
    /// **生产读者随主动接触并入回合消失了**：那条路以前拿它决定"这一轮要不要吃掉
    /// 冷却"（`DeliveryIndeterminate`），现在同一件事由 Core 的动作结果表达
    /// （`InitiativeTurnOutcome::confirms_delivery`）。留着它是因为它钉住的是**传输层
    /// 的契约**——不确定的派发不许按"没发生"处理——而桥的取消测试正是靠它断言的。
    #[cfg(test)]
    pub(crate) const fn is_indeterminate(&self) -> bool {
        self.indeterminate
    }
}

impl fmt::Display for IngressCommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for IngressCommandError {}

async fn send_ingress_command_with_ack<T>(
    ingress: &mpsc::Sender<IngressCommand>,
    command: IngressCommand,
    acknowledged: oneshot::Receiver<T>,
    wait: Duration,
    operation: &'static str,
) -> Result<T, IngressCommandError> {
    send_ingress_command_with_ack_timeouts(ingress, command, acknowledged, wait, wait, operation)
        .await
}

async fn send_ingress_command_with_ack_timeouts<T>(
    ingress: &mpsc::Sender<IngressCommand>,
    command: IngressCommand,
    acknowledged: oneshot::Receiver<T>,
    enqueue_wait: Duration,
    acknowledgement_wait: Duration,
    operation: &'static str,
) -> Result<T, IngressCommandError> {
    // Tokio's bounded `send` is cancellation-safe: an enqueue timeout means
    // the command was not sent. It also detects a receiver that closes at the
    // capacity boundary, which `Permit::send` cannot report.
    match kovi::tokio::time::timeout(enqueue_wait, ingress.send(command)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            return Err(IngressCommandError::definite(format!(
                "Yunxi {operation} ingress is closed"
            )));
        }
        Err(_) => {
            return Err(IngressCommandError::definite(format!(
                "Yunxi {operation} ingress enqueue timed out after {}ms",
                enqueue_wait.as_millis()
            )));
        }
    }
    match kovi::tokio::time::timeout(acknowledgement_wait, acknowledged).await {
        Ok(Ok(result)) => Ok(result),
        // The command was already accepted by the bounded ingress queue. A
        // worker cancellation or crash can happen after a host side effect,
        // so a lost acknowledgement is never proof that the operation did
        // not run.
        Ok(Err(_)) => Err(IngressCommandError::indeterminate(format!(
            "Yunxi {operation} acknowledgement was dropped after enqueue; outcome may be indeterminate"
        ))),
        Err(_) => Err(IngressCommandError::indeterminate(format!(
            "Yunxi {operation} acknowledgement timed out after {}ms; outcome may be indeterminate",
            acknowledgement_wait.as_millis()
        ))),
    }
}

#[cfg(test)]
async fn send_action_ingress_command_with_ack<T>(
    ingress: &mpsc::Sender<IngressCommand>,
    command: IngressCommand,
    mut acknowledged: oneshot::Receiver<T>,
    control: &ActionCommandControl,
    enqueue_wait: Duration,
    initial_acknowledgement_wait: Duration,
    completion_grace: Duration,
) -> Result<T, IngressCommandError> {
    match kovi::tokio::time::timeout(enqueue_wait, ingress.send(command)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            return Err(IngressCommandError::definite(
                "Yunxi action dispatch ingress is closed",
            ));
        }
        Err(_) => {
            return Err(IngressCommandError::definite(format!(
                "Yunxi action dispatch ingress enqueue timed out after {}ms",
                enqueue_wait.as_millis()
            )));
        }
    }
    let _cancellation = PendingActionCommandCancellation { control };

    match kovi::tokio::time::timeout(initial_acknowledgement_wait, &mut acknowledged).await {
        Ok(Ok(result)) => return Ok(result),
        Ok(Err(_)) => {
            if control.cancel_pending() || control.state() == ActionCommandState::Cancelled {
                return Err(IngressCommandError::definite(
                    "Yunxi action dispatch acknowledgement was dropped before execution",
                ));
            }
            return Err(IngressCommandError::indeterminate(
                "Yunxi action dispatch acknowledgement was dropped after execution started; outcome may be indeterminate",
            ));
        }
        Err(_) => {}
    }

    if control.cancel_pending() || control.state() == ActionCommandState::Cancelled {
        return Err(IngressCommandError::definite(format!(
            "Yunxi action dispatch was cancelled before execution after waiting {}ms in ingress",
            initial_acknowledgement_wait.as_millis()
        )));
    }

    match kovi::tokio::time::timeout(completion_grace, &mut acknowledged).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(_)) => Err(IngressCommandError::indeterminate(
            "Yunxi action dispatch acknowledgement was dropped after execution started; outcome may be indeterminate",
        )),
        Err(_) => match acknowledged.try_recv() {
            Ok(result) => Ok(result),
            Err(_) => Err(IngressCommandError::indeterminate(format!(
                "Yunxi action dispatch did not finish within the {}ms completion grace after execution started; outcome may be indeterminate",
                completion_grace.as_millis()
            ))),
        },
    }
}

#[derive(Debug, Clone)]
struct DataErasureAck {
    canonical_person_id: Option<yunxi_core::PersonId>,
    runtime_barrier_person_id: yunxi_core::PersonId,
    blocked_user_ids: Vec<i64>,
    direct_conversation_ids: Vec<ConversationId>,
    purged_conversations: usize,
    cleared_references: usize,
    cleared_person_routes: usize,
    cleared_conversation_routes: usize,
    cleared_tracked_routes: usize,
}

#[derive(Debug, Clone)]
struct GroupDataErasureAck {
    conversation_ids: Vec<ConversationId>,
    purged_runtime_states: usize,
    cleared_references: usize,
    cleared_person_routes: usize,
    cleared_conversation_routes: usize,
}

pub(crate) struct GroupDataErasure {
    bridge: Arc<CoreBridge>,
    group_id: i64,
    conversation_ids: Vec<ConversationId>,
    #[cfg_attr(not(test), allow(dead_code))]
    ack: GroupDataErasureAck,
    finished: bool,
}

impl GroupDataErasure {
    pub(crate) fn conversation_ids(&self) -> &[ConversationId] {
        &self.conversation_ids
    }

    pub(crate) async fn finish(mut self) -> anyhow::Result<()> {
        self.bridge
            .end_group_data_erasure(self.group_id, self.conversation_ids.clone())
            .await?;
        self.finished = true;
        Ok(())
    }

    #[cfg(test)]
    fn ack(&self) -> GroupDataErasureAck {
        self.ack.clone()
    }
}

impl Drop for GroupDataErasure {
    fn drop(&mut self) {
        if !self.finished {
            kovi::log::warn!(
                "Yunxi group data-erasure barrier dropped without resume (QQ group: {})",
                self.group_id
            );
        }
    }
}

pub(crate) struct UserDataErasure {
    bridge: Arc<CoreBridge>,
    user_id: i64,
    blocked_user_ids: Vec<i64>,
    runtime_barrier_person_id: yunxi_core::PersonId,
    #[cfg_attr(not(test), allow(dead_code))]
    ack: DataErasureAck,
    finished: bool,
}

impl UserDataErasure {
    pub(crate) fn qq_user_ids(&self) -> &[i64] {
        &self.blocked_user_ids
    }

    pub(crate) const fn canonical_person_id(&self) -> Option<yunxi_core::PersonId> {
        self.ack.canonical_person_id
    }

    pub(crate) fn direct_conversation_ids(&self) -> &[ConversationId] {
        &self.ack.direct_conversation_ids
    }

    pub(crate) async fn finish(mut self) -> anyhow::Result<()> {
        self.bridge
            .end_user_data_erasure(
                self.user_id,
                self.blocked_user_ids.clone(),
                self.runtime_barrier_person_id,
            )
            .await?;
        self.finished = true;
        Ok(())
    }

    #[cfg(test)]
    fn ack(&self) -> DataErasureAck {
        self.ack.clone()
    }
}

impl Drop for UserDataErasure {
    fn drop(&mut self) {
        if !self.finished {
            kovi::log::warn!(
                "Yunxi data-erasure barrier dropped without resume (QQ user: {})",
                self.user_id
            );
        }
    }
}

#[derive(Debug)]
struct PrivateHandlerGate {
    lock: Arc<RwLock<()>>,
    epoch: AtomicU64,
    deletion_pending: AtomicBool,
}

impl PrivateHandlerGate {
    fn new() -> Self {
        Self {
            lock: Arc::new(RwLock::new(())),
            epoch: AtomicU64::new(0),
            deletion_pending: AtomicBool::new(false),
        }
    }
}

#[derive(Debug, Default)]
struct PrivateHandlerGateEntries {
    entries: HashMap<i64, Arc<PrivateHandlerGate>>,
    order: VecDeque<i64>,
}

#[derive(Debug)]
struct PrivateHandlerGateRegistry {
    entries: StdMutex<PrivateHandlerGateEntries>,
    capacity: usize,
}

impl PrivateHandlerGateRegistry {
    fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "private handler gates must be bounded");
        Self {
            entries: StdMutex::new(PrivateHandlerGateEntries::default()),
            capacity,
        }
    }

    fn gate(&self, user_id: i64) -> Option<Arc<PrivateHandlerGate>> {
        let mut state = self.entries.lock().ok()?;
        if let Some(gate) = state.entries.get(&user_id).cloned() {
            state.order.retain(|candidate| *candidate != user_id);
            state.order.push_back(user_id);
            return Some(gate);
        }
        while state.entries.len() >= self.capacity {
            let position = state.order.iter().position(|candidate| {
                state.entries.get(candidate).is_some_and(|gate| {
                    Arc::strong_count(gate) == 1 && !gate.deletion_pending.load(Ordering::Acquire)
                })
            })?;
            let evicted = state.order.remove(position)?;
            state.entries.remove(&evicted);
        }
        let gate = Arc::new(PrivateHandlerGate::new());
        state.entries.insert(user_id, Arc::clone(&gate));
        state.order.push_back(user_id);
        Some(gate)
    }

    fn deletion_pending(&self, user_id: i64) -> bool {
        self.entries.lock().map_or(true, |state| {
            state
                .entries
                .get(&user_id)
                .is_some_and(|gate| gate.deletion_pending.load(Ordering::Acquire))
        })
    }

    fn capture_data_erasure(&self, user_id: i64) -> Option<PrivateDataErasureToken> {
        let gate = self.gate(user_id)?;
        gate.deletion_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        let epoch = gate.epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        Some(PrivateDataErasureToken {
            gate,
            epoch,
            armed: true,
        })
    }
}

pub(crate) struct PrivateHandlerToken {
    gate: Arc<PrivateHandlerGate>,
    epoch: u64,
}

impl PrivateHandlerToken {
    pub(crate) async fn enter(self) -> Option<PrivateHandlerPermit> {
        let gate = self.gate;
        let guard = Arc::clone(&gate.lock).read_owned().await;
        if gate.epoch.load(Ordering::Acquire) != self.epoch
            || gate.deletion_pending.load(Ordering::Acquire)
        {
            return None;
        }
        Some(PrivateHandlerPermit {
            _guard: guard,
            _gate: gate,
        })
    }
}

pub(crate) struct PrivateHandlerPermit {
    _guard: OwnedRwLockReadGuard<()>,
    _gate: Arc<PrivateHandlerGate>,
}

pub(crate) struct PrivateDataErasureToken {
    gate: Arc<PrivateHandlerGate>,
    epoch: u64,
    armed: bool,
}

impl PrivateDataErasureToken {
    pub(crate) async fn enter(mut self) -> Option<PrivateDataErasurePermit> {
        let guard = Arc::clone(&self.gate.lock).write_owned().await;
        if self.gate.epoch.load(Ordering::Acquire) != self.epoch
            || !self.gate.deletion_pending.load(Ordering::Acquire)
        {
            return None;
        }
        self.armed = false;
        Some(PrivateDataErasurePermit {
            _guard: guard,
            gate: Arc::clone(&self.gate),
        })
    }
}

impl Drop for PrivateDataErasureToken {
    fn drop(&mut self) {
        if self.armed {
            self.gate.deletion_pending.store(false, Ordering::Release);
            self.gate.epoch.fetch_add(1, Ordering::AcqRel);
        }
    }
}

pub(crate) struct PrivateDataErasurePermit {
    _guard: OwnedRwLockWriteGuard<()>,
    gate: Arc<PrivateHandlerGate>,
}

impl Drop for PrivateDataErasurePermit {
    fn drop(&mut self) {
        self.gate.deletion_pending.store(false, Ordering::Release);
        self.gate.epoch.fetch_add(1, Ordering::AcqRel);
    }
}

/// A handle held by the host's event closures. It owns no Kovi event and never
/// performs an await on the hot path.
#[derive(Clone)]
pub(crate) struct CoreBridge {
    ingress: mpsc::Sender<IngressCommand>,
    runtime: RuntimeIngress,
    action_arbiter: Option<Arc<ActionArbiter>>,
    action_port: Option<Arc<dyn ActionPort>>,
    blocked_users: Arc<StdMutex<HashSet<i64>>>,
    blocked_groups: Arc<StdMutex<HashSet<i64>>>,
    private_handler_gates: Arc<PrivateHandlerGateRegistry>,
    group_handler_gates: Arc<PrivateHandlerGateRegistry>,
    ambient_attention: Arc<StdMutex<AmbientAttentionRegistry>>,
    familiarity: Arc<StdMutex<FamiliarityCache>>,
}

impl fmt::Debug for CoreBridge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CoreBridge")
            .field("action_arbiter", &self.action_arbiter.is_some())
            .field("action_port", &self.action_port.is_some())
            .field(
                "blocked_users",
                &self
                    .blocked_users
                    .lock()
                    .map_or(MAX_BLOCKED_USERS, |users| users.len()),
            )
            .field(
                "blocked_groups",
                &self
                    .blocked_groups
                    .lock()
                    .map_or(MAX_BLOCKED_GROUPS, |groups| groups.len()),
            )
            .field("private_handler_gates", &"bounded per-user epochs")
            .field("group_handler_gates", &"bounded per-group epochs")
            .field("ambient_attention", &"bounded per-group sampling")
            .finish_non_exhaustive()
    }
}

impl CoreBridge {
    #[cfg(test)]
    pub(crate) fn start(store: Arc<dyn IdentityStore>) -> Arc<Self> {
        Self::start_inner(store, None, None, None, None, None)
    }

    /// Start the bridge with a real Kovi action adapter. The old constructor
    /// remains observe-only for tests and hosts that have not opted into action
    /// execution yet.
    pub(crate) fn start_with_open_loops_and_actions(
        store: Arc<super::identity_store::PostgresIdentityStore>,
        open_loop_store: Arc<dyn OpenLoopStore>,
        bot: Arc<RuntimeBot>,
    ) -> Arc<Self> {
        let intrinsic = super::intrinsic_runtime::install();
        // TurnGate completion classifier (Phase 2): load missing/failed is
        // fail-soft; engine availability decides whether routing changes.
        let _ = super::turn_gate_runtime::install();
        let model = super::core_model::KoviModelBackend::new_with_intrinsic(
            Arc::clone(&bot),
            Arc::clone(&store),
            Arc::clone(&intrinsic),
        );
        // 未结之事与目标不再由适配器写：它们是 Core 自己的状态，走状态更新通道，
        // 由 `CoreServices` 上挂的 store 落地（见下面的 `with_open_loops` / `with_goals`）。
        let adapter = super::delivery::QqActionAdapter::new(
            bot,
            Arc::clone(&store),
            model.tool_turn_registry(),
        );
        let mut services = CoreServices::new(Arc::clone(&model) as Arc<dyn ModelBackend>)
            .with_identity(Arc::clone(&store) as Arc<dyn IdentityStore>)
            .with_conversation_members(
                Arc::clone(&store) as Arc<dyn yunxi_core::ConversationMemberStore>
            )
            .with_open_loops(Arc::clone(&open_loop_store) as Arc<dyn OpenLoopStore>);
        if let Some(memory) = super::memory_store() {
            services = services.with_memory(memory);
        }
        // 痕迹那本账：它不是"她记得什么"，而是"最近老在发生什么"。
        // 没装上时 runtime 会退化成"只按这一轮编码"——那是接线之前的行为。
        if let Some(traces) = super::memory_trace_store() {
            services = services.with_memory_traces(traces);
        }
        if let Some(relations) = super::relation_store() {
            services = services.with_relations(relations);
        }
        if let Some(affect) = super::affect_store() {
            services = services.with_affect(affect);
        }
        if let Some(goals) = super::goal_store() {
            services = services.with_goals(goals);
        }
        // 校准账本：她"最近在哪些工具/领域上不准"的记录。没装上时退化成纯内存，
        // 也就是每重启一次都把过去的判断力记录忘掉。
        if let Some(calibration) = super::calibration_store() {
            services = services.with_calibration(calibration);
        }
        if let Some(provider) = super::mind_runtime() {
            services = services.with_mind_snapshot_provider(provider);
        }
        // Install neuro advisor: if the model has a NeuroRuntime, wrap it as an advisor.
        // When None or disabled, Core uses pure rule-based decisions.
        if let Some(ref neuro_runtime) = model.neuro_runtime {
            services = services.with_neuro_advisor(
                Arc::clone(neuro_runtime) as Arc<dyn yunxi_core::TurnDecisionAdvisor>
            );
        }
        let behavioral = Arc::new(crate::quiet_commitment::HostQuietSpeakGate);
        services = services
            .with_quiet_speak_gate(Arc::clone(&behavioral) as Arc<dyn yunxi_core::QuietSpeakGate>)
            .with_behavioral_view(behavioral as Arc<dyn yunxi_core::BehavioralView>);
        Self::start_inner(
            store.clone(),
            Some(open_loop_store),
            Some(adapter),
            Some(services),
            Some(model),
            Some(Arc::clone(&store)),
        )
    }

    fn start_inner(
        store: Arc<dyn IdentityStore>,
        open_loop_store: Option<Arc<dyn OpenLoopStore>>,
        action_adapter: Option<Arc<super::delivery::QqActionAdapter>>,
        services: Option<CoreServices>,
        model_backend: Option<Arc<super::core_model::KoviModelBackend>>,
        message_store: Option<Arc<super::identity_store::PostgresIdentityStore>>,
    ) -> Arc<Self> {
        let (ingress, receiver) = mpsc::channel(CORE_INGRESS_CAPACITY);
        let blocked_users = Arc::new(StdMutex::new(HashSet::with_capacity(
            MAX_BLOCKED_USERS.min(32),
        )));
        let blocked_groups = Arc::new(StdMutex::new(HashSet::with_capacity(
            MAX_BLOCKED_GROUPS.min(32),
        )));
        let private_handler_gates =
            Arc::new(PrivateHandlerGateRegistry::new(MAX_PRIVATE_HANDLER_GATES));
        let group_handler_gates =
            Arc::new(PrivateHandlerGateRegistry::new(MAX_PRIVATE_HANDLER_GATES));
        let ambient_attention = Arc::new(StdMutex::new(AmbientAttentionRegistry::new()));
        let familiarity = Arc::new(StdMutex::new(FamiliarityCache::default()));
        // Core 回合的长期记忆写入（入站暂存 + 投递后落库）。进程级单例，幂等安装。
        let _ = super::memory_writeback::install();
        let familiarity_refresh = super::relation_store().map(|relations| FamiliarityRefresh {
            cache: Arc::clone(&familiarity),
            relations,
        });
        // Core owns how much work one task may do. The operator's configured
        // tool rounds are the same number in a different unit, so they are
        // handed over here rather than re-implemented by a host loop.
        // Core owns how much work one task may do. `tools.max_rounds` is the
        // same number in a different unit — until now it only reached the
        // legacy host loop, so setting it changed nothing on the reply path,
        // which silently used Core's hard-coded default instead. The tool-action
        // budget has no operator knob and keeps Core's default.
        let runtime_config = RuntimeConfig {
            task_budget: yunxi_core::TaskBudget {
                max_rounds: crate::config::get().tools().max_rounds(),
                ..yunxi_core::TaskBudget::default()
            },
            // **判据表来自配置，而不是 Core 的默认值。** 它在加载时已经校验过
            // （`ModelConfig::validate` → Core 自己的 `validate`），所以这里能直接
            // 构造；构造不出来就是配置校验漏了一道，当场炸出来比悄悄退回默认值好。
            cognitive: crate::config::get()
                .expression()
                .apply(yunxi_core::CognitiveParameters::default()),
            ticks: crate::config::get()
                .cognition()
                .tick_tuning()
                .expect("validated cognition.ticks must be constructible"),
            ..RuntimeConfig::default()
        };
        let (runtime_handle, mut runtime) = services.map_or_else(
            || {
                CognitiveRuntime::new(runtime_config)
                    .expect("default Yunxi runtime configuration must be valid")
            },
            |services| {
                CognitiveRuntime::new_with_services(runtime_config, services)
                    .expect("default Yunxi runtime configuration must be valid")
            },
        );
        let intrinsic = model_backend
            .as_ref()
            .map(|backend| backend.intrinsic_runtime())
            .unwrap_or_else(super::intrinsic_runtime::install);
        let executive =
            yunxi_core::ExecutiveController::new(crate::config::get().executive().policy())
                .expect("validated Yunxi Executive policy must be constructible");
        let current_capability = intrinsic.capability_snapshot();
        executive
            .set_capability(current_capability.clone())
            .expect("validated Intrinsic capability snapshot must be accepted");
        if let Some(persisted) = super::executive_bootstrap_snapshot() {
            // Health, external availability, and the loaded manifest are
            // startup facts. Never trust a previous process's capability bit.
            // 替换启动事实 = 一次状态变更，版本随之推进——否则这份投影与库里那份
            // "同版本、不同内容"，落盘会被判成冲突并每秒重试一次
            // （2026-09-28 线上：换上修好的 intrinsic 包重启后就是这样刷屏的）。
            if let Err(error) = executive.restore_startup_snapshot(persisted, current_capability) {
                kovi::log::warn!(
                    "Yunxi Executive bootstrap restore was rejected; starting with clean state: {error}"
                );
            }
        }
        let _ = super::install_executive_controller(executive.clone());
        runtime.set_executive(executive);
        kovi::tokio::spawn(async {
            if let Err(error) = super::persist_executive_snapshot().await {
                kovi::log::warn!("Yunxi Executive initial persistence failed: {error}");
            }
        });
        let mind_config = crate::config::get().mind().clone();
        if mind_config.mind_planner_enabled()
            && let Some(provider) = super::mind_runtime()
        {
            runtime.install_mind_snapshot_provider(provider);
            runtime.set_mind_influence_mode(mind_config.influence_mode());
            runtime
                .set_mind_snapshot_limits(mind_config.snapshot_limits())
                .expect("validated Mind snapshot limits");
            runtime.set_mind_snapshot_timeout(std::time::Duration::from_millis(
                mind_config.snapshot_timeout_ms(),
            ));
        }

        let (action_arbiter, action_port): (
            Option<Arc<ActionArbiter>>,
            Option<Arc<dyn ActionPort>>,
        ) = action_adapter.map_or((None, None), |adapter| {
            let resolver: Arc<dyn yunxi_core::DeliveryResolver> = adapter.clone();
            let arbiter = ActionArbiter::new(
                ActionArbiterConfig::default()
                    .with_capabilities(adapter.capabilities())
                    // 宿主声明只写一份：执行计时器（像 capability 一样）来自
                    // `QqActionAdapter`，不在这里再抄一遍——两处各写一份会漂开，
                    // 而漂开的方向正是"Kovi 悄悄丢掉执行预算"。
                    .with_execution_timer(adapter.execution_timer()),
            )
            .with_delivery_resolver(resolver);
            let port: Arc<dyn ActionPort> = adapter;
            (Some(Arc::new(arbiter)), Some(port))
        });

        let scheduler_runtime = runtime_handle.clone();
        let bridge_runtime = runtime_handle.clone();
        let incoming_releaser = model_backend
            .as_ref()
            .map(|backend| Arc::clone(backend) as Arc<dyn IncomingAdmissionReleaser>);
        let executive_store = super::executive_store();
        kovi::tokio::spawn(run_ingress(
            receiver,
            store,
            runtime_handle,
            model_backend,
            message_store,
            executive_store,
            Arc::clone(&blocked_users),
            Arc::clone(&blocked_groups),
            action_arbiter.clone(),
            action_port.clone(),
            Arc::clone(&private_handler_gates),
            familiarity_refresh,
        ));
        kovi::tokio::spawn(run_runtime(
            runtime,
            action_arbiter.clone(),
            action_port.clone(),
            incoming_releaser,
        ));
        if let Some(open_loop_store) = open_loop_store {
            super::open_loop_scheduler::start(open_loop_store, scheduler_runtime);
        }
        Arc::new(Self {
            ingress,
            runtime: bridge_runtime,
            action_arbiter,
            action_port,
            blocked_users,
            blocked_groups,
            private_handler_gates,
            group_handler_gates,
            ambient_attention,
            familiarity,
        })
    }

    /// Dispatch an admitted Core action through the configured host adapter,
    /// attempt to feed the result back into the same runtime event stream, and
    /// then acknowledge the terminal dispatch result. Hosts using the
    /// compatibility constructor receive `None` and keep their existing
    /// observe-only behavior.
    #[cfg(test)]
    pub(crate) async fn dispatch_action(
        &self,
        user_id: i64,
        action: ProposedAction,
    ) -> Result<Option<ActionResult>, IngressCommandError> {
        if !valid_qq_id(user_id)
            || self.is_user_blocked(user_id)
            || self.action_arbiter.is_none()
            || self.action_port.is_none()
        {
            return Ok(None);
        }
        let (acknowledge, acknowledged) = oneshot::channel();
        let control = Arc::new(ActionCommandControl::new());
        match send_action_ingress_command_with_ack(
            &self.ingress,
            IngressCommand::DispatchAction {
                user_id,
                action,
                control: Arc::clone(&control),
                acknowledge,
            },
            acknowledged,
            &control,
            CORE_INGRESS_COMMAND_TIMEOUT,
            CORE_ACTION_INITIAL_ACKNOWLEDGEMENT_TIMEOUT,
            CORE_ACTION_COMPLETION_GRACE,
        )
        .await
        {
            Ok(result) => match result {
                Ok(result) => Ok(result),
                Err(error) => {
                    kovi::log::warn!("{error}");
                    Err(error)
                }
            },
            Err(error) => {
                kovi::log::warn!("{error}");
                Err(error)
            }
        }
    }

    /// Submit an already-canonical host event directly to the Core runtime.
    /// Callers remain responsible for choosing priority and bounding any wait
    /// for reliable-event backpressure.
    pub(crate) async fn submit_event(
        &self,
        event: WorldEvent,
    ) -> Result<Admission, yunxi_core::SubmitError> {
        self.runtime.submit(event).await
    }

    pub(crate) fn drain_wake_requests(&self) -> Vec<yunxi_core::WakeRequest> {
        self.runtime.drain_wake_requests()
    }

    pub(crate) fn acknowledge_wake_request(&self, dedupe_key: &str) {
        self.runtime.acknowledge_wake_request(dedupe_key);
    }

    /// Submit one autonomous conversation turn. The caller has already
    /// claimed the conversation in the host-side autonomous registry; Core
    /// still applies its normal event queue, attention, planner, arbiter, and
    /// delivery boundaries.
    ///
    /// `readings` 是宿主在提交这一刻取齐的读数（关系、记忆锚点、全局闸门）——
    /// Core 在这个回合里用它们做**唯一一次**主动开口判定。取不到读数时留空，
    /// 事件照旧可读（见 `AutonomousConversationTickEvent`）。
    pub(crate) async fn submit_autonomous_conversation_tick(
        &self,
        conversation_id: ConversationId,
        conversation_kind: ConversationKind,
        person_id: Option<PersonId>,
        claim_token: u64,
        readings: super::autonomous::AutonomousTickReadings,
    ) -> Result<(yunxi_core::EventId, Admission), yunxi_core::SubmitError> {
        let event = autonomous_tick_event(
            conversation_id,
            conversation_kind,
            person_id,
            claim_token,
            readings,
        );
        let event_id = event.id();
        self.runtime
            .submit(event)
            .await
            .map(|admission| (event_id, admission))
    }

    /// **提交一次群聊开口**：落点是**一段会话说的话**，不是某个人。
    ///
    /// 与私聊那条同一个事件种类、同一个判定点，差在作用域：会话作用域 + 没有落点人
    /// （读数里的候选本身也不带人）。投递仍然走正常队列/规划/仲裁/投递——群里那句话
    /// 因此和她的任何一条可见回复同路，执行层那本冷却与配额也终于看得见它。
    pub(crate) async fn submit_group_reach_out_tick(
        &self,
        conversation_id: ConversationId,
        readings: super::autonomous::AutonomousTickReadings,
    ) -> Result<(yunxi_core::EventId, Admission), yunxi_core::SubmitError> {
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(
                yunxi_core::AutonomousConversationTickEvent {
                    conversation_kind: Some(ConversationKind::Group),
                    person_id: None,
                    claim_token: None,
                    context: readings.context,
                    candidate: readings.candidate,
                    tuning: readings.tuning,
                    activity: readings.activity,
                },
            ),
        );
        let event_id = event.id();
        self.runtime
            .submit(event)
            .await
            .map(|admission| (event_id, admission))
    }

    /// **提交一次私聊主动接触**：落点是**一个人**，不是一段会话。
    ///
    /// 与自主续聊那条共用一个事件种类（两者都是"宿主给她的一个开口机会，没有新入站
    /// 消息"），差别在作用域与有没有会话租约：
    ///
    /// - **作用域是人**：主动接触是"她去找某个人"，投递由宿主解析成那个人的私聊
    ///   会话；Executive 的冷却与配额也因此记在**这个人名下**（与并进回合之前一致）。
    /// - **没有 claim token**：租约是自主续聊的会话生命周期，主动接触不占它——
    ///   它不进那条链，也不需要被更新的入站消息作废。
    ///
    /// 返回事件 id：宿主拿它在回合结束时结算自己那本账（见
    /// `proactive_chat::settle_reach_out_turn`）。
    pub(crate) async fn submit_private_reach_out_tick(
        &self,
        person_id: PersonId,
        readings: super::autonomous::AutonomousTickReadings,
    ) -> Result<(yunxi_core::EventId, Admission), yunxi_core::SubmitError> {
        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Person { person_id },
            EventPriority::Low,
            WorldEventKind::AutonomousConversationTick(
                yunxi_core::AutonomousConversationTickEvent {
                    conversation_kind: Some(ConversationKind::Direct),
                    person_id: Some(person_id),
                    claim_token: None,
                    context: readings.context,
                    candidate: readings.candidate,
                    tuning: readings.tuning,
                    activity: readings.activity,
                },
            ),
        );
        let event_id = event.id();
        self.runtime
            .submit(event)
            .await
            .map(|admission| (event_id, admission))
    }

    /// 把宿主私聊路径（命令、Core 不接的载荷、cutover 关闭）真正发出去的回复记进
    /// Core 的私聊会话。
    ///
    /// 不记的话，Core 的工作记忆里只有对方那句话（宿主路径会先投一条观察），没有她的
    /// 回复：下一轮 Core 会把那句当成"看过没接"再答一遍（2026-10-23 私聊 `oi`）。
    /// 以 `Normal` 优先级提交，注意力只观察、不会因此再起一轮回复。
    pub(crate) async fn record_host_private_reply(
        &self,
        self_id: i64,
        user_id: i64,
        text: String,
    ) -> Result<Admission, String> {
        if text.trim().is_empty() {
            return Ok(Admission::Accepted);
        }
        if self.is_user_blocked(user_id) {
            return Err("Yunxi destination is blocked by a data-erasure barrier".to_string());
        }
        let (acknowledge, acknowledged) = oneshot::channel();
        send_ingress_command_with_ack(
            &self.ingress,
            IngressCommand::RecordHostPrivateReply {
                self_id,
                user_id,
                text,
                acknowledge,
            },
            acknowledged,
            CORE_INGRESS_COMMAND_TIMEOUT,
            "host private reply record",
        )
        .await
        .map_err(|error| error.to_string())?
    }

    pub(crate) async fn project_destination(
        &self,
        destination: crate::model::MessageDestination,
        priority: EventPriority,
        kind: WorldEventKind,
    ) -> Result<Admission, String> {
        if self.destination_is_blocked(destination) {
            return Err("Yunxi destination is blocked by a data-erasure barrier".to_string());
        }
        let (acknowledge, acknowledged) = oneshot::channel();
        send_ingress_command_with_ack(
            &self.ingress,
            IngressCommand::ProjectDestination {
                destination,
                priority,
                kind,
                acknowledge,
            },
            acknowledged,
            CORE_INGRESS_COMMAND_TIMEOUT,
            "destination projection",
        )
        .await
        .map_err(|error| error.to_string())?
    }

    /// Enqueue a visible group event with bounded backpressure. Explicitly
    /// addressed messages and reply candidates get a short opportunity to
    /// wait for ingress capacity without pinning the host callback forever.
    pub(crate) async fn enqueue_group_reliably(
        &self,
        event: &GroupMsgEvent,
        incoming_admission: IncomingAdmission,
        planner_attention_requested: bool,
        ambient_kind: Option<&'static str>,
        sender_is_admin: bool,
        quiet_judge_deferred: bool,
    ) -> EnqueueOutcome {
        let Some(mut message) =
            InboundMessage::from_group(event, planner_attention_requested, ambient_kind)
        else {
            return EnqueueOutcome::SkippedInvalid;
        };
        message.quiet_judge_deferred = quiet_judge_deferred;
        let expanded = expand_inbound_media(&message.text, &event.message, &event.api_tx).await;
        message.text = expanded.text;
        message.vision_attachments = expanded.images;
        attach_quoted_snapshot(&mut message, &event.api_tx).await;
        message.incoming_admission = Some(incoming_admission);
        message.sender_is_admin = sender_is_admin;
        self.send_reliably(message).await
    }

    /// **观察副本也要带上采样结论。** `Observe` 不是"没进采样器"，恰恰相反——
    /// 它通常**就是采样器的结论**（"没抽中/还没攒够"⇒ 只观察）。第一版在这里写死
    /// `None`，真机上一整批入站行都印着 `ambient=-`（2026-09-21 16:46 抓到）：
    /// 想装的那一格恰好在自己最关心的那条路上空着。
    pub(crate) fn enqueue_group_observation(
        &self,
        event: &GroupMsgEvent,
        ambient_kind: Option<&'static str>,
    ) -> EnqueueOutcome {
        let Some(mut message) = InboundMessage::from_group(event, false, ambient_kind) else {
            return EnqueueOutcome::SkippedInvalid;
        };
        message.visible_reply_allowed = false;
        self.try_enqueue(message)
    }

    /// Enqueue a visible private event with bounded backpressure. The event
    /// remains owned by Core until the ingress worker receives it, the channel
    /// closes, or the bounded wait expires.
    pub(crate) async fn enqueue_private_reliably(
        &self,
        event: &PrivateMsgEvent,
        incoming_admission: IncomingAdmission,
    ) -> EnqueueOutcome {
        let Some(mut message) = InboundMessage::from_private(event) else {
            return EnqueueOutcome::SkippedInvalid;
        };
        let expanded = expand_inbound_media(&message.text, &event.message, &event.api_tx).await;
        message.text = expanded.text;
        message.vision_attachments = expanded.images;
        attach_quoted_snapshot(&mut message, &event.api_tx).await;
        message.incoming_admission = Some(incoming_admission);
        self.send_reliably(message).await
    }

    /// 把完成度合批后的"接续"消息作为一次可见回合并入 Core。
    ///
    /// 与 [`Self::enqueue_group_reliably`] 的区别：这里没有一条单独特定的
    /// kovi 事件可依，整轮内容来自几条连发消息的合并（`text` 已按顺序拼好），
    /// 而 `last_external_message_id` 是其中**最后一条**——回复动作引用它，
    /// 与真人"回最后那句"一致。事件带 `continuation_to_agent`：宿主已经
    /// 判定发言者是她当前对话焦点里的人，所以这条按"对她说的"处理。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn enqueue_group_continuation(
        &self,
        group_id: i64,
        sender_user_id: i64,
        text: String,
        last_external_message_id: Option<i32>,
        vision_attachments: Vec<crate::vision::ImageAttachment>,
        sender_names: super::memory_writeback::SenderNames,
        timestamp: DateTime<Utc>,
        incoming_admission: IncomingAdmission,
        sender_is_admin: bool,
    ) -> EnqueueOutcome {
        let Some(mut message) = InboundMessage::from_continuation(
            group_id,
            sender_user_id,
            text,
            last_external_message_id,
            vision_attachments,
            sender_names,
            timestamp,
        ) else {
            return EnqueueOutcome::SkippedInvalid;
        };
        message.incoming_admission = Some(incoming_admission);
        message.sender_is_admin = sender_is_admin;
        self.send_reliably(message).await
    }

    pub(crate) fn enqueue_private_observation(&self, event: &PrivateMsgEvent) -> EnqueueOutcome {
        let Some(mut message) = InboundMessage::from_private(event) else {
            return EnqueueOutcome::SkippedInvalid;
        };
        message.visible_reply_allowed = false;
        self.try_enqueue(message)
    }

    async fn send_reliably(&self, message: InboundMessage) -> EnqueueOutcome {
        self.send_reliably_with_timeout(message, CORE_RELIABLE_INGRESS_TIMEOUT)
            .await
    }

    async fn send_reliably_with_timeout(
        &self,
        message: InboundMessage,
        wait: Duration,
    ) -> EnqueueOutcome {
        if self.is_user_blocked(message.sender_user_id) || self.address_is_blocked(message.address)
        {
            return EnqueueOutcome::Blocked;
        }
        let metadata = (
            message.address,
            message.sender_user_id,
            message.external_message_id,
            message.visible_reply_allowed,
        );
        match kovi::tokio::time::timeout(wait, self.ingress.send(IngressCommand::Message(message)))
            .await
        {
            Ok(Ok(())) => EnqueueOutcome::Accepted,
            Ok(Err(_)) => {
                kovi::log::error!(
                    "Yunxi Core reliable ingress closed: address={:?} sender_user_id={} external_message_id={:?} visible_reply_allowed={} action=drop",
                    metadata.0,
                    metadata.1,
                    metadata.2,
                    metadata.3,
                );
                EnqueueOutcome::SkippedInvalid
            }
            Err(_) => {
                kovi::log::error!(
                    "Yunxi Core reliable ingress timed out: address={:?} sender_user_id={} external_message_id={:?} visible_reply_allowed={} wait_ms={} action=drop",
                    metadata.0,
                    metadata.1,
                    metadata.2,
                    metadata.3,
                    wait.as_millis(),
                );
                EnqueueOutcome::DroppedAtCapacity
            }
        }
    }

    /// Reliably flush collision records for a Host-owned group event. Unlike
    /// normal message ingress, this waits for queue capacity and worker
    /// acknowledgement so a full Core queue cannot hide a committed send.
    pub(crate) async fn flush_group_collisions(
        &self,
        event: &GroupMsgEvent,
    ) -> anyhow::Result<usize> {
        let Some(message) = InboundMessage::from_group(event, false, None) else {
            return Ok(0);
        };
        self.flush_message_collisions(message.sender_user_id, message.address)
            .await
    }

    /// Reliably flush collision records for a Host-owned direct event.
    pub(crate) async fn flush_private_collisions(
        &self,
        event: &PrivateMsgEvent,
    ) -> anyhow::Result<usize> {
        let Some(message) = InboundMessage::from_private(event) else {
            return Ok(0);
        };
        self.flush_message_collisions(message.sender_user_id, message.address)
            .await
    }

    async fn flush_message_collisions(
        &self,
        sender_user_id: i64,
        address: ConversationAddress,
    ) -> anyhow::Result<usize> {
        if self.is_user_blocked(sender_user_id) || self.address_is_blocked(address) {
            return Ok(0);
        }
        let (acknowledge, acknowledged) = oneshot::channel();
        send_ingress_command_with_ack(
            &self.ingress,
            IngressCommand::FlushMessageCollisions {
                sender_user_id,
                address,
                acknowledge,
            },
            acknowledged,
            CORE_INGRESS_COMMAND_TIMEOUT,
            "collision flush",
        )
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))?
    }

    /// Whether this private event is owned by the Core direct-conversation
    /// path. Ordinary images are supported; control commands and other media
    /// stay on the Host handler so their specialized behavior remains.
    pub(crate) fn handles_private(&self, event: &PrivateMsgEvent) -> bool {
        if event.borrow_text().is_some_and(is_host_command_text) {
            // 私聊命令(#系统信息/#删除我的数据/#mind-status 等)留给 Host。
            return false;
        }
        core_cutover_enabled("YUNXI_CORE_PRIVATE_CUTOVER", true)
            && self.action_arbiter.is_some()
            && self.action_port.is_some()
            && core_private_payload_is_supported(&event.message, event.borrow_text())
            && InboundMessage::from_private(event).is_some()
    }

    /// Core owns ordinary group text/images as bounded observations. Only an
    /// explicit address or a locally sampled ambient candidate receives a
    /// reply admission; background chatter cannot supersede an active reply.
    pub(crate) fn supports_group(&self, event: &GroupMsgEvent) -> bool {
        core_cutover_enabled("YUNXI_CORE_GROUP_CUTOVER", true)
            && self.action_arbiter.is_some()
            && self.action_port.is_some()
            && core_group_payload_is_supported(&event.message, event.borrow_text())
            && InboundMessage::from_group(event, false, None).is_some()
    }

    pub(crate) fn classify_group(
        &self,
        event: &GroupMsgEvent,
        group_paused: bool,
        sender_is_admin: bool,
    ) -> GroupHandlingDecision {
        // # 命令在支持性检查之前就留给 Host 的命令分发。
        // 以 # 开头的正文过不了聊天载荷检查，如果先看 supports_group，
        // 禁言期间的 #结束禁言 会被当成不支持的消息；这里明确走观察，
        // 入站仍会进现有的命令分发，不会被静默吞掉。
        if event.borrow_text().is_some_and(is_host_command_text) {
            return GroupHandlingDecision {
                handling: GroupCoreHandling::Observe,
                planner_attention_requested: false,
                explicit_batch_request: false,
                ambient_kind: None,
            };
        }
        if !self.supports_group(event) {
            return GroupHandlingDecision {
                handling: GroupCoreHandling::Unsupported,
                planner_attention_requested: false,
                explicit_batch_request: false,
                ambient_kind: None,
            };
        }
        // 暂停中的非管理员普通消息故意不回。Core 的可见回复路径不看暂停，
        // 所以不能放进决策；旧聊天路径对非管理员也只是静默，这里直接停。
        // 管理员仍走 Host：禁言期间唯一的可见出口是那边的 group.resume。
        if group_paused && !sender_is_admin {
            return GroupHandlingDecision {
                handling: GroupCoreHandling::Silent,
                planner_attention_requested: false,
                explicit_batch_request: false,
                ambient_kind: None,
            };
        }
        if group_paused {
            return GroupHandlingDecision {
                handling: GroupCoreHandling::Observe,
                planner_attention_requested: false,
                explicit_batch_request: false,
                ambient_kind: None,
            };
        }
        let addressed = message_at_self(&event.message, event.self_id)
            || event.borrow_text().is_some_and(text_mentions_agent);
        let explicit_batch_request = event.borrow_text().is_some_and(|text| {
            super::core_model::requested_message_count(&bounded_text(text)).is_some()
                && !event.message.iter().any(|segment| {
                    segment.type_ == "at"
                        && segment
                            .data
                            .get("qq")
                            .and_then(value_as_i64)
                            .is_some_and(|value| value != event.self_id)
                })
        });
        // A syntactically valid reply segment must cross the admission boundary
        // before any Redis/PostgreSQL lookup. The single ingress worker resolves
        // whether it actually targets Yunxi once the conversation is canonical.
        let reply_target_candidate = reply_message_id(&event.message).is_some();
        // 未点名的纯图片（没有任何文字）只观察，永远不进入 Core 决策：
        // Host 链路对同样的消息一直是"收到群聊纯图片状态，保持静默"，而
        // Core 的注意力采样把"带图片"当成必然够长的候选，于是群友随手发图
        // 会被确定性采样进模型，看起来就是"只要发图片她必回复"。被 @ 或被
        // 引用的图片不受影响：那是明确指向芸汐的识图请求。
        if pure_group_image(event)
            && !addressed
            && !reply_target_candidate
            && !explicit_batch_request
        {
            return GroupHandlingDecision {
                handling: GroupCoreHandling::Observe,
                planner_attention_requested: false,
                explicit_batch_request: false,
                ambient_kind: None,
            };
        }
        // 采样结论**带出来**：它既是"要不要给 Core 决策权"的依据，也是入站日志里
        // "这一条为什么没进采样"的答案（见 `GroupHandlingDecision::ambient_kind`）。
        let ambient = if addressed || reply_target_candidate || explicit_batch_request {
            None
        } else {
            self.ambient_decision_for(event)
        };
        let planner_attention_requested = ambient.is_some_and(AmbientDecision::requests);
        let handling = if addressed
            || reply_target_candidate
            || explicit_batch_request
            || planner_attention_requested
        {
            GroupCoreHandling::Decide
        } else {
            GroupCoreHandling::Observe
        };
        GroupHandlingDecision {
            handling,
            planner_attention_requested,
            explicit_batch_request,
            ambient_kind: ambient.map(AmbientDecision::kind),
        }
    }

    /// 这条未点名群消息的采样结论。`None` = 采样器**不适用于它**
    /// （指向别人、引用、纯图片），与"采样了但没放行"是两件事。
    fn ambient_decision_for(&self, event: &GroupMsgEvent) -> Option<AmbientDecision> {
        // Messages explicitly routed to another member, or quote replies that
        // require Host-side context resolution, are observations rather than
        // opportunities for an unsolicited interjection.
        if !ambient_group_payload_can_be_sampled(&event.message) {
            return None;
        }
        let text = event.borrow_text().unwrap_or_default().trim();
        let has_image = event.message.iter().any(|segment| segment.type_ == "image");
        // 未点名的纯图片不参与采样，也不消耗"够长消息"的计数：`has_image`
        // 在 `message_length_passable` 里等于无条件放行，会让群友随手发的
        // 图片每次都进入语义评估（接续窗口内更是确定性放行），表现为
        // "只要发图片她必回复"。图片要和文字一起出现才算一条可接的群聊消息。
        if has_image && text.is_empty() {
            return None;
        }
        if crate::quiet_commitment::qq_inbound_is_quiet(event.group_id, event.user_id) {
            return Some(AmbientDecision::NotSampled { percent: 0 });
        }
        // 接续对话窗口:芸汐最近是否在本群发过可见消息(由 MessageTransport
        // 统一标记)。窗口内短消息也有机会进入语义评估,窗口外保持严格。
        let continuation_active =
            crate::model::conversation_continuation_active_now(event.group_id);
        let model_config = crate::config::get();
        let config = model_config.group_interjection();
        let policy = AmbientAttentionPolicy {
            enabled: config.enabled(),
            min_eligible_messages: config.min_eligible_messages(),
            candidate_cooldown_secs: config.cooldown_secs().max(config.decision_cooldown_secs()),
            response_probability_percent: config.response_probability_percent(),
            min_message_chars: config.min_message_chars(),
            decision_rate_window_secs: config.decision_rate_window_secs(),
            decision_rate_limit: config.decision_rate_limit(),
            familiar_enabled: config.familiar_admit_enabled(),
            familiar_rate_window_secs: config.familiar_rate_window_secs(),
            familiar_rate_limit: config.familiar_rate_limit(),
            interjection_scale: crate::interjection_modulation::cached_chance_scale(
                event.user_id,
                event.group_id,
            ),
        };
        // 自己人放行：熟悉度过线**或**好感到线时，未点名消息确定性进入语义评估
        // （是否回复仍由评估模型与 Core 决定）。缓存由 ingress worker 异步刷新，
        // 读不到按不认识处理。
        let familiar_active = policy.familiar_enabled
            && self.familiarity.lock().ok().is_some_and(|cache| {
                cache.admits_sampling(
                    event.user_id,
                    config.familiarity_threshold(),
                    config.affinity_threshold(),
                )
            });
        let decision =
            self.ambient_attention
                .lock()
                .ok()
                .map_or(AmbientDecision::Disabled, |mut registry| {
                    registry.should_request(
                        event.group_id,
                        event.message_id,
                        text,
                        has_image,
                        continuation_active,
                        familiar_active,
                        policy,
                    )
                });
        // **把"为什么没交出去"报出来。**
        //
        // 这一句是 2026-09-21 补的：那之前这条通路一个日志都不打，而真机上
        // 连续 8 小时 27 条群消息、0 次 `purpose=core_reply`——"她没开口"
        // 到底是被门限挡住还是这条通路没接线，从日志里分不出来。
        // 与 §9.50/§9.54/§9.56 是同一种病：只在有结论时留痕。
        //
        // **只在"种类"变化或心跳到时打**（`kind()` 不带数字）：群消息每条都打
        // 就是每小时上千行，那种日志等于没有。心跳保证"一直等消息"与
        // "这段代码死了"能分开。
        report_ambient_decision(event.group_id, decision);
        Some(decision)
    }

    fn try_enqueue(&self, message: InboundMessage) -> EnqueueOutcome {
        // **留住可能被补交的那一条**（默认关，见 `retain_shadow_promotion`）。
        // 放在"发出去之前"：补交要用的是这条消息本身，而它一旦进了队列就不再回到这里。
        retain_shadow_promotion(&self.ingress, &message);
        if self.is_user_blocked(message.sender_user_id) || self.address_is_blocked(message.address)
        {
            kovi::log::debug!(
                "Yunxi Core ingress blocked: address={:?} sender_user_id={} external_message_id={:?} visible_reply_allowed={}",
                message.address,
                message.sender_user_id,
                message.external_message_id,
                message.visible_reply_allowed,
            );
            return EnqueueOutcome::Blocked;
        }
        let metadata = (
            message.address,
            message.sender_user_id,
            message.external_message_id,
            message.visible_reply_allowed,
        );
        match self.ingress.try_send(IngressCommand::Message(message)) {
            Ok(()) => EnqueueOutcome::Accepted,
            Err(mpsc::error::TrySendError::Full(_)) => {
                kovi::log::warn!(
                    "Yunxi Core ingress queue full: address={:?} sender_user_id={} external_message_id={:?} visible_reply_allowed={} action=drop",
                    metadata.0,
                    metadata.1,
                    metadata.2,
                    metadata.3,
                );
                EnqueueOutcome::DroppedAtCapacity
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                kovi::log::error!(
                    "Yunxi Core ingress closed: address={:?} sender_user_id={} external_message_id={:?} visible_reply_allowed={} action=drop",
                    metadata.0,
                    metadata.1,
                    metadata.2,
                    metadata.3,
                );
                EnqueueOutcome::SkippedInvalid
            }
        }
    }

    pub(crate) fn is_user_blocked(&self, user_id: i64) -> bool {
        is_blocked(self.blocked_users.as_ref(), user_id)
            || self.private_handler_gates.deletion_pending(user_id)
    }

    pub(crate) fn is_group_blocked(&self, group_id: i64) -> bool {
        is_blocked(self.blocked_groups.as_ref(), group_id)
    }

    fn address_is_blocked(&self, address: ConversationAddress) -> bool {
        matches!(address, ConversationAddress::Group { group_id } if self.is_group_blocked(group_id))
    }

    fn destination_is_blocked(&self, destination: crate::model::MessageDestination) -> bool {
        match destination {
            crate::model::MessageDestination::Group(group_id) => self.is_group_blocked(group_id),
            crate::model::MessageDestination::Private(user_id) => self.is_user_blocked(user_id),
        }
    }

    pub(crate) fn capture_private_handler(&self, user_id: i64) -> Option<PrivateHandlerToken> {
        if !valid_qq_id(user_id) || is_blocked(self.blocked_users.as_ref(), user_id) {
            return None;
        }
        let gate = self.private_handler_gates.gate(user_id)?;
        if gate.deletion_pending.load(Ordering::Acquire) {
            return None;
        }
        Some(PrivateHandlerToken {
            epoch: gate.epoch.load(Ordering::Acquire),
            gate,
        })
    }

    pub(crate) fn capture_private_data_erasure(
        &self,
        user_id: i64,
    ) -> Option<PrivateDataErasureToken> {
        if !valid_qq_id(user_id) || is_blocked(self.blocked_users.as_ref(), user_id) {
            return None;
        }
        self.private_handler_gates.capture_data_erasure(user_id)
    }

    pub(crate) fn capture_group_handler(&self, group_id: i64) -> Option<PrivateHandlerToken> {
        if !valid_qq_id(group_id) || self.is_group_blocked(group_id) {
            return None;
        }
        let gate = self.group_handler_gates.gate(group_id)?;
        if gate.deletion_pending.load(Ordering::Acquire) {
            return None;
        }
        Some(PrivateHandlerToken {
            epoch: gate.epoch.load(Ordering::Acquire),
            gate,
        })
    }

    pub(crate) fn capture_group_data_erasure(
        &self,
        group_id: i64,
    ) -> Option<PrivateDataErasureToken> {
        if !valid_qq_id(group_id) || self.is_group_blocked(group_id) {
            return None;
        }
        self.group_handler_gates.capture_data_erasure(group_id)
    }

    pub(crate) async fn begin_user_data_erasure(
        self: &Arc<Self>,
        user_id: i64,
    ) -> anyhow::Result<UserDataErasure> {
        anyhow::ensure!(valid_qq_id(user_id), "invalid QQ user id for data erasure");
        {
            let mut blocked = self
                .blocked_users
                .lock()
                .map_err(|_| anyhow::anyhow!("Yunxi blocked-user state is poisoned"))?;
            anyhow::ensure!(
                !blocked.contains(&user_id),
                "a data erasure is already active for this QQ user"
            );
            anyhow::ensure!(
                blocked.len() < MAX_BLOCKED_USERS,
                "too many concurrent Yunxi data erasures"
            );
            blocked.insert(user_id);
        }

        // The caller has already interrupted and released the host reply scope.
        // Make the FIFO begin command the first await after synchronously
        // closing the shared ingress gate, so direct action commands cannot
        // overtake deletion through the proactive-send side channel.
        let (acknowledge, acknowledged) = oneshot::channel();
        if self
            .ingress
            .send(IngressCommand::BeginDataErasure {
                user_id,
                acknowledge,
            })
            .await
            .is_err()
        {
            self.unblock_user(user_id);
            return Err(anyhow::anyhow!("Yunxi ingress is closed"));
        }
        let ack = match acknowledged.await {
            Ok(Ok(ack)) => ack,
            Ok(Err(error)) => {
                self.unblock_user(user_id);
                return Err(error);
            }
            Err(_) => {
                // The command entered the FIFO, so a missing acknowledgement
                // leaves Core's barrier state unknown. Keep the synchronous
                // host gate closed instead of risking identity recreation.
                return Err(anyhow::anyhow!(
                    "Yunxi erasure acknowledgement was dropped; ingress remains blocked"
                ));
            }
        };
        Ok(UserDataErasure {
            bridge: Arc::clone(self),
            user_id,
            blocked_user_ids: ack.blocked_user_ids.clone(),
            runtime_barrier_person_id: ack.runtime_barrier_person_id,
            ack,
            finished: false,
        })
    }

    async fn end_user_data_erasure(
        &self,
        user_id: i64,
        blocked_user_ids: Vec<i64>,
        runtime_barrier_person_id: yunxi_core::PersonId,
    ) -> anyhow::Result<()> {
        let (acknowledge, acknowledged) = oneshot::channel();
        self.ingress
            .send(IngressCommand::EndDataErasure {
                user_id,
                blocked_user_ids,
                runtime_barrier_person_id,
                acknowledge,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Yunxi ingress is closed"))?;
        acknowledged
            .await
            .map_err(|_| anyhow::anyhow!("Yunxi resume acknowledgement was dropped"))??;
        self.unblock_user(user_id);
        Ok(())
    }

    pub(crate) async fn begin_group_data_erasure(
        self: &Arc<Self>,
        group_id: i64,
    ) -> anyhow::Result<GroupDataErasure> {
        anyhow::ensure!(
            valid_qq_id(group_id),
            "invalid QQ group id for data erasure"
        );
        {
            let mut blocked = self
                .blocked_groups
                .lock()
                .map_err(|_| anyhow::anyhow!("Yunxi blocked-group state is poisoned"))?;
            anyhow::ensure!(
                !blocked.contains(&group_id),
                "a data erasure is already active for this QQ group"
            );
            anyhow::ensure!(
                blocked.len() < MAX_BLOCKED_GROUPS,
                "too many concurrent Yunxi group data erasures"
            );
            blocked.insert(group_id);
        }
        if let Ok(mut attention) = self.ambient_attention.lock() {
            attention.clear(group_id);
        }

        let (acknowledge, acknowledged) = oneshot::channel();
        if self
            .ingress
            .send(IngressCommand::BeginGroupDataErasure {
                group_id,
                acknowledge,
            })
            .await
            .is_err()
        {
            self.unblock_group(group_id);
            return Err(anyhow::anyhow!("Yunxi ingress is closed"));
        }
        let ack = match acknowledged.await {
            Ok(Ok(ack)) => ack,
            Ok(Err(error)) => {
                self.unblock_group(group_id);
                return Err(error);
            }
            Err(_) => {
                return Err(anyhow::anyhow!(
                    "Yunxi group erasure acknowledgement was dropped; ingress remains blocked"
                ));
            }
        };
        Ok(GroupDataErasure {
            bridge: Arc::clone(self),
            group_id,
            conversation_ids: ack.conversation_ids.clone(),
            ack,
            finished: false,
        })
    }

    async fn end_group_data_erasure(
        &self,
        group_id: i64,
        conversation_ids: Vec<ConversationId>,
    ) -> anyhow::Result<()> {
        let (acknowledge, acknowledged) = oneshot::channel();
        self.ingress
            .send(IngressCommand::EndGroupDataErasure {
                group_id,
                conversation_ids,
                acknowledge,
            })
            .await
            .map_err(|_| anyhow::anyhow!("Yunxi ingress is closed"))?;
        acknowledged
            .await
            .map_err(|_| anyhow::anyhow!("Yunxi group resume acknowledgement was dropped"))??;
        self.unblock_group(group_id);
        Ok(())
    }

    fn unblock_user(&self, user_id: i64) {
        if let Ok(mut blocked) = self.blocked_users.lock() {
            blocked.remove(&user_id);
        }
    }

    fn unblock_group(&self, group_id: i64) {
        unblock(self.blocked_groups.as_ref(), group_id);
    }

    /// Submit a best-effort global idle observation without waiting on the
    /// ingress or runtime queue. Low-priority runtime admission is bounded and
    /// may be dropped when the host is busy.
    pub(crate) fn observe_idle_tick(&self) {
        crate::episode::observe_idle(Utc::now());
        let runtime = self.runtime.clone();
        kovi::tokio::spawn(async move {
            if let Some(mind) = super::mind_runtime() {
                mind.trigger_reflection(yunxi_core::ReflectionTrigger::Idle)
                    .await;
            }
            let event = idle_tick_event(Utc::now());
            let _ = runtime.submit(event).await;
        });
    }

    pub(crate) fn observe_maintenance_tick(&self) {
        let runtime = self.runtime.clone();
        kovi::tokio::spawn(async move {
            // **自动跑一遍在跑的任务条目**（第 5 步验收那句"每周有自发起且通过验证器的任务"）。
            // 只跑验证器注册表里认得的那一档（D1 不变量 / D3 集合相等）；会写她记忆的探针
            // （D2）留在人工端点上（§8.3：行动空间只能与验证器同步放宽）。
            //
            // `RunTrigger::Automatic` 是**这一条路径的全部意义**：维护轮自己转到的、
            // 没有人点按钮——"自发起"指着它。管理端的 `run-due` 走同一个执行器但记
            // `Manual`（那边是人点的按钮），所以触发来源在两处各自点名。
            if let Some(pool) = super::database::pool() {
                let batch = super::task_runner::run_running_entries(
                    &pool,
                    yunxi_core::task_entry::RunTrigger::Automatic,
                )
                .await;
                kovi::log::info!(
                    "Yunxi task entries (维护轮): 跑了 {} 条、被拒 {} 条、跳过 {} 条；明细 {:?}",
                    batch.ran.len(),
                    batch.refused.len(),
                    batch.skipped.len(),
                    batch.ran,
                );
            }
            if let Some(mind) = super::mind_runtime() {
                mind.trigger_reflection(yunxi_core::ReflectionTrigger::Maintenance)
                    .await;
            }
            let event = WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::Low,
                WorldEventKind::MaintenanceTick,
            );
            let _ = runtime.submit(event).await;
        });
    }
}

#[cfg(test)]
fn action_result_event(
    action: &ProposedAction,
    result: &ActionResult,
    occurred_at: DateTime<Utc>,
) -> Option<WorldEvent> {
    let idempotency_key = action.idempotency_key()?.to_owned();
    let scope = match action.scope() {
        yunxi_core::ActionScope::Conversation(conversation_id) => {
            EventScope::Conversation { conversation_id }
        }
        yunxi_core::ActionScope::Person(person_id) => EventScope::Person { person_id },
        yunxi_core::ActionScope::Global => EventScope::Global,
    };
    let kind = match result {
        ActionResult::Executed {
            outcome: yunxi_core::ActionOutcome::Act(ActOutcome::ToolCompleted { operation, output }),
            ..
        } => WorldEventKind::ToolCompleted(yunxi_core::ToolCompletedEvent {
            operation: operation.clone(),
            output: output.clone(),
            requires_follow_up: true,
        }),
        ActionResult::Executed {
            outcome:
                yunxi_core::ActionOutcome::Act(ActOutcome::ToolFailed {
                    operation,
                    error_category,
                    detail,
                }),
            ..
        } => WorldEventKind::ToolFailed(yunxi_core::ToolFailedEvent {
            operation: operation.clone(),
            error_category: error_category.clone(),
            detail: detail.clone(),
            requires_follow_up: true,
        }),
        ActionResult::Executed {
            outcome: yunxi_core::ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
            ..
        } => WorldEventKind::ActionSucceeded(yunxi_core::ActionSucceededEvent { idempotency_key }),
        ActionResult::Executed {
            outcome:
                yunxi_core::ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate {
                    reason,
                    ..
                }),
            ..
        } => WorldEventKind::ActionFailed(yunxi_core::ActionFailedEvent {
            idempotency_key,
            error_category: format!("delivery_indeterminate:{reason}"),
        }),
        // 作为的不确定有自己的类别名：不确定的是"工具有没有产生副作用"，
        // 不是"话有没有说出去"（台账 §6.4）。
        ActionResult::Executed {
            outcome: yunxi_core::ActionOutcome::Act(ActOutcome::Indeterminate { reason, .. }),
            ..
        } => WorldEventKind::ActionFailed(yunxi_core::ActionFailedEvent {
            idempotency_key,
            error_category: format!("tool_indeterminate:{reason}"),
        }),
        ActionResult::Executed {
            outcome: yunxi_core::ActionOutcome::Deferred { reason },
            ..
        } => WorldEventKind::ActionFailed(yunxi_core::ActionFailedEvent {
            idempotency_key,
            error_category: format!("deferred:{reason}"),
        }),
        ActionResult::Failed { error, .. } => {
            WorldEventKind::ActionFailed(yunxi_core::ActionFailedEvent {
                idempotency_key,
                error_category: error.category.clone(),
            })
        }
        ActionResult::Rejected(rejection) => {
            WorldEventKind::ActionRejected(yunxi_core::ActionRejectedEvent {
                idempotency_key,
                reason: rejection.to_string(),
            })
        }
        ActionResult::Noop => return None,
    };
    let event = WorldEvent::new(occurred_at, scope, EventPriority::High, kind);
    Some(match action.actor() {
        Some(actor) => event.with_actor(actor),
        None => event,
    })
}

fn idle_tick_event(occurred_at: DateTime<Utc>) -> WorldEvent {
    WorldEvent::new(
        occurred_at,
        EventScope::Global,
        EventPriority::Low,
        WorldEventKind::IdleTick,
    )
}

#[derive(Debug, Clone, Copy)]
enum ConversationAddress {
    Group { group_id: i64 },
    Direct { self_id: i64, peer_user_id: i64 },
}

impl ConversationAddress {
    fn external(&self) -> Result<ExternalConversation, qq::QqReferenceError> {
        match *self {
            Self::Group { group_id } => qq::group(group_id),
            Self::Direct {
                self_id,
                peer_user_id,
            } => qq::direct(self_id, peer_user_id),
        }
    }

    fn reply_scope(self) -> ReplyScope {
        match self {
            Self::Group { group_id } => ReplyScope::Group(group_id),
            Self::Direct { peer_user_id, .. } => ReplyScope::Private(peer_user_id),
        }
    }

    fn kind(self) -> ConversationKind {
        match self {
            Self::Group { .. } => ConversationKind::Group,
            Self::Direct { .. } => ConversationKind::Direct,
        }
    }
}

/// This is the only data allowed to cross from a Kovi event into the bridge.
/// In particular, it contains no `Arc<Event>`, message segments, JSON, or bot
/// handle.
#[derive(Debug, Clone)]
struct InboundMessage {
    address: ConversationAddress,
    sender_user_id: i64,
    external_message_id: Option<i64>,
    reply_to_external_message_id: Option<i64>,
    /// Resolved during synchronous ingress classification for reply-only
    /// group messages. This avoids a second asynchronous lookup after queueing.
    replies_to_agent_hint: bool,
    text: String,
    attachments: Vec<Attachment>,
    /// 说话人的两张名字：群名片与 QQ 昵称。
    ///
    /// **两张都给**：群名片经常被改（有人会把自己改成群里另一个人的名字），只留一张
    /// 会让长期记忆把两个人混成同一个（用户 2026-09-16）。两者都不作身份——认人只比
    /// 记忆行里的 QQ 号；需要单个显示名的地方用 `SenderNames::display()`。
    sender_names: super::memory_writeback::SenderNames,
    /// Host-only locators used to materialize the current turn's images. They
    /// are bound to the Core MessageId in a bounded one-shot cache and never
    /// enter the platform-neutral event or persistent state.
    vision_attachments: Vec<crate::vision::ImageAttachment>,
    /// Quoted message resolved before the Core turn: the local seen-message
    /// cache, or `get_msg` when the quote is only a platform id.
    quoted: Option<crate::media_context::QuotedSnapshot>,
    timestamp: DateTime<Utc>,
    addressed_to_agent: bool,
    /// 消息带着 at/reply 段、但那些段落指向的是别人（不是芸汐）。
    ///
    /// 只用于日志：`[at]` 在 kovi 的人类可读渲染里对**任何人的 @** 都长得
    /// 一样（`Message::to_human_string` 只看段类型，并明确写着"不要靠此函数
    /// 做判断"），离线采集聊天记录时无法从日志还原"到底在叫谁"。Core 链路
    /// 此前对这一类消息静默跳过，于是 `tools/turngate` 只能把"@别人"记成
    /// "在叫她"，把 TurnGate 训练集教反。
    directed_at_other_members: bool,
    /// 上一条结论的**依据**：`at=[...] reply=... self=...`，同样是给日志看的。
    ///
    /// 只有结论没法排查：2026-09-14 22:27 有人 @ 她问"真能用吗"、她被静默，
    /// 当时日志里只有"指向其他成员"这句话，看不出那个 `[at]` 指向谁，也没有
    /// 她自己的号可以对照——目标恰恰是判定成立的唯一依据（`at=[]` 是悬空 @，
    /// `at=[别人的号]` 才是真的在叫别人）。由 `from_group` 在拿得到原始段的地方
    /// 算一次；私聊与合批接续没有单条原始消息，记为 `none`。
    addressing_evidence: String,
    /// 这条是"接续"：发言者是她当前对话焦点里的那个人，没有 @ 也没有引用。
    ///
    /// 由 `enqueue_group_continuation` 在完成度合批成轮时置位；普通入站一律
    /// false。它决定这条按"对她说的"处理（可以产生可见回复），同时用接续档
    /// 的回复间隔，而不是未点名的防刷屏档。
    continuation_to_agent: bool,
    visible_reply_allowed: bool,
    explicit_request: bool,
    stop_requested: bool,
    /// Ambient group turns set this only when the local sampler has decided
    /// that Core may spend a model turn evaluating a possible interjection.
    planner_attention_requested: bool,
    /// **这一条是"已经观察过"的补交**（§9.87）：Core 那边只重跑决策，
    /// 不再跑一次减量——否则同一条消息的情绪/关系增量会记两遍。
    already_observed: bool,
    /// 这一条进/没进采样的**原因短名**（`AmbientDecision::kind()`）。
    ///
    /// 只用来落一行诊断日志：第 3 步的反事实读数要"逐条可解释"，
    /// 而解释需要"当时是哪条规则挡下的"。它**不参与任何判定**——
    /// 采样结论已经在 `planner_attention_requested` 里生效过了。
    ambient_kind: Option<&'static str>,
    /// Host conversation admission captured before this event entered the
    /// asynchronous Core queues. It is consumed exactly once by the model
    /// backend and never crosses into the platform-neutral Core event schema.
    incoming_admission: Option<IncomingAdmission>,
    /// 说话人是不是机器人管理员。Core 的事件里只有平台无关的 `PersonId`，
    /// 没有 QQ 号，因此这个判定只能在 Host 侧做完再带进来；静默门控要用它
    /// 给管理员留通道。
    sender_is_admin: bool,
    /// 群聊点名还差回复间隔：quiet judge 留到规划里等完间隔再跑。
    /// 私聊和其余群消息在入站时就已经判定过，这里是 false。
    quiet_judge_deferred: bool,
}

impl InboundMessage {
    fn from_group(
        event: &GroupMsgEvent,
        planner_attention_requested: bool,
        ambient_kind: Option<&'static str>,
    ) -> Option<Self> {
        valid_qq_id(event.self_id)
            .then_some(())
            .and_then(|()| valid_qq_id(event.group_id).then_some(()))
            .and_then(|()| valid_qq_id(event.user_id).then_some(()))?;
        if event.user_id == event.self_id {
            return None;
        }
        let text = bounded_text(&crate::media_context::compose_inbound_text(
            event.borrow_text().unwrap_or_default(),
            &event.message,
        ));
        // QQ 的系统通知不是谁说的话：NapCat 会把"某人回复了你的消息："这类 UI 文案
        // 当成普通群消息送进来，而它附会的"发送者"还对不上（同一条通知四分钟内以两个
        // 不同成员的身份出现，正文里写的又是第三个昵称）。一旦放进去，焦点判定就会
        // 把它当成"对方在接着跟我说"——2026-09-14 23:01 就是这么让她回了一句
        // 「这个表情我还没看懂呢，不过感觉你在笑我」。
        // 这里直接丢掉，并把形态记一行：下次要确认判据是否够准，看日志就够。
        if crate::model::qq_reply_notice(&event.message, event.borrow_text().unwrap_or_default()) {
            println!(
                "[INFO] 群聊收到 QQ 回复通知，已忽略 (群组: {}, 用户: {}, 正文: {})",
                event.group_id, event.user_id, text
            );
            return None;
        }
        let explicit_request = group_message_requests_explicit_batch(&event.message, &text);
        let attachments = normalize_attachments(&event.message);
        let vision_attachments = crate::vision::extract_image_attachments(&event.message);
        let addressed_to_agent =
            message_at_self(&event.message, event.self_id) || text_mentions_agent(&text);
        // 与 Host 链路的 `directed_at_others` 同一口径：只要带 at/reply 段就
        // 算"有指向"，因此这里必须已经排除了指向她本人的情况。
        let directed_at_other_members =
            directed_at_other_members(&event.message, addressed_to_agent);
        let addressing_evidence = crate::model::addressing_evidence(&event.message, event.self_id);
        Some(Self {
            address: ConversationAddress::Group {
                group_id: event.group_id,
            },
            sender_user_id: event.user_id,
            external_message_id: positive_message_id(event.message_id),
            reply_to_external_message_id: reply_message_id(&event.message),
            replies_to_agent_hint: false,
            addressed_to_agent,
            directed_at_other_members,
            addressing_evidence,
            continuation_to_agent: false,
            visible_reply_allowed: true,
            explicit_request,
            stop_requested: crate::quiet_commitment::observe_inbound_text(
                Some(event.group_id),
                event.user_id,
                &text,
                addressed_to_agent,
            ),
            planner_attention_requested,
            ambient_kind,
            already_observed: false,
            incoming_admission: None,
            sender_is_admin: false,
            quiet_judge_deferred: false,
            text,
            attachments,
            vision_attachments,
            quoted: None,
            sender_names: crate::yunxi::memory_writeback::SenderNames::from_raw(
                event.sender.card.as_deref(),
                event.sender.nickname.as_deref(),
            ),
            timestamp: event_timestamp(event.time),
        })
    }

    fn from_private(event: &PrivateMsgEvent) -> Option<Self> {
        valid_qq_id(event.self_id).then_some(())?;
        valid_qq_id(event.user_id).then_some(())?;
        if event.user_id == event.self_id {
            return None;
        }
        let text = bounded_text(&crate::media_context::compose_inbound_text(
            event.borrow_text().unwrap_or_default(),
            &event.message,
        ));
        let attachments = normalize_attachments(&event.message);
        let vision_attachments = crate::vision::extract_image_attachments(&event.message);
        Some(Self {
            address: ConversationAddress::Direct {
                self_id: event.self_id,
                peer_user_id: event.user_id,
            },
            sender_user_id: event.user_id,
            external_message_id: positive_message_id(event.message_id),
            reply_to_external_message_id: reply_message_id(&event.message),
            replies_to_agent_hint: false,
            addressed_to_agent: true,
            directed_at_other_members: false,
            addressing_evidence: String::from("none"),
            continuation_to_agent: false,
            visible_reply_allowed: true,
            explicit_request: true,
            stop_requested: crate::quiet_commitment::observe_inbound_text(
                None,
                event.user_id,
                &text,
                true,
            ),
            planner_attention_requested: true,
            ambient_kind: None,
            already_observed: false,
            incoming_admission: None,
            sender_is_admin: false,
            quiet_judge_deferred: false,
            text,
            attachments,
            vision_attachments,
            quoted: None,
            sender_names: crate::yunxi::memory_writeback::SenderNames::from_raw(
                None,
                Some(&event.get_sender_nickname()),
            ),
            timestamp: event_timestamp(event.time),
        })
    }

    /// 合成一条"接续"入站回合：内容已经由调用方按顺序合批好（见
    /// `plugins/model/src/lib.rs` 的接续分支），这里只负责把它变成一个普通
    /// 的可见回合。`continuation_to_agent = true`、`addressed_to_agent = false`
    /// 是有意的：没有人 @ 她，但宿主已经判定这句话是在接着跟她说。
    #[allow(clippy::too_many_arguments)]
    fn from_continuation(
        group_id: i64,
        sender_user_id: i64,
        text: String,
        last_external_message_id: Option<i32>,
        vision_attachments: Vec<crate::vision::ImageAttachment>,
        sender_names: super::memory_writeback::SenderNames,
        timestamp: DateTime<Utc>,
    ) -> Option<Self> {
        valid_qq_id(group_id).then_some(())?;
        valid_qq_id(sender_user_id).then_some(())?;
        let text = bounded_text(&text);
        if text.trim().is_empty() && vision_attachments.is_empty() {
            return None;
        }
        // 正文里的附件由视觉附件反推：图片这条路上真正被解析的是
        // `vision_attachments`，核心事件里的 `content.attachments()` 只负责让
        // 提示词知道"这一轮带了图"。两处必须一致，否则会出现"说了有图却看不到"。
        let attachments = vision_attachments
            .iter()
            .map(|image| Attachment::new(AttachmentKind::Image, image.key.clone()))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        Some(Self {
            address: ConversationAddress::Group { group_id },
            sender_user_id,
            external_message_id: last_external_message_id.and_then(positive_message_id),
            reply_to_external_message_id: None,
            replies_to_agent_hint: false,
            addressed_to_agent: false,
            directed_at_other_members: false,
            addressing_evidence: String::from("none"),
            continuation_to_agent: true,
            visible_reply_allowed: true,
            explicit_request: false,
            stop_requested: crate::quiet_commitment::observe_inbound_text(
                Some(group_id),
                sender_user_id,
                &text,
                false,
            ),
            planner_attention_requested: false,
            already_observed: false,
            // **接续不是"采样器不适用"，它是一条独立的手写规则**：她正在跟这个人对话、
            // 对方既没 @ 也没引用 ⇒ 直接按"对她说"处理（§9.72 那张表里没有它，
            // 因为它压根不在采样器里）。给它一个名字，"哪条规则决定了这一轮"才数得出来。
            ambient_kind: Some("continuation"),
            incoming_admission: None,
            sender_is_admin: false,
            quiet_judge_deferred: false,
            text,
            attachments,
            vision_attachments,
            quoted: None,
            sender_names,
            timestamp,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct MessageReference {
    message_id: MessageId,
    from_agent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct MessageReferenceKey {
    conversation_id: ConversationId,
    external_message_id: i64,
}

/// A small LRU used only for references that have already crossed the Core
/// boundary. It is intentionally owned by the single ingress worker, so no
/// lock can be held across identity resolution.
#[derive(Debug)]
struct MessageReferenceCache {
    entries: HashMap<MessageReferenceKey, MessageReference>,
    order: VecDeque<MessageReferenceKey>,
    capacity: usize,
}

impl MessageReferenceCache {
    fn new(capacity: usize) -> Self {
        assert!(
            capacity > 0,
            "message reference cache must be bounded and non-empty"
        );
        Self {
            entries: HashMap::with_capacity(capacity.min(128)),
            order: VecDeque::with_capacity(capacity.min(128)),
            capacity,
        }
    }

    fn get(&mut self, key: MessageReferenceKey) -> Option<MessageReference> {
        let value = self.entries.get(&key).copied()?;
        self.touch(key);
        Some(value)
    }

    fn insert(&mut self, key: MessageReferenceKey, value: MessageReference) {
        self.entries.insert(key, value);
        self.touch(key);
        while self.entries.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if oldest != key || self.entries.len() > self.capacity {
                self.entries.remove(&oldest);
            }
        }
    }

    fn touch(&mut self, key: MessageReferenceKey) {
        self.order.retain(|candidate| *candidate != key);
        self.order.push_back(key);
    }

    fn remove_conversations(&mut self, conversation_ids: &[ConversationId]) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|key, _| !conversation_ids.contains(&key.conversation_id));
        self.order
            .retain(|key| !conversation_ids.contains(&key.conversation_id));
        before.saturating_sub(self.entries.len())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Debug, Clone, Default)]
struct TrackedUserRoutes {
    person_id: Option<yunxi_core::PersonId>,
    direct_conversation_ids: VecDeque<ConversationId>,
}

#[derive(Debug)]
struct IngressRouteTracker {
    entries: HashMap<i64, TrackedUserRoutes>,
    order: VecDeque<i64>,
    capacity: usize,
    conversations_per_user: usize,
}

impl IngressRouteTracker {
    fn new(capacity: usize, conversations_per_user: usize) -> Self {
        assert!(capacity > 0, "route tracker must be bounded and non-empty");
        assert!(
            conversations_per_user > 0,
            "per-user route tracker must be bounded and non-empty"
        );
        Self {
            entries: HashMap::with_capacity(capacity.min(32)),
            order: VecDeque::with_capacity(capacity.min(32)),
            capacity,
            conversations_per_user,
        }
    }

    fn record(
        &mut self,
        user_id: i64,
        person_id: yunxi_core::PersonId,
        direct_conversation_id: Option<ConversationId>,
    ) {
        if !self.entries.contains_key(&user_id) {
            while self.entries.len() >= self.capacity {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        let routes = self.entries.entry(user_id).or_default();
        if routes.person_id.is_some_and(|current| current != person_id) {
            routes.direct_conversation_ids.clear();
        }
        routes.person_id = Some(person_id);
        if let Some(conversation_id) = direct_conversation_id {
            routes
                .direct_conversation_ids
                .retain(|candidate| *candidate != conversation_id);
            routes.direct_conversation_ids.push_back(conversation_id);
            while routes.direct_conversation_ids.len() > self.conversations_per_user {
                routes.direct_conversation_ids.pop_front();
            }
        }
        self.order.retain(|candidate| *candidate != user_id);
        self.order.push_back(user_id);
    }

    fn get(&self, user_id: i64) -> Option<TrackedUserRoutes> {
        self.entries.get(&user_id).cloned()
    }

    fn remove(&mut self, user_id: i64) -> bool {
        let removed = self.entries.remove(&user_id).is_some();
        if removed {
            self.order.retain(|candidate| *candidate != user_id);
        }
        removed
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

// The ingress loop owns several independent bounded lifecycles; keeping them
// explicit makes the FIFO and erasure barriers auditable at the call site.
#[allow(clippy::too_many_arguments)]
async fn run_ingress(
    mut receiver: mpsc::Receiver<IngressCommand>,
    store: Arc<dyn IdentityStore>,
    runtime: RuntimeIngress,
    model_backend: Option<Arc<super::core_model::KoviModelBackend>>,
    message_store: Option<Arc<super::identity_store::PostgresIdentityStore>>,
    executive_store: Option<Arc<super::executive_store::PostgresExecutiveStore>>,
    blocked_users: Arc<StdMutex<HashSet<i64>>>,
    blocked_groups: Arc<StdMutex<HashSet<i64>>>,
    #[cfg_attr(not(test), allow(unused_variables))] action_arbiter: Option<Arc<ActionArbiter>>,
    #[cfg_attr(not(test), allow(unused_variables))] action_port: Option<Arc<dyn ActionPort>>,
    private_handler_gates: Arc<PrivateHandlerGateRegistry>,
    familiarity_refresh: Option<FamiliarityRefresh>,
) {
    let mut references = MessageReferenceCache::new(MESSAGE_REFERENCE_CAPACITY);
    let mut routes =
        IngressRouteTracker::new(MAX_TRACKED_USERS, MAX_TRACKED_DIRECT_CONVERSATIONS_PER_USER);
    let mut blocked_at_ingress = HashSet::with_capacity(MAX_BLOCKED_USERS.min(32));
    let mut blocked_groups_at_ingress = HashSet::with_capacity(MAX_BLOCKED_GROUPS.min(32));
    let mut group_erasure_conversations: HashMap<i64, Vec<ConversationId>> = HashMap::new();
    let mut alias_handler_barriers: HashMap<i64, Vec<PrivateDataErasurePermit>> = HashMap::new();
    while let Some(command) = receiver.recv().await {
        match command {
            IngressCommand::Message(message) => {
                if blocked_at_ingress.contains(&message.sender_user_id)
                    || matches!(
                        message.address,
                        ConversationAddress::Group { group_id }
                            if blocked_groups_at_ingress.contains(&group_id)
                    )
                {
                    if let Some(admission) = message.incoming_admission {
                        crate::model::ConversationCoordinator::abandon_incoming(admission).await;
                    }
                    continue;
                }
                let result = kovi::tokio::time::timeout(
                    CORE_INGRESS_PROCESSING_TIMEOUT,
                    resolve_and_submit_inner(
                        &message,
                        store.as_ref(),
                        &runtime,
                        &mut references,
                        model_backend.clone(),
                        message_store.as_deref(),
                        Some(&mut routes),
                        familiarity_refresh.clone(),
                    ),
                )
                .await;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        // `resolve_and_submit_inner` owns the admission guard
                        // for both ordinary errors and cancellation. Do not
                        // abandon it here: an accepted Core event may already
                        // own the ticket when a later bookkeeping step fails.
                        eprintln!(
                            "[WARN] Yunxi Core message dropped during ingress: sender_user_id={} external_message_id={:?} address={:?} error={error}",
                            message.sender_user_id, message.external_message_id, message.address,
                        );
                    }
                    Err(_) => {
                        // Dropping the timed-out future runs the same guard;
                        // it also removes a context inserted just before the
                        // cancellation boundary.
                        eprintln!(
                            "[WARN] Yunxi Core message ingress processing timed out after {}ms: sender_user_id={} external_message_id={:?} address={:?}",
                            CORE_INGRESS_PROCESSING_TIMEOUT.as_millis(),
                            message.sender_user_id,
                            message.external_message_id,
                            message.address,
                        );
                    }
                }
            }
            IngressCommand::RecordHostPrivateReply {
                self_id,
                user_id,
                text,
                acknowledge,
            } => {
                let result = if blocked_at_ingress.contains(&user_id) {
                    Err("Yunxi destination is blocked by a data-erasure barrier".to_string())
                } else {
                    match kovi::tokio::time::timeout(
                        CORE_INGRESS_PROCESSING_TIMEOUT,
                        record_host_private_reply_inner(
                            self_id,
                            user_id,
                            text,
                            store.as_ref(),
                            message_store.as_deref(),
                            &runtime,
                        ),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => Err(format!(
                            "Yunxi host reply record timed out after {}ms",
                            CORE_INGRESS_PROCESSING_TIMEOUT.as_millis()
                        )),
                    }
                };
                let _ = acknowledge.send(result);
            }
            IngressCommand::ProjectDestination {
                destination,
                priority,
                kind,
                acknowledge,
            } => {
                let blocked = match destination {
                    crate::model::MessageDestination::Private(user_id) => {
                        blocked_at_ingress.contains(&user_id)
                    }
                    crate::model::MessageDestination::Group(group_id) => {
                        blocked_groups_at_ingress.contains(&group_id)
                    }
                };
                let result = if blocked {
                    Err("Yunxi destination is blocked by a data-erasure barrier".to_string())
                } else {
                    match kovi::tokio::time::timeout(
                        CORE_INGRESS_PROCESSING_TIMEOUT,
                        resolve_projected_destination(
                            destination,
                            priority,
                            kind,
                            store.as_ref(),
                            &runtime,
                        ),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => Err(format!(
                            "Yunxi destination projection timed out after {}ms",
                            CORE_INGRESS_PROCESSING_TIMEOUT.as_millis()
                        )),
                    }
                };
                let _ = acknowledge.send(result);
            }
            IngressCommand::FlushMessageCollisions {
                sender_user_id,
                address,
                acknowledge,
            } => {
                let result = if blocked_at_ingress.contains(&sender_user_id)
                    || matches!(
                        address,
                        ConversationAddress::Group { group_id }
                            if blocked_groups_at_ingress.contains(&group_id)
                    ) {
                    Err(anyhow::anyhow!(
                        "Yunxi collision flush blocked by data-erasure barrier"
                    ))
                } else {
                    resolve_and_submit_collisions(
                        address,
                        sender_user_id,
                        store.as_ref(),
                        message_store.as_deref(),
                        &runtime,
                    )
                    .await
                };
                if let Err(error) = &result {
                    kovi::log::warn!(
                        "Yunxi message collision flush failed for QQ user {sender_user_id}: {error}"
                    );
                }
                let _ = acknowledge.send(result);
            }
            #[cfg(test)]
            IngressCommand::DispatchAction {
                user_id,
                action,
                control,
                acknowledge,
            } => {
                if !control.claim() {
                    debug_assert_eq!(control.state(), ActionCommandState::Cancelled);
                    continue;
                }
                let blocked_conversation = match action.scope() {
                    yunxi_core::ActionScope::Conversation(conversation_id) => {
                        group_erasure_conversations
                            .values()
                            .any(|blocked| blocked.contains(&conversation_id))
                    }
                    yunxi_core::ActionScope::Person(_) | yunxi_core::ActionScope::Global => false,
                };
                if blocked_at_ingress.contains(&user_id) || blocked_conversation {
                    control.finish();
                    let _ = acknowledge.send(Ok(None));
                    continue;
                }
                let result = if let (Some(arbiter), Some(port)) =
                    (action_arbiter.as_deref(), action_port.as_deref())
                {
                    let result = dispatch_action_with_timeout(
                        arbiter,
                        port,
                        action.clone(),
                        CORE_ACTION_DISPATCH_TIMEOUT,
                    )
                    .await;
                    if matches!(
                        result,
                        ActionResult::Executed {
                            outcome: yunxi_core::ActionOutcome::Expression(
                                ExpressionOutcome::DeliveryIndeterminate { .. }
                            ),
                            ..
                        }
                    ) {
                        kovi::log::warn!(
                            "Yunxi action dispatch completed with an indeterminate outcome"
                        );
                    }
                    let feedback = action_result_event(&action, &result, Utc::now());
                    if let Some(event) = feedback {
                        // 两条路都必须出声：工具结果进不去运行时，就再没人告诉模型这一轮
                        // 干了什么——用户看到的是她莫名不说话。容量丢弃以前被当成成功
                        // 静默吞掉（`submit_runtime_with_timeout` 返回的是 Admission），
                        // 与入站路径同一判据（见 `handle_inbound` 的 queue full 警告）。
                        match submit_runtime_with_timeout(
                            &runtime,
                            event,
                            CORE_RUNTIME_SUBMIT_TIMEOUT,
                        )
                        .await
                        {
                            Ok(Admission::Accepted) => {}
                            Ok(Admission::DroppedAtCapacity) => kovi::log::warn!(
                                "Yunxi action result dropped at runtime capacity: action_id={:?}",
                                action.action_id(),
                            ),
                            Err(error) => {
                                kovi::log::warn!(
                                    "Yunxi action result could not enter runtime: {error}"
                                );
                            }
                        }
                    }
                    control.finish();
                    let _ = acknowledge.send(Ok(Some(result)));
                    continue;
                } else {
                    Ok(None)
                };
                control.finish();
                let _ = acknowledge.send(result);
            }
            IngressCommand::BeginDataErasure {
                user_id,
                acknowledge,
            } => {
                blocked_at_ingress.insert(user_id);
                let result = begin_data_erasure_at_ingress_barrier(
                    user_id,
                    &runtime,
                    &mut references,
                    &mut routes,
                    model_backend.as_deref(),
                    message_store.as_deref(),
                    executive_store.as_deref(),
                    &mut blocked_at_ingress,
                    &blocked_users,
                    &private_handler_gates,
                    &mut alias_handler_barriers,
                )
                .await;
                if let Ok(ack) = &result {
                    kovi::log::debug!(
                        "Yunxi data-erasure barrier ready: user={} aliases={} canonical_person={:?} runtime={} references={} person_routes={} conversation_routes={} tracked={}",
                        user_id,
                        ack.blocked_user_ids.len(),
                        ack.canonical_person_id,
                        ack.purged_conversations,
                        ack.cleared_references,
                        ack.cleared_person_routes,
                        ack.cleared_conversation_routes,
                        ack.cleared_tracked_routes,
                    );
                }
                if result.is_err() && !alias_handler_barriers.contains_key(&user_id) {
                    // A failure before Core's FIFO barrier was established is
                    // recoverable in this process. Once the alias permit map
                    // exists, the barrier is intentionally retained closed.
                    blocked_at_ingress.remove(&user_id);
                    unblock(&blocked_users, user_id);
                }
                if let Err(result) = acknowledge.send(result)
                    && let Ok(ack) = result
                {
                    match end_data_erasure_at_ingress_barrier(
                        ack.runtime_barrier_person_id,
                        &runtime,
                    )
                    .await
                    {
                        Ok(()) => {
                            alias_handler_barriers.remove(&user_id);
                            unblock_users(
                                &mut blocked_at_ingress,
                                &blocked_users,
                                &ack.blocked_user_ids,
                            );
                        }
                        Err(error) => {
                            // Losing the caller after Core accepted begin must
                            // not reopen host ingress unless Core also confirms
                            // resume. Retaining both gates is the fail-closed
                            // state and prevents identity recreation.
                            kovi::log::warn!(
                                "Yunxi erasure caller disappeared and resume failed; retaining ingress block for QQ user {user_id}: {error}"
                            );
                        }
                    }
                }
            }
            IngressCommand::EndDataErasure {
                user_id,
                blocked_user_ids,
                runtime_barrier_person_id,
                acknowledge,
            } => {
                let result =
                    end_data_erasure_at_ingress_barrier(runtime_barrier_person_id, &runtime).await;
                if result.is_ok() {
                    alias_handler_barriers.remove(&user_id);
                    routes.remove(user_id);
                    for blocked_user_id in &blocked_user_ids {
                        routes.remove(*blocked_user_id);
                    }
                    unblock_users(&mut blocked_at_ingress, &blocked_users, &blocked_user_ids);
                }
                let _ = acknowledge.send(result);
            }
            IngressCommand::BeginGroupDataErasure {
                group_id,
                acknowledge,
            } => {
                blocked_groups_at_ingress.insert(group_id);
                let result = begin_group_data_erasure_at_ingress_barrier(
                    group_id,
                    &runtime,
                    &mut references,
                    model_backend.as_deref(),
                    message_store.as_deref(),
                    executive_store.as_deref(),
                    &mut group_erasure_conversations,
                )
                .await;
                if let Ok(ack) = &result {
                    kovi::log::debug!(
                        "Yunxi group data-erasure barrier ready: group={} conversations={:?} runtime_states={} references={} person_routes={} conversation_routes={}",
                        group_id,
                        ack.conversation_ids,
                        ack.purged_runtime_states,
                        ack.cleared_references,
                        ack.cleared_person_routes,
                        ack.cleared_conversation_routes,
                    );
                }
                if result.is_err() && !group_erasure_conversations.contains_key(&group_id) {
                    blocked_groups_at_ingress.remove(&group_id);
                    unblock(&blocked_groups, group_id);
                }
                if let Err(result) = acknowledge.send(result)
                    && let Ok(ack) = result
                {
                    match end_group_data_erasure_at_ingress_barrier(
                        group_id,
                        ack.conversation_ids,
                        &runtime,
                        &mut group_erasure_conversations,
                    )
                    .await
                    {
                        Ok(()) => {
                            blocked_groups_at_ingress.remove(&group_id);
                            unblock(&blocked_groups, group_id);
                        }
                        Err(error) => kovi::log::warn!(
                            "Yunxi group erasure caller disappeared and resume failed; retaining ingress block for QQ group {group_id}: {error}"
                        ),
                    }
                }
            }
            IngressCommand::EndGroupDataErasure {
                group_id,
                conversation_ids,
                acknowledge,
            } => {
                let result = end_group_data_erasure_at_ingress_barrier(
                    group_id,
                    conversation_ids,
                    &runtime,
                    &mut group_erasure_conversations,
                )
                .await;
                if result.is_ok() {
                    blocked_groups_at_ingress.remove(&group_id);
                    unblock(&blocked_groups, group_id);
                }
                let _ = acknowledge.send(result);
            }
        }
    }
}

/// Bound host-side action execution independently from the command
/// acknowledgement. The arbiter owns cancellation safety for an admitted
/// idempotency reservation, so dropping this future cannot make a later retry
/// issue a duplicate platform action.
#[cfg(test)]
async fn dispatch_action_with_timeout(
    arbiter: &ActionArbiter,
    port: &dyn ActionPort,
    action: ProposedAction,
    wait: Duration,
) -> ActionResult {
    arbiter.dispatch_with_timeout(action, port, wait).await
}

#[allow(clippy::too_many_arguments)]
async fn begin_data_erasure_at_ingress_barrier(
    user_id: i64,
    runtime: &RuntimeIngress,
    references: &mut MessageReferenceCache,
    routes: &mut IngressRouteTracker,
    model_backend: Option<&super::core_model::KoviModelBackend>,
    message_store: Option<&super::identity_store::PostgresIdentityStore>,
    executive_store: Option<&super::executive_store::PostgresExecutiveStore>,
    blocked_at_ingress: &mut HashSet<i64>,
    blocked_users: &StdMutex<HashSet<i64>>,
    private_handler_gates: &PrivateHandlerGateRegistry,
    alias_handler_barriers: &mut HashMap<i64, Vec<PrivateDataErasurePermit>>,
) -> anyhow::Result<DataErasureAck> {
    anyhow::ensure!(
        !alias_handler_barriers.contains_key(&user_id),
        "duplicate Yunxi alias handler barrier"
    );
    let persistent = if let Some(message_store) = message_store {
        message_store
            .qq_person_domain_targets(user_id)
            .await
            .map_err(anyhow::Error::from)?
    } else {
        super::identity_store::QqPersonDomainTargets::default()
    };
    let mut lookup_user_ids = persistent.qq_user_ids.clone();
    lookup_user_ids.push(user_id);
    lookup_user_ids.sort_unstable();
    lookup_user_ids.dedup();
    let tracked = collect_tracked_routes(routes, &lookup_user_ids)?;
    let targets = merge_data_erasure_targets(user_id, persistent, tracked)?;
    block_user_aliases(
        user_id,
        &targets.blocked_user_ids,
        blocked_at_ingress,
        blocked_users,
    )?;
    let alias_permits = match acquire_alias_handler_barriers(
        user_id,
        &targets.blocked_user_ids,
        private_handler_gates,
    )
    .await
    {
        Ok(permits) => permits,
        Err(error) => {
            unblock_users(blocked_at_ingress, blocked_users, &targets.blocked_user_ids);
            return Err(error);
        }
    };
    let purged_conversations = match runtime
        .begin_data_erasure(
            targets.runtime_barrier_person_id,
            targets.direct_conversation_ids.iter().copied(),
        )
        .await
    {
        Ok(purged) => purged,
        Err(error) => {
            unblock_users(blocked_at_ingress, blocked_users, &targets.blocked_user_ids);
            return Err(anyhow::Error::from(error));
        }
    };
    super::autonomous::forget(&targets.direct_conversation_ids);
    if let Some(person_id) = targets.canonical_person_id {
        super::autonomous::forget_person(person_id);
    }
    // From this point onward Core's FIFO barrier is live. Retain the host
    // permits even if a later purge fails, so ingress cannot reopen around
    // data that has not yet been fully erased.
    alias_handler_barriers.insert(user_id, alias_permits);
    let cleared_references = references.remove_conversations(&targets.direct_conversation_ids);
    let (cleared_person_routes, cleared_conversation_routes) =
        if let Some(model_backend) = model_backend {
            model_backend
                .purge_private_message_contexts(&targets.blocked_user_ids)
                .await?;
            model_backend
                .purge_routes(
                    targets.canonical_person_id,
                    &targets.direct_conversation_ids,
                )
                .await
        } else {
            (0, 0)
        };
    let mut executive_scopes = Vec::with_capacity(
        usize::from(targets.canonical_person_id.is_some())
            .saturating_add(targets.direct_conversation_ids.len()),
    );
    if let Some(person_id) = targets.canonical_person_id {
        executive_scopes.push(yunxi_core::ExecutiveScope::Person { person_id });
    }
    executive_scopes.extend(
        targets
            .direct_conversation_ids
            .iter()
            .copied()
            .map(|conversation_id| yunxi_core::ExecutiveScope::Conversation { conversation_id }),
    );
    super::erase_executive_scopes_with_store(
        &executive_scopes,
        message_store.is_some(),
        executive_store,
    )
    .await?;
    let cleared_tracked_routes = targets
        .blocked_user_ids
        .iter()
        .filter(|user_id| routes.remove(**user_id))
        .count();
    Ok(DataErasureAck {
        canonical_person_id: targets.canonical_person_id,
        runtime_barrier_person_id: targets.runtime_barrier_person_id,
        blocked_user_ids: targets.blocked_user_ids,
        direct_conversation_ids: targets.direct_conversation_ids,
        purged_conversations,
        cleared_references,
        cleared_person_routes,
        cleared_conversation_routes,
        cleared_tracked_routes,
    })
}

async fn acquire_alias_handler_barriers(
    initiating_user_id: i64,
    user_ids: &[i64],
    private_handler_gates: &PrivateHandlerGateRegistry,
) -> anyhow::Result<Vec<PrivateDataErasurePermit>> {
    let mut tokens = Vec::with_capacity(user_ids.len().saturating_sub(1));
    for user_id in user_ids {
        if *user_id == initiating_user_id {
            continue;
        }
        let token = private_handler_gates
            .capture_data_erasure(*user_id)
            .ok_or_else(|| anyhow::anyhow!("a QQ alias already has a pending data erasure"))?;
        tokens.push(token);
    }
    let mut permits = Vec::with_capacity(tokens.len());
    for token in tokens {
        let permit = token
            .enter()
            .await
            .ok_or_else(|| anyhow::anyhow!("a QQ alias data-erasure epoch changed"))?;
        permits.push(permit);
    }
    Ok(permits)
}

#[derive(Debug)]
struct DataErasureTargets {
    canonical_person_id: Option<yunxi_core::PersonId>,
    runtime_barrier_person_id: yunxi_core::PersonId,
    blocked_user_ids: Vec<i64>,
    direct_conversation_ids: Vec<ConversationId>,
}

fn merge_data_erasure_targets(
    user_id: i64,
    persistent: super::identity_store::QqPersonDomainTargets,
    tracked: TrackedUserRoutes,
) -> anyhow::Result<DataErasureTargets> {
    if let (Some(persistent), Some(tracked)) = (persistent.person_id, tracked.person_id) {
        anyhow::ensure!(
            persistent == tracked,
            "Yunxi persistent and ingress person routes disagree"
        );
    }
    let canonical_person_id = persistent.person_id.or(tracked.person_id);
    let mut blocked_user_ids = persistent.qq_user_ids;
    blocked_user_ids.push(user_id);
    blocked_user_ids.sort_unstable();
    blocked_user_ids.dedup();
    anyhow::ensure!(
        blocked_user_ids.len() <= MAX_BLOCKED_USERS
            && blocked_user_ids.iter().all(|user_id| valid_qq_id(*user_id)),
        "invalid or excessive QQ aliases for data erasure"
    );
    let mut direct_conversation_ids = persistent.direct_conversation_ids;
    direct_conversation_ids.extend(tracked.direct_conversation_ids);
    direct_conversation_ids.sort_unstable();
    direct_conversation_ids.dedup();
    anyhow::ensure!(
        direct_conversation_ids.len() <= MAX_TRACKED_DIRECT_CONVERSATIONS_PER_USER,
        "too many direct conversations to erase safely"
    );

    // Older deletion code may already have removed the QQ Person mapping but
    // left direct conversations behind. Core requires a PersonId to key its
    // barrier, so use an ephemeral internal scope only for begin/end while
    // preserving the missing canonical id for model-route cleanup.
    let runtime_barrier_person_id = canonical_person_id.unwrap_or_default();
    Ok(DataErasureTargets {
        canonical_person_id,
        runtime_barrier_person_id,
        blocked_user_ids,
        direct_conversation_ids,
    })
}

fn collect_tracked_routes(
    routes: &IngressRouteTracker,
    user_ids: &[i64],
) -> anyhow::Result<TrackedUserRoutes> {
    let mut combined = TrackedUserRoutes::default();
    for user_id in user_ids {
        let Some(tracked) = routes.get(*user_id) else {
            continue;
        };
        if let (Some(current), Some(candidate)) = (combined.person_id, tracked.person_id) {
            anyhow::ensure!(
                current == candidate,
                "Yunxi QQ aliases have conflicting ingress person routes"
            );
        }
        combined.person_id = combined.person_id.or(tracked.person_id);
        combined
            .direct_conversation_ids
            .extend(tracked.direct_conversation_ids);
    }
    Ok(combined)
}

async fn end_data_erasure_at_ingress_barrier(
    runtime_barrier_person_id: yunxi_core::PersonId,
    runtime: &RuntimeIngress,
) -> anyhow::Result<()> {
    let resumed = runtime
        .end_data_erasure(runtime_barrier_person_id)
        .await
        .map_err(anyhow::Error::from)?;
    anyhow::ensure!(
        resumed,
        "Yunxi runtime had no matching data-erasure barrier"
    );
    Ok(())
}

async fn begin_group_data_erasure_at_ingress_barrier(
    group_id: i64,
    runtime: &RuntimeIngress,
    references: &mut MessageReferenceCache,
    model_backend: Option<&super::core_model::KoviModelBackend>,
    message_store: Option<&super::identity_store::PostgresIdentityStore>,
    executive_store: Option<&super::executive_store::PostgresExecutiveStore>,
    active: &mut HashMap<i64, Vec<ConversationId>>,
) -> anyhow::Result<GroupDataErasureAck> {
    anyhow::ensure!(
        !active.contains_key(&group_id),
        "duplicate Yunxi group data-erasure barrier"
    );
    let message_store = message_store
        .context("Yunxi PostgreSQL identity store is unavailable for group data erasure")?;
    let persistent_conversation_id = message_store
        .qq_group_conversation_id(group_id)
        .await
        .map_err(anyhow::Error::from)?;
    let (mut conversation_ids, cleared_person_routes, cleared_conversation_routes) =
        if let Some(model_backend) = model_backend {
            model_backend.purge_group_routes(group_id).await
        } else {
            (Vec::new(), 0, 0)
        };
    if let Some(conversation_id) = persistent_conversation_id
        && !conversation_ids.contains(&conversation_id)
    {
        conversation_ids.push(conversation_id);
    }
    let purged_runtime_states = if conversation_ids.is_empty() {
        0
    } else {
        runtime
            .begin_conversation_data_erasures(conversation_ids.iter().copied())
            .await
            .map_err(anyhow::Error::from)?
    };
    super::autonomous::forget(&conversation_ids);
    // Mark the barrier before later cleanup can fail. An error after this
    // point deliberately leaves both Core and host ingress closed.
    active.insert(group_id, conversation_ids.clone());
    let cleared_references = references.remove_conversations(&conversation_ids);
    if let Some(model_backend) = model_backend {
        model_backend.purge_group_message_contexts(group_id).await?;
    }
    let executive_scopes = conversation_ids
        .iter()
        .copied()
        .map(|conversation_id| yunxi_core::ExecutiveScope::Conversation { conversation_id })
        .collect::<Vec<_>>();
    super::erase_executive_scopes_with_store(&executive_scopes, true, executive_store).await?;
    Ok(GroupDataErasureAck {
        conversation_ids,
        purged_runtime_states,
        cleared_references,
        cleared_person_routes,
        cleared_conversation_routes,
    })
}

async fn end_group_data_erasure_at_ingress_barrier(
    group_id: i64,
    conversation_ids: Vec<ConversationId>,
    runtime: &RuntimeIngress,
    active: &mut HashMap<i64, Vec<ConversationId>>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        active.get(&group_id) == Some(&conversation_ids),
        "Yunxi ingress had no matching group data-erasure barrier"
    );
    if !conversation_ids.is_empty() {
        let resumed = runtime
            .end_conversation_data_erasures(conversation_ids.iter().copied())
            .await
            .map_err(anyhow::Error::from)?;
        anyhow::ensure!(
            resumed == conversation_ids.len(),
            "Yunxi runtime resumed {resumed} of {} conversation data-erasure barriers",
            conversation_ids.len()
        );
    }
    active.remove(&group_id);
    Ok(())
}

fn block_user_aliases(
    initiating_user_id: i64,
    user_ids: &[i64],
    blocked_at_ingress: &mut HashSet<i64>,
    blocked_users: &StdMutex<HashSet<i64>>,
) -> anyhow::Result<()> {
    let mut shared = blocked_users
        .lock()
        .map_err(|_| anyhow::anyhow!("Yunxi blocked-user state is poisoned"))?;
    anyhow::ensure!(
        user_ids.iter().all(|user_id| {
            *user_id == initiating_user_id
                || (!shared.contains(user_id) && !blocked_at_ingress.contains(user_id))
        }),
        "a QQ alias is already covered by another data erasure"
    );
    let shared_additions = user_ids
        .iter()
        .filter(|user_id| !shared.contains(user_id))
        .count();
    let local_additions = user_ids
        .iter()
        .filter(|user_id| !blocked_at_ingress.contains(user_id))
        .count();
    anyhow::ensure!(
        shared.len().saturating_add(shared_additions) <= MAX_BLOCKED_USERS
            && blocked_at_ingress.len().saturating_add(local_additions) <= MAX_BLOCKED_USERS,
        "too many QQ users are blocked by concurrent data erasures"
    );
    shared.extend(user_ids.iter().copied());
    blocked_at_ingress.extend(user_ids.iter().copied());
    Ok(())
}

fn unblock_users(
    blocked_at_ingress: &mut HashSet<i64>,
    blocked_users: &StdMutex<HashSet<i64>>,
    user_ids: &[i64],
) {
    for user_id in user_ids {
        blocked_at_ingress.remove(user_id);
    }
    if let Ok(mut shared) = blocked_users.lock() {
        for user_id in user_ids {
            shared.remove(user_id);
        }
    }
}

fn is_blocked(blocked_users: &StdMutex<HashSet<i64>>, user_id: i64) -> bool {
    blocked_users
        .lock()
        .map_or(true, |blocked| blocked.contains(&user_id))
}

fn unblock(blocked_users: &StdMutex<HashSet<i64>>, user_id: i64) {
    if let Ok(mut blocked) = blocked_users.lock() {
        blocked.remove(&user_id);
    }
}

type IncomingAdmissionReleaseFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

trait IncomingAdmissionReleaser: Send + Sync {
    fn discard<'a>(&'a self, message_id: MessageId) -> IncomingAdmissionReleaseFuture<'a>;
}

impl IncomingAdmissionReleaser for super::core_model::KoviModelBackend {
    fn discard(&self, message_id: MessageId) -> IncomingAdmissionReleaseFuture<'_> {
        Box::pin(async move {
            self.discard_incoming(message_id).await;
        })
    }
}

/// Cancellation-safe ownership for an admission while the serialized Host
/// ingress worker resolves identities and constructs the Core event. If the
/// worker is cancelled by its processing deadline after registering a host
/// context, remove that context before abandoning the admission.
struct IngressAdmissionGuard {
    admission: Option<IncomingAdmission>,
    model_backend: Option<Arc<super::core_model::KoviModelBackend>>,
    message_id: MessageId,
    context_registered: bool,
}

impl IngressAdmissionGuard {
    fn new(
        admission: IncomingAdmission,
        model_backend: Option<Arc<super::core_model::KoviModelBackend>>,
        message_id: MessageId,
    ) -> Self {
        Self {
            admission: Some(admission),
            model_backend,
            message_id,
            context_registered: false,
        }
    }

    fn disarm(&mut self) {
        self.admission = None;
    }

    fn mark_context_registered(&mut self) {
        self.context_registered = true;
    }
}

impl Drop for IngressAdmissionGuard {
    fn drop(&mut self) {
        let Some(admission) = self.admission.take() else {
            return;
        };
        let model_backend = self
            .context_registered
            .then(|| self.model_backend.clone())
            .flatten();
        let message_id = self.message_id;
        if let Ok(runtime) = kovi::tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(model_backend) = model_backend {
                    model_backend.discard_incoming(message_id).await;
                }
                crate::model::ConversationCoordinator::abandon_incoming(admission).await;
            });
        }
    }
}

/// The exact `WorldEvent` a host submits for an autonomous turn.
///
/// Split out of [`CoreBridge::submit_autonomous_conversation_tick`] so the
/// host-side end-to-end test drives the **production** event shape — scope,
/// priority, and payload — instead of re-building it in the test and letting
/// the two definitions drift apart. A drift here is silent: the tick still
/// arrives, but the expression gate reads a different scope or drops a reading.
pub(crate) fn autonomous_tick_event(
    conversation_id: ConversationId,
    conversation_kind: ConversationKind,
    person_id: Option<PersonId>,
    claim_token: u64,
    readings: super::autonomous::AutonomousTickReadings,
) -> WorldEvent {
    WorldEvent::new(
        Utc::now(),
        EventScope::Conversation { conversation_id },
        EventPriority::Low,
        WorldEventKind::AutonomousConversationTick(super::autonomous::tick_event_payload(
            conversation_kind,
            person_id,
            claim_token,
            readings,
        )),
    )
}

fn autonomous_tick_conversation_id(event: &WorldEvent) -> Option<ConversationId> {
    matches!(event.kind(), WorldEventKind::AutonomousConversationTick(_))
        .then(|| event.scope().conversation_id())
        .flatten()
}

fn autonomous_tick_claim_token(event: &WorldEvent) -> Option<u64> {
    match event.kind() {
        WorldEventKind::AutonomousConversationTick(tick) => tick.claim_token,
        _ => None,
    }
}

fn release_autonomous_claim_for_event(event: &WorldEvent) {
    let Some(conversation_id) = autonomous_tick_conversation_id(event) else {
        return;
    };
    if let Some(token) = autonomous_tick_claim_token(event) {
        super::autonomous::release_claim_token(conversation_id, token);
    } else {
        // Compatibility for ticks emitted by an older host before claim
        // tokens were added to the event payload.
        super::autonomous::release_claim(conversation_id);
    }
}

fn retry_autonomous_claim_for_event(event: &WorldEvent) {
    let Some(conversation_id) = autonomous_tick_conversation_id(event) else {
        return;
    };
    if let Some(token) = autonomous_tick_claim_token(event) {
        super::autonomous::retry_claim_token(conversation_id, token);
    } else {
        super::autonomous::retry_claim(conversation_id);
    }
}

fn autonomous_claim_is_current_for_event(event: &WorldEvent) -> bool {
    let Some(conversation_id) = autonomous_tick_conversation_id(event) else {
        return true;
    };
    let Some(token) = autonomous_tick_claim_token(event) else {
        // Legacy ticks have no fencing token and are handled by the
        // compatibility release/finish paths below.
        return true;
    };
    super::autonomous::claim_is_current(conversation_id, token)
}

/// 这一轮真正落地到 QQ 的消息号（投递结果里的 `qq-message:<id>`）。
///
/// 只认 `Delivered`：撤回联动必须建立在"平台确实收了这条"之上，`Deferred` 与
/// `DeliveryIndeterminate` 都不能算（后者连发没发出去都不确定）。
fn delivered_qq_message_ids(actions: &[ActionResult]) -> Vec<i32> {
    actions
        .iter()
        .filter_map(|action| match action {
            ActionResult::Executed {
                outcome:
                    yunxi_core::ActionOutcome::Expression(ExpressionOutcome::Delivered {
                        external_reference: Some(reference),
                        ..
                    }),
                ..
            } => reference.strip_prefix("qq-message:")?.parse::<i32>().ok(),
            _ => None,
        })
        .collect()
}

/// 宿主那一侧（世界模型）的置信度读数。
///
/// **两套状态各自留着。** 工具/领域那本账归 `yunxi_core`（它看得见每一次工具
/// 预期的结算）；世界知识这本账归世界模型。这里只把后者读一眼交给 Core，不复制。
struct WorldModelConfidence;

impl yunxi_core::CalibrationSource for WorldModelConfidence {
    fn world_confidence(&self) -> Vec<yunxi_core::WorldConfidence> {
        super::world_model::world_confidence()
            .into_iter()
            .filter_map(|(subject, confidence)| {
                yunxi_core::WorldConfidence::new(subject, confidence).ok()
            })
            .collect()
    }
}

async fn run_runtime(
    mut runtime: CognitiveRuntime,
    action_arbiter: Option<Arc<ActionArbiter>>,
    action_port: Option<Arc<dyn ActionPort>>,
    incoming_releaser: Option<Arc<dyn IncomingAdmissionReleaser>>,
) {
    // 世界那一边的置信度：**读一眼，不复制**。工具/领域那本账由 Core 自己记。
    runtime.install_calibration_source(std::sync::Arc::new(WorldModelConfidence));

    // Core 是文本聊天的**正式回复路径**，但它由这条独立循环消费事件，
    // 所以不在私聊/群聊那些入口的标签范围内。标签设在**最外层**：驱动
    // 内部的每一次模型调用（首轮与每个工具跟进轮）都归到 `core_reply`。
    crate::model::llm_trace::with_purpose(
        "core_reply",
        drive_core(
            &mut runtime,
            action_arbiter.as_deref(),
            action_port.as_deref(),
            incoming_releaser.as_deref(),
        ),
    )
    .await;
}

/// Drives Core's cycle with the host's delivery, memory, and lease bookkeeping.
///
/// The loop topology, turn classification, and autonomous retry decision all
/// live in `yunxi_core::driver`; this type only answers the questions only the
/// Kovi host can answer.
async fn drive_core(
    runtime: &mut CognitiveRuntime,
    action_arbiter: Option<&ActionArbiter>,
    action_port: Option<&dyn ActionPort>,
    incoming_releaser: Option<&dyn IncomingAdmissionReleaser>,
) {
    let mut observer = KoviCoreObserver {
        incoming_releaser,
        action_port,
    };
    match (action_arbiter, action_port) {
        (Some(arbiter), Some(port)) => {
            yunxi_core::run(runtime, arbiter, port, &mut observer).await;
        }
        // A compatibility host without a planner/action adapter observes
        // events without ever producing a continuation.
        _ => {
            yunxi_core::run_observed(runtime, &mut observer).await;
        }
    }
}

/// The Kovi host's side of Core's driver.
struct KoviCoreObserver<'a> {
    incoming_releaser: Option<&'a dyn IncomingAdmissionReleaser>,
    /// Absent only on a compatibility bridge, which has no action boundary and
    /// therefore cannot honour a continuation.
    action_port: Option<&'a dyn ActionPort>,
}

impl KoviCoreObserver<'_> {
    /// Releases the exact host admission carried by a visible message.
    ///
    /// Core consumes the event even when its turn is refused, so without this
    /// the conversation stays marked active and later replies are suppressed
    /// behind a phantom turn.
    async fn release_incoming(&self, event: &WorldEvent) {
        let (Some(releaser), WorldEventKind::MessageReceived(message)) =
            (self.incoming_releaser, event.kind())
        else {
            return;
        };
        releaser.discard(message.message_id).await;
    }
}

/// 这条事件是不是"工具结果跟进轮"的输入；是的话返回工具名。
///
/// 只看 Core 明确要求跟进的那两种（`requires_follow_up`）：普通工具结果是在同一轮里
/// 回灌给模型的，不构成独立回合，为它留痕没有意义。
fn tool_follow_up_operation(event: &WorldEvent) -> Option<&str> {
    match event.kind() {
        WorldEventKind::ToolCompleted(tool) if tool.requires_follow_up => Some(&tool.operation),
        WorldEventKind::ToolFailed(tool) if tool.requires_follow_up => Some(&tool.operation),
        _ => None,
    }
}

impl CognitiveTurnObserver for KoviCoreObserver<'_> {
    fn should_process(&self, event: &WorldEvent) -> bool {
        // Core asks this before dispatching, so a superseded autonomous claim
        // never has its turn completed.
        autonomous_claim_is_current_for_event(event)
    }

    fn before_turn(&mut self) -> TurnHook<'_> {
        super::refresh_executive_capability();
        Box::pin(async {})
    }

    fn on_turn<'a>(&'a mut self, event: &'a WorldEvent, report: &'a TurnReport) -> TurnHook<'a> {
        Box::pin(self.on_turn_inner(event, report))
    }

    fn on_planner_error<'a>(
        &'a mut self,
        event: &'a WorldEvent,
        error: &'a yunxi_core::PlannerError,
    ) -> TurnHook<'a> {
        Box::pin(self.on_planner_error_inner(event, error))
    }

    fn on_turn_end(&mut self) -> TurnHook<'_> {
        Box::pin(persist_executive_after_turn())
    }

    /// **她安静的时候按自己的节拍维护了自己。**
    ///
    /// 宿主在这里只做两件事：留一行可查的账，以及把可能被动过的 Executive
    /// 状态落盘（预期结算会改它）。**不投递、不调模型、不算一个回合**——那些
    /// 都是回合才有的东西。
    fn on_tick<'a>(&'a mut self, reports: &'a [yunxi_core::TickReport]) -> TurnHook<'a> {
        Box::pin(async move {
            for report in reports {
                kovi::log::debug!("Yunxi cognitive tick: {}", report.describe());
            }
            if reports.iter().any(|report| !report.is_noop()) {
                persist_executive_after_turn().await;
            }
        })
    }
}

impl KoviCoreObserver<'_> {
    /// Applies Core's verdict to the host's delivery, memory, and lease state.
    async fn on_turn_inner(&mut self, event: &WorldEvent, report: &TurnReport) {
        // 规划器说开口时账先押着。这里才看有没有真的 `[sent]`：发出去才写
        // `replied*`，没发出去记 `delivery_not_sent`，并且不要再补一条静默回合记忆。
        let delivered = !report.delivered_replies.is_empty();
        let mut skip_silent_memory = false;
        let mut settle_delivery = |event_id| {
            if let Some(outcome) = super::must_handle::take_pending_delivery(event_id, delivered) {
                super::core_model::log_must_handle_outcome(event, outcome);
                skip_silent_memory |= !outcome.answered();
            }
        };
        settle_delivery(event.id());
        if let Some(observed) = report.observed.as_ref()
            && observed.event_id != event.id()
        {
            settle_delivery(observed.event_id);
        }
        // **补交的回合走完了：她到底开没开口。**
        //
        // 补交那条路的日志到"已交给 Core 当候选"就断了，而**候选不等于开口**：
        // Core 还要判一次、模型还要写一条正文。翻开开关之后最该看的正是这一格
        // （"补了几条、其中几条真的发出去了"），不然只能靠覆盖率读数间接推。
        if take_promoted_turn(event.id()) {
            kovi::log::info!(
                "决策 shadow 延后晋升的回合走完了：event_id={} 投递 {} 条（0 条＝这一轮她还是没开口）",
                event.id(),
                report.delivered_replies.len()
            );
        }
        // **主动接触的结算。** Core 把"这一轮真的投出去了一条对人说的主动接触吗"
        // 交回来（`report.initiative`），宿主据此回填自己那本账（冷却、配额）与那条
        // `proactive` 记忆——投递由 Core 做，而账本归宿主。没有登记的那一轮
        // （自主续聊、别人的回合）在这里是空操作。
        crate::proactive_chat::settle_reach_out_turn(
            event.id(),
            report.initiative.as_ref(),
            &report.delivered_replies,
        )
        .await;
        // **她这一轮改了什么状态。** Core 把本轮产出的状态迁移放进回合报告
        // （`TurnReport::state_transitions`），宿主负责让它可见：进后台面板的诊断环，
        // 同时按 info 打一行——被闸门挡下、情绪被推动、话题被改这些事以前只看得到
        // 结果，看不到"状态是怎么变的"。
        if !report.state_transitions.is_empty() {
            crate::admin::record_state_transitions(&report.state_transitions);
            kovi::log::info!(
                "Yunxi state transitions: event_id={} count={} [{}]",
                event.id(),
                report.state_transitions.len(),
                report.state_transitions.join(" | "),
            );
        }
        // **P0：把这一轮的决策落成回放数据。** 离线评估与表达头训练都吃这份语料，
        // 而它只在当轮存在——不记，这一轮就永远拿不回来了。best-effort：
        // 失败只 WARN（回放是旁路采集，聊天不依赖它）。
        //
        // Neuro advisor is consulted before speak intents dispatch
        // (`CognitiveRuntime::apply_neuro_speak_gate`).
        // 让出去等重投的点名：同一个事件号还会再走一轮，这一轮不落回放、不结记忆。
        let yielded = super::must_handle::take_yielded(event.id());
        if yielded {
            super::discard_turn_replay(event.id());
        } else if let Some(replay) = report.replay.as_ref()
            && let Err(error) = super::record_turn_replay(event.id(), replay).await
        {
            kovi::log::warn!(
                "回合回放落库失败（不影响本轮）: event_id={} action={} error={error}",
                event.id(),
                replay.chosen_action,
            );
        }
        match &report.outcome {
            yunxi_core::TurnOutcome::Planned { plan, actions } => {
                if let Some(observation) = report.observed.as_ref() {
                    kovi::log::debug!(
                        "Yunxi Core event observed: id={} trace={} root={} type={:?} scope={:?} priority={:?} stages={} attention={:?} state={:?}",
                        observation.event_id,
                        observation.trace_id,
                        observation.root_event_id,
                        observation.event_type,
                        observation.scope,
                        observation.priority,
                        observation.stages,
                        observation.attention,
                        observation.state,
                    );
                }
                // 工具跟进轮是"必办"的：Core 收下工具结果后明确要求它出一轮可见回复
                // （`requires_follow_up`）。真的什么都没说时留一行证据——这一轮是 Core
                // 从跟进队列里排空、直接进规划的，既没有网关调用也没有决策日志可据以
                // 判断它跑没跑，只能靠推断（2026-09-16：一通没拨出去的电话之后她全程
                // 沉默，日志里查不到任何痕迹）。正常说话时不留痕，免得刷屏。
                if report.delivered_replies.is_empty()
                    && let Some(tool) = tool_follow_up_operation(event)
                {
                    kovi::log::info!(
                        "Yunxi Core tool follow-up turn delivered nothing: event_id={} tool={} directive={:?}",
                        event.id(),
                        tool,
                        report.expected_directive,
                    );
                }
                // A compatibility bridge without a planner/action adapter
                // cannot deliver a continuation. Do not leave its host claim
                // leased until the timeout.
                if self.action_port.is_none() && report.autonomous_tick {
                    release_autonomous_claim_for_event(event);
                }
                self.record_planned(event, report, plan, actions, yielded, skip_silent_memory)
                    .await;
            }
            yunxi_core::TurnOutcome::Cancelled => {
                // The claim was superseded mid-turn; the host released the
                // event it carried. Anything this turn already delivered is
                // still recorded so it is not mistaken for silence.
                if report.autonomous_tick {
                    release_autonomous_claim_for_event(event);
                }
                self.release_incoming(event).await;
                kovi::log::info!(
                    "Yunxi Core turn cancelled before completion: event_id={} delivered={}",
                    event.id(),
                    report.delivered_replies.len(),
                );
                let _ = report;
            }
            yunxi_core::TurnOutcome::InvalidEvent | yunxi_core::TurnOutcome::InvalidState => {
                // A rejection can be caused by a transient queue or
                // persistence race. Use the same bounded retry path as a
                // planner error; an invalid autonomous event still suspends
                // after the retry budget is exhausted.
                retry_autonomous_claim_for_event(event);
                self.release_incoming(event).await;
                kovi::log::warn!("Yunxi Core rejected an event");
            }
        }
    }

    async fn on_planner_error_inner(
        &mut self,
        event: &WorldEvent,
        error: &yunxi_core::PlannerError,
    ) {
        if let Some(conversation_id) = autonomous_tick_conversation_id(event) {
            retry_autonomous_claim_for_event(event);
            kovi::log::warn!(
                "Yunxi autonomous planner failure will be retried: conversation_id={} error={error}",
                conversation_id,
            );
        }
        // The runtime has consumed the event even when planning fails.
        self.release_incoming(event).await;
        kovi::log::error!("Yunxi Core planner failed before action outcome: {error}");
    }
}

impl KoviCoreObserver<'_> {
    async fn record_planned(
        &self,
        event: &WorldEvent,
        report: &TurnReport,
        plan: &yunxi_core::DecisionPlan,
        actions: &[yunxi_core::ActionResult],
        yielded: bool,
        skip_silent_memory: bool,
    ) {
        let observation = report.observed.as_ref();
        let event_id = observation.map_or_else(|| event.id(), |observation| observation.event_id);
        let autonomous_tick = report.autonomous_tick;
        for (intent, action) in plan.intents.iter().zip(actions.iter()) {
            // 只有**本轮产出**才进这条账：主动接触不是"这一轮她回了什么"。
            // 判据是显式属性（台账 §6.2），不再靠变体。
            let CognitiveIntent::Speak {
                target: yunxi_core::SpeakTarget::Conversation(conversation_id),
                is_turn_output: true,
                ..
            } = intent
            else {
                continue;
            };
            if !matches!(
                action,
                yunxi_core::ActionResult::Executed {
                    outcome: yunxi_core::ActionOutcome::Expression(
                        ExpressionOutcome::Delivered { .. }
                    ),
                    ..
                }
            ) {
                continue;
            }
            if !autonomous_tick {
                let proactive_config = crate::config::get().proactive().clone();
                let effective_directive = super::autonomous::record_outbound_with_directive(
                    *conversation_id,
                    Utc::now(),
                    report.expected_directive,
                    Some(&proactive_config),
                );
                if let Some(directive) = effective_directive {
                    kovi::log::info!(
                        "Yunxi conversation continuation registered: conversation_id={conversation_id} model_directive={:?} effective_directive={directive:?} idle_secs={}",
                        report.expected_directive,
                        proactive_config.autonomous_conversation_idle_secs(),
                    );
                    if report.expected_directive
                        == Some(yunxi_core::ConversationTurnDirective::Continue)
                        && directive != yunxi_core::ConversationTurnDirective::Continue
                    {
                        // 宿主请求了续聊却没有登记成功：不是模型的问题，
                        // 是生命周期策略把它降级了（例如上一轮还没结清、
                        // 或已达到 max_turns）。没有这条日志就只能靠"续聊率
                        // 一直是 0"反推。
                        kovi::log::warn!(
                            "Yunxi continuation request was downgraded: conversation_id={conversation_id} requested={:?} effective={directive:?}",
                            report.expected_directive,
                        );
                    }
                } else if report.expected_directive
                    == Some(yunxi_core::ConversationTurnDirective::Continue)
                {
                    kovi::log::warn!(
                        "Yunxi continuation request was not registered: conversation_id={conversation_id} reason=no_lifecycle_entry"
                    );
                }
            }
        }
        // 长期记忆：这一轮真的发出去了，就把「对方说的 + 她回的」写进
        // Memory v2（适配器会同步回旧表）。主动消息没有入站行，因此这里
        // 是空操作——那是已知缺口，见 docs/yunxi-memory-v2-writeback.md。
        // 撤回联动：这一轮在答哪条、真的发出了哪几条。群友撤回源消息时，
        // 她的回复要跟着撤（`handle_recalled_message` 消费这份登记）。
        //
        // 让出去等重投的那一轮什么都不结：入站暂存、承诺账、撤回联动都按事件号挂着，
        // 留给重投那一轮（同一个事件号）照第一次就处理时那样配对。
        if yielded {
            if let Some(writeback) = super::memory_writeback::writeback() {
                writeback.settle_unanswered_turn(event_id, true).await;
            }
            return;
        }
        if let Some((link_scope, source_message_ids)) =
            crate::model::take_core_turn_sources(event_id).await
        {
            let sent_message_ids = delivered_qq_message_ids(actions);
            if !sent_message_ids.is_empty() {
                crate::model::record_core_reply_linkage(
                    link_scope,
                    source_message_ids,
                    sent_message_ids,
                )
                .await;
            }
        }
        if !report.delivered_replies.is_empty() {
            let reply = report.delivered_replies.join("\n");
            if let Some(writeback) = super::memory_writeback::writeback() {
                writeback.record_delivered_turn(event_id, &reply).await;
            }
            crate::own_promise::observe_delivered_reply(event_id, &reply);
        } else if skip_silent_memory {
            // 正文生成了但没进 `[sent]`（例如出站被换代丢掉）。账本已经是
            // `delivery_not_sent`，再写一条静默回合会让"没说"和"说了没发出去"叠在一起。
            kovi::log::warn!(
                "Yunxi silent turn memory skipped: event_id={event_id} reason=delivery_not_sent"
            );
        } else {
            // 什么都没发出去：她读过、判了沉默的回合也留一条入站行，
            // 否则"读过的"一小时后消失，"没被抽样的噪声"反倒留着。
            // 开关与每会话护栏都在 writeback 里，这里是空操作兜底。
            if let Some(writeback) = super::memory_writeback::writeback() {
                writeback.settle_unanswered_turn(event_id, false).await;
            }
            crate::own_promise::observe_silent_turn(event_id);
        }
        if autonomous_tick
            && let Some(conversation_id) = observation.and_then(|o| o.scope.conversation_id())
        {
            // Core already decided whether this turn earned a retry and, if
            // not, what continuation it settled on. The host only applies it.
            match report.autonomous {
                Some(yunxi_core::AutonomousTurnDisposition::Retry) => {
                    if let Some(token) = autonomous_tick_claim_token(event) {
                        super::autonomous::retry_claim_token(conversation_id, token);
                    } else {
                        super::autonomous::retry_claim(conversation_id);
                    }
                    kovi::log::warn!(
                        "Yunxi autonomous turn scheduled for retry: event_id={event_id} conversation_id={conversation_id} directive={:?} actions={actions:?}",
                        report.expected_directive,
                    );
                }
                Some(yunxi_core::AutonomousTurnDisposition::Finish {
                    delivered,
                    directive,
                }) => {
                    if let Some(token) = autonomous_tick_claim_token(event) {
                        super::autonomous::finish_claim_token(
                            conversation_id,
                            token,
                            Utc::now(),
                            delivered,
                            directive,
                            crate::config::get().proactive(),
                        );
                    } else {
                        super::autonomous::finish_claim(
                            conversation_id,
                            Utc::now(),
                            delivered,
                            directive,
                            crate::config::get().proactive(),
                        );
                    }
                }
                None => {}
            }
        }
        let has_action_failure = actions.iter().any(|action| !action.is_success());
        if has_action_failure {
            kovi::log::warn!(
                "Yunxi Core turn outcome: event_id={event_id} attention={:?} disposition={:?} intents={} actions={actions:?}",
                observation.map(|o| o.attention),
                plan.disposition,
                plan.intents.len(),
            );
        } else {
            // Most turns are routine ObserveOnly/Silent observations with no
            // action. Keep them out of the warned journal so real failures
            // stay visible; under RUST_LOG=info debug! is suppressed.
            kovi::log::debug!(
                "Yunxi Core turn outcome: event_id={event_id} attention={:?} disposition={:?} intents={} actions={}",
                observation.map(|o| o.attention),
                plan.disposition,
                plan.intents.len(),
                actions.len(),
            );
        }
    }
}

async fn persist_executive_after_turn() {
    if let Err(error) = super::persist_executive_snapshot().await {
        // Persistence is a recovery aid, not a reason to stop the bounded
        // deterministic runtime. The next turn will retry the latest state.
        kovi::log::warn!("Yunxi Executive turn persistence failed: {error}");
    }
}

/// 把这一轮的入站行挂到事件上，等投递成功时由 [`super::memory_writeback`] 落库。
///
/// 作用域在这里定，是因为出了 ingress 就只剩平台无关的 Core 事件——那里只有
/// conversation，没有"这个人是私聊对象"这层信息：
/// 群聊写 `Conversation`（legacy 投影成 `group_chat` + 群号），
/// 私聊写 `Person`（legacy 投影成 `private_chat` + QQ，与旧语料同形，人物页也数得到）。
fn stash_pending_memory_line(
    message: &InboundMessage,
    person_id: yunxi_core::PersonId,
    conversation_id: yunxi_core::ConversationId,
    event_id: yunxi_core::EventId,
) {
    let qq_group_id = match message.address {
        ConversationAddress::Group { group_id } => Some(group_id),
        ConversationAddress::Direct { .. } => None,
    };
    crate::own_promise::stash_turn(
        event_id,
        person_id,
        conversation_id,
        qq_group_id,
        message.sender_user_id,
        &message.text,
    );
    if !crate::config::get().memory().core_writeback_enabled() {
        return;
    }
    let Some(writeback) = super::memory_writeback::writeback() else {
        return;
    };
    let (scope, line, conversation_kind) = match message.address {
        ConversationAddress::Group { .. } => (
            yunxi_core::MemoryScope::Conversation(conversation_id),
            super::memory_writeback::group_inbound_line(
                message.sender_user_id,
                person_id,
                &message.sender_names,
                &message.text,
                message.timestamp,
            ),
            yunxi_core::ConversationKind::Group,
        ),
        ConversationAddress::Direct { .. } => (
            yunxi_core::MemoryScope::Person(person_id),
            super::memory_writeback::private_inbound_line(
                message.sender_user_id,
                person_id,
                &message.sender_names.nickname,
                &message.text,
            ),
            yunxi_core::ConversationKind::Direct,
        ),
    };
    writeback.stash_inbound(
        event_id,
        scope,
        line,
        message.timestamp,
        message.visible_reply_allowed,
        super::memory_writeback::InboundAttribution {
            speaker: Some(person_id),
            conversation_kind: Some(conversation_kind),
        },
    );
}

#[cfg(test)]
async fn resolve_and_submit(
    message: &InboundMessage,
    store: &dyn IdentityStore,
    runtime: &RuntimeIngress,
    references: &mut MessageReferenceCache,
) -> anyhow::Result<()> {
    resolve_and_submit_inner(message, store, runtime, references, None, None, None, None).await
}

/// Submit an event while bounding the wait imposed by High/Critical runtime
/// backpressure. The event is moved into the cancellable future, so a timeout
/// cannot later enqueue it unexpectedly; callers can therefore release any
/// host-side admission and report a deterministic drop.
async fn submit_runtime_with_timeout(
    runtime: &RuntimeIngress,
    event: WorldEvent,
    wait: Duration,
) -> anyhow::Result<Admission> {
    let event_id = event.id();
    let event_scope = event.scope();
    let event_priority = event.priority();
    match kovi::tokio::time::timeout(wait, runtime.submit(event)).await {
        Ok(Ok(admission)) => Ok(admission),
        Ok(Err(error)) => Err(anyhow::anyhow!(error)),
        Err(_) => {
            kovi::log::error!(
                "Yunxi Core runtime submit timed out: event_id={} scope={:?} priority={:?} wait_ms={} action=drop",
                event_id,
                event_scope,
                event_priority,
                wait.as_millis(),
            );
            Err(anyhow::anyhow!(
                "Yunxi runtime submit timed out: event_id={} scope={:?} priority={:?} wait_ms={}",
                event_id,
                event_scope,
                event_priority,
                wait.as_millis(),
            ))
        }
    }
}

/// 与入站同一套解析：私聊会话按"这个人 + direct 地址"落点，保证宿主回复和对方的
/// 消息进的是同一个 `ConversationId`。
async fn record_host_private_reply_inner(
    self_id: i64,
    user_id: i64,
    text: String,
    store: &dyn IdentityStore,
    message_store: Option<&super::identity_store::PostgresIdentityStore>,
    runtime: &RuntimeIngress,
) -> Result<Admission, String> {
    let external_identity = qq::person(user_id).map_err(|error| error.to_string())?;
    let external_conversation = qq::direct(self_id, user_id).map_err(|error| error.to_string())?;
    let person_id = store
        .resolve_external_identity(&external_identity)
        .await
        .map_err(|error| error.to_string())?;
    let conversation_id = match message_store {
        Some(message_store) => message_store
            .resolve_direct_for_person(person_id, &external_conversation)
            .await
            .map_err(|error| error.to_string())?,
        None => store
            .resolve_external_conversation(&external_conversation)
            .await
            .map_err(|error| error.to_string())?,
    };
    submit_runtime_with_timeout(
        runtime,
        host_private_reply_event(conversation_id, text, Utc::now()),
        CORE_RUNTIME_SUBMIT_TIMEOUT,
    )
    .await
    .map_err(|error| error.to_string())
}

fn host_private_reply_event(
    conversation_id: ConversationId,
    text: String,
    sent_at: DateTime<Utc>,
) -> WorldEvent {
    WorldEvent::new(
        sent_at,
        EventScope::Conversation { conversation_id },
        // Normal ⇒ 注意力只观察：记账，不起新回合。
        EventPriority::Normal,
        WorldEventKind::MessageSent(yunxi_core::MessageSentEvent {
            message_id: MessageId::new(),
            conversation_id,
            timestamp: sent_at,
            content: Some(MessageContent::text(text)),
        }),
    )
}

async fn resolve_projected_destination(
    destination: crate::model::MessageDestination,
    priority: EventPriority,
    kind: WorldEventKind,
    store: &dyn IdentityStore,
    runtime: &RuntimeIngress,
) -> Result<Admission, String> {
    let scope = match destination {
        crate::model::MessageDestination::Private(user_id) => {
            let external = qq::person(user_id).map_err(|error| error.to_string())?;
            let person_id = store
                .resolve_external_identity(&external)
                .await
                .map_err(|error| error.to_string())?;
            EventScope::Person { person_id }
        }
        crate::model::MessageDestination::Group(group_id) => {
            let external = qq::group(group_id).map_err(|error| error.to_string())?;
            let conversation_id = store
                .resolve_external_conversation(&external)
                .await
                .map_err(|error| error.to_string())?;
            EventScope::Conversation { conversation_id }
        }
    };
    submit_runtime_with_timeout(
        runtime,
        WorldEvent::new(Utc::now(), scope, priority, kind),
        CORE_RUNTIME_SUBMIT_TIMEOUT,
    )
    .await
    .map_err(|error| error.to_string())
}

/// 宿主**当场**能判出来的那部分解释：规则那一半。
///
/// 交给 Core 的是 [`InterpretedMessage`]——哪一类言语行为、对着谁、谁判的、多大把握。
/// 三个边界：
///
/// - **只报规则认得出的**：`stop_requested` ⇒ 拒绝，`explicit_request` ⇒ 请求；其余一律
///   [`SpeechAct::Unknown`]（置信度 0）。**不猜**——更细的"纠正/承诺"要等那次会话理解
///   （见 `events.rs` 的 `observe_core_owned_message`），规则这一层没有依据，猜出来的
///   分类比 `Unknown` 更坏。
/// - **接续不算点名**：`continuation_to_agent` 落在**会话**上，不是 `Agent`。没有 @、
///   没有引用的接续被当成点名，会直接改变注意门控。
/// - **与那五个布尔并存、不替代它们**：Core 的注意力先读标记、再读言语行为，所以挂上
///   这一格与挂上之前判定逐位相同（Core 侧有单测把这条对拍钉住）。
fn inbound_interpretation(
    message: &InboundMessage,
    conversation_id: ConversationId,
    addressed_to_agent: bool,
    replies_to_agent: bool,
) -> InterpretedMessage {
    let (speech_act, confidence) = if message.stop_requested {
        (SpeechAct::Refusal, 1.0)
    } else if message.explicit_request {
        (SpeechAct::Request, 1.0)
    } else {
        (SpeechAct::Unknown, 0.0)
    };
    let target = if addressed_to_agent || replies_to_agent {
        InterpretationTarget::Agent
    } else if message.continuation_to_agent {
        InterpretationTarget::Conversation(conversation_id)
    } else {
        InterpretationTarget::Unspecified
    };
    InterpretedMessage::new(
        speech_act,
        target,
        InterpretationEvidence::HostRule,
        confidence,
    )
}

#[allow(clippy::too_many_arguments)]
async fn resolve_and_submit_inner(
    message: &InboundMessage,
    store: &dyn IdentityStore,
    runtime: &RuntimeIngress,
    references: &mut MessageReferenceCache,
    model_backend: Option<Arc<super::core_model::KoviModelBackend>>,
    message_store: Option<&super::identity_store::PostgresIdentityStore>,
    route_tracker: Option<&mut IngressRouteTracker>,
    familiarity_refresh: Option<FamiliarityRefresh>,
) -> anyhow::Result<()> {
    let message_id = MessageId::new();
    // **把"这条消息当初是哪条规则挡下的"递给模型后端**（§9.83）：
    // 闸门那个钩子只有平台无关的 `PlannerInput`，看不出这一条走的是哪条路，
    // 而反事实提问要不要花令牌，正该按这个判——采样器没参与的那些读数
    // **永远补不了**，等于把令牌花在了不可行动的地方。
    if let Some(backend) = model_backend.as_ref() {
        backend.remember_ambient_kind(message_id, message.ambient_kind);
    }
    let mut admission_guard = message
        .incoming_admission
        .map(|admission| IngressAdmissionGuard::new(admission, model_backend.clone(), message_id));
    let external_identity = qq::person(message.sender_user_id)?;
    let external_conversation = message.address.external()?;
    let person_id = store
        .resolve_external_identity(&external_identity)
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    let direct_resolution =
        matches!(message.address, ConversationAddress::Direct { .. }) && message_store.is_some();
    let conversation_id = if direct_resolution {
        message_store
            .expect("direct resolution requires the configured PostgreSQL message store")
            .resolve_direct_for_person(person_id, &external_conversation)
            .await
            .map_err(|error| anyhow::anyhow!(error))?
    } else {
        store
            .resolve_external_conversation(&external_conversation)
            .await
            .map_err(|error| anyhow::anyhow!(error))?
    };
    let reply_scope = message.address.reply_scope();

    // Core 接管的这条消息补跑一次会话理解（情绪 / 兴趣 / 画像与关系证据）。
    //
    // 放在这个函数里，是因为它是**所有**交给 Core 的消息的唯一汇聚点：入站闭包
    // 只覆盖"新消息"那条路，接续合批与私聊窗口排空同样会走到这里，而它们也是
    // 用户真的说过的话。
    //
    // `visible_reply_allowed` 是"这一条归 Core 的可见回合"的准确判据：观察型消息
    // （未点名的群聊背景流量）是 Host 在处理，那两条入站处理器自己会跑一次理解——
    // 不在这里排掉它们，`interaction_count` 就会涨两次。
    {
        let is_private = matches!(message.address, ConversationAddress::Direct { .. });
        crate::yunxi::events::observe_core_owned_message(
            message.sender_user_id,
            // 因果 ID + 会话归属：后台理解的解释结果要落回**这条消息所在的会话**，
            // 没有它们 Core 只能把它放进全局工作状态（见 `MessageInterpretedEvent`）。
            Some(message_id),
            Some(conversation_id),
            message.text.clone(),
            if is_private {
                "private_chat"
            } else {
                "group_chat"
            },
            message.sender_names.display(),
            is_private,
            message.visible_reply_allowed,
        );
    }

    if let Some(route_tracker) = route_tracker {
        route_tracker.record(
            message.sender_user_id,
            person_id,
            matches!(message.address, ConversationAddress::Direct { .. })
                .then_some(conversation_id),
        );
    }

    if !direct_resolution && let Some(member_store) = message_store.as_ref() {
        let member = yunxi_core::ConversationMember::new(conversation_id, person_id);
        if let Err(error) = member_store.upsert(&member).await {
            kovi::log::warn!("Yunxi conversation-member upsert failed: {error}");
        }
    }

    // 群聊消息:按 TTL 刷新说话人熟悉度缓存(有界超时,fail-soft)。
    // 同步的 classify_group 用不到异步查库,只能读这份缓存。
    if let Some(refresh) = familiarity_refresh.as_ref()
        && matches!(message.address, ConversationAddress::Group { .. })
        && refresh
            .cache
            .lock()
            .ok()
            .is_some_and(|cache| cache.should_refresh(message.sender_user_id))
    {
        let refreshed = kovi::tokio::time::timeout(
            FAMILIARITY_REFRESH_TIMEOUT,
            refresh.relations.get(person_id),
        )
        .await;
        if let Ok(Ok(Some(state))) = refreshed
            && let Ok(mut cache) = refresh.cache.lock()
        {
            cache.record(
                message.sender_user_id,
                RelationWarmth {
                    familiarity: state.familiarity,
                    affinity: state.affinity,
                    tension: state.tension,
                },
            );
        }
    }

    if let ConversationAddress::Group { group_id } = message.address
        && crate::interjection_modulation::group_pressure_needs_refresh(group_id)
        && let Some(store) = crate::yunxi::group_cooling_store()
    {
        let refreshed =
            kovi::tokio::time::timeout(FAMILIARITY_REFRESH_TIMEOUT, store.load(group_id)).await;
        match refreshed {
            Ok(Ok(Some(state))) => {
                crate::interjection_modulation::note_group_pressure(group_id, state.pressure);
            }
            Ok(Ok(None)) => {
                crate::interjection_modulation::note_group_pressure(group_id, 0.0);
            }
            _ => {}
        }
    }

    if let Some(model_backend) = model_backend.as_deref() {
        let conversation = match message.address {
            ConversationAddress::Group { group_id } => {
                super::core_model::QqConversation::Group { group_id }
            }
            ConversationAddress::Direct { peer_user_id, .. } => {
                super::core_model::QqConversation::Private {
                    user_id: peer_user_id,
                }
            }
        };
        model_backend
            .register(
                conversation_id,
                person_id,
                conversation,
                message.sender_user_id,
            )
            .await;
    }

    let reference_key =
        message
            .external_message_id
            .map(|external_message_id| MessageReferenceKey {
                conversation_id,
                external_message_id,
            });
    if let Some(key) = reference_key
        && references.get(key).is_some()
    {
        if let Some(admission) = message.incoming_admission {
            crate::model::ConversationCoordinator::abandon_incoming(admission).await;
        }
        if let Some(guard) = admission_guard.as_mut() {
            guard.disarm();
        }
        if let Err(error) = submit_message_collisions(reply_scope, conversation_id, runtime).await {
            kovi::log::warn!("Yunxi message collision event was not admitted: {error}");
        }
        return Ok(());
    }
    let reply_reference = message
        .reply_to_external_message_id
        .and_then(|external_message_id| {
            references.get(MessageReferenceKey {
                conversation_id,
                external_message_id,
            })
        });
    let recent_agent_reply =
        resolve_recent_agent_reply(message, conversation_id, reply_reference, message_store).await;
    if recent_agent_reply
        && !message.addressed_to_agent
        && !message.continuation_to_agent
        && let ConversationAddress::Group { group_id } = message.address
    {
        crate::model::record_group_quoted_experience(
            group_id,
            message.sender_user_id,
            &message.sender_names.display(),
            &message.text,
        );
    }
    // 点名结论直接来自 `addressed_to_agent`：**点名就是点名**。
    //
    // 这里曾经有一道"按关系概率决定这一轮回不回"的闸门（`apply_addressed_reply_gate`
    // + `FamiliarityCache::admits_addressed_reply`，2026-09-16 引入）。用户口径
    // （2026-09-16）："这样设计不好，很像概率机器……应该是她回复前默认调用工具查询
    // 那个人的好感度，通过一个工具查询，然后她就能知道这个人和她关系好不好、该不该
    // 回，而不是这种机械性的，太冰冷了。" 于是那道门整个拆掉：关系只作她判断的依据
    // （`relation.lookup` 工具 + 每轮的 `affect_tone_guidance` 语气提示），不再由代码
    // 掷骰子替她静默任何人。
    //
    // 保留的是防刷屏与防冷群打扰那几道**非关系**门限：限流、reply gap、群级冷却、
    // 连发点名封锁、纯图片静默，以及张力 ≥ 0.6 的静默门控（那是另一道门）。
    let effective_addressed = message.addressed_to_agent;
    // 消息通过 at/reply 段指向其他成员（而非芸汐）时只观察不插话。Host 链路
    // 早有一条同名日志，Core 链路此前是静默跳过；离线采集（tools/turngate）
    // 只能看到 kovi 渲染的 `[at]`/`[reply]`、看不到目标是谁，于是把"@别人"
    // 记成"在叫她"。补上这条，两条链路的判定在日志里才一致可查。
    if let ConversationAddress::Group { group_id } = message.address
        && !effective_addressed
        && !recent_agent_reply
        && message.directed_at_other_members
    {
        println!(
            "[INFO] 群聊消息指向其他成员，仅观察不回复 (群组: {}, 用户: {}, {})",
            group_id, message.sender_user_id, message.addressing_evidence
        );
    }
    let visible_reply_allowed =
        effective_visible_reply_allowed(message, effective_addressed, recent_agent_reply);

    let priority = if message.address.kind() == ConversationKind::Direct
        || effective_addressed
        || message.continuation_to_agent
        || recent_agent_reply
        || message.stop_requested
        || message.explicit_request
        || message.planner_attention_requested
    {
        EventPriority::High
    } else {
        EventPriority::Normal
    };
    let requested_message_count = (message.address.kind() == ConversationKind::Direct
        || effective_addressed
        || message.continuation_to_agent
        || recent_agent_reply
        || message.explicit_request)
        .then(|| super::core_model::requested_message_count(&message.text))
        .flatten();
    let event = WorldEvent::message_received(
        priority,
        MessageReceivedEvent {
            message_id,
            conversation_id,
            sender: person_id,
            content: MessageContent::text(message.text.clone())
                .with_attachments(message.attachments.clone())
                .map_err(|error| anyhow::anyhow!(error))?,
            reply_to: reply_reference.map(|reference| reference.message_id),
            timestamp: message.timestamp,
            conversation_kind: message.address.kind(),
            addressed_to_agent: effective_addressed,
            replies_to_agent: recent_agent_reply,
            continuation_to_agent: message.continuation_to_agent,
            stop_requested: message.stop_requested,
            explicit_request: message.explicit_request,
            visible_reply_allowed,
        },
    )
    .with_requested_message_count(requested_message_count)
    .with_interpretation(inbound_interpretation(
        message,
        conversation_id,
        effective_addressed,
        recent_agent_reply,
    ));
    // **补交的重放要带上"已经观察过"**（§9.87）：这条消息作为观察已经进过一次
    // 感知层，Core 那边不能再跑一次减量——否则同一条消息的情绪/关系增量记两遍。
    let event = apply_promotion_marker(event, message);
    crate::quiet_commitment::note_inbound_turn(
        event.id(),
        conversation_id,
        person_id,
        match message.address {
            ConversationAddress::Group { group_id } => Some(group_id),
            ConversationAddress::Direct { .. } => None,
        },
        message.sender_user_id,
    );
    // Persist the external reference before admitting the event. The runtime
    // may process a high-priority message immediately and a reply action must
    // be able to resolve its Core MessageId without racing this write.
    crate::media_context::remember_images(conversation_id, &message.vision_attachments);
    crate::media_context::bind_message_images(
        conversation_id,
        message_id,
        message.external_message_id,
        &message.vision_attachments,
    );
    if let Some(external_message_id) = message.external_message_id {
        crate::media_context::remember_seen_message(
            quote_scope(message.address),
            external_message_id,
            &message.text,
            &message.vision_attachments,
        );
    }
    if let Some(quoted) = message.quoted.clone() {
        let quoted_core_message_id = reply_reference.map(|reference| reference.message_id);
        kovi::log::info!(
            "Yunxi quote caption kickoff: turn_message_id={} reply_external_id={} quoted_core_bound={} images={}",
            message_id,
            quoted.external_message_id,
            quoted_core_message_id.is_some(),
            quoted.images.len(),
        );
        crate::media_context::adopt_quoted_snapshot(
            conversation_id,
            message_id,
            quoted_core_message_id,
            quoted,
        );
    }
    if let Some(external_message_id) = message.external_message_id
        && let Some(message_store) = message_store
        && let Err(error) = message_store
            .record_qq_message_mapping(message_id, conversation_id, external_message_id, "inbound")
            .await
    {
        kovi::log::warn!("Yunxi inbound message mapping could not be persisted: {error}");
    }
    // 发言人身份给 shadow 的 `y_self`：observe_only / 禁言 / 不发
    // 都走不到 `record_dialogue_samples`（那一行只在可见回复时写）。
    // 这一行把 `yunxi_turn_replays.event_id` 对上是谁说的。不让她开口。
    if super::dialogue_store::records_speaker_on_inbound(message.address.kind())
        && let Err(error) = super::record_speaker_attribution(
            conversation_id,
            event.id().to_string(),
            person_id,
            message.sender_user_id,
            &message.sender_names,
            &message.text,
        )
        .await
    {
        kovi::log::warn!(
            "Yunxi speaker attribution write failed (does not affect this turn): event_id={} error={error}",
            event.id(),
        );
    }
    let registered_incoming = if let (Some(model_backend), Some(incoming_admission)) =
        (model_backend.as_deref(), message.incoming_admission)
    {
        if priority != EventPriority::High {
            crate::model::ConversationCoordinator::abandon_incoming(incoming_admission).await;
            if let Some(guard) = admission_guard.as_mut() {
                guard.disarm();
            }
            false
        } else if incoming_admission.ticket.scope() == reply_scope {
            if let Some(guard) = admission_guard.as_mut() {
                // `register_incoming` can be cancelled after inserting the
                // context while it releases a displaced admission.
                guard.mark_context_registered();
            }
            model_backend
                .register_incoming(
                    message_id,
                    incoming_admission,
                    message.vision_attachments.clone(),
                    message.sender_is_admin,
                    message.sender_user_id,
                    message.sender_names.clone(),
                    message.quiet_judge_deferred,
                )
                .await;
            true
        } else {
            kovi::log::warn!(
                "Yunxi incoming admission scope does not match the resolved message route"
            );
            crate::model::ConversationCoordinator::abandon_incoming(incoming_admission).await;
            if let Some(guard) = admission_guard.as_mut() {
                guard.disarm();
            }
            false
        }
    } else {
        if let Some(incoming_admission) = message.incoming_admission {
            crate::model::ConversationCoordinator::abandon_incoming(incoming_admission).await;
            if let Some(guard) = admission_guard.as_mut() {
                guard.disarm();
            }
        }
        false
    };
    let group_paused = if let ConversationAddress::Group { group_id } = message.address {
        let paused = crate::model::utils::is_group_paused(group_id).await;
        if let Some(backend) = model_backend.as_ref() {
            backend.remember_group_turn(message_id, conversation_id, group_id, paused);
        }
        if paused {
            super::paused_metrics::exclude(event.id());
        }
        paused
    } else {
        false
    };
    if let Some(mind) = super::mind_runtime()
        && !group_paused
    {
        // `recent_events` is recorded here (microseconds). Agenda / open-loop
        // settlement runs on a per-conversation background queue so inbound
        // no longer awaits a 150ms recall under `lock_memory_read`.
        // 暂停群不进 Mind：那些消息按定义不开口，结算只会把观察写进心智。
        mind.observe_inbound(&event);
    }
    let event_id = event.id();
    let event_scope = event.scope();
    let event_priority = event.priority();
    // 记下"这一轮在答哪条 QQ 消息"：投递前要用它拦住"源消息已被撤回"的回复，
    // 投递成功后要用它把她的回复与源消息绑在一起（撤回联动）。Core 的回合由
    // yunxi-core 驱动，投递端口拿不到事件身份，所以只能在这里按 EventId 登记。
    if let Some(external_message_id) = message
        .external_message_id
        .and_then(|value| i32::try_from(value).ok())
    {
        // **两个号一次登记齐**（`register_turn_sources`，见它的说明）。
        //
        // 时机很关键：必须在这儿——事件刚铸出来、**规划还没开始**——因为闸门上的
        // 那次旁路提问就发生在规划阶段，而它的答案要按 `EventId` 找回来补交。
        // 以前那一步靠下面这张登记表反查，而它在回合结束就被取走，提问 1~2 秒才
        // 回来 ⇒ 永远反查不到（真机日志坐实）。号在这里一次写死，后面谁也不用再查。
        register_turn_sources(event_id, reply_scope, external_message_id).await;
    }
    // **入站长度登记**：回复配速要用它算"读"的时间（见 `model::reply_pacing`）。
    //
    // 为什么在这儿：这是 Core 那条链路收到一条用户消息的唯一收口（后面投递时手里
    // 只有"要说什么"，拿不到"对方说了多长"）。按作用域记，投递时按同一个作用域取回。
    // 记的是**合并后**的正文长度——她实际要读的就是这一份。
    crate::model::reply_pacing::note_inbound(reply_scope, message.text.chars().count()).await;
    // 新一轮入站：上一轮"刚发过气泡"的登记作废，下一条该被当成第一条
    // （否则上一轮的后续条判定会跨轮串到这一轮的第一条）。
    crate::model::reply_pacing::clear_bubble_sent(reply_scope).await;
    // 对方在补刀窗口里说话：取消这个会话待发的补刀（她已经在接着聊了，再补就是抢话）。
    crate::model::later_followup::cancel(reply_scope).await;
    let admission = match submit_runtime_with_timeout(runtime, event, CORE_RUNTIME_SUBMIT_TIMEOUT)
        .await
    {
        Ok(admission) => admission,
        Err(error) => {
            if registered_incoming {
                if let Some(model_backend) = model_backend.as_ref() {
                    model_backend.discard_incoming(message_id).await;
                }
                if let Some(guard) = admission_guard.as_mut() {
                    guard.disarm();
                }
            }
            kovi::log::error!(
                "Yunxi Core runtime rejected inbound event: event_id={} message_id={} scope={:?} priority={:?} error={error}",
                event_id,
                message_id,
                event_scope,
                event_priority,
            );
            return Err(anyhow::anyhow!(error));
        }
    };
    if matches!(admission, Admission::DroppedAtCapacity) {
        kovi::log::warn!(
            "Yunxi Core runtime queue full: event_id={} message_id={} scope={:?} priority={:?} action=drop",
            event_id,
            message_id,
            event_scope,
            event_priority,
        );
    } else {
        // 事件真的进了 Core 才暂存入站行：投递成功时它会连同回复一起变成一条长期
        // 记忆（见 memory_writeback）。被丢弃的事件不会有回复，暂存只会占位。
        //
        // 观察副本（`visible_reply_allowed=false`）同样暂存：它偶尔也会真的说话
        // （Mind 的 AgendaResume 会越过 Silent 基线），那次的回复必须留档。它什么
        // 都没说时不能写——那条消息的记忆归 Host 的观察流，所以所有权标记随暂存
        // 一起带上，由 `record_silent_turn` 自己跳过。
        stash_pending_memory_line(message, person_id, conversation_id, event_id);
        // **入站诊断**：这条事件是谁发的、平台消息号是多少、说了什么。
        //
        // 为什么值得一行 info：日志里以前只有内部 UUID（event_id / message_id），
        // 与平台对不上——2026-09-18 排查"她把自己发的照片说成主人发的"时，只能靠
        // `yunxi_message_mappings` 反查才能把两边对上，而"这一轮到底是哪条消息触发的"
        // 在日志里根本没有答案。外部号 + 发送者 QQ + 正文前 40 字是回答这个问题的最小集。
        kovi::log::info!(
            "Yunxi inbound: event_id={} platform_msg_id={:?} conversation_id={} sender_qq={} chars={} ambient={} text={}",
            event_id,
            message.external_message_id,
            conversation_id,
            message.sender_user_id,
            message.text.chars().count(),
            // **采样结论按 event_id 精确落在这里**：反事实读数也是按 event_id 落的，
            // 于是"她说会开口 / 代码沉默"能直接对到"当时是哪条规则挡下的"，
            // 不必再加一列，也不必靠时间戳猜（§9.75 那条分歧是靠猜读出来的）。
            // `-` = 采样器不适用（点名/引用/纯图片）。
            ambient_kind_or_dash(message),
            message.text.chars().take(40).collect::<String>(),
        );
    }
    if registered_incoming
        && !matches!(admission, Admission::Accepted)
        && let Some(model_backend) = model_backend.as_ref()
    {
        model_backend.discard_incoming(message_id).await;
        if let Some(guard) = admission_guard.as_mut() {
            guard.disarm();
        }
    } else if matches!(admission, Admission::Accepted) {
        // Core now owns the registered host context and will consume it in the
        // planner, so cancellation of this ingress future must not abandon it.
        if let Some(guard) = admission_guard.as_mut() {
            guard.disarm();
        }
    }
    if let Err(error) = submit_message_collisions(reply_scope, conversation_id, runtime).await {
        kovi::log::warn!("Yunxi message collision event was not admitted: {error}");
    }
    if matches!(admission, Admission::Accepted)
        && let Some(key) = reference_key
    {
        references.insert(
            key,
            MessageReference {
                message_id,
                from_agent: false,
            },
        );
    }
    if matches!(admission, Admission::Accepted) {
        // 主动开口的反响：私聊里对方回话、群里有人冲她来，都算"接住了"。
        let (reception_target, engaged) = match message.address {
            ConversationAddress::Group { group_id } => (
                crate::proactive_reception::group_target(group_id),
                message.addressed_to_agent
                    || message.explicit_request
                    || message.planner_attention_requested
                    || recent_agent_reply,
            ),
            ConversationAddress::Direct { peer_user_id, .. } => (
                crate::proactive_reception::private_target(peer_user_id),
                true,
            ),
        };
        crate::proactive_reception::note_inbound(&reception_target, message.timestamp, engaged);
        if message.address.kind() == ConversationKind::Group {
            super::autonomous::observe_group_activity(conversation_id, message.timestamp);
        }
        super::autonomous::observe_inbound_from_person(
            conversation_id,
            message.address.kind(),
            message.timestamp,
            message.address.kind() == ConversationKind::Direct
                || message.addressed_to_agent
                || message.explicit_request
                || message.planner_attention_requested
                || recent_agent_reply,
            person_id,
        );
    }
    Ok(())
}

async fn resolve_and_submit_collisions(
    address: ConversationAddress,
    sender_user_id: i64,
    store: &dyn IdentityStore,
    message_store: Option<&super::identity_store::PostgresIdentityStore>,
    runtime: &RuntimeIngress,
) -> anyhow::Result<usize> {
    let external_conversation = address.external()?;
    let conversation_id = kovi::tokio::time::timeout(CORE_INGRESS_PROCESSING_TIMEOUT, async {
        if matches!(address, ConversationAddress::Direct { .. })
            && let Some(message_store) = message_store
        {
            let external_identity = qq::person(sender_user_id)?;
            let person_id = store
                .resolve_external_identity(&external_identity)
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
            message_store
                .resolve_direct_for_person(person_id, &external_conversation)
                .await
                .map_err(|error| anyhow::anyhow!(error))
        } else {
            store
                .resolve_external_conversation(&external_conversation)
                .await
                .map_err(|error| anyhow::anyhow!(error))
        }
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "Yunxi collision conversation lookup timed out after {}ms",
            CORE_INGRESS_PROCESSING_TIMEOUT.as_millis()
        )
    })??;
    submit_message_collisions(address.reply_scope(), conversation_id, runtime).await
}

async fn submit_message_collisions(
    reply_scope: ReplyScope,
    conversation_id: ConversationId,
    runtime: &RuntimeIngress,
) -> anyhow::Result<usize> {
    let collisions = take_message_collisions(reply_scope).await;
    let collision_count = collisions.len();
    let mut pending = collisions.into_iter();
    while let Some(collision) = pending.next() {
        kovi::log::debug!(
            "Yunxi message collision detected: scope={:?} source={:?}",
            collision.scope,
            collision.source,
        );
        let collision_event = WorldEvent::new(
            Utc::now(),
            EventScope::Conversation { conversation_id },
            EventPriority::High,
            WorldEventKind::MessageCollisionDetected(MessageCollisionDetectedEvent {
                conversation_id,
                outgoing_generation: collision.outgoing_generation,
                conversation_version: collision.conversation_version,
                fingerprint: collision.fingerprint,
            }),
        );
        // Shadow-mode World Model: record "both sides spoke almost at once"
        // as a ConversationEvent observation + scene version touch. It is a
        // normal world state change, never an apology/retract signal, and it
        // cannot influence delivery here (v4 appendix §3, §7).
        super::world_model::record_collision(conversation_id);
        if let Some(mind) = super::mind_runtime() {
            mind.observe_inbound(&collision_event);
        }
        let admission =
            submit_runtime_with_timeout(runtime, collision_event, CORE_RUNTIME_SUBMIT_TIMEOUT)
                .await;
        if !matches!(admission, Ok(Admission::Accepted)) {
            let remaining = std::iter::once(collision)
                .chain(pending)
                .collect::<Vec<_>>();
            let remaining_count = remaining.len();
            let restored = restore_message_collisions(reply_scope, remaining).await;
            if restored != remaining_count {
                kovi::log::warn!(
                    "Yunxi collision retry state disappeared during data erasure: restored={restored} expected={remaining_count}"
                );
            }
            return match admission {
                Err(error) => Err(error),
                Ok(Admission::DroppedAtCapacity) => Err(anyhow::anyhow!(
                    "Yunxi runtime dropped a collision at capacity"
                )),
                Ok(Admission::Accepted) => unreachable!("accepted admission matched above"),
            };
        }
    }
    Ok(collision_count)
}

/// 入站日志里那一格"这一条为什么进/没进采样"。`-` = 采样器不适用。
fn ambient_kind_or_dash(message: &InboundMessage) -> &'static str {
    message.ambient_kind.unwrap_or("-")
}

async fn recent_bot_message(
    address: ConversationAddress,
    reply_to_external_message_id: Option<i64>,
) -> bool {
    let Some(message_id) = reply_to_external_message_id.and_then(|value| i32::try_from(value).ok())
    else {
        return false;
    };
    is_recent_bot_message(address.reply_scope(), message_id).await
}

/// Resolve a quote after it has crossed ingress admission. Durable outbound
/// mappings survive Redis restarts and are checked first; the short-lived
/// recall cache remains useful for legacy sends that predate the mapping.
///
/// A storage timeout/error is deliberately fail-open for a syntactically valid
/// quote. The message is already a bounded, visible Core candidate, and losing
/// it solely because a side-channel is unhealthy is the failure mode this
/// bridge is intended to avoid.
async fn resolve_recent_agent_reply(
    message: &InboundMessage,
    conversation_id: ConversationId,
    reply_reference: Option<MessageReference>,
    message_store: Option<&super::identity_store::PostgresIdentityStore>,
) -> bool {
    if message.replies_to_agent_hint
        || reply_reference.is_some_and(|reference| reference.from_agent)
    {
        return true;
    }
    let Some(external_message_id) = message.reply_to_external_message_id else {
        return false;
    };

    if let Some(message_store) = message_store {
        match kovi::tokio::time::timeout(
            CORE_REPLY_MAPPING_TIMEOUT,
            message_store.qq_outbound_message_exists(conversation_id, external_message_id),
        )
        .await
        {
            Ok(Ok(true)) => return true,
            Ok(Ok(false)) => {}
            Ok(Err(error)) => {
                kovi::log::warn!(
                    "Yunxi durable reply mapping lookup failed; treating quote as a Core reply candidate: {error}"
                );
                return true;
            }
            Err(_) => {
                kovi::log::warn!(
                    "Yunxi durable reply mapping lookup timed out; treating quote as a Core reply candidate"
                );
                return true;
            }
        }
    }

    match kovi::tokio::time::timeout(
        CORE_REPLY_MAPPING_TIMEOUT,
        recent_bot_message(message.address, Some(external_message_id)),
    )
    .await
    {
        Ok(found) => found,
        Err(_) => {
            kovi::log::warn!(
                "Yunxi Redis reply mapping lookup timed out; retaining the admitted Core candidate"
            );
            false
        }
    }
}

/// 这一条归 Core 的可见回合吗。点名结论直接来自 `addressed_to_agent`（"点名就是
/// 点名"，这里不再有任何按关系抽签）：被点名的消息自动获得可见回复权。
fn effective_visible_reply_allowed(
    message: &InboundMessage,
    effective_addressed: bool,
    recent_agent_reply: bool,
) -> bool {
    // 控制面命令（`#禁言`/`#删除我的数据`/`#系统信息` 等）归宿主：Core 只观察、不决策。
    //
    // 这个收窄**必须在这里做**，而不是让 Core 去判 `#`：前缀是宿主控制面的语法，
    // Core 认识它等于替宿主把"什么是命令"写进领域判据。收窄用 Core 的中性字段表达
    // （`visible_reply_allowed = false`），于是 Core 的权威基线与 Mind 投影都会走
    // 那条"宿主说了别回"的分支——行为与改动前逐字相同，而第二个没有 `#` 命令的宿主
    // 不再被迫沿用这套语法。
    if is_host_command_text(&message.text) {
        return false;
    }
    message.visible_reply_allowed
        && (message.address.kind() == ConversationKind::Direct
            || effective_addressed
            || message.continuation_to_agent
            || recent_agent_reply
            || message.stop_requested
            || message.explicit_request
            || message.planner_attention_requested)
}

fn valid_qq_id(value: i64) -> bool {
    value > 0
}

fn positive_message_id(value: i32) -> Option<i64> {
    (value > 0).then_some(i64::from(value))
}

fn event_timestamp(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(seconds, 0)
        .single()
        .unwrap_or_else(Utc::now)
}

fn bounded_text(value: &str) -> String {
    let mut bounded = String::with_capacity(value.len().min(MAX_MESSAGE_BYTES));
    for character in value.chars().take(MAX_MESSAGE_CHARS) {
        if bounded.len() + character.len_utf8() > MAX_MESSAGE_BYTES {
            break;
        }
        bounded.push(character);
    }
    bounded
}

struct ExpandedInbound {
    text: String,
    images: Vec<crate::vision::ImageAttachment>,
}

async fn expand_inbound_media(
    text: &str,
    message: &Message,
    api_tx: &mpsc::Sender<kovi::types::ApiAndOneshot>,
) -> ExpandedInbound {
    let direct = crate::vision::extract_image_attachments(message);
    let config = crate::config::get();
    let vision = config.vision();
    if !vision.forward_expand_enabled() {
        return ExpandedInbound {
            text: text.to_owned(),
            images: direct,
        };
    }
    let ids = crate::media_context::forward_ids(message);
    if ids.is_empty() {
        return ExpandedInbound {
            text: text.to_owned(),
            images: direct,
        };
    }
    let expansion = crate::media_context::expand_forwards_in_text(
        text,
        &ids,
        vision.forward_expand_timeout_ms(),
        vision.forward_expand_max_nodes() as usize,
        vision.forward_expand_max_chars() as usize,
        |id| fetch_forward_msg(api_tx, id),
    )
    .await;
    ExpandedInbound {
        text: bounded_text(&expansion.text),
        images: crate::media_context::ordered_inbound_images(
            message,
            &expansion.images_per_forward,
        ),
    }
}

fn quote_scope(address: ConversationAddress) -> crate::media_context::QuoteScope {
    match address {
        ConversationAddress::Group { group_id } => crate::media_context::QuoteScope {
            is_private: false,
            scope_id: group_id,
        },
        ConversationAddress::Direct { peer_user_id, .. } => crate::media_context::QuoteScope {
            is_private: true,
            scope_id: peer_user_id,
        },
    }
}

fn sticker_scope_for(address: ConversationAddress) -> crate::sticker_memory::StickerScope {
    match address {
        ConversationAddress::Group { group_id } => {
            crate::sticker_memory::StickerScope::Group(group_id)
        }
        ConversationAddress::Direct { peer_user_id, .. } => {
            crate::sticker_memory::StickerScope::Private(peer_user_id)
        }
    }
}

const QUOTE_LOOKUP_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Quote segments carry only a message id. Use the seen-message cache, and
/// `get_msg` when the body and images are not there, so captioning can start
/// before the Core turn.
async fn attach_quoted_snapshot(
    message: &mut InboundMessage,
    api_tx: &mpsc::Sender<kovi::types::ApiAndOneshot>,
) {
    let Some(reply_id) = message.reply_to_external_message_id else {
        return;
    };
    let scope = quote_scope(message.address);
    let cached = crate::media_context::lookup_seen_message(scope, reply_id);
    if let Some(hit) = cached
        .clone()
        .filter(crate::media_context::quote_snapshot_usable)
    {
        kovi::log::info!(
            "Yunxi quoted message: reply_external_id={} source=cache images={} chars={}",
            reply_id,
            hit.images.len(),
            hit.text.chars().count(),
        );
        message.quoted = Some(hit);
        return;
    }
    let fetched = fetch_quote_snapshot(api_tx, reply_id, message.address).await;
    let Some(snapshot) = crate::media_context::prefer_cached_quote(cached, fetched) else {
        kovi::log::info!(
            "Yunxi quoted message unavailable: reply_external_id={} action=continue_without_quote_body",
            reply_id,
        );
        return;
    };
    kovi::log::info!(
        "Yunxi quoted message: reply_external_id={} source=get_msg images={} chars={}",
        reply_id,
        snapshot.images.len(),
        snapshot.text.chars().count(),
    );
    message.quoted = Some(snapshot);
}

async fn fetch_quote_snapshot(
    api_tx: &mpsc::Sender<kovi::types::ApiAndOneshot>,
    reply_id: i64,
    address: ConversationAddress,
) -> Option<crate::media_context::QuotedSnapshot> {
    let requested = i32::try_from(reply_id).ok()?;
    let data = match kovi::tokio::time::timeout(QUOTE_LOOKUP_TIMEOUT, fetch_msg(api_tx, reply_id))
        .await
    {
        Ok(Ok(data)) => data,
        Ok(Err(error)) => {
            kovi::log::info!("Yunxi get_msg failed: reply_external_id={reply_id} error={error}");
            return None;
        }
        Err(_) => {
            kovi::log::info!("Yunxi get_msg timed out: reply_external_id={reply_id}");
            return None;
        }
    };
    let fetched = crate::sticker_memory::fetched_message_from_get_msg(
        &data,
        requested,
        sticker_scope_for(address),
    )
    .ok()?;
    let plain = crate::sticker_memory::quoted_message_plain_text(&fetched.message);
    let composed = crate::media_context::compose_inbound_text(&plain, &fetched.message);
    let expanded = expand_inbound_media(&composed, &fetched.message, api_tx).await;
    Some(crate::media_context::QuotedSnapshot {
        external_message_id: reply_id,
        text: bounded_text(&expanded.text),
        images: expanded.images,
    })
}

async fn fetch_msg(
    api_tx: &mpsc::Sender<kovi::types::ApiAndOneshot>,
    message_id: i64,
) -> Result<kovi::serde_json::Value, String> {
    let (response_tx, response_rx) = oneshot::channel();
    let request = kovi::bot::SendApi::new(
        "get_msg",
        kovi::serde_json::json!({ "message_id": message_id }),
    );
    api_tx
        .send((request, Some(response_tx)))
        .await
        .map_err(|_| "get_msg queue closed".to_owned())?;
    let response = response_rx
        .await
        .map_err(|_| "get_msg no response".to_owned())?
        .map_err(|rejected| {
            format!(
                "get_msg status={} retcode={}",
                rejected.status, rejected.retcode
            )
        })?;
    Ok(response.data)
}

async fn fetch_forward_msg(
    api_tx: &mpsc::Sender<kovi::types::ApiAndOneshot>,
    id: String,
) -> Result<kovi::serde_json::Value, String> {
    let (response_tx, response_rx) = oneshot::channel();
    let request = kovi::bot::SendApi::new("get_forward_msg", kovi::serde_json::json!({ "id": id }));
    api_tx
        .send((request, Some(response_tx)))
        .await
        .map_err(|_| "get_forward_msg queue closed".to_owned())?;
    let response = response_rx
        .await
        .map_err(|_| "get_forward_msg no response".to_owned())?
        .map_err(|rejected| {
            format!(
                "get_forward_msg status={} retcode={}",
                rejected.status, rejected.retcode
            )
        })?;
    Ok(response.data)
}

/// Convert supported OneBot media segments into bounded opaque Core
/// references. The adapter never stores the segment JSON itself in Core.
fn normalize_attachments(message: &Message) -> Vec<Attachment> {
    message
        .iter()
        .filter_map(|segment| {
            let kind = match segment.type_.as_str() {
                "image" => AttachmentKind::Image,
                "record" | "audio" => AttachmentKind::Audio,
                "video" => AttachmentKind::Video,
                "file" => AttachmentKind::File,
                _ => return None,
            };
            let reference = ["file_unique", "md5", "file_id", "file", "url"]
                .iter()
                .find_map(|field| segment.data.get(*field).and_then(|value| value.as_str()))
                .map(bounded_text)
                .filter(|value| !value.trim().is_empty())?;
            Attachment::new(kind, reference).ok()
        })
        .take(yunxi_core::MAX_MESSAGE_ATTACHMENTS)
        .collect()
}

fn core_private_payload_is_supported(message: &Message, text: Option<&str>) -> bool {
    core_chat_payload_is_supported(message, text)
}

fn core_group_payload_is_supported(message: &Message, text: Option<&str>) -> bool {
    core_chat_payload_is_supported(message, text)
}

fn core_chat_payload_is_supported(message: &Message, text: Option<&str>) -> bool {
    let text = text.unwrap_or_default().trim();
    let media_segments = message
        .iter()
        .filter(|segment| {
            matches!(
                segment.type_.as_str(),
                "image"
                    | "record"
                    | "audio"
                    | "video"
                    | "file"
                    | "forward"
                    | "json"
                    | "xml"
                    | "face"
                    | "mface"
            )
        })
        .count();
    let reply_segments = message
        .iter()
        .filter(|segment| segment.type_ == "reply")
        .count();
    let segments_supported = message.iter().all(|segment| {
        matches!(
            segment.type_.as_str(),
            "text"
                | "image"
                | "reply"
                | "record"
                | "audio"
                | "video"
                | "file"
                | "forward"
                | "json"
                | "xml"
                | "face"
                | "mface"
                | "at"
        )
    });
    segments_supported
        && (!text.is_empty() || media_segments > 0 || reply_segments > 0)
        && !text.starts_with('#')
        && crate::vision::image_segments_are_resolvable(message)
}

fn message_at_self(message: &Message, self_id: i64) -> bool {
    message.iter().any(|segment| {
        // @所有人 同样包含芸汐，按点名处理。
        segment.type_ == "at"
            && segment
                .data
                .get("qq")
                .is_some_and(|qq| qq.as_str() == Some("all") || value_as_i64(qq) == Some(self_id))
    })
}

fn value_as_i64(value: &serde_json::Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        .or_else(|| value.as_str().and_then(|value| value.parse::<i64>().ok()))
}

fn reply_message_id(message: &Message) -> Option<i64> {
    message.iter().find_map(|segment| {
        (segment.type_ == "reply")
            .then(|| segment.data.get("id").and_then(value_as_i64))
            .flatten()
            .filter(|value| *value > 0)
    })
}

fn text_mentions_agent(message: &str) -> bool {
    ["芸汐", "云汐"].iter().any(|name| message.contains(name))
}

/// 群聊里"这条消息在点名她"的廉价判据：结构化 at，或正文里叫她的名字。
///
/// 与 `group.rs` 的 `locally_addressed`、`InboundMessage::from_group` 的
/// `addressed_to_agent` 同一口径。引用她需要异步解析被引用的那条消息，不在
/// 这里判（那一支仍由 Host 链路按同一条消息处理）。
///
/// `lib.rs` 在选主之前用它判两件事：这条消息要不要拿"点名豁免档"的入站额度，
/// 以及要不要计入连发点名封锁。两处必须是同一个判据，所以只有这一份实现。
pub(crate) fn group_message_directly_addressed(event: &GroupMsgEvent) -> bool {
    message_at_self(&event.message, event.self_id)
        || event
            .borrow_text()
            .is_some_and(|text| text_mentions_agent(&bounded_text(text)))
}

pub(crate) fn group_message_requests_explicit_batch(message: &Message, text: &str) -> bool {
    ambient_group_payload_can_be_sampled(message)
        && super::core_model::requested_message_count(text).is_some()
}

/// Read an explicit rollout switch while keeping the repository default
/// enabled. Unknown values fall back to the supplied default instead of
/// silently changing ownership at the ingress boundary.
fn core_cutover_enabled(name: &str, default: bool) -> bool {
    core_cutover_enabled_from_value(
        std::env::var_os(name)
            .as_deref()
            .and_then(|value| value.to_str()),
        default,
    )
}

fn core_cutover_enabled_from_value(value: Option<&str>, default: bool) -> bool {
    let Some(value) = value else {
        return default;
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

/// 未点名的纯图片消息：带 image 段且没有任何文字。
///
/// 这类消息在 Host 链路里只会被记录成"收到群聊纯图片状态，保持静默"；
/// Core 侧也必须一致，否则图片会绕过 `min_message_chars` 进入注意力采样。
fn pure_group_image(event: &GroupMsgEvent) -> bool {
    event.message.iter().any(|segment| segment.type_ == "image")
        && event.borrow_text().unwrap_or_default().trim().is_empty()
}

/// 消息带着 at/reply 段、但那些段落不指向芸汐本人（`addressed_to_agent`
/// 已把"@她 / 引用她 / 正文叫她名字"排除掉）。
///
/// 与 Host 链路的 `directed_at_others` 同一口径（那边只判段类型，由调用方
/// 保证已经排除指向她本人的情况）。这个判定只用于日志：日志里的 `[at]`/
/// `[reply]` 渲染不带目标，离线采集靠它还原"到底在叫谁"。
fn directed_at_other_members(message: &Message, addressed_to_agent: bool) -> bool {
    !addressed_to_agent
        && message
            .iter()
            .any(|segment| matches!(segment.type_.as_str(), "at" | "reply"))
}

/// 这条群消息是不是"纯文字接续"：没有 at/reply 段、正文非空、也不是控制命令。
///
/// 接续判定（发言者是她当前对话焦点里的人）由调用方完成；这里只管**形状**——
/// 带 @ 或引用的消息有自己的通道，控制命令（`#…`）有自己的处理，都不该被
/// 合批成聊天回合。
pub(crate) fn group_message_is_plain_continuation(event: &GroupMsgEvent) -> bool {
    if !ambient_group_payload_can_be_sampled(&event.message) {
        return false;
    }
    let text = event.borrow_text().unwrap_or_default().trim();
    !text.is_empty() && !text.starts_with('#')
}

fn ambient_group_payload_can_be_sampled(message: &Message) -> bool {
    !message
        .iter()
        .any(|segment| matches!(segment.type_.as_str(), "at" | "reply"))
}

#[cfg(test)]
mod tests {
    /// 宿主私聊回复记进 Core 的是一条观察级 `MessageSent`：记账、带原文、不起新回合。
    #[test]
    fn host_private_reply_is_recorded_as_an_observe_only_message_sent() {
        let conversation_id = ConversationId::new();
        let event = super::host_private_reply_event(conversation_id, "嗯？".to_owned(), Utc::now());
        let yunxi_core::WorldEventKind::MessageSent(sent) = event.kind() else {
            panic!("expected MessageSent");
        };
        assert_eq!(sent.conversation_id, conversation_id);
        assert_eq!(sent.content.as_ref().map(|c| c.as_text()), Some("嗯？"));
        assert_eq!(
            yunxi_core::AttentionSystem.evaluate(&event).disposition,
            yunxi_core::AttentionDisposition::ObserveOnly
        );
    }

    use super::{
        PromotionBlock, PromotionGate, ambient_tally_snapshot, ambient_tally_summary,
        delivered_qq_message_ids, promotion_block, report_ambient_decision, reset_ambient_tally,
        should_promote,
    };

    use super::{AmbientAttentionPolicy, AmbientAttentionRegistry, AmbientDecision};

    /// 点名只认名字子串。问句、招呼、别的词都不算点名。
    #[test]
    fn name_mention_stays_a_narrow_substring() {
        assert!(super::text_mentions_agent("芸汐在吗"));
        assert!(super::text_mentions_agent("叫一下云汐"));
        assert!(!super::text_mentions_agent("你猜"));
        assert!(!super::text_mentions_agent("在吗"));
        assert!(!super::text_mentions_agent("帮我看看"));
    }

    /// **计数器数的是"每一条"，不是"报了的那几条"。**
    ///
    /// 这一格的价值全在这个区别上：日志那行只在结论变化时报，
    /// 若计数器放在 `should_report` 之后，被它挡掉的那些就永远数不到，
    /// 于是"各挡下多少条"这个问题的答案会**系统性地偏小**。
    ///
    /// 变异：把 `tally_ambient_decision(decision)` 挪到 `should_report` 之后 ⇒ 这条红。
    #[test]
    fn the_ambient_tally_counts_every_decision_not_only_the_reported_ones() {
        let group = 424242_i64;
        // 先把这一格清零（静态量在同一个测试进程里是共享的）。
        reset_ambient_tally();
        // 同一个结论连着来三条：日志只会报**第一条**（其余是"没变化"），
        // 而计数器必须数到三。
        for _ in 0..3 {
            report_ambient_decision(group, AmbientDecision::NotSampled { percent: 45 });
        }
        report_ambient_decision(group, AmbientDecision::Request { percent: 45 });
        let tally = ambient_tally_snapshot();
        let count = |kind: &str| {
            tally
                .iter()
                .find(|(name, _)| *name == kind)
                .map(|(_, count)| *count)
                .unwrap_or(0)
        };
        assert_eq!(count("not_sampled"), 3, "没变化的那些也要数进去");
        assert_eq!(count("request"), 1);
        // **同一份摘要有两个读者**（采样日志那一行、维护轮那一行），口径必须逐字一致；
        // 这里把它的内容钉住——变异：`ambient_tally_summary` 里去掉总数那句 ⇒ 这条红。
        let summary = ambient_tally_summary();
        assert!(summary.contains("共 4 条"), "总数要报出来：{summary}");
        assert!(summary.contains("not_sampled 3"), "按种类分：{summary}");
        reset_ambient_tally();
        assert!(
            ambient_tally_summary().contains("还没有采过样"),
            "清零之后要说得出话，而不是空字符串"
        );
    }

    fn ambient_policy() -> AmbientAttentionPolicy {
        AmbientAttentionPolicy {
            enabled: true,
            min_eligible_messages: 4,
            candidate_cooldown_secs: 180,
            response_probability_percent: 45,
            min_message_chars: 4,
            decision_rate_window_secs: 600,
            decision_rate_limit: 3,
            familiar_enabled: false,
            familiar_rate_window_secs: 600,
            familiar_rate_limit: 2,
            interjection_scale: 1.0,
        }
    }

    /// **每一条"没交出去"的路都由一个可读的原因占着。**
    ///
    /// 这一格挡的是这一整段反复吃过的那种病：`bool` 返回值让"被门限挡住"
    /// 与"这条通路根本没接线"产生完全相同的日志。真机上为此卡过一整轮
    /// ——连续 8 小时 27 条群消息、0 次 `purpose=core_reply`，而原因查不出来。
    ///
    /// 逐条断言**具体是哪一个原因**，而不是"返回了假"——
    /// 前者才是"要不要调门限"这个决定需要的信息。
    #[test]
    fn every_ambient_refusal_carries_its_own_reason() {
        let group = 641996763_i64;
        let mut registry = AmbientAttentionRegistry::new();

        // 总开关关着。
        let off = AmbientAttentionPolicy {
            enabled: false,
            ..ambient_policy()
        };
        assert_eq!(
            registry.should_request(group, 1, "在说什么呢", false, false, false, off),
            AmbientDecision::Disabled
        );

        // 太短：**带上是几位、要求几位**，否则调门限只能靠猜。
        assert_eq!(
            registry.should_request(group, 2, "666", false, false, false, ambient_policy()),
            AmbientDecision::TooShort {
                chars: 3,
                required: 4,
                lenient: false
            }
        );
        // 宽松窗口内只要 2 个字——同一条消息在接续窗口里是够长的。
        assert!(
            registry
                .should_request(group, 3, "66", false, true, false, ambient_policy())
                .requests(),
            "接续窗口内 2 个字就该进语义评估"
        );

        // 焦点里的下一句不再掷张力骰子：scale=0 只把未点名抽样收成 0，
        // 接续仍进语义评估。点名从不走 should_request。
        let muted = AmbientAttentionPolicy {
            interjection_scale: 0.0,
            ..ambient_policy()
        };
        assert_eq!(
            AmbientAttentionRegistry::new().should_request(
                group,
                4,
                "接着刚才的话题",
                false,
                true,
                false,
                muted
            ),
            AmbientDecision::Request { percent: 100 },
            "接续不看张力刻度，说不说留给模型"
        );
        let mut unsolicited = AmbientAttentionRegistry::new();
        unsolicited.should_request(group, 5, "这条消息够长了吧", false, false, false, muted);
        unsolicited.should_request(group, 6, "这条消息够长了吧", false, false, false, muted);
        unsolicited.should_request(group, 7, "这条消息够长了吧", false, false, false, muted);
        assert_eq!(
            unsolicited.should_request(group, 8, "这条消息够长了吧", false, false, false, muted),
            AmbientDecision::NotSampled { percent: 0 }
        );

        // 窗口外要先攒够条数，而**每一条都报出"攒到几了"**。
        let mut registry = AmbientAttentionRegistry::new();
        for index in 0..3_u32 {
            assert_eq!(
                registry.should_request(
                    group,
                    10 + index as i32,
                    "这条消息够长了吧",
                    false,
                    false,
                    false,
                    ambient_policy()
                ),
                AmbientDecision::WaitingForMoreMessages {
                    have: index + 1,
                    need: 4
                }
            );
        }
        let decision = registry.should_request(
            group,
            20,
            "这条消息够长了吧",
            false,
            false,
            false,
            ambient_policy(),
        );
        assert!(
            matches!(
                decision,
                AmbientDecision::Request { .. } | AmbientDecision::NotSampled { .. }
            ),
            "攒够之后必须给出「交给模型」或「掷骰子没中」，实际 {decision:?}"
        );
    }

    /// **比较键不带数字。**
    ///
    /// 带数字的话每来一条消息都算"变了"，日志又会变成每条一行——
    /// 那正是"等于没有"的那种日志。
    #[test]
    fn the_ambient_reporting_key_ignores_the_numbers() {
        assert_eq!(
            AmbientDecision::WaitingForMoreMessages { have: 1, need: 4 }.kind(),
            AmbientDecision::WaitingForMoreMessages { have: 3, need: 4 }.kind()
        );
        assert_eq!(
            AmbientDecision::NotSampled { percent: 12 }.kind(),
            AmbientDecision::NotSampled { percent: 45 }.kind()
        );
        assert_ne!(
            AmbientDecision::TooShort {
                chars: 3,
                required: 4,
                lenient: false
            }
            .kind(),
            AmbientDecision::Disabled.kind()
        );
        // 描述里**要**带数字：它才是给人看的那一份。
        assert!(
            AmbientDecision::WaitingForMoreMessages { have: 2, need: 4 }
                .describe()
                .contains("2/4")
        );
        assert!(
            AmbientDecision::NotSampled { percent: 31 }
                .describe()
                .contains("31%")
        );
    }

    /// **"太短"要说出要求几位，而且宽松窗口内是 2 位。**
    ///
    /// 变异：把 `required` 一律写成 `policy.min_message_chars` ⇒ 这条红。
    /// 它值得单独一条：调门限的人要看的正是这两个数——"要求几位"与
    /// "当时算不算宽松窗口"。
    #[test]
    fn the_too_short_reason_names_both_numbers() {
        let group = 7_i64;
        let mut registry = AmbientAttentionRegistry::new();
        assert_eq!(
            registry.should_request(group, 1, "6", false, true, false, ambient_policy()),
            AmbientDecision::TooShort {
                chars: 1,
                required: 2,
                lenient: true
            },
            "接续窗口内要求 2 位（1 位仍不够）"
        );
        assert_eq!(
            registry.should_request(group, 2, "666", false, false, false, ambient_policy()),
            AmbientDecision::TooShort {
                chars: 3,
                required: 4,
                lenient: false
            },
            "窗口外要求 4 位"
        );
        // 2 位在宽松窗口内是**够**的——上面那条是"要求 2 位却没到 2 位"，
        // 这里补上真够的那一条，免得把"放宽到 2"读成"必须超过 2"。
        assert!(
            registry
                .should_request(group, 3, "66", false, true, false, ambient_policy())
                .requests(),
            "2 位在宽松窗口内要放行"
        );
    }

    /// 撤回联动只认"平台确实收了"的投递结果：`Deferred`（含"源消息已撤回"那条
    /// 拦截）与 `DeliveryIndeterminate` 都不能算，否则撤回的对象会指错。
    #[test]
    fn only_delivered_qq_messages_count_for_recall_linkage() {
        use yunxi_core::{ActionOutcome, ActionReceipt};
        let receipt = ActionReceipt {
            action_id: None,
            idempotency_key: None,
            admitted_at: chrono::Utc::now(),
        };
        let delivered = |reference: &str| ActionResult::Executed {
            receipt: receipt.clone(),
            outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered {
                external_reference: Some(reference.to_string()),
                message_id: None,
                conversation_id: None,
            }),
        };
        let deferred = ActionResult::Executed {
            receipt: receipt.clone(),
            outcome: ActionOutcome::Deferred {
                reason: "input_recalled_before_delivery".to_string(),
            },
        };
        let indeterminate = ActionResult::Executed {
            receipt: receipt.clone(),
            outcome: ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate {
                reason: "unknown".to_string(),
                conversation_id: None,
            }),
        };

        assert_eq!(
            delivered_qq_message_ids(&[
                delivered("qq-message:123"),
                deferred,
                indeterminate,
                ActionResult::Noop,
                delivered("qq-message:456"),
                // 非 QQ 引用（别的适配器）不参与这次联动。
                delivered("telegram-message:789"),
            ]),
            vec![123, 456]
        );
        assert!(delivered_qq_message_ids(&[]).is_empty());
    }

    use super::{
        ActionCommandControl, ActionCommandState, ConversationAddress, CoreBridge, EnqueueOutcome,
        GroupCoreHandling, InboundMessage, IncomingAdmissionReleaseFuture,
        IncomingAdmissionReleaser, IngressRouteTracker, MessageReference, MessageReferenceCache,
        MessageReferenceKey, acquire_alias_handler_barriers, action_result_event,
        ambient_group_payload_can_be_sampled, block_user_aliases, bounded_text,
        core_cutover_enabled_from_value, core_group_payload_is_supported,
        core_private_payload_is_supported, dispatch_action_with_timeout,
        effective_visible_reply_allowed, group_message_requests_explicit_batch, idle_tick_event,
        inbound_interpretation, merge_data_erasure_targets, message_at_self,
        message_length_passable, normalize_attachments, pure_group_image, reply_message_id,
        resolve_and_submit, run_ingress, run_runtime, send_action_ingress_command_with_ack,
        send_ingress_command_with_ack, send_ingress_command_with_ack_timeouts,
        submit_message_collisions, submit_runtime_with_timeout, text_mentions_agent, unblock_users,
    };
    use crate::model::{
        OutgoingSource, ReplyScope, commit_outgoing, interrupt, mark_active, mark_outgoing_sent,
        outgoing_fingerprint, prepare_outgoing, take_message_collisions,
    };
    use chrono::Utc;
    use kovi::bot::message::{Message, Segment};
    use kovi::tokio::sync::{Notify, mpsc};
    use serde_json::json;
    use sqlx_postgres::PgPoolOptions;
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Duration as StdDuration;
    use yunxi_core::{
        ActionArbiter, ActionArbiterConfig, ActionOutcome, ActionPort, ActionRejection,
        ActionResult, Admission, AttachmentKind, AttentionDisposition, ConversationId,
        ConversationKind, EnvironmentCapabilities, EventPriority, EventType, ExecutionTimer,
        ExpressionOutcome, IdentityStore, IdentityStoreError, IdentityStoreFuture, MessageContent,
        MessageId, MessageReceivedEvent, PersonId, ProcessingOutcome, ProposedAction,
        RuntimeConfig, WorldEvent,
    };

    struct FakeIdentityStore {
        person_id: PersonId,
        conversation_id: ConversationId,
        stored_kind: ConversationKind,
    }

    struct FailingIdentityStore;

    #[derive(Default)]
    struct TestIncomingAdmissionReleaser {
        admissions: kovi::tokio::sync::Mutex<HashMap<MessageId, crate::model::IncomingAdmission>>,
        discarded: StdMutex<Vec<MessageId>>,
    }

    impl IncomingAdmissionReleaser for TestIncomingAdmissionReleaser {
        fn discard<'a>(&'a self, message_id: MessageId) -> IncomingAdmissionReleaseFuture<'a> {
            Box::pin(async move {
                if let Some(admission) = self.admissions.lock().await.remove(&message_id) {
                    crate::model::ConversationCoordinator::abandon_incoming(admission).await;
                }
                self.discarded
                    .lock()
                    .expect("discard recorder lock")
                    .push(message_id);
            })
        }
    }

    struct BlockingActionPort {
        conversation_id: ConversationId,
        calls: AtomicUsize,
        entered: Notify,
        release: Notify,
    }

    impl ActionPort for BlockingActionPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a yunxi_core::SpeakAction,
        ) -> yunxi_core::ExpressionPortFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_one();
                self.release.notified().await;
                Ok(yunxi_core::PortAnswer::Outcome(
                    ExpressionOutcome::Delivered {
                        external_reference: None,
                        message_id: None,
                        conversation_id: Some(self.conversation_id),
                    },
                ))
            })
        }
    }

    #[test]
    fn pending_action_ack_timeout_cancels_before_worker_side_effect() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let user_id = 456;
            let conversation_id = ConversationId::new();
            let person_id = PersonId::new();
            let (ingress, receiver) = mpsc::channel(2);
            let (runtime_handle, _core_runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let arbiter = Arc::new(ActionArbiter::new(
                ActionArbiterConfig::default()
                    .with_capabilities(EnvironmentCapabilities::all())
                    .with_execution_timer(ExecutionTimer::Declared),
            ));
            let port = Arc::new(BlockingActionPort {
                conversation_id,
                calls: AtomicUsize::new(0),
                entered: Notify::new(),
                release: Notify::new(),
            });
            let action_port: Arc<dyn ActionPort> = port.clone();
            let control = Arc::new(ActionCommandControl::new());
            let action = ProposedAction::send_message(
                conversation_id,
                MessageContent::text("must stay cancelled"),
            )
            .expect("valid action");
            let (acknowledge, acknowledged) = kovi::tokio::sync::oneshot::channel();

            let error = send_action_ingress_command_with_ack(
                &ingress,
                super::IngressCommand::DispatchAction {
                    user_id,
                    action,
                    control: Arc::clone(&control),
                    acknowledge,
                },
                acknowledged,
                &control,
                StdDuration::from_secs(1),
                StdDuration::from_millis(10),
                StdDuration::from_millis(100),
            )
            .await
            .expect_err("a pending command must be cancelled at its first deadline");
            assert!(!error.is_indeterminate());
            assert_eq!(control.state(), ActionCommandState::Cancelled);

            let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                person_id,
                conversation_id,
                stored_kind: ConversationKind::Direct,
            });
            let ingress_task = kovi::tokio::spawn(run_ingress(
                receiver,
                store,
                runtime_handle,
                None,
                None,
                None,
                Arc::new(StdMutex::new(HashSet::new())),
                Arc::new(StdMutex::new(HashSet::new())),
                Some(arbiter),
                Some(action_port),
                Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                None,
            ));
            drop(ingress);
            kovi::tokio::time::timeout(StdDuration::from_secs(1), ingress_task)
                .await
                .expect("cancelled command must not stall the worker")
                .expect("ingress worker");
            assert_eq!(port.calls.load(Ordering::SeqCst), 0);
        });
    }

    #[test]
    fn running_action_gets_completion_grace_after_first_ack_deadline() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let user_id = 456;
            let conversation_id = ConversationId::new();
            let person_id = PersonId::new();
            let (ingress, receiver) = mpsc::channel(2);
            let (runtime_handle, _core_runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let arbiter = Arc::new(ActionArbiter::new(
                ActionArbiterConfig::default()
                    .with_capabilities(EnvironmentCapabilities::all())
                    .with_execution_timer(ExecutionTimer::Declared),
            ));
            let port = Arc::new(BlockingActionPort {
                conversation_id,
                calls: AtomicUsize::new(0),
                entered: Notify::new(),
                release: Notify::new(),
            });
            let action_port: Arc<dyn ActionPort> = port.clone();
            let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                person_id,
                conversation_id,
                stored_kind: ConversationKind::Direct,
            });
            let ingress_task = kovi::tokio::spawn(run_ingress(
                receiver,
                store,
                runtime_handle,
                None,
                None,
                None,
                Arc::new(StdMutex::new(HashSet::new())),
                Arc::new(StdMutex::new(HashSet::new())),
                Some(arbiter),
                Some(action_port),
                Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                None,
            ));
            let control = Arc::new(ActionCommandControl::new());
            let action = ProposedAction::send_message(
                conversation_id,
                MessageContent::text("finish during grace"),
            )
            .expect("valid action");
            let (acknowledge, acknowledged) = kovi::tokio::sync::oneshot::channel();
            let dispatch = send_action_ingress_command_with_ack(
                &ingress,
                super::IngressCommand::DispatchAction {
                    user_id,
                    action,
                    control: Arc::clone(&control),
                    acknowledge,
                },
                acknowledged,
                &control,
                StdDuration::from_secs(1),
                StdDuration::from_millis(10),
                StdDuration::from_millis(250),
            );
            let release = async {
                kovi::tokio::time::timeout(StdDuration::from_secs(1), port.entered.notified())
                    .await
                    .expect("worker must claim the action");
                kovi::tokio::time::sleep(StdDuration::from_millis(30)).await;
                assert_eq!(control.state(), ActionCommandState::Running);
                port.release.notify_one();
            };
            let (result, ()) = kovi::tokio::join!(dispatch, release);
            assert!(matches!(
                result,
                Ok(Ok(Some(ActionResult::Executed {
                    outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }),
                    ..
                })))
            ));
            assert_eq!(control.state(), ActionCommandState::Finished);
            assert_eq!(port.calls.load(Ordering::SeqCst), 1);

            drop(ingress);
            kovi::tokio::time::timeout(StdDuration::from_secs(1), ingress_task)
                .await
                .expect("ingress worker must stop")
                .expect("ingress worker");
        });
    }

    #[test]
    fn action_dispatch_timeout_releases_the_worker_without_permitting_replay() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let conversation_id = ConversationId::new();
            let arbiter = ActionArbiter::new(
                ActionArbiterConfig::default()
                    .with_capabilities(EnvironmentCapabilities::all())
                    .with_execution_timer(ExecutionTimer::Declared),
            );
            let port = BlockingActionPort {
                conversation_id,
                calls: AtomicUsize::new(0),
                entered: Notify::new(),
                release: Notify::new(),
            };
            let action =
                ProposedAction::send_message(conversation_id, MessageContent::text("timeout"))
                    .expect("valid action");
            let entered = &port.entered;
            let action_id = action.action_id().expect("action id");
            let dispatch = dispatch_action_with_timeout(
                &arbiter,
                &port,
                action.clone(),
                StdDuration::from_millis(10),
            );
            let (result, _) = kovi::tokio::join!(dispatch, entered.notified());
            assert!(matches!(
                result,
                ActionResult::Executed {
                    outcome: ActionOutcome::Expression(
                        ExpressionOutcome::DeliveryIndeterminate { .. }
                    ),
                    ..
                }
            ));
            let replay_port = BlockingActionPort {
                conversation_id,
                calls: AtomicUsize::new(0),
                entered: Notify::new(),
                release: Notify::new(),
            };
            assert!(matches!(
                arbiter.dispatch(action, &replay_port).await,
                ActionResult::Rejected(ActionRejection::Duplicate {
                    original_action_id,
                    ..
                }) if original_action_id == action_id
            ));
            assert_eq!(port.calls.load(Ordering::SeqCst), 1);
            assert_eq!(replay_port.calls.load(Ordering::SeqCst), 0);
        });
    }

    impl IdentityStore for FailingIdentityStore {
        fn resolve_external_identity<'a>(
            &'a self,
            _external: &'a yunxi_core::ExternalIdentity,
        ) -> IdentityStoreFuture<'a, PersonId> {
            Box::pin(async {
                Err(IdentityStoreError::storage(std::io::Error::other(
                    "identity lookup unavailable",
                )))
            })
        }

        fn resolve_external_conversation<'a>(
            &'a self,
            _external: &'a yunxi_core::ExternalConversation,
        ) -> IdentityStoreFuture<'a, ConversationId> {
            Box::pin(async {
                Err(IdentityStoreError::storage(std::io::Error::other(
                    "conversation lookup unavailable",
                )))
            })
        }
    }

    impl IdentityStore for FakeIdentityStore {
        fn resolve_external_identity<'a>(
            &'a self,
            _external: &'a yunxi_core::ExternalIdentity,
        ) -> IdentityStoreFuture<'a, PersonId> {
            Box::pin(async move { Ok(self.person_id) })
        }

        fn resolve_external_conversation<'a>(
            &'a self,
            external: &'a yunxi_core::ExternalConversation,
        ) -> IdentityStoreFuture<'a, ConversationId> {
            Box::pin(async move {
                if external.kind() != self.stored_kind {
                    return Err(IdentityStoreError::ConversationKindMismatch {
                        requested: external.kind(),
                        stored: self.stored_kind,
                    });
                }
                Ok(self.conversation_id)
            })
        }
    }

    /// 合批后的接续回合：正文是几条拼起来的、回复目标是最后一条、按"对她说的"
    /// 处理，但不算被点名（`addressed_to_agent` 保持 false）。
    #[test]
    fn continuation_message_merges_text_and_keeps_the_last_reply_target() {
        let message = InboundMessage::from_continuation(
            641_996_763,
            3_052_405_886,
            "你去看看德国现在几点了\n然后帮我计算一下时差".to_owned(),
            Some(893_183_052),
            Vec::new(),
            crate::yunxi::memory_writeback::SenderNames::from_raw(Some("小猫"), None),
            Utc::now(),
        )
        .expect("continuation message");

        assert!(message.continuation_to_agent);
        assert!(!message.addressed_to_agent);
        assert_eq!(message.external_message_id, Some(893_183_052));
        assert!(message.text.contains("时差"));
        // 没有它，这条消息连可见回复的资格都没有（见 effective_visible_reply_allowed）。
        assert!(effective_visible_reply_allowed(&message, false, false));

        // 空正文又没图：不成轮，直接丢弃。
        assert!(
            InboundMessage::from_continuation(
                641_996_763,
                3_052_405_886,
                "   ".to_owned(),
                None,
                Vec::new(),
                crate::yunxi::memory_writeback::SenderNames::from_raw(Some("小猫"), None),
                Utc::now(),
            )
            .is_none()
        );
    }

    fn inbound(address: ConversationAddress, addressed_to_agent: bool) -> InboundMessage {
        InboundMessage {
            address,
            sender_user_id: 456,
            external_message_id: Some(789),
            reply_to_external_message_id: None,
            replies_to_agent_hint: false,
            text: "hello".to_string(),
            attachments: Vec::new(),
            vision_attachments: Vec::new(),
            quoted: None,
            sender_names: crate::yunxi::memory_writeback::SenderNames::from_raw(
                Some("测试说话人"),
                None,
            ),
            timestamp: Utc::now(),
            addressed_to_agent,
            directed_at_other_members: false,
            addressing_evidence: String::from("none"),
            continuation_to_agent: false,
            visible_reply_allowed: true,
            explicit_request: false,
            stop_requested: false,
            ambient_kind: None,
            already_observed: false,
            planner_attention_requested: addressed_to_agent,
            incoming_admission: None,
            sender_is_admin: false,
            quiet_judge_deferred: false,
        }
    }

    /// A reply that only carries a message id must `get_msg` when the body is
    /// not cached, keep that message's images, and skip the call once cached.
    /// A payload from another chat is dropped.
    #[kovi::tokio::test]
    #[allow(clippy::await_holding_lock)] // serializes config and the seen-message cache for the whole lookup
    async fn quote_id_cache_miss_calls_get_msg_and_keeps_the_image() {
        let _lock = crate::config::config_test_lock();
        let peer = 880_023_i64;
        let reply_id = 880_023_001_i64;
        let scope = crate::media_context::QuoteScope {
            is_private: true,
            scope_id: peer,
        };
        assert!(
            crate::media_context::lookup_seen_message(scope, reply_id).is_none(),
            "this id must start as a cache miss"
        );

        let mut message = inbound(
            ConversationAddress::Direct {
                self_id: 1,
                peer_user_id: peer,
            },
            true,
        );
        message.reply_to_external_message_id = Some(reply_id);
        let (api_tx, mut api_rx) = mpsc::channel::<kovi::types::ApiAndOneshot>(2);
        let responder = kovi::tokio::spawn(async move {
            let (request, reply) = api_rx.recv().await.expect("get_msg request");
            assert_eq!(request.action, "get_msg");
            assert_eq!(request.params["message_id"].as_i64(), Some(reply_id));
            let payload = json!({
                "message_id": reply_id,
                "message_type": "private",
                "user_id": peer,
                "sender": {"user_id": peer, "nickname": "甲"},
                "message": [
                    {"type": "text", "data": {"text": "这是什么"}},
                    {"type": "image", "data": {
                        "file_unique": "quoted-gap",
                        "url": "https://example.test/quoted-gap.png"
                    }}
                ]
            });
            reply
                .expect("get_msg oneshot")
                .send(Ok(kovi::bot::ApiReturn {
                    status: "ok".to_owned(),
                    retcode: 0,
                    data: payload,
                    echo: String::new(),
                }))
                .expect("get_msg response");
            assert!(
                api_rx.try_recv().is_err(),
                "a cache miss fetches the quoted message once"
            );
        });
        super::attach_quoted_snapshot(&mut message, &api_tx).await;
        responder.await.expect("responder");
        let quoted = message.quoted.expect("fetched quote");
        assert_eq!(quoted.external_message_id, reply_id);
        assert!(quoted.text.contains("这是什么"), "{}", quoted.text);
        assert!(
            quoted.text.contains(crate::media_context::UNVIEWED_IMAGE),
            "{}",
            quoted.text
        );
        assert_eq!(quoted.images.len(), 1);
        assert_eq!(quoted.images[0].key, "image:quoted-gap");

        crate::media_context::remember_seen_message(scope, reply_id, &quoted.text, &quoted.images);
        let (api_tx, mut api_rx) = mpsc::channel::<kovi::types::ApiAndOneshot>(1);
        let mut again = inbound(
            ConversationAddress::Direct {
                self_id: 1,
                peer_user_id: peer,
            },
            true,
        );
        again.reply_to_external_message_id = Some(reply_id);
        super::attach_quoted_snapshot(&mut again, &api_tx).await;
        assert!(
            api_rx.try_recv().is_err(),
            "a usable cache must not call get_msg"
        );
        assert_eq!(
            again.quoted.expect("cached quote").images[0].key,
            "image:quoted-gap"
        );

        let foreign = reply_id + 1;
        let mut foreign_message = inbound(
            ConversationAddress::Direct {
                self_id: 1,
                peer_user_id: peer,
            },
            true,
        );
        foreign_message.reply_to_external_message_id = Some(foreign);
        let (api_tx, mut api_rx) = mpsc::channel::<kovi::types::ApiAndOneshot>(1);
        let responder = kovi::tokio::spawn(async move {
            let (request, reply) = api_rx.recv().await.expect("get_msg request");
            assert_eq!(request.action, "get_msg");
            reply
                .expect("get_msg oneshot")
                .send(Ok(kovi::bot::ApiReturn {
                    status: "ok".to_owned(),
                    retcode: 0,
                    data: json!({
                        "message_id": foreign,
                        "message_type": "group",
                        "group_id": 999,
                        "message": [{
                            "type": "image",
                            "data": {"file_unique": "other-chat", "file": "x.png"}
                        }]
                    }),
                    echo: String::new(),
                }))
                .expect("get_msg response");
        });
        super::attach_quoted_snapshot(&mut foreign_message, &api_tx).await;
        responder.await.expect("responder");
        assert!(
            foreign_message.quoted.is_none(),
            "a quote from another chat must not become this turn's image"
        );
    }

    /// 宿主那份**规则读法**与 Core 的**退回推导**必须给出同一个答案。
    ///
    /// 两份都存在各有理由：宿主这份多带一格"这是规则判的"（`HostRule`），Core 那份
    /// 保证"宿主什么都不给"时主链也走得通。但它们是同一件事的两种说法——一旦漂开，
    /// 同一条消息就会因为"宿主报没报解释结果"而拿到**不同的门控**，而这种偏差是
    /// 静默的。所以在这里穷举对拍。
    #[test]
    fn the_host_rule_reading_agrees_with_cores_fallback() {
        for stop in [false, true] {
            for request in [false, true] {
                for continuation in [false, true] {
                    for addressed in [false, true] {
                        let mut message =
                            inbound(ConversationAddress::Group { group_id: 1 }, addressed);
                        message.stop_requested = stop;
                        message.explicit_request = request;
                        message.continuation_to_agent = continuation;
                        let conversation_id = yunxi_core::ConversationId::new();
                        let host =
                            inbound_interpretation(&message, conversation_id, addressed, false);

                        let event = yunxi_core::MessageReceivedEvent {
                            message_id: yunxi_core::MessageId::new(),
                            conversation_id,
                            sender: yunxi_core::PersonId::new(),
                            content: yunxi_core::MessageContent::text("hello"),
                            reply_to: None,
                            timestamp: Utc::now(),
                            conversation_kind: yunxi_core::ConversationKind::Group,
                            addressed_to_agent: addressed,
                            replies_to_agent: false,
                            continuation_to_agent: continuation,
                            stop_requested: stop,
                            explicit_request: request,
                            visible_reply_allowed: true,
                        };
                        let derived = yunxi_core::InterpretedMessage::from_legacy_markers(&event);
                        assert_eq!(
                            host.speech_act, derived.speech_act,
                            "言语行为漂了：stop={stop} request={request} continuation={continuation} addressed={addressed}"
                        );
                        assert_eq!(
                            host.target, derived.target,
                            "对象漂了：stop={stop} request={request} continuation={continuation} addressed={addressed}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn quote_candidate_requires_an_agent_mapping_before_visible_reply() {
        let mut message = inbound(ConversationAddress::Group { group_id: 123 }, false);
        message.reply_to_external_message_id = Some(456);

        assert!(!effective_visible_reply_allowed(&message, false, false));
        assert!(effective_visible_reply_allowed(&message, false, true));

        message.planner_attention_requested = true;
        assert!(effective_visible_reply_allowed(&message, false, false));

        message.visible_reply_allowed = false;
        assert!(!effective_visible_reply_allowed(&message, false, true));
    }

    #[test]
    fn text_is_bounded_by_unicode_chars_and_bytes() {
        let bounded = bounded_text(&"界".repeat(20_000));
        assert_eq!(bounded.chars().count(), 8_192);
        assert!(bounded.len() <= 32 * 1_024);
    }

    #[test]
    fn reply_ids_accept_numbers_and_decimal_strings() {
        let message = Message::from(vec![
            Segment::new("reply", json!({"id": "12345"})),
            Segment::new("reply", json!({"id": 67890})),
        ]);
        assert_eq!(reply_message_id(&message), Some(12345));
    }

    #[test]
    fn structured_at_and_name_detection_are_conservative() {
        let at = Message::from(vec![Segment::new("at", json!({"qq": "123"}))]);
        assert!(message_at_self(&at, 123));
        assert!(!message_at_self(&at, 456));
        let at_all = Message::from(vec![Segment::new("at", json!({"qq": "all"}))]);
        assert!(message_at_self(&at_all, 123));
        assert!(!ambient_group_payload_can_be_sampled(&at));
        let reply = Message::from(vec![Segment::new("reply", json!({"id": "456"}))]);
        assert!(!ambient_group_payload_can_be_sampled(&reply));
        assert!(ambient_group_payload_can_be_sampled(&Message::from(
            "大家觉得这个怎么样"
        )));
        assert!(text_mentions_agent("芸汐，看看这个"));
    }

    #[test]
    fn explicit_group_message_batches_receive_reply_admission_without_a_mention() {
        let plain = Message::from("给我发两条消息");
        assert!(group_message_requests_explicit_batch(
            &plain,
            "给我发两条消息"
        ));
        assert!(group_message_requests_explicit_batch(
            &Message::from("请发送 3 条自然回复"),
            "请发送 3 条自然回复"
        ));
        assert!(!group_message_requests_explicit_batch(
            &Message::from("帮我检查这两条消息为什么没发出去"),
            "帮我检查这两条消息为什么没发出去"
        ));
        assert!(!group_message_requests_explicit_batch(
            &Message::from("他说发两条消息"),
            "他说发两条消息"
        ));

        let at_other = Message::from(vec![
            Segment::new("at", json!({"qq": "456"})),
            Segment::new("text", json!({"text": "给我发两条消息"})),
        ]);
        assert!(!group_message_requests_explicit_batch(
            &at_other,
            "给我发两条消息"
        ));
        let reply_other = Message::from(vec![
            Segment::new("reply", json!({"id": "789"})),
            Segment::new("text", json!({"text": "给我发两条消息"})),
        ]);
        assert!(!group_message_requests_explicit_batch(
            &reply_other,
            "给我发两条消息"
        ));
    }

    #[test]
    fn cutover_flags_have_explicit_boolean_parsing_and_safe_defaults() {
        for value in ["1", "true", "YES", "on"] {
            assert!(core_cutover_enabled_from_value(Some(value), false));
        }
        for value in ["0", "false", "NO", "off"] {
            assert!(!core_cutover_enabled_from_value(Some(value), true));
        }
        assert!(core_cutover_enabled_from_value(None, true));
        assert!(!core_cutover_enabled_from_value(Some("unexpected"), false));
    }

    #[test]
    fn emoji_mentions_private_at_pause_and_commands_keep_an_owner() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (runtime_handle, _core_runtime) =
                    yunxi_core::CognitiveRuntime::new(RuntimeConfig::default())
                        .expect("valid runtime");
                let (ingress, _receiver) = mpsc::channel(8);
                let (api_tx, _api_rx) = mpsc::channel::<kovi::types::ApiAndOneshot>(1);
                let arbiter = Arc::new(ActionArbiter::new(
                    ActionArbiterConfig::default()
                        .with_capabilities(EnvironmentCapabilities::all())
                        .with_execution_timer(ExecutionTimer::Declared),
                ));
                let port = Arc::new(BlockingActionPort {
                    conversation_id: ConversationId::new(),
                    calls: AtomicUsize::new(0),
                    entered: Notify::new(),
                    release: Notify::new(),
                });
                let bridge = CoreBridge {
                    ingress,
                    runtime: runtime_handle,
                    action_arbiter: Some(arbiter),
                    action_port: Some(port as Arc<dyn ActionPort>),
                    blocked_users: Arc::new(StdMutex::new(HashSet::new())),
                    blocked_groups: Arc::new(StdMutex::new(HashSet::new())),
                    private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                    group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                    ambient_attention: Arc::new(StdMutex::new(
                        super::AmbientAttentionRegistry::new(),
                    )),
                    familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
                };
                let event = kovi::event::GroupMsgEvent {
                    time: 0,
                    self_id: 1_000,
                    post_type: kovi::event::PostType::Message,
                    message_type: "group".to_string(),
                    sub_type: "normal".to_string(),
                    message: Message::from("芸汐，看看这个"),
                    message_id: 1,
                    group_id: 123,
                    user_id: 456,
                    anonymous: None,
                    raw_message: "芸汐，看看这个".to_string(),
                    font: 0,
                    sender: kovi::event::Sender {
                        user_id: 456,
                        nickname: Some("测试用户".to_string()),
                        card: None,
                        sex: None,
                        age: None,
                        area: None,
                        level: None,
                        role: None,
                        title: None,
                    },
                    text: Some("芸汐，看看这个".to_string()),
                    human_text: "芸汐，看看这个".to_string(),
                    original_json: json!({}),
                    api_tx,
                };
                // 未禁言：点名消息有权进入 Core 决策。
                assert_eq!(
                    bridge.classify_group(&event, false, false).handling,
                    GroupCoreHandling::Decide
                );
                // 禁言中的非管理员：Core 直接静默，不再丢回旧聊天路径。
                let paused = bridge.classify_group(&event, true, false);
                assert_eq!(paused.handling, GroupCoreHandling::Silent);
                assert_eq!(
                    paused.handling.ingress_route(),
                    super::GroupIngressRoute::IntentionalSilence
                );
                // 禁言中的管理员仍走 Host，那边才有 group.resume。
                let admin = bridge.classify_group(&event, true, true);
                assert_eq!(admin.handling, GroupCoreHandling::Observe);
                assert_eq!(
                    admin.handling.ingress_route(),
                    super::GroupIngressRoute::Host
                );
                assert!(!paused.planner_attention_requested);
                assert!(!paused.explicit_batch_request);

                let (more_api, _more_rx) = mpsc::channel::<kovi::types::ApiAndOneshot>(1);
                let sender = event.sender.clone();
                let next_group = |message_id: i32, message: Message, text: Option<&str>| {
                    kovi::event::GroupMsgEvent {
                        time: 0,
                        self_id: 1_000,
                        post_type: kovi::event::PostType::Message,
                        message_type: "group".to_string(),
                        sub_type: "normal".to_string(),
                        message,
                        message_id,
                        group_id: 123,
                        user_id: 456,
                        anonymous: None,
                        raw_message: text.unwrap_or("").to_string(),
                        font: 0,
                        sender: sender.clone(),
                        text: text.map(str::to_owned),
                        human_text: text.unwrap_or("").to_string(),
                        original_json: json!({}),
                        api_tx: more_api.clone(),
                    }
                };

                // 只发表情、并 @ 她：Core 决策，正文里有表情占位，不会变成没人接的消息。
                let face_at = next_group(
                    2,
                    Message::from(vec![
                        Segment::new("at", json!({"qq": "1000"})),
                        Segment::new("face", json!({"id": "14"})),
                    ]),
                    None,
                );
                assert_eq!(
                    bridge.classify_group(&face_at, false, false).handling,
                    GroupCoreHandling::Decide
                );
                assert_eq!(
                    bridge.classify_group(&face_at, true, false).handling,
                    GroupCoreHandling::Silent
                );
                let face_at_inbound = InboundMessage::from_group(&face_at, false, None)
                    .expect("带表情的点名消息应能组成 Core 入站");
                assert!(
                    face_at_inbound.text.contains("[表情]"),
                    "模型看到的正文应带表情占位，实际是 {}",
                    face_at_inbound.text
                );
                assert!(face_at_inbound.addressed_to_agent);
                assert!(face_at_inbound.visible_reply_allowed);

                // 没点名的表情：不是不支持，也不是禁言静默。太短所以只观察，
                // Host 的插话采样仍会看到它。
                let face_only = next_group(
                    3,
                    Message::from(vec![Segment::new(
                        "mface",
                        json!({"emoji_id": "9", "summary": "笑哭"}),
                    )]),
                    None,
                );
                let face_only_decision = bridge.classify_group(&face_only, false, false);
                assert_eq!(face_only_decision.handling, GroupCoreHandling::Observe);
                assert_eq!(
                    face_only_decision.handling.ingress_route(),
                    super::GroupIngressRoute::Host
                );
                let face_only_inbound = InboundMessage::from_group(&face_only, false, None)
                    .expect("商城表情应能组成 Core 入站");
                assert!(face_only_inbound.text.contains("笑哭"));

                // 禁言期间的 # 命令仍交给 Host 命令分发，不能被静默吞掉。
                let pause_command = next_group(4, Message::from("#禁言"), Some("#禁言"));
                let pause_command_decision = bridge.classify_group(&pause_command, true, false);
                assert_eq!(pause_command_decision.handling, GroupCoreHandling::Observe);
                assert_eq!(
                    pause_command_decision.handling.ingress_route(),
                    super::GroupIngressRoute::Host
                );
                let resume_command = next_group(5, Message::from("#结束禁言"), Some("#结束禁言"));
                assert_eq!(
                    bridge.classify_group(&resume_command, true, false).handling,
                    GroupCoreHandling::Observe
                );

                // 不认识的段在禁言时仍是不支持，留给 Host，不误判成故意静默。
                let dice = next_group(
                    6,
                    Message::from(vec![Segment::new("dice", json!({}))]),
                    Some("掷一个"),
                );
                assert_eq!(
                    bridge.classify_group(&dice, true, false).handling,
                    GroupCoreHandling::Unsupported
                );

                let (private_api, _private_rx) = mpsc::channel::<kovi::types::ApiAndOneshot>(1);
                let private_event = |message_id: i32, message: Message, text: Option<&str>| {
                    kovi::event::PrivateMsgEvent {
                        time: 0,
                        self_id: 1_000,
                        post_type: kovi::event::PostType::Message,
                        message_type: "private".to_string(),
                        sub_type: "friend".to_string(),
                        message,
                        message_id,
                        user_id: 456,
                        anonymous: None,
                        raw_message: text.unwrap_or("").to_string(),
                        font: 0,
                        sender: sender.clone(),
                        text: text.map(str::to_owned),
                        human_text: text.unwrap_or("").to_string(),
                        original_json: json!({}),
                        api_tx: private_api.clone(),
                    }
                };
                let private_at = private_event(
                    7,
                    Message::from(vec![
                        Segment::new("at", json!({"qq": "1000"})),
                        Segment::new("text", json!({"text": "在吗"})),
                    ]),
                    Some("在吗"),
                );
                assert!(
                    bridge.handles_private(&private_at),
                    "私聊里的 at 应归 Core，而不是掉回没人接"
                );
                let private_face = private_event(
                    8,
                    Message::from(vec![Segment::new("face", json!({"id": "14"}))]),
                    None,
                );
                assert!(bridge.handles_private(&private_face));
                let private_face_inbound = InboundMessage::from_private(&private_face)
                    .expect("私聊表情应能组成 Core 入站");
                assert!(private_face_inbound.text.contains("[表情]"));
                assert!(private_face_inbound.visible_reply_allowed);
                let private_command =
                    private_event(9, Message::from("#系统信息"), Some("#系统信息"));
                assert!(
                    !bridge.handles_private(&private_command),
                    "私聊 # 命令仍留给 Host"
                );
            });
    }

    /// **延后晋升那条管子整条走一遍**：留候选 → 登记表反查 → 补交回队列。
    ///
    /// 纯判据用例只盯 `should_promote`；真正会出错的是**管子**——谁被留住、
    /// 按什么键留、补交出去的那条长什么样。开关长期默认关，所以这条管子在生产上
    /// **一次都没跑过**：没有这条用例，第一次打开就是它的第一次运行。
    ///
    /// 变异：
    /// ① 把 `retain_shadow_promotion(&self.ingress, &message)` 从 `try_enqueue` 里删掉
    ///    ⇒ 红（补不出去）；
    /// ② 补交那份的 `planner_attention_requested` 改回 `false` ⇒ 红
    ///    （补出去的是一条"只观察"，等于白补）。
    #[test]
    fn a_blocked_message_can_be_promoted_back_into_the_ingress_queue() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut config = previous.clone();
        config.set_group_interjection_for_test(|interjection| {
            interjection.set_promotion_scope_for_test("all");
        });
        crate::config::install(config).expect("应安装测试配置");

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (runtime_handle, _core_runtime) =
                    yunxi_core::CognitiveRuntime::new(RuntimeConfig::default())
                        .expect("valid runtime");
                let (ingress, mut receiver) = mpsc::channel(8);
                let (api_tx, _api_rx) = mpsc::channel::<kovi::types::ApiAndOneshot>(1);
                let bridge = CoreBridge {
                    ingress,
                    runtime: runtime_handle,
                    action_arbiter: Some(Arc::new(ActionArbiter::new(
                        ActionArbiterConfig::default()
                            .with_capabilities(EnvironmentCapabilities::all())
                            .with_execution_timer(ExecutionTimer::Declared),
                    ))),
                    action_port: Some(Arc::new(BlockingActionPort {
                        conversation_id: ConversationId::new(),
                        calls: AtomicUsize::new(0),
                        entered: Notify::new(),
                        release: Notify::new(),
                    }) as Arc<dyn ActionPort>),
                    blocked_users: Arc::new(StdMutex::new(HashSet::new())),
                    blocked_groups: Arc::new(StdMutex::new(HashSet::new())),
                    private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                    group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                    ambient_attention: Arc::new(StdMutex::new(
                        super::AmbientAttentionRegistry::new(),
                    )),
                    familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
                };

                // 被"骰子没抽中"挡下的一条：观察副本 + 有采样结论。
                let group_event = kovi::event::GroupMsgEvent {
                    time: 0,
                    self_id: 1_000,
                    post_type: kovi::event::PostType::Message,
                    message_type: "group".to_string(),
                    sub_type: "normal".to_string(),
                    message: Message::from("青蛙好啊"),
                    message_id: 456_789,
                    group_id: 987_654,
                    user_id: 456,
                    anonymous: None,
                    raw_message: "青蛙好啊".to_string(),
                    font: 0,
                    sender: kovi::event::Sender {
                        user_id: 456,
                        nickname: Some("测试用户".to_string()),
                        card: None,
                        sex: None,
                        age: None,
                        area: None,
                        level: None,
                        role: None,
                        title: None,
                    },
                    text: Some("青蛙好啊".to_string()),
                    human_text: "青蛙好啊".to_string(),
                    original_json: json!({}),
                    api_tx: api_tx.clone(),
                };
                let mut message =
                    InboundMessage::from_group(&group_event, false, Some("not_sampled"))
                        .expect("这条消息应能构造");
                message.visible_reply_allowed = false;
                let reply_scope = message.address.reply_scope();
                assert_eq!(
                    bridge.try_enqueue(message),
                    EnqueueOutcome::Accepted,
                    "第一次仍然照常进队列"
                );
                // 队列里流的是 `IngressCommand`（消息只是其中一种），取的时候要拆开。
                let take_message = |receiver: &mut mpsc::Receiver<super::IngressCommand>| {
                    match receiver.try_recv() {
                        Ok(super::IngressCommand::Message(message)) => message,
                        // `IngressCommand` 不是 `Debug`（里面装着 oneshot），所以只说结论。
                        Ok(_) => panic!("期望一条入站消息，拿到的是别的命令"),
                        Err(error) => panic!("队列里没有东西：{error}"),
                    }
                };
                let first = take_message(&mut receiver);
                assert!(!first.planner_attention_requested, "拦下时不给决策权");

                // 补交要找的是**留住的那条**：生产上事件一铸出来就盖上事件号
                // （`submit_inbound`），这里照做。源消息登记也照旧——
                // 它是给撤回联动用的，不再是补交的依据。
                let event_id: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                super::register_turn_sources(event_id, reply_scope, 456_789).await;

                // **"她本来就不会开口"这一条不许补**（真机里它是绝大多数读数，
                // 11:1）。少了这一道，`would_stay_silent` 也会去补一句——那不是
                // "把判断交给权重"，那是"权重说不说都要发"。
                assert!(
                    !super::note_shadow_reading(event_id, "would_stay_silent").await,
                    "说不会开口的读数不许补"
                );
                assert!(receiver.try_recv().is_err(), "而且一个字节都不该发");

                assert!(
                    super::note_shadow_reading(event_id, "would_speak").await,
                    "开关开着、还新鲜、没答过、有预算 ⇒ 应该补交"
                );
                let promoted = take_message(&mut receiver);
                assert!(
                    promoted.already_observed,
                    "补交那条必须标成**已经观察过**（§9.87）：不标就会把同一条消息的\
                     情绪/关系增量记两遍"
                );
                assert!(
                    promoted.planner_attention_requested,
                    "补交出去的是**候选**：要给 Core 决策权，否则等于白补"
                );
                assert!(promoted.visible_reply_allowed, "补交的那条允许可见回复");
                assert!(
                    promoted.incoming_admission.is_none(),
                    "入站许可已被第一次提交消费掉，补交不能再带一份"
                );
                // **读数要数得出来**：这是一次真的补交，账本上的 `promoted` 必须动，
                // 而且"她本就不开口"那一格也要各记一次（上面那两次读数）。
                // 变异：去掉成功那一路的 `bump_promotion(|t| &mut t.promoted)` ⇒ 红。
                let tally = super::promotion_tally();
                assert!(tally.promoted >= 1, "补交成功要记在 promoted 上：{tally:?}");
                assert!(
                    tally.not_diverged >= 1,
                    "『她说不会开口』那一次也要记，否则分母只剩分歧：{tally:?}"
                );
                assert!(
                    tally.describe().contains("补交 1") || tally.describe().contains("补交 2"),
                    "摘要要把这一格打出来：{}",
                    tally.describe()
                );
                // **同一条只能补一次**：候选已经被取走，再问就什么都没有了。
                assert!(
                    !super::note_shadow_reading(event_id, "would_speak").await,
                    "补过的不该再补一次"
                );
            });

        crate::config::install(previous).expect("应还原配置");
    }

    /// **她刚在这个群里说过话时，不许补交**（"追着同一群人再说一句"）。
    ///
    /// 判据本身在 `should_promote` 里有纯函数用例，但**纯函数用例盯不到这一格
    /// 从哪儿取值**——§9.97 那个竞态就是"判据对了、接线错了"。跑变异确认过：
    /// 把 `continuation_active` 换成常量 `false`，**所有用例全绿**。
    ///
    /// 夹具用的是生产函数 `mark_group_reply_sent`（她真的发了条可见回复时会调的
    /// 那一个），不是测试专用的写入点——规则留在生产代码里。
    ///
    /// 变异：`continuation_active: crate::model::conversation_continuation_active_now(...)`
    /// 换成 `continuation_active: false` ⇒ 这条红。
    #[test]
    fn a_promotion_waits_while_she_is_still_talking_in_that_group() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut config = previous.clone();
        config.set_group_interjection_for_test(|interjection| {
            interjection.set_promotion_scope_for_test("all");
        });
        crate::config::install(config).expect("应安装测试配置");

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let group_id = 555_555;
                let (ingress, mut receiver) = mpsc::channel(8);
                let mut message = inbound(ConversationAddress::Group { group_id }, false);
                message.visible_reply_allowed = false;
                message.ambient_kind = Some("not_sampled");
                message.external_message_id = Some(905);
                let scope = message.address.reply_scope();
                super::retain_shadow_promotion(&ingress, &message);
                let event_id: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                super::register_turn_sources(event_id, scope, 905).await;
                // **她刚在这个群里发过一条可见回复**（生产那条路会调这个函数）。
                crate::model::mark_group_reply_sent(group_id).await;
                assert!(
                    crate::model::conversation_continuation_active_now(group_id),
                    "夹具前提：她刚说过话，接续窗口是开着的"
                );

                assert!(
                    !super::note_shadow_reading(event_id, "would_speak").await,
                    "**她刚说过话就不许补**——不然是追着同一群人再说一句"
                );
                assert!(receiver.try_recv().is_err(), "一个字节都不该发");
                assert!(
                    super::promotion_tally().fact_blocked >= 1,
                    "这一条要记进「事实挡下」：{:?}",
                    super::promotion_tally()
                );
            });

        crate::config::install(previous).expect("应还原配置");
    }

    /// **预算用完时不补交**（免得白烧一次 Core 回合）。
    ///
    /// 与上一条同理：纯判据用例盯不到取值处。跑变异确认过——把 `budget_available`
    /// 换成常量 `true`，所有用例全绿。
    ///
    /// 后果比听起来小（可见回复的最终硬限制在投递层），但它是"预算用完时还会去问
    /// 一次 Core"的唯一防线，而那次 Core 回合是**花钱的**（§9.90 算了钱）。
    ///
    /// 夹具用生产函数 `reserve_group_chat_reply_slot`（同群每发一条可见回复就占一格），
    /// 间隔传 0 以免撞上 `reply_gap_secs`——这里要单独考的是额度那一条。
    ///
    /// 变异：`budget_available: crate::model::group_reply_budget_available_now(...)`
    /// 换成 `budget_available: true` ⇒ 这条红。
    #[test]
    fn a_promotion_needs_reply_budget_left_in_that_group() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut config = previous.clone();
        config.set_group_interjection_for_test(|interjection| {
            interjection.set_promotion_scope_for_test("all");
        });
        let limit = config.group_interjection().reply_rate_limit();
        crate::config::install(config).expect("应安装测试配置");

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let group_id = 666_666;
                let (ingress, mut receiver) = mpsc::channel(8);
                let mut message = inbound(ConversationAddress::Group { group_id }, false);
                message.visible_reply_allowed = false;
                message.ambient_kind = Some("not_sampled");
                message.external_message_id = Some(906);
                let scope = message.address.reply_scope();
                super::retain_shadow_promotion(&ingress, &message);
                let event_id: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                super::register_turn_sources(event_id, scope, 906).await;
                // **把本群这一窗口的可见回复额度占满**（间隔传 0，只考额度）。
                for _ in 0..limit {
                    let _ = crate::model::reserve_group_chat_reply_slot(
                        group_id,
                        0,
                        crate::model::ReplyBudgetClass::Ambient,
                    )
                    .await;
                }
                assert!(
                    !crate::model::group_reply_budget_available_now(group_id),
                    "夹具前提：额度确实占满了（limit={limit}）"
                );

                assert!(
                    !super::note_shadow_reading(event_id, "would_speak").await,
                    "**额度用完了就别补**——补了也只是白烧一次 Core 回合"
                );
                assert!(receiver.try_recv().is_err(), "一个字节都不该发");
                assert!(
                    super::promotion_tally().fact_blocked >= 1,
                    "这一条同样记进「事实挡下」：{:?}",
                    super::promotion_tally()
                );
            });

        crate::config::install(previous).expect("应还原配置");
    }

    /// **已经答过的那条不许再补**——补交绕过了采样器，这一条判据得自己补回来。
    ///
    /// 线上的形状：某条群消息**先被正常路径答了**，而它在闸门处也留了一份候选；
    /// 若 `already_answered` 那行接线坏掉（恒 `false`），补交就会**对同一条消息
    /// 再答一遍**——用户看到的是她复读，而这条链路上没有任何别的读数会报警。
    ///
    /// 为什么单开一条：纯判据用例（`a_promotion_needs_the_switch_freshness_and_four_more_clearances`）
    /// 盯的是 `should_promote` 这个函数，**盯不到"这一格从哪儿取值"**——
    /// 与 §9.97 那个竞态同一类：判据对了，接线错了。
    ///
    /// 变异：`already_answered: crate::model::source_messages_already_answered(...)`
    /// 换成 `already_answered: false` ⇒ 这条红，而其它晋升用例全绿。
    #[test]
    fn an_already_answered_message_is_not_promoted_again() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut config = previous.clone();
        config.set_group_interjection_for_test(|interjection| {
            interjection.set_promotion_scope_for_test("all");
        });
        crate::config::install(config).expect("应安装测试配置");

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (ingress, mut receiver) = mpsc::channel(8);
                let mut message = inbound(ConversationAddress::Group { group_id: 444_444 }, false);
                message.visible_reply_allowed = false;
                message.ambient_kind = Some("not_sampled");
                message.external_message_id = Some(904);
                let scope = message.address.reply_scope();
                super::retain_shadow_promotion(&ingress, &message);
                let event_id: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                super::register_turn_sources(event_id, scope, 904).await;
                // **这条源消息已经被答过了**（正常路径答的：她的回复 9001 挂在它身上）。
                crate::model::record_core_reply_linkage(scope, vec![904], vec![9001]).await;
                assert!(
                    crate::model::source_messages_already_answered(scope, &[904]).await,
                    "夹具前提：这条源消息在账上确实已经答过"
                );

                assert!(
                    !super::note_shadow_reading(event_id, "would_speak").await,
                    "**已经答过的不许再补**——补了用户就看到她复读"
                );
                assert!(receiver.try_recv().is_err(), "一个字节都不该发");
                assert!(
                    super::promotion_tally().fact_blocked >= 1,
                    "这一条要记进「事实挡下」，不是「档位挡下」：{:?}",
                    super::promotion_tally()
                );
            });

        crate::config::install(previous).expect("应还原配置");
    }

    /// **回合结束之后读数才回来，补交照样要成功**（2026-09-22 真机抓到的那个洞）。
    ///
    /// 这条链子的时序在生产上是这样的：
    ///
    /// ```text
    /// 入队（留住候选）→ 铸事件（盖事件号）→ 规划：闸门挡下 ⇒ 旁路提问（1~2 秒）
    ///                                      → 回合结束：**取走源消息登记**
    ///                                      → 答案回来：按 EventId 找回候选
    /// ```
    ///
    /// 第一版在最后一步"按 `EventId` 去 `recall` 那张登记表反查平台消息号"——
    /// 而那张表在**上一步就被取走了**。真机日志坐实了这件事：22:36:24 与 22:53:38
    /// 两条读数都是 `这条读数反查不到平台消息号（补不了）`，也就是说
    /// **打开 dice 之后一条都补不出去**，症状正是"开关开了却什么都没发生"。
    ///
    /// 这条用例把那个时序原样摆出来：登记源消息 → **取走它**（回合结束）→
    /// 再让读数回来。判据是"必须补出去"。
    ///
    /// 变异：把 `stamp_shadow_promotion_event(...)` 从事件提交那一步删掉 ⇒ 这条红
    ///（`take_shadow_promotion_for_event` 找不到人）。
    #[test]
    fn a_reading_survives_the_turn_that_owns_it() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut config = previous.clone();
        config.set_group_interjection_for_test(|interjection| {
            interjection.set_promotion_scope_for_test("all");
        });
        crate::config::install(config).expect("应安装测试配置");

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (ingress, mut receiver) = mpsc::channel(8);
                let mut message = inbound(ConversationAddress::Group { group_id: 333_333 }, false);
                message.visible_reply_allowed = false;
                message.ambient_kind = Some("not_sampled");
                message.external_message_id = Some(903);
                let scope = message.address.reply_scope();
                // 入队那一刻留住候选（那时还没有事件，所以事件号是空的）。
                super::retain_shadow_promotion(&ingress, &message);
                let event_id: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                // 铸事件那一步：盖上事件号，并按老规矩登记源消息……
                super::register_turn_sources(event_id, scope, 903).await;
                // ……然后**回合结束，登记被取走**（这正是生产上发生的事）。
                assert!(
                    crate::model::take_core_turn_sources(event_id)
                        .await
                        .is_some(),
                    "夹具前提：回合结束时登记确实会被取走"
                );

                assert!(
                    super::note_shadow_reading(event_id, "would_speak").await,
                    "**回合结束了，补交仍然要成功**——它只依赖自己盖的那个号"
                );
                let promoted = match receiver.try_recv() {
                    Ok(super::IngressCommand::Message(message)) => message,
                    Ok(_) => panic!("期望一条入站消息"),
                    Err(error) => panic!("该补却没补：{error}"),
                };
                assert_eq!(promoted.external_message_id, Some(903));
            });

        crate::config::install(previous).expect("应还原配置");
    }

    /// **线上此刻那一档（`dice`）在真链子上确实只补骰子没抽中的那些。**
    ///
    /// 为什么单开一条：上面那条端到端用例用的是 `all` 档，而 `all` 档下
    /// `scope_allows` 恒真——于是 **`blocked_by: entry.message.ambient_kind`
    /// 这行接线坏掉它照样绿**（改成 `None`，1420+ 条用例全绿，我跑变异验过）。
    /// 而线上此刻正是 `dice`：那一行一坏，症状就是"打开了开关却什么都没发生"
    /// ——§9.81 自己写下的最难查的那一类，也正是 §9.93 那本账要分开的五格之一。
    ///
    /// 变异（两条都要跑）：
    /// ① `blocked_by: entry.message.ambient_kind` 改成 `blocked_by: None`
    ///    ⇒ 第 1 条断言红（`not_sampled` 那条补不出去）；
    /// ② `scope_allows` 的 `Dice` 支改成恒真 ⇒ 第 3 条断言红
    ///    （`too_short` 那条也会被补出去，等于偷偷变成了 `all`）。
    #[test]
    fn the_live_dice_scope_promotes_only_what_the_dice_dropped() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut config = previous.clone();
        config.set_group_interjection_for_test(|interjection| {
            interjection.set_promotion_scope_for_test("dice");
        });
        crate::config::install(config).expect("应安装测试配置");

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (ingress, mut receiver) = mpsc::channel(8);
                // 两条消息用**不同的群**：同群会互相影响接续窗口与预算，
                // 而那两者都是这条链子上的判据——夹具自己制造干扰就测不出接线了。
                let staged = |group_id: i64, id: i32, kind: &'static str| {
                    let mut message = inbound(ConversationAddress::Group { group_id }, false);
                    message.visible_reply_allowed = false;
                    message.ambient_kind = Some(kind);
                    message.external_message_id = Some(i64::from(id));
                    message
                };
                let dropped = staged(111_111, 901, "not_sampled");
                let short = staged(222_222, 902, "too_short");
                super::retain_shadow_promotion(&ingress, &dropped);
                super::retain_shadow_promotion(&ingress, &short);
                let dropped_event: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                let short_event: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                // **生产时序**：事件铸出来时盖上号（`submit_inbound` 那一步），
                // 源消息登记照旧（撤回联动还要用）。两条都要，缺了盖号那一步
                // 就是 2026-09-22 真机上那个洞。
                super::register_turn_sources(dropped_event, dropped.address.reply_scope(), 901)
                    .await;
                super::register_turn_sources(short_event, short.address.reply_scope(), 902).await;

                assert!(
                    super::note_shadow_reading(dropped_event, "would_speak").await,
                    "dice 档要补**骰子没抽中**的那条（这也是这条链子在线上唯一会走的分支）"
                );
                let promoted = match receiver.try_recv() {
                    Ok(super::IngressCommand::Message(message)) => message,
                    Ok(_) => panic!("期望一条入站消息"),
                    Err(error) => panic!("dice 档该补却没补：{error}"),
                };
                assert!(promoted.planner_attention_requested, "补出去的是候选");
                assert_eq!(
                    promoted.external_message_id,
                    Some(901),
                    "补出去的必须是骰子没抽中的那条，不是别的规则挡下的"
                );

                assert!(
                    !super::note_shadow_reading(short_event, "would_speak").await,
                    "**dice 档不补别的规则挡下的**——补了就等于偷偷变成 all"
                );
                assert!(receiver.try_recv().is_err(), "一条都不该再发");
                // 账本要分得开：一条真补、一条被档位挡下。
                let tally = super::promotion_tally();
                assert!(tally.promoted >= 1, "真补的那条要记进 promoted：{tally:?}");
                assert!(
                    tally.scope_blocked >= 1,
                    "too_short 那条要记进「档位挡下」而不是「事实挡下」：{tally:?}"
                );
            });

        crate::config::install(previous).expect("应还原配置");
    }

    /// **"补交"这件事真的标在事件上了**（两件一起）：跳过 Core 的减量 + 登记结局。
    ///
    /// 这条用例是补出来的：第一版把这两件事写在提交那条长函数里，去掉"登记"那行之后
    /// **1422 条用例全绿**——跑变异才发现那一格没有网。
    ///
    /// 变异：`apply_promotion_marker` 里去掉 `remember_promoted_turn(...)` ⇒ 红。
    #[test]
    fn a_promoted_event_is_marked_and_its_turn_registered() {
        let mut message = inbound(ConversationAddress::Group { group_id: 987_654 }, false);
        message.already_observed = true;
        let event = WorldEvent::message_received(
            EventPriority::High,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id: ConversationId::new(),
                sender: yunxi_core::PersonId::new(),
                content: MessageContent::text("青蛙好啊"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Group,
                addressed_to_agent: false,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        );
        let id = event.id();
        let marked = super::apply_promotion_marker(event, &message);
        assert!(
            marked.already_observed(),
            "要标成'已经观察过'（Core 才不会重复减量）"
        );
        assert!(
            super::take_promoted_turn(id),
            "还要登记这个回合，等它走完时回报'到底开没开口'"
        );

        // 不是补交的那些**一件都不该做**。
        let plain = inbound(ConversationAddress::Group { group_id: 987_654 }, false);
        let event = WorldEvent::message_received(
            EventPriority::High,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id: ConversationId::new(),
                sender: yunxi_core::PersonId::new(),
                content: MessageContent::text("普通一条"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Group,
                addressed_to_agent: false,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        );
        let id = event.id();
        let untouched = super::apply_promotion_marker(event, &plain);
        assert!(!untouched.already_observed(), "普通回合不该被标");
        assert!(!super::take_promoted_turn(id), "普通回合不该被登记");
    }

    /// **补交的回合要有"结局"那一格**：候选不等于开口。
    ///
    /// 判据是"登记过、结束时取走一次、再问就没有"——留着会让下一轮误报成补交回合。
    ///
    /// 变异：`take_promoted_turn` 改成不 `remove`（只查）⇒ 第二次仍返回真 ⇒ 红。
    #[test]
    fn a_promoted_turn_is_reported_once_and_only_once() {
        let event_id: yunxi_core::EventId = uuid::Uuid::new_v4().into();
        assert!(
            !super::take_promoted_turn(event_id),
            "没登记过的不该被当成补交"
        );
        super::remember_promoted_turn(event_id);
        assert!(super::take_promoted_turn(event_id), "登记过的要认得出来");
        assert!(
            !super::take_promoted_turn(event_id),
            "**同一轮只报一次**：取走了就不该再报（不然下一轮会被误报成补交）"
        );
    }

    /// **留住那一步要有读数**：它是无声的（开关关着时不发任何东西），
    /// 于是"管子还活着吗"在生产上曾经没有任何读数——真等开关打开那天才发现它早就断了，
    /// 是这类机制最典型的失败方式。
    ///
    /// 变异：把 `SHADOW_RETENTIONS.fetch_add(...)` 去掉 ⇒ 这条红（计数停在 0）。
    #[test]
    fn the_retention_step_has_a_reading_of_its_own() {
        let _serial = crate::config::config_test_lock();
        let (ingress, _receiver) = mpsc::channel(8);
        let before = super::shadow_promotion_snapshot().0;
        let mut message = inbound(ConversationAddress::Group { group_id: 987_654 }, false);
        message.visible_reply_allowed = false;
        message.ambient_kind = Some("not_sampled");
        message.external_message_id = Some(11);
        super::retain_shadow_promotion(&ingress, &message);
        let after = super::shadow_promotion_snapshot();
        assert_eq!(after.0, before + 1, "留住一条，计数要加一");
        assert!(after.1 >= 1, "而且当前持有至少一条");
        // 不够格的那一类**不该**被留住（不然这个数会虚高，读数就没用了）。
        // **这一条要挑"观察副本但没有采样结论"的形状**（例如接续那条路）：
        // 拿一条"可回复"的消息来当反例是测不到 `ambient_kind` 那一格的
        // ——它会被前面那道 `visible_reply_allowed` 挡掉，用例照样绿（跑变异时发现的）。
        let mut without_verdict = inbound(ConversationAddress::Group { group_id: 987_654 }, false);
        without_verdict.visible_reply_allowed = false;
        without_verdict.ambient_kind = None;
        without_verdict.external_message_id = Some(12);
        super::retain_shadow_promotion(&ingress, &without_verdict);
        assert_eq!(
            super::shadow_promotion_snapshot().0,
            before + 1,
            "没有采样结论的那条不是「被挡下的候选」，不该进这个计数"
        );
    }

    /// **开关关着时是干跑：只记"如果开着会怎样"，绝不发。**
    ///
    /// 这是"打开之前唯一的真机证据"——但前提是它**真的不发**。判据与补发是
    /// 两件事，这里盯的是后者：干跑那一路必须原样返回 `false`，且队列里
    /// 不能多出任何东西。
    ///
    /// 变异：把干跑那一段的 `return false` 删掉（让它继续走到发送）⇒ 红。
    #[test]
    fn a_dry_run_never_promotes_anything() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        // 默认档就是 off —— 干跑那一路。**不动配置**（就地改一节也没必要）：
        // 这一条要验的正是"默认那个档"。

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (ingress, mut receiver) = mpsc::channel(8);
                let event_id: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                let address = ConversationAddress::Group { group_id: 987_654 };
                // **夹具必须真的够格被留住**：第一版直接拿通用夹具（它是"可回复"的、
                // 没有采样结论），于是 `retain_shadow_promotion` 第一行就返回了——
                // 测试**空过**（变异怎么改都绿）。逐条对齐留住的条件：
                // 观察副本 + 有采样结论 + 有平台消息号。
                let mut message = inbound(address, false);
                message.visible_reply_allowed = false;
                message.ambient_kind = Some("not_sampled");
                message.external_message_id = Some(789);
                super::retain_shadow_promotion(&ingress, &message);
                super::register_turn_sources(event_id, address.reply_scope(), 789).await;
                assert!(
                    !super::note_shadow_reading(event_id, "would_speak").await,
                    "开关是 off，干跑不该补"
                );
                assert!(
                    receiver.try_recv().is_err(),
                    "干跑**一个字节都不该发**——真发了就不叫干跑"
                );
                // **干跑那一条也要记**：开关是 off 时"一条都没补"的原因是"这一档
                // 谁都不补"，而打开 dice 之后同一个数会因为"没轮到这一档"而继续涨
                // ——两种"没补"读的是同一格，语义都是"档位不允许"。
                // 变异：去掉干跑分支的 `bump_promotion(scope_blocked)` ⇒ 红。
                assert!(
                    super::promotion_tally().scope_blocked >= 1,
                    "开关 off 时被挡下的那一条要记进 scope_blocked：{:?}",
                    super::promotion_tally()
                );
            });

        crate::config::install(previous).expect("应还原配置");
    }

    /// **晋升账本的摘要要认得出来每一段。**
    ///
    /// 它回答的是"打开开关之后什么都没发生，死在哪一段"——五个出口少报一个，
    /// 那个出口就重新变成无声的（而它恰恰可能是唯一在动的那一个）。
    ///
    /// 变异（两条都要跑）：
    /// ① `describe` 里去掉任意一段 ⇒ 第 1 条断言红；
    /// ② 第一行的"读到分歧 N 条"漏掉某一格 ⇒ 第 2 条断言红。
    #[test]
    fn the_promotion_ledger_names_every_stage_it_died_at() {
        let tally = super::PromotionTally {
            not_diverged: 11,
            queue_miss: 2,
            scope_blocked: 3,
            fact_blocked: 4,
            send_failed: 5,
            promoted: 6,
        };
        let text = tally.describe();
        for stage in [
            // 五格 + "她本就不开口"：求和要**含每一格**（漏一格这个数就偏小）。
            "读到分歧 20 条",
            "补交 6",
            "档位挡下 3",
            "事实挡下 4",
            "没留住 2",
            "投递失败 5",
            "11 条读数",
        ] {
            assert!(text.contains(stage), "摘要里少了「{stage}」：{text}");
        }
        // 空账本也要说得出话（不能是一行空字符串），且每一格都是 0。
        let empty = super::PromotionTally::default().describe();
        assert!(empty.contains("补交 0"), "{empty}");
        assert!(empty.contains("读到分歧 0 条"), "{empty}");
    }

    /// **不补的时候记哪一格：档位不允许 ≠ 事实不允许。**
    ///
    /// 变异（两条都要跑）：
    /// ① `promotion_block` 两个分支对调 ⇒ 前两条断言红；
    /// ② 判据换成 `facts_clear(gate)`（把"事实"当成"档位"）⇒ 第 3 条断言红。
    #[test]
    fn the_blocked_bucket_separates_scope_from_facts() {
        use crate::config::ShadowPromotionScope;
        let gate = |scope, blocked_by: Option<&'static str>| PromotionGate {
            scope,
            blocked_by,
            age: std::time::Duration::from_secs(1),
            window: std::time::Duration::from_secs(60),
            continuation_active: false,
            already_answered: false,
            budget_available: true,
        };
        assert_eq!(
            promotion_block(gate(ShadowPromotionScope::Dice, Some("too_short"))),
            PromotionBlock::Scope,
            "dice 档下别的规则挡下的，是**档位**不允许"
        );
        assert_eq!(
            promotion_block(gate(ShadowPromotionScope::Off, Some("not_sampled"))),
            PromotionBlock::Scope,
            "开关是 off 时谁都不补，也算档位"
        );
        assert_eq!(
            promotion_block(gate(ShadowPromotionScope::Dice, Some("not_sampled"))),
            PromotionBlock::Fact,
            "dice 档放行了 not_sampled ⇒ 接下来不补只能是事实的问题"
        );
        assert_eq!(
            promotion_block(gate(ShadowPromotionScope::All, Some("too_short"))),
            PromotionBlock::Fact,
            "all 档放行一切 ⇒ 同上"
        );
    }

    /// **延后晋升的判据：只有"开着、还新鲜、她没在追话"才补。**
    ///
    /// 变异：每一条去掉一个 ⇒ 红（见 `should_promote` 的注释）。
    #[test]
    fn a_promotion_needs_the_switch_freshness_and_four_more_clearances() {
        let window = std::time::Duration::from_secs(60);
        let fresh = std::time::Duration::from_secs(2);
        let stale = std::time::Duration::from_secs(120);
        use crate::config::ShadowPromotionScope;
        let ok = |age: std::time::Duration| PromotionGate {
            scope: ShadowPromotionScope::All,
            blocked_by: Some("not_sampled"),
            age,
            window,
            continuation_active: false,
            already_answered: false,
            budget_available: true,
        };
        assert!(should_promote(ok(fresh)), "六条都过才补");
        assert!(
            !should_promote(PromotionGate {
                scope: ShadowPromotionScope::Off,
                ..ok(fresh)
            }),
            "关着不补"
        );
        // **`dice` 那一档只补骰子没抽中的**（§9.76 建议的第一步）：别的规则挡下的不补。
        assert!(
            should_promote(PromotionGate {
                scope: ShadowPromotionScope::Dice,
                blocked_by: Some("not_sampled"),
                ..ok(fresh)
            }),
            "dice 档补骰子"
        );
        assert!(
            !should_promote(PromotionGate {
                scope: ShadowPromotionScope::Dice,
                blocked_by: Some("too_short"),
                ..ok(fresh)
            }),
            "dice 档**不补**别的规则挡下的——那是 `all` 档"
        );
        assert!(!should_promote(ok(stale)), "过期不补");
        assert!(
            !should_promote(PromotionGate {
                continuation_active: true,
                ..ok(fresh)
            }),
            "她刚在这个群里说过话就不补——不然是追着同一群人再说一句"
        );
        assert!(
            !should_promote(PromotionGate {
                already_answered: true,
                ..ok(fresh)
            }),
            "**已经答过的不补**——补交绕过了采样器，这一条得自己补回来"
        );
        assert!(
            !should_promote(PromotionGate {
                budget_available: false,
                ..ok(fresh)
            }),
            "预算不补回来就白花一次 Core 回合"
        );
        // 边界：正好等于窗口时还补（`<=`），窗口外一秒不补。
        assert!(should_promote(ok(window)));
        assert!(!should_promote(ok(
            window + std::time::Duration::from_secs(1)
        )));
    }

    /// **接续那条手写规则也要有名字。**
    ///
    /// 她正在跟这个人对话、对方又没 @ 也没引用 ⇒ 直接按"对她说"处理。这条规则
    /// **不在采样器里**（§9.72 那张表因此没有它），第一版让它落成 `ambient=-`，
    /// 而真机上 `-` 占了七成——"哪条规则决定了这一轮"就数不出来了。
    ///
    /// 变异：把 `ambient_kind: Some("continuation")` 改回 `None` ⇒ 这条红。
    #[test]
    fn a_continuation_carries_its_own_rule_name() {
        let message = InboundMessage::from_continuation(
            987_654,
            456,
            "接着说".to_owned(),
            Some(123),
            Vec::new(),
            crate::yunxi::memory_writeback::SenderNames::from_raw(Some("小猫"), None),
            chrono::Utc::now(),
        )
        .expect("接续消息应能构造");
        assert_eq!(message.ambient_kind, Some("continuation"));
        assert!(message.continuation_to_agent, "接续标记本身不变");
    }

    /// **采样结论跟着消息一路走到入站日志。**
    ///
    /// 第 3 步的反事实读数按 `event_id` 落库，而"这一条当时是被哪条规则挡下的"
    /// 以前只能拿时间戳猜（§9.75 那条分歧就是这么读出来的）。这一格把它变成
    /// **精确对应**：结论跟着 `GroupHandlingDecision` → `InboundMessage` → 入站日志
    /// 走一遍，**不用加列**。
    ///
    /// 用 `response_probability_percent = 0` 把骰子钉死（`sample >= 0` 恒真），
    /// 于是结论必然是 `not_sampled`——**确定性**，不靠哈希碰运气。
    ///
    /// 变异：① `ambient_kind: ambient.map(AmbientDecision::kind)` 改成 `None` ⇒ 红；
    ///       ② `planner_attention_requested = ambient.is_some_and(requests)` 改成
    ///          `ambient.is_some()` ⇒ 红（`not_sampled` 也是 `Some`）。
    #[test]
    fn the_sampling_verdict_travels_with_the_message() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        // **就地改一节再装回去**，不拼全新默认配置：`install` 是进程级替换，
        // 拼出来的那份"别的节全是默认值"，并行跑的其他用例会读到它。
        let mut config = previous.clone();
        config.set_group_interjection_for_test(|interjection| {
            interjection.apply_immediate_sampling_for_test();
        });
        crate::config::install(config).expect("应安装测试配置");

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (runtime_handle, _core_runtime) =
                    yunxi_core::CognitiveRuntime::new(RuntimeConfig::default())
                        .expect("valid runtime");
                let (ingress, _receiver) = mpsc::channel(8);
                let bridge = CoreBridge {
                    ingress,
                    runtime: runtime_handle,
                    action_arbiter: Some(Arc::new(ActionArbiter::new(
                        ActionArbiterConfig::default()
                            .with_capabilities(EnvironmentCapabilities::all())
                            .with_execution_timer(ExecutionTimer::Declared),
                    ))),
                    action_port: Some(Arc::new(BlockingActionPort {
                        conversation_id: ConversationId::new(),
                        calls: AtomicUsize::new(0),
                        entered: Notify::new(),
                        release: Notify::new(),
                    }) as Arc<dyn ActionPort>),
                    blocked_users: Arc::new(StdMutex::new(HashSet::new())),
                    blocked_groups: Arc::new(StdMutex::new(HashSet::new())),
                    private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                    group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                    ambient_attention: Arc::new(StdMutex::new(
                        super::AmbientAttentionRegistry::new(),
                    )),
                    familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
                };
                let (api_tx, _api_rx) = mpsc::channel::<kovi::types::ApiAndOneshot>(1);
                let group_event = |message_id: i32, text: &str| kovi::event::GroupMsgEvent {
                    time: 0,
                    self_id: 1_000,
                    post_type: kovi::event::PostType::Message,
                    message_type: "group".to_string(),
                    sub_type: "normal".to_string(),
                    message: Message::from(text),
                    message_id,
                    group_id: 987_654,
                    user_id: 456,
                    anonymous: None,
                    raw_message: text.to_string(),
                    font: 0,
                    sender: kovi::event::Sender {
                        user_id: 456,
                        nickname: Some("测试用户".to_string()),
                        card: None,
                        sex: None,
                        age: None,
                        area: None,
                        level: None,
                        role: None,
                        title: None,
                    },
                    text: Some(text.to_string()),
                    human_text: text.to_string(),
                    original_json: json!({}),
                    // 闭包要被调用两次，所以每次克隆一个发送端（`FnOnce` 会把它移走）。
                    api_tx: api_tx.clone(),
                };

                // 未被点名的群聊：采样器真的跑过 ⇒ **结论必须带出来**。
                let quiet =
                    bridge.classify_group(&group_event(11, "今天的天气真不错"), false, false);
                let kind = quiet.ambient_kind.expect("未点名的群消息必须带上采样结论");
                assert_ne!(kind, "request", "概率被钉成 0%，任何一条都不该放行");
                assert!(
                    !quiet.planner_attention_requested,
                    "结论不是 request 就不该给 Core 决策权（这一条同时盯着两个字段的对应关系）"
                );

                // **观察副本那条路也要带上结论**——`Observe` 通常正是采样器的结论
                // （没抽中/还没攒够）。第一版在这里写死 `None`，真机上一整批入站行
                // 都印着 `ambient=-`：想装的那一格恰好在自己最关心的那条路上空着。
                assert_eq!(
                    quiet.handling,
                    GroupCoreHandling::Observe,
                    "没抽中的未点名消息就该是只观察"
                );

                // 点名她的消息：**采样器压根不适用**，不能凭空记一条结论。
                let addressed =
                    bridge.classify_group(&group_event(12, "芸汐，看看这个"), false, false);
                assert_eq!(
                    addressed.ambient_kind, None,
                    "点名走的不是采样那条路，记一条结论就是把两件事混起来"
                );
                assert!(!addressed.planner_attention_requested);
                assert_eq!(addressed.handling, GroupCoreHandling::Decide);
            });

        crate::config::install(previous).expect("应还原配置");
    }

    #[test]
    fn core_private_media_support_is_limited_to_resolvable_images() {
        let text = Message::from("你好呀");
        assert!(core_private_payload_is_supported(&text, Some("你好呀")));

        let image = Message::from(vec![Segment::new(
            "image",
            json!({"file_unique": "image-hash", "file": "image.png"}),
        )]);
        assert!(core_private_payload_is_supported(&image, None));

        let text_and_image = Message::from(vec![
            Segment::new("text", json!({"text": "看看这个"})),
            Segment::new(
                "image",
                json!({"file_unique": "image-hash", "url": "https://example.test/image.png"}),
            ),
        ]);
        assert!(core_private_payload_is_supported(
            &text_and_image,
            Some("看看这个")
        ));

        let unusable_image = Message::from(vec![Segment::new("image", json!({}))]);
        assert!(!core_private_payload_is_supported(&unusable_image, None));
        let audio = Message::from(vec![Segment::new("record", json!({"file": "voice.amr"}))]);
        assert!(core_private_payload_is_supported(&audio, None));
        assert!(!core_private_payload_is_supported(
            &Message::from("#看图"),
            Some("#看图")
        ));
        let face = Message::from(vec![Segment::new("face", json!({"id": "14"}))]);
        assert!(core_private_payload_is_supported(&face, None));
        let at_text = Message::from(vec![
            Segment::new("at", json!({"qq": "1000"})),
            Segment::new("text", json!({"text": "在吗"})),
        ]);
        assert!(core_private_payload_is_supported(&at_text, Some("在吗")));
    }

    #[test]
    fn core_group_media_accepts_ambient_content() {
        let addressed = Message::from(vec![
            Segment::new("text", json!({"text": "芸汐看看这个"})),
            Segment::new(
                "image",
                json!({"file_unique": "image-hash", "file": "image.png"}),
            ),
        ]);
        assert!(core_group_payload_is_supported(
            &addressed,
            Some("芸汐看看这个")
        ));

        let structured_at = Message::from(vec![
            Segment::new("at", json!({"qq": "123"})),
            Segment::new(
                "image",
                json!({"file_unique": "image-hash", "file": "image.png"}),
            ),
        ]);
        assert!(core_group_payload_is_supported(&structured_at, None));

        let ambient = Message::from(vec![Segment::new(
            "image",
            json!({"file_unique": "image-hash", "file": "image.png"}),
        )]);
        assert!(core_group_payload_is_supported(&ambient, None));

        let reply_with_text = Message::from(vec![
            Segment::new("reply", json!({"id": "12345"})),
            Segment::new("text", json!({"text": "接着说"})),
        ]);
        assert!(core_group_payload_is_supported(
            &reply_with_text,
            Some("接着说")
        ));

        let reply_only = Message::from(vec![Segment::new("reply", json!({"id": "12345"}))]);
        assert!(core_group_payload_is_supported(&reply_only, None));
        assert!(core_private_payload_is_supported(&reply_only, None));

        let forward = Message::from(vec![Segment::new("forward", json!({"id": "fwd-1"}))]);
        assert!(core_group_payload_is_supported(&forward, None));
        let card = Message::from(vec![Segment::new(
            "json",
            json!({"data": "{\"prompt\":\"分享\"}"}),
        )]);
        assert!(core_group_payload_is_supported(&card, None));

        let face_at = Message::from(vec![
            Segment::new("at", json!({"qq": "1000"})),
            Segment::new("face", json!({"id": "14"})),
        ]);
        assert!(core_group_payload_is_supported(&face_at, None));
        let mface = Message::from(vec![Segment::new(
            "mface",
            json!({"emoji_id": "9", "summary": "笑哭"}),
        )]);
        assert!(core_group_payload_is_supported(&mface, None));
    }

    #[test]
    fn pure_group_images_are_never_ambient_candidates() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (api_tx, _api_rx) = mpsc::channel(1);
                let event_with =
                    |text: Option<&str>, message: Message| kovi::event::GroupMsgEvent {
                        time: 0,
                        self_id: 1_000,
                        post_type: kovi::event::PostType::Message,
                        message_type: "group".to_string(),
                        sub_type: "normal".to_string(),
                        message,
                        message_id: 7,
                        group_id: 123,
                        user_id: 456,
                        anonymous: None,
                        raw_message: String::new(),
                        font: 0,
                        sender: kovi::event::Sender {
                            user_id: 456,
                            nickname: Some("测试用户".to_string()),
                            card: None,
                            sex: None,
                            age: None,
                            area: None,
                            level: None,
                            role: None,
                            title: None,
                        },
                        text: text.map(str::to_owned),
                        human_text: text.unwrap_or_default().to_owned(),
                        original_json: json!({}),
                        api_tx: api_tx.clone(),
                    };

                let image_segment = || {
                    Segment::new(
                        "image",
                        json!({"file_unique": "image-hash", "file": "a.png"}),
                    )
                };
                // 只有图片、没有文字：Host 链路保持静默，Core 采样也必须拒绝。
                let pure_image = event_with(None, Message::from(vec![image_segment()]));
                assert!(pure_group_image(&pure_image));

                // 图片加文字仍然是一条可以自然接话的群聊消息。
                let image_with_text = event_with(
                    Some("看这个"),
                    Message::from(vec![
                        image_segment(),
                        Segment::new("text", json!({"text": "看这个"})),
                    ]),
                );
                assert!(!pure_group_image(&image_with_text));

                // 纯文字不受影响。
                let text_only = event_with(Some("看这个"), Message::from("看这个"));
                assert!(!pure_group_image(&text_only));
            });
    }

    #[test]
    fn ambient_attention_is_sampled_after_a_bounded_message_floor() {
        let mut registry = super::AmbientAttentionRegistry::new();
        let policy = super::AmbientAttentionPolicy {
            enabled: true,
            min_eligible_messages: 2,
            candidate_cooldown_secs: 180,
            response_probability_percent: 100,
            min_message_chars: 4,
            decision_rate_window_secs: 600,
            decision_rate_limit: 3,
            familiar_enabled: false,
            familiar_rate_window_secs: 600,
            familiar_rate_limit: 6,
            interjection_scale: 1.0,
        };
        let sample = |registry: &mut super::AmbientAttentionRegistry, message_id| {
            registry.should_request(123, message_id, "讲个笑话吧", false, false, false, policy)
        };

        // 第 1 条：还没攒够（min_eligible_messages = 2）。
        assert_eq!(
            sample(&mut registry, 1),
            super::AmbientDecision::WaitingForMoreMessages { have: 1, need: 2 }
        );
        // 第 2 条：攒够了 ⇒ 门开了（中不中看概率调制，两者都是"门开了"）。
        assert!(matches!(
            sample(&mut registry, 2),
            super::AmbientDecision::Request { .. } | super::AmbientDecision::NotSampled { .. }
        ));
        // 第 3 条：门开过之后计数**已经清零**，于是重新开始攒——
        // 这一条钉的是"攒够即清零、冷却里不让计数一直挂着"这个语义。
        assert_eq!(
            sample(&mut registry, 3),
            super::AmbientDecision::WaitingForMoreMessages { have: 1, need: 2 }
        );
    }

    #[test]
    fn hash_prefixed_messages_are_always_host_commands() {
        assert!(super::is_host_command_text("#禁言"));
        assert!(super::is_host_command_text("  #结束禁言"));
        assert!(super::is_host_command_text("#删除本群数据"));
        assert!(!super::is_host_command_text("你好"));
        // 以 # 开头即视为命令文本(即使短);普通文本不受影响。
        assert!(super::is_host_command_text("#不是命令"));
    }

    #[test]
    fn continuation_window_allows_short_messages_but_not_single_char() {
        assert!(!message_length_passable(1, false, 5, true));
        assert!(message_length_passable(2, false, 5, true));
        assert!(message_length_passable(5, false, 5, true));
        assert!(!message_length_passable(3, false, 5, false));
        assert!(message_length_passable(0, true, 5, false));
    }

    #[test]
    fn continuation_window_admits_followups_that_just_triggered_the_reply() {
        // 真实场景:未点名消息"我有点疑问"被采样(bot 随即回复并开启接续
        // 窗口),几秒后同一个人追问"如果/所有人都想错了…"。若候选冷却
        // (180s)在前,这些瞬间到达的接续会被静默挡下,窗口内必须确定性放行。
        let mut registry = super::AmbientAttentionRegistry::new();
        let policy = super::AmbientAttentionPolicy {
            enabled: true,
            min_eligible_messages: 1,
            candidate_cooldown_secs: 180,
            response_probability_percent: 100,
            min_message_chars: 4,
            decision_rate_window_secs: 600,
            decision_rate_limit: 5,
            familiar_enabled: false,
            familiar_rate_window_secs: 600,
            familiar_rate_limit: 6,
            interjection_scale: 1.0,
        };
        // 触发 bot 回复的那次采样,把 last_candidate 更新到"刚刚"。
        assert!(
            registry
                .should_request(123, 1, "我有点疑问", false, false, false, policy)
                .requests()
        );
        // 几秒后紧跟的接续:窗口内,2 字短句也必须放行。
        assert!(
            registry
                .should_request(123, 2, "如果", false, true, false, policy)
                .requests()
        );
        assert!(
            registry
                .should_request(123, 3, "所有人都想错了", false, true, false, policy)
                .requests()
        );
        assert!(
            registry
                .should_request(123, 4, "ai并不是未来呢", false, true, false, policy)
                .requests()
        );
    }

    #[test]
    fn continuation_window_shares_the_ambient_rate_budget() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut config = previous.clone();
        config.set_group_interjection_for_test(|group| {
            group.set_reply_pacing_for_test(150, 15, 15, 4);
        });
        crate::config::install(config).expect("应安装测试配置");

        let mut registry = super::AmbientAttentionRegistry::new();
        let policy = super::AmbientAttentionPolicy {
            enabled: true,
            min_eligible_messages: 1,
            // 单独验证频率上限:把冷却设为 0,让连续采样只被 rate limit 挡住。
            candidate_cooldown_secs: 0,
            response_probability_percent: 100,
            min_message_chars: 4,
            decision_rate_window_secs: 600,
            decision_rate_limit: 3,
            familiar_enabled: false,
            familiar_rate_window_secs: 600,
            familiar_rate_limit: 6,
            interjection_scale: 1.0,
        };
        // 先用完旁听的决策额度(3 次/600s)。
        assert!(
            registry
                .should_request(123, 1, "第一条消息", false, false, false, policy)
                .requests()
        );
        assert!(
            registry
                .should_request(123, 2, "第二条消息", false, false, false, policy)
                .requests()
        );
        assert!(
            registry
                .should_request(123, 3, "第三条消息", false, false, false, policy)
                .requests()
        );
        // 接续可以再用到可见回复额度那一档（这里是 4），不是旁听的 3。
        // 再多一条就和旁听一样排不上：窗口内不是无限看模型。
        assert!(
            registry
                .should_request(123, 4, "如果", false, true, false, policy)
                .requests(),
            "焦点里还没到可见回复额度时，下一句应该进得去"
        );
        assert!(
            !registry
                .should_request(123, 5, "再来一句", false, true, false, policy)
                .requests(),
            "额度用完之后，接着说也不再进模型"
        );
        // 窗口外行为不变:冷却/频率限制仍然生效。
        assert!(
            !registry
                .should_request(123, 6, "第四条消息", false, false, false, policy)
                .requests()
        );

        crate::config::install(previous).expect("应还原配置");
    }

    /// 她 20 秒前刚说过话：没人点名的插话仍被 150 秒挡住；
    /// 正在聊的下一句按 15 秒接续档放行。刚说完（间隔还没到）两边都不放。
    #[test]
    fn a_recent_reply_blocks_unsolicited_chatter_but_not_an_ongoing_conversation() {
        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut config = previous.clone();
        config.set_group_interjection_for_test(|group| {
            group.set_reply_pacing_for_test(150, 15, 15, 10);
        });
        crate::config::install(config).expect("应安装测试配置");

        let policy = super::AmbientAttentionPolicy {
            enabled: true,
            min_eligible_messages: 1,
            candidate_cooldown_secs: 0,
            response_probability_percent: 100,
            min_message_chars: 2,
            decision_rate_window_secs: 600,
            decision_rate_limit: 10,
            familiar_enabled: false,
            familiar_rate_window_secs: 600,
            familiar_rate_limit: 6,
            interjection_scale: 0.0,
        };
        let ongoing = 919_191_i64;
        let just_spoke = 919_192_i64;
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                crate::model::note_confirmed_reply_age_for_test(
                    ongoing,
                    std::time::Duration::from_secs(20),
                )
                .await;
                crate::model::note_confirmed_reply_age_for_test(
                    just_spoke,
                    std::time::Duration::from_secs(5),
                )
                .await;
            });

        assert!(
            !crate::model::group_reply_budget_available_now(ongoing),
            "20 秒前说过话，未点名的 150 秒还没到"
        );
        assert!(
            crate::model::group_reply_budget_available_for(ongoing, 15),
            "同一条回复对 15 秒的接续档已经过期"
        );

        let mut registry = super::AmbientAttentionRegistry::new();
        assert!(
            matches!(
                registry.should_request(ongoing, 1, "没人点名的一句", false, false, false, policy),
                super::AmbientDecision::BudgetExhausted
            ),
            "旁听不该在防刷屏间隔里进模型"
        );
        assert!(
            registry
                .should_request(ongoing, 2, "接着刚才那句", false, true, false, policy)
                .requests(),
            "正在聊的下一句不该被 150 秒墙或张力骰子丢掉"
        );
        assert!(
            matches!(
                registry.should_request(just_spoke, 3, "刚说完又来", false, true, false, policy),
                super::AmbientDecision::BudgetExhausted
            ),
            "接续间隔还没到时不逐条放行"
        );

        crate::config::install(previous).expect("应还原配置");
    }

    #[test]
    fn directed_at_other_members_only_counts_messages_not_addressed_to_her() {
        let plain = Message::from("今天群里有点安静");
        assert!(!super::directed_at_other_members(&plain, false));

        let at_other = Message::from(vec![Segment::new("at", json!({"qq": "654321"}))]);
        assert!(super::directed_at_other_members(&at_other, false));
        // 已经判定为"在叫她"的消息不再算指向别人（"@她 + 引用别人"也不能
        // 被记成指向别人，否则采集器会把真点名丢进 other_member）。
        assert!(!super::directed_at_other_members(&at_other, true));

        let reply = Message::from(vec![
            Segment::new("reply", json!({"id": "10001"})),
            Segment::new("text", json!({"text": "我说完了"})),
        ]);
        assert!(super::directed_at_other_members(&reply, false));

        // 同样的口径决定了未点名消息能不能被采样。
        assert!(!super::ambient_group_payload_can_be_sampled(&at_other));
        assert!(super::ambient_group_payload_can_be_sampled(&plain));
    }

    #[test]
    fn familiar_speaker_admits_despite_cooldown_and_respects_rate_cap() {
        let mut registry = super::AmbientAttentionRegistry::new();
        let policy = super::AmbientAttentionPolicy {
            enabled: true,
            min_eligible_messages: 1,
            candidate_cooldown_secs: 180,
            response_probability_percent: 100,
            min_message_chars: 4,
            decision_rate_window_secs: 600,
            decision_rate_limit: 3,
            familiar_enabled: true,
            familiar_rate_window_secs: 600,
            familiar_rate_limit: 2,
            interjection_scale: 1.0,
        };
        // 触发 bot 回复的那次采样(刚从冷却中放行,last_candidate=刚刚)。
        assert!(
            registry
                .should_request(123, 1, "我有点疑问", false, false, false, policy)
                .requests()
        );
        // 熟人的未点名消息:虽然还在 180s 候选冷却内,也确定性放行。
        assert!(
            registry
                .should_request(123, 2, "如果", false, false, true, policy)
                .requests()
        );
        assert!(
            registry
                .should_request(123, 3, "所有人都想错了", false, false, true, policy)
                .requests()
        );
        // 熟人放行有独立限流:第 3 条被挡。
        assert!(
            !registry
                .should_request(123, 4, "ai并不是未来呢", false, false, true, policy)
                .requests()
        );
        // 陌生/不熟的人依然只走原采样路径(冷却内,不放行)。
        assert!(
            !registry
                .should_request(123, 5, "陌生人说了一句话", false, false, false, policy)
                .requests()
        );
    }

    #[test]
    fn familiarity_cache_records_and_evicts_without_panic() {
        let mut cache = super::FamiliarityCache::default();
        assert!(cache.should_refresh(1));
        cache.record(
            1,
            super::RelationWarmth {
                familiarity: 0.97,
                affinity: 0.1,
                tension: 0.0,
            },
        );
        assert!(!cache.should_refresh(1));
        assert_eq!(
            cache.warmth(1),
            Some(super::RelationWarmth {
                familiarity: 0.97,
                affinity: 0.1,
                tension: 0.0,
            })
        );
        assert_eq!(cache.warmth(2), None);
        for user_id in 1..=(super::MAX_FAMILIARITY_ENTRIES as i64 + 8) {
            cache.record(
                user_id,
                super::RelationWarmth {
                    familiarity: 0.5,
                    affinity: 0.0,
                    tension: 0.0,
                },
            );
        }
        // 有界淘汰:最早的条目被挤出,容量不失控。
        assert!(cache.warmth(1).is_none());
        assert!(
            cache
                .warmth(super::MAX_FAMILIARITY_ENTRIES as i64)
                .is_some()
        );
    }

    #[test]
    fn sampling_admits_either_a_familiar_person_or_a_liked_one() {
        let mut cache = super::FamiliarityCache::default();
        // 熟悉度不过线但好感过线：她喜欢这个人，未点名消息照样值得听。
        cache.record(
            7,
            super::RelationWarmth {
                familiarity: 0.2,
                affinity: 0.8,
                tension: 0.0,
            },
        );
        assert!(cache.admits_sampling(7, 0.5, 0.5));
        // 两维都在线下：仍然走原来的抽样路径。
        cache.record(
            8,
            super::RelationWarmth {
                familiarity: 0.2,
                affinity: 0.1,
                tension: 0.0,
            },
        );
        assert!(!cache.admits_sampling(8, 0.5, 0.5));
        // 熟悉度过线、好感是负的（天天抬杠的老熟人）：熟悉这一维放行，
        // 是否回复仍由评估模型与静默门控决定。
        cache.record(
            9,
            super::RelationWarmth {
                familiarity: 0.9,
                affinity: -0.6,
                tension: 0.0,
            },
        );
        assert!(cache.admits_sampling(9, 0.5, 0.5));
        // 读不到的按不认识处理（fail-soft）。
        assert!(!cache.admits_sampling(404, 0.5, 0.5));
    }

    #[test]
    fn reference_cache_is_bounded_and_isolated_by_conversation() {
        let first_conversation = ConversationId::new();
        let second_conversation = ConversationId::new();
        let mut cache = MessageReferenceCache::new(2);
        let first_key = MessageReferenceKey {
            conversation_id: first_conversation,
            external_message_id: 1,
        };
        cache.insert(
            first_key,
            MessageReference {
                message_id: MessageId::new(),
                from_agent: false,
            },
        );
        cache.insert(
            MessageReferenceKey {
                conversation_id: second_conversation,
                external_message_id: 1,
            },
            MessageReference {
                message_id: MessageId::new(),
                from_agent: false,
            },
        );
        cache.insert(
            MessageReferenceKey {
                conversation_id: first_conversation,
                external_message_id: 2,
            },
            MessageReference {
                message_id: MessageId::new(),
                from_agent: false,
            },
        );
        assert_eq!(cache.len(), 2);
        assert!(cache.get(first_key).is_none());
        assert!(
            cache
                .get(MessageReferenceKey {
                    conversation_id: first_conversation,
                    external_message_id: 2,
                })
                .is_some()
        );
        assert!(
            cache
                .get(MessageReferenceKey {
                    conversation_id: second_conversation,
                    external_message_id: 1,
                })
                .is_some()
        );
    }

    #[test]
    fn ingress_drops_at_capacity_without_waiting() {
        let (ingress, _receiver) = mpsc::channel(1);
        let (runtime, _consumer) =
            yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        let bridge = CoreBridge {
            ingress,
            runtime,
            action_arbiter: None,
            action_port: None,
            blocked_users: Arc::new(StdMutex::new(HashSet::new())),
            blocked_groups: Arc::new(StdMutex::new(HashSet::new())),
            private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
            group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
            ambient_attention: Arc::new(StdMutex::new(super::AmbientAttentionRegistry::new())),
            familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
        };
        let message = inbound(ConversationAddress::Group { group_id: 123 }, false);

        assert_eq!(
            bridge.try_enqueue(message.clone()),
            EnqueueOutcome::Accepted
        );
        assert_eq!(
            bridge.try_enqueue(message),
            EnqueueOutcome::DroppedAtCapacity
        );
    }

    #[test]
    fn reliable_ingress_waits_for_capacity_and_then_accepts() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let (ingress, mut receiver) = mpsc::channel(1);
            let (runtime_handle, _consumer) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let bridge = Arc::new(CoreBridge {
                ingress,
                runtime: runtime_handle,
                action_arbiter: None,
                action_port: None,
                blocked_users: Arc::new(StdMutex::new(HashSet::new())),
                blocked_groups: Arc::new(StdMutex::new(HashSet::new())),
                private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                ambient_attention: Arc::new(StdMutex::new(super::AmbientAttentionRegistry::new())),
                familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
            });
            assert_eq!(
                bridge.try_enqueue(inbound(ConversationAddress::Group { group_id: 123 }, true)),
                EnqueueOutcome::Accepted
            );

            let waiting_bridge = Arc::clone(&bridge);
            let mut waiting = kovi::tokio::spawn(async move {
                waiting_bridge
                    .send_reliably(inbound(ConversationAddress::Group { group_id: 123 }, true))
                    .await
            });
            assert!(
                kovi::tokio::time::timeout(StdDuration::from_millis(20), &mut waiting)
                    .await
                    .is_err(),
                "reliable ingress must wait while the queue is full"
            );
            receiver
                .recv()
                .await
                .expect("first message should be queued");
            assert_eq!(
                waiting.await.expect("waiting task should join"),
                EnqueueOutcome::Accepted
            );
            assert!(
                receiver.recv().await.is_some(),
                "waiting message should arrive"
            );
        });
    }

    #[test]
    fn reliable_ingress_times_out_when_capacity_never_returns() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let (ingress, _receiver) = mpsc::channel(1);
            let (runtime_handle, _consumer) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let bridge = CoreBridge {
                ingress,
                runtime: runtime_handle,
                action_arbiter: None,
                action_port: None,
                blocked_users: Arc::new(StdMutex::new(HashSet::new())),
                blocked_groups: Arc::new(StdMutex::new(HashSet::new())),
                private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                ambient_attention: Arc::new(StdMutex::new(super::AmbientAttentionRegistry::new())),
                familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
            };
            assert_eq!(
                bridge.try_enqueue(inbound(ConversationAddress::Group { group_id: 123 }, true)),
                EnqueueOutcome::Accepted
            );
            let started = std::time::Instant::now();
            let outcome = bridge
                .send_reliably_with_timeout(
                    inbound(ConversationAddress::Group { group_id: 123 }, true),
                    StdDuration::from_millis(10),
                )
                .await;
            assert_eq!(outcome, EnqueueOutcome::DroppedAtCapacity);
            assert!(started.elapsed() < StdDuration::from_secs(1));
        });
    }

    #[test]
    fn acknowledged_ingress_commands_bound_enqueue_and_worker_waits() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let (full_ingress, mut full_receiver) = mpsc::channel(1);
            full_ingress
                .send(super::IngressCommand::Message(inbound(
                    ConversationAddress::Group { group_id: 123 },
                    false,
                )))
                .await
                .expect("fill ingress queue");
            let (acknowledge, acknowledged) = kovi::tokio::sync::oneshot::channel();
            let enqueue_error = send_ingress_command_with_ack(
                &full_ingress,
                super::IngressCommand::ProjectDestination {
                    destination: crate::model::MessageDestination::Group(123),
                    priority: EventPriority::Normal,
                    kind: yunxi_core::WorldEventKind::HostStarted,
                    acknowledge,
                },
                acknowledged,
                StdDuration::from_millis(10),
                "test projection",
            )
            .await
            .expect_err("full ingress queue must time out");
            assert!(enqueue_error.to_string().contains("enqueue timed out"));
            assert!(matches!(
                full_receiver.recv().await,
                Some(super::IngressCommand::Message(_))
            ));
            assert!(full_receiver.try_recv().is_err());

            let (idle_ingress, _idle_receiver) = mpsc::channel(1);
            let (acknowledge, acknowledged) = kovi::tokio::sync::oneshot::channel();
            let acknowledgement_error = send_ingress_command_with_ack_timeouts(
                &idle_ingress,
                super::IngressCommand::ProjectDestination {
                    destination: crate::model::MessageDestination::Group(123),
                    priority: EventPriority::Normal,
                    kind: yunxi_core::WorldEventKind::HostStarted,
                    acknowledge,
                },
                acknowledged,
                StdDuration::from_secs(1),
                StdDuration::from_millis(10),
                "test projection",
            )
            .await
            .expect_err("stalled ingress worker must time out");
            assert!(
                acknowledgement_error
                    .to_string()
                    .contains("outcome may be indeterminate")
            );
        });
    }

    #[test]
    fn high_priority_runtime_submit_times_out_when_runtime_queue_is_full() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let (handle, _core_runtime) = yunxi_core::CognitiveRuntime::new(RuntimeConfig {
                event_queue_capacity: 1,
                ..RuntimeConfig::default()
            })
            .expect("valid runtime");
            let first = WorldEvent::new(
                Utc::now(),
                yunxi_core::EventScope::Global,
                EventPriority::High,
                yunxi_core::WorldEventKind::HostStarted,
            );
            assert_eq!(handle.submit(first).await, Ok(Admission::Accepted));
            let second = WorldEvent::new(
                Utc::now(),
                yunxi_core::EventScope::Global,
                EventPriority::High,
                yunxi_core::WorldEventKind::HostStarted,
            );
            let error = submit_runtime_with_timeout(&handle, second, StdDuration::from_millis(10))
                .await
                .expect_err("full high-priority queue should time out");
            assert!(error.to_string().contains("timed out"));
        });
    }

    #[test]
    fn group_data_erasure_gate_synchronously_blocks_core_ingress_and_resumes() {
        let (ingress, _receiver) = mpsc::channel(1);
        let (runtime, _consumer) =
            yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
        let bridge = CoreBridge {
            ingress,
            runtime,
            action_arbiter: None,
            action_port: None,
            blocked_users: Arc::new(StdMutex::new(HashSet::new())),
            blocked_groups: Arc::new(StdMutex::new(HashSet::from([123]))),
            private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
            group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
            ambient_attention: Arc::new(StdMutex::new(super::AmbientAttentionRegistry::new())),
            familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
        };

        assert!(bridge.is_group_blocked(123));
        assert_eq!(
            bridge.try_enqueue(inbound(ConversationAddress::Group { group_id: 123 }, true)),
            EnqueueOutcome::Blocked
        );
        bridge.unblock_group(123);
        assert!(!bridge.is_group_blocked(123));
        assert_eq!(
            bridge.try_enqueue(inbound(ConversationAddress::Group { group_id: 123 }, true)),
            EnqueueOutcome::Accepted
        );
    }

    #[test]
    fn collision_flush_waits_for_full_ingress_and_reaches_core() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let user_id = 9_200_456;
            let queued_user_id = 9_200_457;
            let self_id = 111;
            let conversation_id = ConversationId::new();
            let scope = ReplyScope::Private(user_id);
            let ticket = interrupt(scope).await;
            assert!(mark_active(ticket).await);
            let outgoing = prepare_outgoing(
                ticket,
                outgoing_fingerprint("already committed"),
                OutgoingSource::Reply,
            )
            .await
            .expect("outgoing should prepare");
            assert!(commit_outgoing(outgoing).await);
            let _ = interrupt(scope).await;
            mark_outgoing_sent(outgoing).await;

            let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                person_id: PersonId::new(),
                conversation_id,
                stored_kind: ConversationKind::Direct,
            });
            let (ingress, receiver) = mpsc::channel(1);
            let (runtime_handle, mut core_runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let blocked_users = Arc::new(StdMutex::new(HashSet::new()));
            let blocked_groups = Arc::new(StdMutex::new(HashSet::new()));
            let bridge = Arc::new(CoreBridge {
                ingress,
                runtime: runtime_handle.clone(),
                action_arbiter: None,
                action_port: None,
                blocked_users: Arc::clone(&blocked_users),
                blocked_groups: Arc::clone(&blocked_groups),
                private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                ambient_attention: Arc::new(StdMutex::new(super::AmbientAttentionRegistry::new())),
                familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
            });
            let mut queued = inbound(
                ConversationAddress::Direct {
                    self_id,
                    peer_user_id: queued_user_id,
                },
                true,
            );
            queued.sender_user_id = queued_user_id;
            queued.external_message_id = Some(790);
            assert_eq!(bridge.try_enqueue(queued), EnqueueOutcome::Accepted);
            assert_eq!(
                bridge.try_enqueue(inbound(
                    ConversationAddress::Direct {
                        self_id,
                        peer_user_id: user_id,
                    },
                    true,
                )),
                EnqueueOutcome::DroppedAtCapacity
            );

            let flush_bridge = Arc::clone(&bridge);
            let mut flush = kovi::tokio::spawn(async move {
                flush_bridge
                    .flush_message_collisions(
                        user_id,
                        ConversationAddress::Direct {
                            self_id,
                            peer_user_id: user_id,
                        },
                    )
                    .await
            });
            assert!(
                kovi::tokio::time::timeout(StdDuration::from_millis(20), &mut flush)
                    .await
                    .is_err(),
                "reliable collision flush must wait while ingress is full"
            );

            kovi::tokio::spawn(run_ingress(
                receiver,
                store,
                runtime_handle,
                None,
                None,
                None,
                blocked_users,
                blocked_groups,
                None,
                None,
                Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                None,
            ));
            assert_eq!(
                flush
                    .await
                    .expect("flush task should complete")
                    .expect("collision should resolve"),
                1
            );

            let ProcessingOutcome::Observed(message) = core_runtime
                .process_next()
                .await
                .expect("queued message should reach Core")
            else {
                panic!("queued message should be observed");
            };
            assert_eq!(message.event_type, EventType::MessageReceived);
            let ProcessingOutcome::Observed(collision) = core_runtime
                .process_next()
                .await
                .expect("collision should reach Core")
            else {
                panic!("collision should be observed");
            };
            assert_eq!(collision.event_type, EventType::MessageCollisionDetected);
            assert_eq!(
                collision.scope,
                yunxi_core::EventScope::Conversation { conversation_id }
            );
            assert_eq!(collision.priority, EventPriority::High);
        });
    }

    #[test]
    fn collision_flush_restores_unsubmitted_records_when_runtime_is_closed() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let scope = ReplyScope::Private(9_200_458);
            let ticket = interrupt(scope).await;
            assert!(mark_active(ticket).await);
            let outgoing = prepare_outgoing(
                ticket,
                outgoing_fingerprint("committed before runtime close"),
                OutgoingSource::Reply,
            )
            .await
            .expect("outgoing should prepare");
            assert!(commit_outgoing(outgoing).await);
            let _ = interrupt(scope).await;
            mark_outgoing_sent(outgoing).await;

            let (runtime_handle, core_runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            drop(core_runtime);
            let error = submit_message_collisions(scope, ConversationId::new(), &runtime_handle)
                .await
                .expect_err("closed runtime must reject the collision");
            assert!(error.to_string().contains("closed"));

            let restored = take_message_collisions(scope).await;
            assert_eq!(restored.len(), 1);
            assert_eq!(restored[0].scope, scope);
        });
    }

    #[test]
    fn lost_begin_acknowledgement_keeps_host_ingress_fail_closed() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let (ingress, mut receiver) = mpsc::channel(1);
            let (runtime_handle, _consumer) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let bridge = Arc::new(CoreBridge {
                ingress,
                runtime: runtime_handle,
                action_arbiter: None,
                action_port: None,
                blocked_users: Arc::new(StdMutex::new(HashSet::new())),
                blocked_groups: Arc::new(StdMutex::new(HashSet::new())),
                private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                ambient_attention: Arc::new(StdMutex::new(super::AmbientAttentionRegistry::new())),
                familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
            });
            kovi::tokio::spawn(async move {
                let Some(super::IngressCommand::BeginDataErasure { acknowledge, .. }) =
                    receiver.recv().await
                else {
                    panic!("expected begin command");
                };
                drop(acknowledge);
            });

            let Err(error) = bridge.begin_user_data_erasure(456).await else {
                panic!("lost acknowledgement must fail");
            };
            assert!(error.to_string().contains("remains blocked"));
            assert!(bridge.is_user_blocked(456));
        });
    }

    #[test]
    fn lost_group_begin_acknowledgement_keeps_host_ingress_fail_closed() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let (ingress, mut receiver) = mpsc::channel(1);
            let (runtime_handle, _consumer) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let bridge = Arc::new(CoreBridge {
                ingress,
                runtime: runtime_handle,
                action_arbiter: None,
                action_port: None,
                blocked_users: Arc::new(StdMutex::new(HashSet::new())),
                blocked_groups: Arc::new(StdMutex::new(HashSet::new())),
                private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                ambient_attention: Arc::new(StdMutex::new(super::AmbientAttentionRegistry::new())),
                familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
            });
            kovi::tokio::spawn(async move {
                let Some(super::IngressCommand::BeginGroupDataErasure { acknowledge, .. }) =
                    receiver.recv().await
                else {
                    panic!("expected group begin command");
                };
                drop(acknowledge);
            });

            let Err(error) = bridge.begin_group_data_erasure(456).await else {
                panic!("lost acknowledgement must fail");
            };
            assert!(error.to_string().contains("remains blocked"));
            assert!(bridge.is_group_blocked(456));
        });
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_group_erasure_barrier_purges_runtime_references_and_mapping() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
            let pool = PgPoolOptions::new()
                .max_connections(2)
                .connect(&database_url)
                .await
                .expect("connect PostgreSQL");
            let executive_store = Arc::new(
                crate::yunxi::executive_store::PostgresExecutiveStore::new(pool.clone()),
            );
            executive_store
                .initialize_schema()
                .await
                .expect("initialize Executive schema");
            // **群擦除要用的 schema 只有一份清单**（`erasure_tests::initialize_erasure_schemas`）。
            //
            // 这里原来自己建了 identity 一份，少了 delivery ledger / 目标 / 开口账单 /
            // 记忆 / 关系那几张：干净库上走到 `delete_qq_group_domain_data` 就
            // `42P01: relation "yunxi_action_delivery_ledger" does not exist`，
            // 而**本地开发库早就有那张表**——于是它一直绿到 2026-09-26 被接进 CI 的
            // 真库门禁为止。这跟 `initialize_erasure_schemas` 注释里记的 2026-09-22
            // 那次（dialogue_samples）是同一个坑：清单写两份必然漂开，要让第二份不存在
            // （AGENTS §1.0）。
            let store = crate::yunxi::erasure_tests::initialize_erasure_schemas(&pool).await;
            let group_id = i64::try_from(
                (uuid::Uuid::new_v4().as_u128() % 8_000_000_000_u128) + 1_000_000_000_u128,
            )
            .expect("bounded test group id");
            let user_id = i64::try_from(
                (uuid::Uuid::new_v4().as_u128() % 8_000_000_000_u128) + 1_000_000_000_u128,
            )
            .expect("bounded test user id");
            let (runtime_handle, mut core_runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let (ingress, receiver) = mpsc::channel(8);
            let blocked_users = Arc::new(StdMutex::new(HashSet::new()));
            let blocked_groups = Arc::new(StdMutex::new(HashSet::new()));
            let identity_store: Arc<dyn IdentityStore> = store.clone();
            let ingress_task = kovi::tokio::spawn(run_ingress(
                receiver,
                identity_store,
                runtime_handle.clone(),
                None,
                Some(Arc::clone(&store)),
                Some(executive_store),
                Arc::clone(&blocked_users),
                Arc::clone(&blocked_groups),
                None,
                None,
                Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                None,
            ));
            let driver = kovi::tokio::spawn(async move {
                while core_runtime.process_next().await.is_some() {}
                core_runtime
            });
            let bridge = Arc::new(CoreBridge {
                ingress,
                runtime: runtime_handle.clone(),
                action_arbiter: None,
                action_port: None,
                blocked_users,
                blocked_groups,
                private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                ambient_attention: Arc::new(StdMutex::new(super::AmbientAttentionRegistry::new())),
                familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
            });
            let mut message = inbound(ConversationAddress::Group { group_id }, true);
            message.sender_user_id = user_id;
            message.external_message_id = Some(42);
            assert_eq!(bridge.try_enqueue(message), EnqueueOutcome::Accepted);

            let erasure = bridge
                .begin_group_data_erasure(group_id)
                .await
                .expect("begin group barrier");
            let ack = erasure.ack();
            assert_eq!(ack.conversation_ids.len(), 1);
            let conversation_id = ack.conversation_ids[0];
            assert_eq!(ack.purged_runtime_states, 1);
            assert_eq!(ack.cleared_references, 1);

            assert!(
                store
                    .delete_qq_group_domain_data(group_id)
                    .await
                    .expect("delete canonical group")
                    > 0
            );
            assert!(
                bridge
                    .project_destination(
                        crate::model::MessageDestination::Group(group_id),
                        EventPriority::High,
                        yunxi_core::WorldEventKind::ActionSucceeded(
                            yunxi_core::ActionSucceededEvent {
                                idempotency_key: "blocked-projection".to_string(),
                            },
                        ),
                    )
                    .await
                    .is_err(),
                "projection must be rejected before it can recreate the deleted mapping"
            );
            let (projection_acknowledge, projected) = kovi::tokio::sync::oneshot::channel();
            bridge
                .ingress
                .send(super::IngressCommand::ProjectDestination {
                    destination: crate::model::MessageDestination::Group(group_id),
                    priority: EventPriority::High,
                    kind: yunxi_core::WorldEventKind::ActionSucceeded(
                        yunxi_core::ActionSucceededEvent {
                            idempotency_key: "fifo-blocked-projection".to_string(),
                        },
                    ),
                    acknowledge: projection_acknowledge,
                })
                .await
                .expect("enqueue projection behind begin barrier");
            assert!(
                projected
                    .await
                    .expect("projection acknowledgement")
                    .is_err(),
                "ingress FIFO must reject a raced projection before identity resolution"
            );
            assert_eq!(
                store
                    .qq_group_conversation_id(group_id)
                    .await
                    .expect("lookup group during barrier"),
                None
            );
            runtime_handle
                .submit(WorldEvent::new(
                    Utc::now(),
                    yunxi_core::EventScope::Conversation { conversation_id },
                    EventPriority::High,
                    yunxi_core::WorldEventKind::ActionSucceeded(yunxi_core::ActionSucceededEvent {
                        idempotency_key: "late-group-receipt".to_string(),
                    }),
                ))
                .await
                .expect("enqueue blocked late receipt");
            erasure.finish().await.expect("end group barrier");
            assert_eq!(
                store
                    .qq_group_conversation_id(group_id)
                    .await
                    .expect("lookup deleted group"),
                None
            );
            store
                .delete_person_domain_data(
                    &crate::yunxi::qq::person(user_id).expect("valid QQ user"),
                    &crate::yunxi::qq::direct(9_999_999_999, user_id)
                        .expect("valid cleanup direct route"),
                )
                .await
                .expect("clean up test person");

            drop(bridge);
            drop(runtime_handle);
            ingress_task.await.expect("ingress worker");
            let core_runtime = driver.await.expect("runtime driver");
            assert!(core_runtime.state().conversation(conversation_id).is_none());
        });
    }

    #[test]
    fn private_handler_epoch_drains_old_work_and_rejects_waiters_across_erasure() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                person_id: PersonId::new(),
                conversation_id: ConversationId::new(),
                stored_kind: ConversationKind::Direct,
            });
            let bridge = CoreBridge::start(store);
            let active = bridge
                .capture_private_handler(456)
                .expect("handler token")
                .enter()
                .await
                .expect("handler permit");
            let stale = bridge
                .capture_private_handler(456)
                .expect("waiting handler token");
            let erasure = bridge
                .capture_private_data_erasure(456)
                .expect("erasure token");
            assert!(bridge.is_user_blocked(456));
            assert!(bridge.capture_private_handler(456).is_none());

            let mut entering = kovi::tokio::spawn(async move { erasure.enter().await });
            assert!(
                kovi::tokio::time::timeout(StdDuration::from_millis(20), &mut entering)
                    .await
                    .is_err(),
                "write permit must drain the active legacy handler"
            );
            drop(active);
            let erasure_permit = entering
                .await
                .expect("erasure permit task")
                .expect("erasure permit");
            drop(erasure_permit);

            assert!(stale.enter().await.is_none());
            assert!(!bridge.is_user_blocked(456));
            assert!(
                bridge
                    .capture_private_handler(456)
                    .expect("fresh handler token")
                    .enter()
                    .await
                    .is_some()
            );
        });
    }

    #[test]
    fn group_handler_epoch_drains_old_work_and_rejects_waiters_across_erasure() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                person_id: PersonId::new(),
                conversation_id: ConversationId::new(),
                stored_kind: ConversationKind::Group,
            });
            let bridge = CoreBridge::start(store);
            let active = bridge
                .capture_group_handler(456)
                .expect("group handler token")
                .enter()
                .await
                .expect("group handler permit");
            let stale = bridge
                .capture_group_handler(456)
                .expect("waiting group handler token");
            let erasure = bridge
                .capture_group_data_erasure(456)
                .expect("group erasure token");
            assert!(bridge.capture_group_handler(456).is_none());

            let mut entering = kovi::tokio::spawn(async move { erasure.enter().await });
            assert!(
                kovi::tokio::time::timeout(StdDuration::from_millis(20), &mut entering)
                    .await
                    .is_err(),
                "group write permit must drain the active legacy handler"
            );
            drop(active);
            let erasure_permit = entering
                .await
                .expect("group erasure permit task")
                .expect("group erasure permit");
            drop(erasure_permit);

            assert!(stale.enter().await.is_none());
            assert!(
                bridge
                    .capture_group_handler(456)
                    .expect("fresh group handler token")
                    .enter()
                    .await
                    .is_some()
            );
        });
    }

    #[test]
    fn rejected_state_releases_the_exact_registered_incoming_admission() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let conversation_id = ConversationId::new();
            let sender = PersonId::new();
            let scope = ReplyScope::Private(9_200_459);
            let admission = crate::model::ConversationCoordinator::begin_incoming(scope).await;
            let rejected_message_id = MessageId::new();
            let releaser = Arc::new(TestIncomingAdmissionReleaser::default());
            releaser
                .admissions
                .lock()
                .await
                .insert(rejected_message_id, admission);
            let message = |message_id, conversation_kind| {
                WorldEvent::message_received(
                    EventPriority::Critical,
                    MessageReceivedEvent {
                        message_id,
                        conversation_id,
                        sender,
                        content: MessageContent::text("hello"),
                        reply_to: None,
                        timestamp: Utc::now(),
                        conversation_kind,
                        addressed_to_agent: true,
                        replies_to_agent: false,
                        continuation_to_agent: false,
                        stop_requested: false,
                        explicit_request: true,
                        visible_reply_allowed: true,
                    },
                )
            };
            let (runtime_handle, core_runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            assert_eq!(
                runtime_handle
                    .submit(message(MessageId::new(), ConversationKind::Group))
                    .await,
                Ok(Admission::Accepted)
            );
            assert_eq!(
                runtime_handle
                    .submit(message(rejected_message_id, ConversationKind::Direct))
                    .await,
                Ok(Admission::Accepted)
            );
            drop(runtime_handle);
            let runtime_releaser: Arc<dyn IncomingAdmissionReleaser> = releaser.clone();

            run_runtime(core_runtime, None, None, Some(runtime_releaser)).await;

            assert!(releaser.admissions.lock().await.is_empty());
            assert_eq!(
                releaser
                    .discarded
                    .lock()
                    .expect("discard recorder lock")
                    .as_slice(),
                &[rejected_message_id]
            );
            assert!(
                !crate::model::ConversationCoordinator::abandon_incoming(admission).await,
                "runtime rejection must have already released the exact reservation"
            );
        });
    }

    #[test]
    fn erasure_barrier_is_fifo_clears_ingress_state_and_resumes() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let person_id = PersonId::new();
            let conversation_id = ConversationId::new();
            let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                person_id,
                conversation_id,
                stored_kind: ConversationKind::Direct,
            });
            let bridge = CoreBridge::start(store);
            let message = inbound(
                ConversationAddress::Direct {
                    self_id: 111,
                    peer_user_id: 456,
                },
                true,
            );

            assert_eq!(
                bridge.try_enqueue(message.clone()),
                EnqueueOutcome::Accepted
            );
            let erasure = bridge
                .begin_user_data_erasure(456)
                .await
                .expect("FIFO barrier should acknowledge");
            let ack = erasure.ack();
            assert_eq!(ack.canonical_person_id, Some(person_id));
            assert_eq!(ack.runtime_barrier_person_id, person_id);
            assert_eq!(ack.purged_conversations, 1);
            assert_eq!(ack.cleared_references, 1);
            assert_eq!(ack.cleared_tracked_routes, 1);
            assert!(bridge.is_user_blocked(456));
            assert_eq!(bridge.try_enqueue(message.clone()), EnqueueOutcome::Blocked);

            erasure.finish().await.expect("barrier should resume");
            assert!(!bridge.is_user_blocked(456));
            assert_eq!(bridge.try_enqueue(message), EnqueueOutcome::Accepted);
        });
    }

    #[test]
    fn erasure_barrier_drains_prior_direct_dispatch_and_blocks_later_dispatch() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let user_id = 456;
            let person_id = PersonId::new();
            let conversation_id = ConversationId::new();
            let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                person_id,
                conversation_id,
                stored_kind: ConversationKind::Direct,
            });
            let (ingress, receiver) = mpsc::channel(super::CORE_INGRESS_CAPACITY);
            let (runtime_handle, core_runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let blocked_users = Arc::new(StdMutex::new(HashSet::new()));
            let blocked_groups = Arc::new(StdMutex::new(HashSet::new()));
            let arbiter = Arc::new(ActionArbiter::new(
                ActionArbiterConfig::default()
                    .with_capabilities(EnvironmentCapabilities::all())
                    .with_execution_timer(ExecutionTimer::Declared),
            ));
            let port = Arc::new(BlockingActionPort {
                conversation_id,
                calls: AtomicUsize::new(0),
                entered: Notify::new(),
                release: Notify::new(),
            });
            let action_port: Arc<dyn ActionPort> = port.clone();
            kovi::tokio::spawn(run_ingress(
                receiver,
                store,
                runtime_handle.clone(),
                None,
                None,
                None,
                Arc::clone(&blocked_users),
                Arc::clone(&blocked_groups),
                Some(Arc::clone(&arbiter)),
                Some(Arc::clone(&action_port)),
                Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                None,
            ));
            kovi::tokio::spawn(run_runtime(core_runtime, None, None, None));
            let bridge = Arc::new(CoreBridge {
                ingress,
                runtime: runtime_handle,
                action_arbiter: Some(arbiter),
                action_port: Some(action_port),
                blocked_users,
                blocked_groups,
                private_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                group_handler_gates: Arc::new(super::PrivateHandlerGateRegistry::new(4)),
                ambient_attention: Arc::new(StdMutex::new(super::AmbientAttentionRegistry::new())),
                familiarity: Arc::new(StdMutex::new(super::FamiliarityCache::default())),
            });
            let action = ProposedAction::send_message(
                conversation_id,
                MessageContent::text("before erasure"),
            )
            .expect("valid action");
            let dispatch_bridge = Arc::clone(&bridge);
            let dispatch = kovi::tokio::spawn(async move {
                dispatch_bridge.dispatch_action(user_id, action).await
            });
            port.entered.notified().await;

            let begin_bridge = Arc::clone(&bridge);
            let mut begin =
                kovi::tokio::spawn(
                    async move { begin_bridge.begin_user_data_erasure(user_id).await },
                );
            kovi::tokio::time::timeout(StdDuration::from_secs(1), async {
                while !bridge.is_user_blocked(user_id) {
                    kovi::tokio::task::yield_now().await;
                }
            })
            .await
            .expect("begin task should close the synchronous ingress gate");
            assert!(
                kovi::tokio::time::timeout(StdDuration::from_millis(20), &mut begin)
                    .await
                    .is_err(),
                "begin must wait until the prior side effect has drained"
            );

            port.release.notify_one();
            assert!(matches!(
                dispatch.await.expect("dispatch task"),
                Ok(Some(ActionResult::Executed { .. }))
            ));
            let erasure = begin
                .await
                .expect("begin task")
                .expect("barrier should acknowledge");
            let blocked_action = ProposedAction::send_message(
                conversation_id,
                MessageContent::text("during erasure"),
            )
            .expect("valid action");
            assert!(
                bridge
                    .dispatch_action(user_id, blocked_action)
                    .await
                    .is_ok_and(|result| result.is_none())
            );
            assert_eq!(port.calls.load(Ordering::SeqCst), 1);

            erasure.finish().await.expect("barrier should resume");
            assert!(!bridge.is_user_blocked(user_id));
        });
    }

    #[test]
    fn ingress_route_tracker_is_bounded_and_keeps_only_direct_conversations() {
        let first_person = PersonId::new();
        let second_person = PersonId::new();
        let first_conversation = ConversationId::new();
        let second_conversation = ConversationId::new();
        let mut tracker = IngressRouteTracker::new(1, 1);
        tracker.record(1, first_person, Some(first_conversation));
        tracker.record(1, first_person, Some(second_conversation));
        let tracked = tracker.get(1).expect("first user should remain tracked");
        assert_eq!(tracked.person_id, Some(first_person));
        assert_eq!(
            tracked
                .direct_conversation_ids
                .into_iter()
                .collect::<Vec<_>>(),
            vec![second_conversation]
        );

        tracker.record(2, second_person, None);
        assert_eq!(tracker.len(), 1);
        assert!(tracker.get(1).is_none());
        assert_eq!(
            tracker.get(2).and_then(|routes| routes.person_id),
            Some(second_person)
        );
    }

    #[test]
    fn erasure_alias_blocks_are_atomic_and_resumed_together() {
        let mut local = HashSet::from([456]);
        let shared = StdMutex::new(HashSet::from([456]));
        block_user_aliases(456, &[456, 789, 999], &mut local, &shared)
            .expect("all aliases should fit the bounded gate");
        assert_eq!(local, HashSet::from([456, 789, 999]));
        assert_eq!(
            *shared.lock().expect("shared block state"),
            HashSet::from([456, 789, 999])
        );

        unblock_users(&mut local, &shared, &[456, 789, 999]);
        assert!(local.is_empty());
        assert!(shared.lock().expect("shared block state").is_empty());
    }

    #[test]
    fn erasure_alias_conflict_fails_without_partially_blocking_new_aliases() {
        let mut local = HashSet::from([456, 789]);
        let shared = StdMutex::new(HashSet::from([456, 789]));
        assert!(block_user_aliases(456, &[456, 789, 999], &mut local, &shared).is_err());
        assert_eq!(local, HashSet::from([456, 789]));
        assert_eq!(
            *shared.lock().expect("shared block state"),
            HashSet::from([456, 789])
        );
    }

    #[test]
    fn alias_handler_barrier_drains_an_active_legacy_handler() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                person_id: PersonId::new(),
                conversation_id: ConversationId::new(),
                stored_kind: ConversationKind::Direct,
            });
            let bridge = CoreBridge::start(store);
            let active = bridge
                .capture_private_handler(789)
                .expect("alias handler token")
                .enter()
                .await
                .expect("alias handler permit");
            let gates = Arc::clone(&bridge.private_handler_gates);
            let mut draining = kovi::tokio::spawn(async move {
                acquire_alias_handler_barriers(456, &[456, 789], &gates).await
            });
            assert!(
                kovi::tokio::time::timeout(StdDuration::from_millis(20), &mut draining)
                    .await
                    .is_err(),
                "alias write permit must wait for the old handler"
            );
            assert!(bridge.is_user_blocked(789));

            drop(active);
            let permits = draining
                .await
                .expect("alias drain task")
                .expect("alias barriers");
            assert_eq!(permits.len(), 1);
            drop(permits);
            assert!(!bridge.is_user_blocked(789));
        });
    }

    #[test]
    fn conversation_only_erasure_uses_an_internal_runtime_person_scope() {
        let conversation_id = ConversationId::new();
        let targets = merge_data_erasure_targets(
            456,
            crate::yunxi::identity_store::QqPersonDomainTargets {
                person_id: None,
                qq_user_ids: vec![456],
                direct_conversation_ids: vec![conversation_id],
            },
            Default::default(),
        )
        .expect("legacy orphaned direct conversation must remain erasable");

        assert_eq!(targets.canonical_person_id, None);
        assert_eq!(targets.direct_conversation_ids, vec![conversation_id]);
        assert_ne!(
            targets.runtime_barrier_person_id.into_uuid(),
            uuid::Uuid::nil()
        );
    }

    #[test]
    fn idle_tick_is_global_low_priority() {
        let event = idle_tick_event(Utc::now());
        assert_eq!(event.scope(), yunxi_core::EventScope::Global);
        assert_eq!(event.priority(), EventPriority::Low);
        assert!(matches!(event.kind(), yunxi_core::WorldEventKind::IdleTick));
        assert!(event.validate(8).is_ok());
    }

    #[test]
    fn only_required_tool_follow_ups_count_as_follow_up_turns() {
        use super::tool_follow_up_operation;

        let tool_event = |requires_follow_up: bool| {
            WorldEvent::new(
                Utc::now(),
                yunxi_core::EventScope::Global,
                EventPriority::High,
                yunxi_core::WorldEventKind::ToolFailed(yunxi_core::ToolFailedEvent {
                    operation: "call.start".to_string(),
                    error_category: "tool_execution_failed".to_string(),
                    detail: "no receipt".to_string(),
                    requires_follow_up,
                }),
            )
        };

        assert_eq!(
            tool_follow_up_operation(&tool_event(true)),
            Some("call.start"),
            "Core 明确要求跟进的结果是一条独立的必办回合"
        );
        assert_eq!(
            tool_follow_up_operation(&tool_event(false)),
            None,
            "普通工具结果是在同一轮里回灌给模型的，不构成独立回合"
        );
        assert_eq!(
            tool_follow_up_operation(&super::idle_tick_event(Utc::now())),
            None,
            "与工具无关的事件不该被当成跟进轮"
        );
    }

    #[test]
    fn action_results_become_scoped_core_events() {
        let conversation_id = ConversationId::new();
        let action = ProposedAction::send_message(conversation_id, MessageContent::text("hello"))
            .expect("action should validate");
        let result = ActionResult::Executed {
            receipt: yunxi_core::ActionReceipt {
                action_id: action.action_id(),
                idempotency_key: action.idempotency_key().map(ToOwned::to_owned),
                admitted_at: Utc::now(),
            },
            outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered {
                external_reference: Some("qq-message:42".to_owned()),
                message_id: None,
                conversation_id: Some(conversation_id),
            }),
        };
        let event = action_result_event(&action, &result, Utc::now()).expect("event");
        assert_eq!(
            event.scope(),
            yunxi_core::EventScope::Conversation { conversation_id }
        );
        assert_eq!(event.priority(), EventPriority::High);
        assert!(matches!(
            event.kind(),
            yunxi_core::WorldEventKind::ActionSucceeded(payload)
                if action
                    .idempotency_key()
                    .is_some_and(|key| payload.idempotency_key == key)
        ));
        assert!(event.validate(8).is_ok());
    }

    #[test]
    fn rejected_action_result_preserves_person_scope_and_reason() {
        let person_id = PersonId::new();
        let action = ProposedAction::reach_out(
            person_id,
            MessageContent::text("hello"),
            yunxi_core::ProactiveMotive::CheckIn,
        )
        .expect("action should validate");
        let result = ActionResult::Rejected(ActionRejection::TargetUnavailable {
            action_id: action.action_id(),
            person_id,
        });
        let event = action_result_event(&action, &result, Utc::now()).expect("event");
        assert_eq!(event.scope(), yunxi_core::EventScope::Person { person_id });
        assert!(matches!(
            event.kind(),
            yunxi_core::WorldEventKind::ActionRejected(payload)
                if payload.reason.contains("no delivery route")
        ));
        assert!(event.validate(8).is_ok());
    }

    #[test]
    fn direct_and_addressed_messages_use_reliable_priority() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            for (address, addressed, expected_priority) in [
                (
                    ConversationAddress::Direct {
                        self_id: 111,
                        peer_user_id: 456,
                    },
                    false,
                    EventPriority::High,
                ),
                (
                    ConversationAddress::Group { group_id: 123 },
                    true,
                    EventPriority::High,
                ),
                (
                    ConversationAddress::Group { group_id: 123 },
                    false,
                    EventPriority::Normal,
                ),
            ] {
                let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                    person_id: PersonId::new(),
                    conversation_id: ConversationId::new(),
                    stored_kind: address.kind(),
                });
                let (handle, mut runtime) =
                    yunxi_core::CognitiveRuntime::new(RuntimeConfig::default())
                        .expect("valid runtime");
                resolve_and_submit(
                    &inbound(address, addressed),
                    store.as_ref(),
                    &handle,
                    &mut MessageReferenceCache::new(4),
                )
                .await
                .expect("fake mappings should resolve");
                let ProcessingOutcome::Observed(observation) = runtime
                    .process_next()
                    .await
                    .expect("submitted event should be processed")
                else {
                    panic!("event should be observed");
                };
                assert_eq!(observation.priority, expected_priority);
            }
        });
    }

    #[test]
    fn sampled_ambient_group_messages_use_reliable_priority() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let address = ConversationAddress::Group { group_id: 123 };
            let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                person_id: PersonId::new(),
                conversation_id: ConversationId::new(),
                stored_kind: ConversationKind::Group,
            });
            let (handle, mut runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
            let mut message = inbound(address, false);
            message.planner_attention_requested = true;
            resolve_and_submit(
                &message,
                store.as_ref(),
                &handle,
                &mut MessageReferenceCache::new(4),
            )
            .await
            .expect("fake mappings should resolve");
            let ProcessingOutcome::Observed(observation) = runtime
                .process_next()
                .await
                .expect("submitted event should be processed")
            else {
                panic!("event should be observed");
            };
            assert_eq!(observation.priority, EventPriority::High);
            assert_eq!(
                observation.attention.disposition,
                AttentionDisposition::Attend
            );
        });
    }

    #[test]
    fn fake_store_preserves_direct_and_group_attention() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            for (address, kind, addressed, expected) in [
                (
                    ConversationAddress::Group { group_id: 123 },
                    ConversationKind::Group,
                    false,
                    AttentionDisposition::ObserveOnly,
                ),
                (
                    ConversationAddress::Group { group_id: 123 },
                    ConversationKind::Group,
                    true,
                    AttentionDisposition::MustHandle,
                ),
                (
                    ConversationAddress::Direct {
                        self_id: 111,
                        peer_user_id: 456,
                    },
                    ConversationKind::Direct,
                    true,
                    AttentionDisposition::MustHandle,
                ),
            ] {
                let store: Arc<dyn IdentityStore> = Arc::new(FakeIdentityStore {
                    person_id: PersonId::new(),
                    conversation_id: ConversationId::new(),
                    stored_kind: kind,
                });
                let (handle, mut runtime) =
                    yunxi_core::CognitiveRuntime::new(RuntimeConfig::default())
                        .expect("valid runtime");
                resolve_and_submit(
                    &inbound(address, addressed),
                    store.as_ref(),
                    &handle,
                    &mut MessageReferenceCache::new(4),
                )
                .await
                .expect("fake mappings should resolve");
                let ProcessingOutcome::Observed(observation) = runtime
                    .process_next()
                    .await
                    .expect("submitted event should be processed")
                else {
                    panic!("event should be observed");
                };
                assert_eq!(observation.attention.disposition, expected);
            }
        });
    }

    #[test]
    fn conversation_kind_mismatch_is_dropped_before_core_submission() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let store = FakeIdentityStore {
                person_id: PersonId::new(),
                conversation_id: ConversationId::new(),
                stored_kind: ConversationKind::Direct,
            };
            let (handle, _runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let error = resolve_and_submit(
                &inbound(ConversationAddress::Group { group_id: 123 }, true),
                &store,
                &handle,
                &mut MessageReferenceCache::new(4),
            )
            .await
            .expect_err("kind mismatch must be rejected");
            assert!(error.to_string().contains("kind mismatch"));
        });
    }

    #[test]
    fn identity_store_failure_does_not_submit_or_cache_an_event() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let (handle, _runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let mut references = MessageReferenceCache::new(4);
            let error = resolve_and_submit(
                &inbound(
                    ConversationAddress::Direct {
                        self_id: 111,
                        peer_user_id: 456,
                    },
                    true,
                ),
                &FailingIdentityStore,
                &handle,
                &mut references,
            )
            .await
            .expect_err("storage failure should be returned");
            assert!(
                error
                    .chain()
                    .any(|cause| cause.to_string().contains("identity lookup unavailable"))
            );
            assert_eq!(references.len(), 0);
        });
    }

    #[test]
    fn duplicate_external_message_ids_are_not_submitted_twice() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            let store = FakeIdentityStore {
                person_id: PersonId::new(),
                conversation_id: ConversationId::new(),
                stored_kind: ConversationKind::Group,
            };
            let (handle, mut runtime) =
                yunxi_core::CognitiveRuntime::new(RuntimeConfig::default()).expect("valid runtime");
            let message = inbound(ConversationAddress::Group { group_id: 123 }, false);
            let mut references = MessageReferenceCache::new(4);
            resolve_and_submit(&message, &store, &handle, &mut references)
                .await
                .expect("first message should resolve");
            resolve_and_submit(&message, &store, &handle, &mut references)
                .await
                .expect("duplicate should be ignored");
            assert_eq!(references.len(), 1);
            assert!(matches!(
                runtime.process_next().await,
                Some(ProcessingOutcome::Observed(_))
            ));
        });
    }

    #[test]
    fn onebot_media_segments_normalize_to_opaque_core_attachments() {
        let message = Message::from(vec![
            Segment::new(
                "image",
                json!({"file_unique": "image-hash", "file_id": "image-id", "url": "https://image"}),
            ),
            Segment::new("record", json!({"file": "voice.amr"})),
            Segment::new("audio", json!({"file_id": "voice-id"})),
            Segment::new("video", json!({"url": "https://video"})),
            Segment::new("file", json!({"file": "document.pdf"})),
            Segment::new("image", json!({"url": "   "})),
            Segment::new("text", json!({"text": "not an attachment"})),
            Segment::new("image", json!({"file_id": 1234})),
        ]);

        let attachments = normalize_attachments(&message);
        assert_eq!(attachments.len(), 5);
        assert_eq!(attachments[0].kind(), AttachmentKind::Image);
        assert_eq!(attachments[0].reference(), "image-hash");
        assert_eq!(attachments[1].kind(), AttachmentKind::Audio);
        assert_eq!(attachments[1].reference(), "voice.amr");
        assert_eq!(attachments[2].kind(), AttachmentKind::Audio);
        assert_eq!(attachments[2].reference(), "voice-id");
        assert_eq!(attachments[3].kind(), AttachmentKind::Video);
        assert_eq!(attachments[3].reference(), "https://video");
        assert_eq!(attachments[4].kind(), AttachmentKind::File);
        assert_eq!(attachments[4].reference(), "document.pdf");
    }

    #[test]
    fn onebot_attachment_normalization_is_bounded_and_drops_oversized_references() {
        let message = Message::from(
            (0..20)
                .map(|index| Segment::new("image", json!({"file_id": format!("asset-{index}")})))
                .collect::<Vec<_>>(),
        );
        let attachments = normalize_attachments(&message);
        assert_eq!(attachments.len(), 16);
        assert_eq!(
            attachments.first().map(|item| item.reference()),
            Some("asset-0")
        );
        assert_eq!(
            attachments.last().map(|item| item.reference()),
            Some("asset-15")
        );

        let oversized = Message::from(vec![Segment::new(
            "file",
            json!({"file_id": "x".repeat(5_000)}),
        )]);
        assert!(
            normalize_attachments(&oversized).is_empty(),
            "references outside Core bounds must not enter the event"
        );
    }
}
