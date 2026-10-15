//! Persistent, platform-neutral conversation lifecycle state.
//!
//! This is deliberately separate from message transport. A host reports
//! normalized inbound/outbound events and asks the lifecycle whether an idle
//! autonomous turn is due. QQ, WeChat, and non-chat hosts can therefore share
//! the same continuation semantics.

use crate::{ConversationId, ConversationKind, ConversationTurnDirective, PersonId};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use thiserror::Error;

pub const MAX_LIFECYCLE_PARTICIPANTS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationPhase {
    New,
    Active,
    Waiting,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutonomyPolicy {
    pub direct_idle: Duration,
    pub group_idle: Duration,
    pub direct_cooldown: Duration,
    pub group_cooldown: Duration,
    /// Hard ceiling on consecutive autonomous continuation turns after one
    /// inbound turn. A new inbound resets the counter, so this bounds a single
    /// "alive" burst without disabling future initiative after the user talks
    /// again. Prevents a model tuned to feel alive from spinning indefinitely.
    /// Direct chat uses this; group follow-ups use
    /// [`Self::group_max_autonomous_turns`].
    pub max_autonomous_turns: u64,
    /// Group follow-up ceiling after she has already replied. `0` means she
    /// does not continue her own turn in a group. Ambient openings from a new
    /// burst of group activity are gated separately and still allowed.
    pub group_max_autonomous_turns: u64,
}

impl Default for AutonomyPolicy {
    fn default() -> Self {
        Self {
            // Direct chat should feel live while still giving the user a
            // chance to answer before a new autonomous turn is considered.
            direct_idle: Duration::seconds(5),
            group_idle: Duration::seconds(45),
            direct_cooldown: Duration::seconds(3),
            group_cooldown: Duration::seconds(15),
            // A single inbound may inspire at most this many follow-up turns
            // before the conversation rests until the user speaks again.
            max_autonomous_turns: 6,
            // Core unit tests keep group follow-ups available via Default.
            // Production host maps `[proactive] autonomous_conversation_group_max_turns`
            // (default 0) onto this field.
            group_max_autonomous_turns: 6,
        }
    }
}

impl AutonomyPolicy {
    pub fn validate(self) -> Result<Self, ConversationLifecycleError> {
        if [
            self.direct_idle,
            self.group_idle,
            self.direct_cooldown,
            self.group_cooldown,
        ]
        .iter()
        .any(|duration| *duration <= Duration::zero())
        {
            return Err(ConversationLifecycleError::InvalidPolicy);
        }
        if self.max_autonomous_turns == 0 {
            return Err(ConversationLifecycleError::InvalidPolicy);
        }
        Ok(self)
    }

    /// Follow-up turns after she has already spoken. Groups may be `0`.
    #[must_use]
    pub fn max_follow_up_turns(self, kind: ConversationKind) -> u64 {
        match kind {
            ConversationKind::Group => self.group_max_autonomous_turns,
            ConversationKind::Direct | ConversationKind::System => self.max_autonomous_turns,
        }
    }

    fn idle_for(self, kind: ConversationKind) -> Option<Duration> {
        match kind {
            ConversationKind::Direct => Some(self.direct_idle),
            ConversationKind::Group => Some(self.group_idle),
            ConversationKind::System => None,
        }
    }

    fn cooldown_for(self, kind: ConversationKind) -> Option<Duration> {
        match kind {
            ConversationKind::Direct => Some(self.direct_cooldown),
            ConversationKind::Group => Some(self.group_cooldown),
            ConversationKind::System => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConversationLifecycleError {
    #[error("conversation kind conflicts with existing lifecycle state")]
    ConversationKindMismatch,
    #[error("autonomy policy durations must be positive")]
    InvalidPolicy,
    #[error("conversation lifecycle version counter is exhausted")]
    VersionExhausted,
}

/// Serializable conversation state shared by every host adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationLifecycle {
    conversation_id: ConversationId,
    kind: ConversationKind,
    phase: ConversationPhase,
    current_topic: Option<String>,
    active_people: VecDeque<PersonId>,
    last_inbound_at: Option<DateTime<Utc>>,
    last_outbound_at: Option<DateTime<Utc>>,
    last_autonomous_at: Option<DateTime<Utc>>,
    directive: ConversationTurnDirective,
    continuation_decided: bool,
    next_wake_at: Option<DateTime<Utc>>,
    in_flight: bool,
    autonomous_turns: u64,
    /// 这一波群聊动静是否已经给过她一次自主开口的机会。
    ///
    /// 单独一个字段而不是复用 `autonomous_turns`：那个计数器记的是"她说过几句"，
    /// 而这里要记的是"**这一波还没回复过的群聊动静**有没有被用过"。混用会让
    /// "沉默的那一次自主回合"既不计数也不落账，于是每来一条群消息就又能开一次口
    /// ——那正是"每句都接"。
    ///
    /// 它由三处影响，且**只有第一处是真正决定行为的**：
    /// 1. `observe_ambient_group` 在**隔够 [`Self::AMBIENT_BURST_GAP`]** 的新一波上
    ///    清掉它——这是节流的粒度所在："一波"而不是"一条"，也不是"永久"；
    /// 2. `finish_autonomous_claim` 在评估完一轮时置位（无论她说没说话）；
    /// 3. `record_outbound` / `observe_inbound` 也清它，但那两处各自都会把状态推到
    ///    `autonomous_due` 的另一条分支上，所以对读这个旗标的那条路是冗余的。
    ///
    /// 序列化兼容：这个结构体带 `deny_unknown_fields`，新增字段若不给 `default`，
    /// 没有这个键的旧快照反序列化时会直接失败；而"键缺席"的正确语义正是"还没用过"。
    #[serde(default)]
    ambient_opening_spent: bool,
    /// **最近一条入站是不是"旁听"来的**（群聊里别人互相说话，不是在叫她）。
    ///
    /// 为什么要单独记：自主开口的由头是"**群里有动静**"，不是"有人跟她说话"。
    /// 被点名那条走的是正常的请求/回复路径，由表达闸门与投递各自处理；如果它也把
    /// 自主开口那一支点亮，同一个回合就会同时有两条路可走——被点名的问题刚答完，
    /// 过一会儿她又能以"群里很热闹"为理由自己起一轮。
    ///
    /// 2026-10-01 修 BUG 时第一版就是漏了这个区分，被
    /// `group_activity_cancels_pending_claim_and_preserves_members` 当场抓住：
    /// 一条被点名的入站之后，`autonomous_due` 在短短 2 秒后（测试把 idle 调成 1 秒）
    /// 就变成了 `true`。
    ///
    /// 序列化兼容同 `ambient_opening_spent`：缺席即"最近这条不是旁听来的"（保守，
    /// 不会因此凭空多给一次开口）。
    #[serde(default)]
    last_inbound_was_ambient: bool,
    version: u64,
}

impl ConversationLifecycle {
    pub fn new(
        conversation_id: ConversationId,
        kind: ConversationKind,
    ) -> Result<Self, ConversationLifecycleError> {
        Self {
            conversation_id,
            kind,
            phase: ConversationPhase::New,
            current_topic: None,
            active_people: VecDeque::new(),
            last_inbound_at: None,
            last_outbound_at: None,
            last_autonomous_at: None,
            directive: ConversationTurnDirective::Wait,
            continuation_decided: false,
            next_wake_at: None,
            in_flight: false,
            autonomous_turns: 0,
            ambient_opening_spent: false,
            last_inbound_was_ambient: false,
            version: 0,
        }
        .with_validated_policy(AutonomyPolicy::default())
    }

    fn with_validated_policy(
        self,
        policy: AutonomyPolicy,
    ) -> Result<Self, ConversationLifecycleError> {
        policy.validate().map(|_| self)
    }

    #[must_use]
    pub const fn conversation_id(&self) -> ConversationId {
        self.conversation_id
    }

    #[must_use]
    pub const fn kind(&self) -> ConversationKind {
        self.kind
    }

    #[must_use]
    pub const fn phase(&self) -> ConversationPhase {
        self.phase
    }

    #[must_use]
    pub fn current_topic(&self) -> Option<&str> {
        self.current_topic.as_deref()
    }

    #[must_use]
    pub fn active_people(&self) -> impl ExactSizeIterator<Item = PersonId> + '_ {
        self.active_people.iter().copied()
    }

    #[must_use]
    pub const fn last_inbound_at(&self) -> Option<DateTime<Utc>> {
        self.last_inbound_at
    }

    #[must_use]
    pub const fn last_outbound_at(&self) -> Option<DateTime<Utc>> {
        self.last_outbound_at
    }

    #[must_use]
    pub const fn last_autonomous_at(&self) -> Option<DateTime<Utc>> {
        self.last_autonomous_at
    }

    #[must_use]
    pub const fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    #[must_use]
    pub const fn directive(&self) -> ConversationTurnDirective {
        self.directive
    }

    #[must_use]
    pub const fn next_wake_at(&self) -> Option<DateTime<Utc>> {
        self.next_wake_at
    }

    #[must_use]
    pub const fn autonomous_turns(&self) -> u64 {
        self.autonomous_turns
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    pub fn set_topic(
        &mut self,
        topic: impl Into<String>,
    ) -> Result<(), ConversationLifecycleError> {
        self.current_topic = Some(topic.into());
        self.bump_version()
    }

    /// Record a participant-aware inbound turn. Any new inbound activity
    /// supersedes a pending autonomous continuation and reopens the session.
    pub fn observe_inbound(
        &mut self,
        kind: ConversationKind,
        person_id: PersonId,
        occurred_at: DateTime<Utc>,
    ) -> Result<(), ConversationLifecycleError> {
        if self.kind != kind {
            return Err(ConversationLifecycleError::ConversationKindMismatch);
        }
        push_person(&mut self.active_people, person_id);
        self.last_inbound_at = Some(
            self.last_inbound_at
                .map_or(occurred_at, |current| current.max(occurred_at)),
        );
        self.phase = ConversationPhase::Active;
        self.directive = ConversationTurnDirective::Wait;
        self.continuation_decided = false;
        self.next_wake_at = None;
        self.in_flight = false;
        self.autonomous_turns = 0;
        // 这条是**冲她来的**（点名/引用/私聊），不是群里的旁听动静。
        self.last_inbound_was_ambient = false;
        // 有人重新点名她 = 新的一波对话开始，允许再给一次自主开口的机会。
        // 这一行必须在生产使用的 participant-aware 入口上：宿主总能解析发送者，
        // 不会走 conversation-only 的兼容变体。
        self.ambient_opening_spent = false;
        self.bump_version()
    }

    /// Variant for hosts that only know the conversation-level activity at
    /// the autonomy boundary. Participant identity can be supplied later by
    /// the normalized message event without changing lifecycle semantics.
    pub fn observe_inbound_activity(
        &mut self,
        kind: ConversationKind,
        occurred_at: DateTime<Utc>,
    ) -> Result<(), ConversationLifecycleError> {
        if self.kind != kind {
            return Err(ConversationLifecycleError::ConversationKindMismatch);
        }
        self.last_inbound_at = Some(
            self.last_inbound_at
                .map_or(occurred_at, |current| current.max(occurred_at)),
        );
        self.phase = ConversationPhase::Active;
        self.directive = ConversationTurnDirective::Wait;
        self.continuation_decided = false;
        self.next_wake_at = None;
        self.in_flight = false;
        self.autonomous_turns = 0;
        // 这里只知道会话有动静，不知道发送者是不是点名她；
        // 需要 participant-aware 的 `observe_inbound` 才能重置自主开口旗标。
        self.last_inbound_was_ambient = false;
        self.bump_version()
    }

    /// 安静多久之后来的群消息算**新的一波**动静。
    ///
    /// 口径：它必须 ≥ `group_idle`（否则新一波还没到安静窗口就又续上了，等于没换波），
    /// 取两倍 idle 留出余量——一波聊完、冷下来、再起一波，是群聊里最常见的形状。
    /// 这个值不进配置：它只决定"节流的粒度"，不影响"她该不该说话"，改动它不需要
    /// 重新校准判据表。
    const AMBIENT_BURST_GAP: Duration = Duration::seconds(90);

    /// Cancel a pending autonomous continuation without treating this as a
    /// fresh inbound. Used when a quiet commitment has to stop a Continue
    /// chain that is already scheduled.
    pub fn cancel_pending_continuation(&mut self) -> Result<(), ConversationLifecycleError> {
        self.directive = ConversationTurnDirective::Wait;
        self.continuation_decided = false;
        self.next_wake_at = None;
        self.bump_version()
    }

    /// Ambient group traffic updates activity while leaving the session
    /// dormant. It cancels a stale continuation without creating one.
    ///
    /// **节流的粒度是一波动静，不是一条消息，也不是永久。** 离上一条群消息超过
    /// [`Self::AMBIENT_BURST_GAP`] 才算新的一波，那时重新给一次自主评估的机会；
    /// 同一波里的后续消息不会重开（否则每条群消息都变 due，线上就是"每句都接"）。
    ///
    /// 这里**不**在每条消息上重置 [`Self::ambient_opening_spent`]，正是为了让
    /// "一波最多一次"成立；而真正的新一波由下面的时间判据负责。
    pub fn observe_ambient_group(
        &mut self,
        occurred_at: DateTime<Utc>,
    ) -> Result<(), ConversationLifecycleError> {
        if self.kind != ConversationKind::Group {
            return Ok(());
        }
        if self.last_inbound_at.is_some_and(|last| occurred_at <= last) {
            return Ok(());
        }
        // 隔得够久 = 上一波已经结束，这一条是新的开始：重新给一次机会。
        let starts_new_burst = self
            .last_inbound_at
            .is_none_or(|last| occurred_at.signed_duration_since(last) >= Self::AMBIENT_BURST_GAP);
        self.last_inbound_at = Some(occurred_at);
        self.phase = ConversationPhase::Active;
        self.directive = ConversationTurnDirective::Wait;
        self.continuation_decided = false;
        self.next_wake_at = None;
        self.in_flight = false;
        self.autonomous_turns = 0;
        // 这是**旁听动静**：自主开口的由头正是它（而不是"有人跟她说话"）。
        self.last_inbound_was_ambient = true;
        if starts_new_burst {
            self.ambient_opening_spent = false;
        }
        self.bump_version()
    }

    /// Record a delivered or prepared model turn and its semantic lifecycle
    /// decision. No message-count budget is consulted here.
    pub fn record_outbound(
        &mut self,
        occurred_at: DateTime<Utc>,
        directive: Option<ConversationTurnDirective>,
        policy: AutonomyPolicy,
    ) -> Result<(), ConversationLifecycleError> {
        policy.validate()?;
        self.last_outbound_at = Some(
            self.last_outbound_at
                .map_or(occurred_at, |current| current.max(occurred_at)),
        );
        self.in_flight = false;
        // **这里不再清 `ambient_opening_spent`。**
        //
        // 2026-10-01 实测：把那一行整行删掉，**836 条用例一条都不红**——可构造的
        // 流程里它早被 `observe_inbound` 清过了（她可见地回话之前，那条入站必然先
        // 经过 `observe_inbound`）。留一行任何用例都区分不出来的代码，只会让下一个
        // 人以为它在起作用。
        //
        // 于是旗标的不变式收敛成一句：**由自主评估置位（`finish_autonomous_claim`），
        // 只由"新的一波"（`observe_ambient_group` 的 burst 窗口）或"有人重新点名她"
        // （`observe_inbound`）清除。** 她自己的产出不是这两者之一。
        //
        // 注意自主回合**不走这里**（`bridge.rs` 用 `if !autonomous_tick` 分流），
        // 它的置位在 `finish_autonomous_claim` 里。
        // A missing directive is a decision, not an undecided state: the model
        // answered without asking to continue, so the session waits for the
        // human instead of re-firing after the idle window. Only an explicit
        // `Continue` may schedule another autonomous turn.
        self.apply_directive(
            occurred_at,
            directive.unwrap_or(ConversationTurnDirective::Wait),
            policy,
        )?;
        Ok(())
    }

    /// Atomically claim an eligible autonomous turn. A caller must release or
    /// finish the claim even when the host cannot enqueue the event.
    pub fn claim_autonomous(
        &mut self,
        now: DateTime<Utc>,
        policy: AutonomyPolicy,
    ) -> Result<bool, ConversationLifecycleError> {
        let due = self.autonomous_due(now, policy)?;
        if due {
            self.in_flight = true;
            self.bump_version()?;
        }
        Ok(due)
    }

    /// Claim a host-mediated wake without requiring the ordinary idle or
    /// continuation deadline. A wake is still bounded by the same lifecycle
    /// invariants as a normal autonomous turn: the conversation must have a
    /// real inbound context, must not be a System conversation, and must not
    /// have exhausted its autonomous-turn cap.
    pub fn claim_autonomous_for_wake(
        &mut self,
        _now: DateTime<Utc>,
        policy: AutonomyPolicy,
    ) -> Result<bool, ConversationLifecycleError> {
        policy.validate()?;
        if self.in_flight
            || self.kind == ConversationKind::System
            || self.last_inbound_at.is_none()
            || self.follow_up_cap_reached(policy)
        {
            return Ok(false);
        }
        self.in_flight = true;
        self.bump_version()?;
        Ok(true)
    }

    fn follow_up_cap_reached(&self, policy: AutonomyPolicy) -> bool {
        let cap = policy.max_follow_up_turns(self.kind);
        if self.kind == ConversationKind::Group {
            let Some(last_inbound) = self.last_inbound_at else {
                return true;
            };
            let follow_up = self
                .last_outbound_at
                .is_some_and(|outbound| outbound >= last_inbound);
            if !follow_up {
                return false;
            }
        }
        self.autonomous_turns >= cap
    }

    /// Check whether an autonomous turn is eligible without mutating state.
    /// Hosts use this to choose a candidate; `claim_autonomous` performs the
    /// atomic state transition after the candidate has been selected.
    pub fn autonomous_due(
        &self,
        now: DateTime<Utc>,
        policy: AutonomyPolicy,
    ) -> Result<bool, ConversationLifecycleError> {
        policy.validate()?;
        if self.in_flight || self.kind == ConversationKind::System {
            return Ok(false);
        }
        let Some(last_inbound) = self.last_inbound_at else {
            return Ok(false);
        };
        // **一波群聊动静最多换来一次自主评估。**
        //
        // 判据是"**这一波**有没有被用过"，不是"她以前说没说过话"。两处要一起看：
        //
        // 1. `ambient_opening_spent` 由 `finish_autonomous_claim` 置位（评估过一次），
        //    由 `observe_ambient_group` 在**新的一波**上、或 `observe_inbound`
        //    在**有人重新点名她**时清掉；
        // 2. 这一支只在"**她上次开口之后群里又有新动静**"（`last_outbound < last_inbound`）
        //    或"她还没开口过"（`last_outbound` 为空）时才可能为真。
        //
        // 2026-10-01 review 修掉的缺陷：上一版把这一支挂在
        // `last_outbound_at.is_none()` 上，于是她一旦开过口，`last_outbound_at`
        // 永久有值、这一支再也走不到，`ambient_opening_spent` 与 burst 窗口**一起
        // 失效**——那个群从此只能靠点名说话，正好退回"一问一答"。
        //
        // 反过来也要挡住（第一版修法就在这里踩了）：她**刚被点名并回完话**时
        // （`last_inbound` 是被点名那条、`last_outbound` 是她的回复，即
        // `last_outbound >= last_inbound`），群里并没有新动静，不能因为"安静够久了"
        // 就自己再起一轮——那正是
        // `missing_outbound_directive_pauses_group_until_human_speaks` 守的契约。
        //
        // `autonomous_turns` 那一项在这条路上**目前恒为真**：`last_inbound_was_ambient`
        // 要求刚跑过 `observe_ambient_group`，而它会把计数器清零。留着它是**有意**的
        // 兜底——哪天那处清零被改掉，这一项就会立刻变成真正的上限，而不是让"一次
        // 想接话的高潮"失去约束。真正在这条路上起作用的节流是 `ambient_opening_spent`
        // （一波一次）与宿主那本 `reply_rate_limit`。
        let ambient_group_opening = self.kind == ConversationKind::Group
            && self.last_inbound_was_ambient
            && !self.ambient_opening_spent
            && policy
                .idle_for(self.kind)
                .is_some_and(|idle| now.signed_duration_since(last_inbound) >= idle);
        let Some(last_outbound) = self.last_outbound_at else {
            return Ok(ambient_group_opening);
        };
        if last_outbound < last_inbound {
            return Ok(ambient_group_opening);
        }
        if self.follow_up_cap_reached(policy) {
            // The burst ceiling is reached; rest until a fresh inbound resets
            // the chain counter instead of letting one message spin forever.
            return Ok(false);
        }
        Ok(if self.continuation_decided {
            self.directive == ConversationTurnDirective::Continue
                && self.next_wake_at.is_some_and(|wake| now >= wake)
        } else {
            // `System` returned above; every other kind has an idle window.
            policy
                .idle_for(self.kind)
                .is_some_and(|idle| now.signed_duration_since(last_inbound) >= idle)
        })
    }

    pub fn release_autonomous_claim(&mut self) -> Result<(), ConversationLifecycleError> {
        if self.in_flight {
            self.in_flight = false;
            self.bump_version()?;
        }
        Ok(())
    }

    pub fn finish_autonomous_claim(
        &mut self,
        occurred_at: DateTime<Utc>,
        delivered: bool,
        directive: ConversationTurnDirective,
        policy: AutonomyPolicy,
    ) -> Result<(), ConversationLifecycleError> {
        policy.validate()?;
        if !self.in_flight {
            return Ok(());
        }
        self.in_flight = false;
        self.autonomous_turns = self.autonomous_turns.saturating_add(1);
        // **这一波机会用掉了。** 无论她最后说没说、也无论她以前说没说过：自主回合
        // 已经评估过一次，同一波动静再重开就是"每条消息都想一次"。
        //
        // 上一版把这一句写成"只有从没说过话才置位"，理由是"说过话之后由
        // `last_outbound_at` 那条分支管"——而那条分支永远走不到（见 `autonomous_due`
        // 的说明），于是两个节流**一起失效**。重新给机会的是**新的一波**或
        // **有人重新点名她**，不是"她说过话"这件事本身。
        self.ambient_opening_spent = true;
        self.last_autonomous_at = Some(
            self.last_autonomous_at
                .map_or(occurred_at, |current| current.max(occurred_at)),
        );
        if delivered {
            self.last_outbound_at = Some(
                self.last_outbound_at
                    .map_or(occurred_at, |current| current.max(occurred_at)),
            );
            self.apply_directive(occurred_at, directive, policy)?;
        } else {
            self.apply_directive(occurred_at, ConversationTurnDirective::Wait, policy)?;
        }
        Ok(())
    }

    fn apply_directive(
        &mut self,
        occurred_at: DateTime<Utc>,
        directive: ConversationTurnDirective,
        policy: AutonomyPolicy,
    ) -> Result<(), ConversationLifecycleError> {
        self.directive = directive;
        self.continuation_decided = true;
        self.phase = match directive {
            ConversationTurnDirective::Continue | ConversationTurnDirective::Wait => {
                ConversationPhase::Waiting
            }
            ConversationTurnDirective::End => ConversationPhase::Ended,
        };
        // `cooldown_for` deliberately has no value for `System` (it never autonomously
        // continues), so map instead of unwrapping: `record_outbound` is public and
        // accepts a System lifecycle, and a panic there would poison the host registry.
        self.next_wake_at = match directive {
            ConversationTurnDirective::Continue => policy
                .cooldown_for(self.kind)
                .map(|cooldown| occurred_at + cooldown),
            ConversationTurnDirective::Wait | ConversationTurnDirective::End => None,
        };
        self.bump_version()
    }

    fn bump_version(&mut self) -> Result<(), ConversationLifecycleError> {
        self.version = self
            .version
            .checked_add(1)
            .ok_or(ConversationLifecycleError::VersionExhausted)?;
        Ok(())
    }
}

fn push_person(people: &mut VecDeque<PersonId>, person_id: PersonId) {
    people.retain(|candidate| *candidate != person_id);
    people.push_back(person_id);
    while people.len() > MAX_LIFECYCLE_PARTICIPANTS {
        people.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_pending_continuation_clears_a_continue_wake_without_a_new_inbound() {
        let id = ConversationId::new();
        let person = PersonId::new();
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Direct).unwrap();
        let policy = AutonomyPolicy::default();
        let start = Utc::now();
        lifecycle
            .observe_inbound(ConversationKind::Direct, person, start)
            .unwrap();
        lifecycle
            .record_outbound(start, Some(ConversationTurnDirective::Continue), policy)
            .unwrap();
        assert_eq!(lifecycle.directive(), ConversationTurnDirective::Continue);
        assert!(lifecycle.next_wake_at().is_some());
        lifecycle.cancel_pending_continuation().unwrap();
        assert_eq!(lifecycle.directive(), ConversationTurnDirective::Wait);
        assert!(lifecycle.next_wake_at().is_none());
    }

    #[test]
    fn continuation_is_bounded_by_the_chain_cap_and_resets_on_inbound() {
        let id = ConversationId::new();
        let person = PersonId::new();
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Direct).unwrap();
        let policy = AutonomyPolicy {
            direct_idle: Duration::seconds(1),
            direct_cooldown: Duration::seconds(1),
            max_autonomous_turns: 4,
            ..AutonomyPolicy::default()
        };
        let start = Utc::now();
        lifecycle
            .observe_inbound(ConversationKind::Direct, person, start)
            .unwrap();
        lifecycle
            .record_outbound(start, Some(ConversationTurnDirective::Continue), policy)
            .unwrap();
        // Exactly the cap may run; beyond it the chain rests until a new inbound.
        for index in 0..4u64 {
            let at = start + Duration::seconds(2 + (index as i64) * 2);
            assert!(lifecycle.claim_autonomous(at, policy).unwrap());
            lifecycle
                .finish_autonomous_claim(at, true, ConversationTurnDirective::Continue, policy)
                .unwrap();
        }
        assert_eq!(lifecycle.autonomous_turns(), 4);
        assert!(
            !lifecycle
                .claim_autonomous(start + Duration::seconds(20), policy)
                .unwrap(),
            "the chain cap must stop further autonomous turns until a fresh inbound resets it"
        );
        // A fresh inbound both cancels the pending continuation and resets the chain.
        lifecycle
            .observe_inbound(
                ConversationKind::Direct,
                person,
                start + Duration::seconds(30),
            )
            .unwrap();
        lifecycle
            .record_outbound(
                start + Duration::seconds(31),
                Some(ConversationTurnDirective::Continue),
                policy,
            )
            .unwrap();
        assert!(
            lifecycle
                .claim_autonomous(start + Duration::seconds(33), policy)
                .unwrap(),
            "a fresh inbound resets the chain cap"
        );
    }

    /// **节流盯的是一波动静，不是一条消息。**
    ///
    /// 上一条用例证明"一波群聊动静能换来一次自主开口"。这一条把节流的边界钉死：
    /// 她评估过一轮（没说）之后，**同一波动静里的后续消息不会重新把它变成 due**；
    /// 而下一条**新的**群消息会。
    ///
    /// 为什么值得单独钉：这两件事在代码里只差一个 `ambient_opening_spent`，但行为上
    /// 差得远——前者是"她自己在判断要不要说"，后者是"每来一条消息就想一次"
    /// （线上表现就是每条群消息都接一句）。
    ///
    /// 这条只覆盖**沉默**那一半（`delivered = false`）。"说过话之后新一波还能不能重开"
    /// 是另一条路，曾有一个真缺陷，见 `a_new_group_burst_reopens_after_she_has_spoken`。
    #[test]
    fn an_addressed_turn_rearms_an_unanswered_group_burst() {
        let id = ConversationId::new();
        let person = PersonId::new();
        let now = Utc::now();
        let policy = AutonomyPolicy {
            group_idle: Duration::seconds(5),
            ..AutonomyPolicy::default()
        };
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Group).unwrap();
        lifecycle
            .observe_ambient_group(now - Duration::seconds(6))
            .unwrap();
        assert!(lifecycle.claim_autonomous(now, policy).unwrap());
        lifecycle
            .finish_autonomous_claim(now, false, ConversationTurnDirective::Wait, policy)
            .unwrap();

        // A participant-aware addressed message must reopen the same burst;
        // the next ambient message then remains eligible without waiting for a
        // 90-second burst boundary.
        lifecycle
            .observe_inbound(ConversationKind::Group, person, now + Duration::seconds(1))
            .unwrap();
        lifecycle
            .observe_ambient_group(now + Duration::seconds(2))
            .unwrap();
        assert!(
            lifecycle
                .autonomous_due(now + Duration::seconds(8), policy)
                .unwrap(),
            "点名应重新武装同一波群聊动静的自主开口"
        );
    }

    #[test]
    fn a_spent_group_burst_is_not_reopened_by_later_messages_in_the_same_burst() {
        let id = ConversationId::new();
        let now = Utc::now();
        let policy = AutonomyPolicy {
            group_idle: Duration::seconds(5),
            ..AutonomyPolicy::default()
        };
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Group).unwrap();
        lifecycle
            .observe_ambient_group(now - Duration::seconds(6))
            .unwrap();
        assert!(lifecycle.claim_autonomous(now, policy).unwrap());
        lifecycle
            .finish_autonomous_claim(now, false, ConversationTurnDirective::Wait, policy)
            .unwrap();
        assert!(
            !lifecycle
                .autonomous_due(now + Duration::seconds(60), policy)
                .unwrap(),
            "同一波动静评估过之后不该重开"
        );

        // **同一波里的后续消息也不该重开。** 这一格才是节流真正要挡的东西：
        // 群里每隔几秒有人说话，每条都落在一波的间隔以内，于是都不该重开。
        // 没有这一格，把 `starts_new_burst` 写成恒 `true` 也照样绿——
        // 那正是"每条消息都想一次"。
        lifecycle
            .observe_ambient_group(now + Duration::seconds(20))
            .unwrap();
        assert!(
            !lifecycle
                .autonomous_due(now + Duration::seconds(60), policy)
                .unwrap(),
            "同一波内的后续消息必须保持 settled"
        );

        // 新的一波（隔足间隔）重新给机会——节流是"一波"，不是"永久"。
        lifecycle
            .observe_ambient_group(now + Duration::seconds(120))
            .unwrap();
        assert!(
            !lifecycle
                .autonomous_due(now + Duration::seconds(121), policy)
                .unwrap(),
            "刚来的消息还没过安静窗口，不该立刻 due"
        );
        assert!(
            lifecycle
                .autonomous_due(now + Duration::seconds(130), policy)
                .unwrap(),
            "新的一波动静过了安静窗口后应当重新可判"
        );
    }

    /// **她说过话之后，新的一波群聊动静仍然能再换来一次开口。**
    ///
    /// 这条钉的是一个真实缺陷（2026-10-01 review 发现、由端到端探针定位）：
    /// 上一版把开口支路挂在 `last_outbound_at.is_none()` 上，而她一旦开口，
    /// `last_outbound_at` 就**永久有值**，那一支再也走不到；随后
    /// `last_outbound < last_inbound` 又让新动静直接返回 `false`。两个节流一起失效，
    /// 结果是：**她说第一句话的那个群，从此只能靠点名才说话**——正好退回"一问一答"。
    ///
    /// 判据必须是"**这一波**用没用过"，不是"她这一辈子说没说过话"。
    /// 同一波仍然不许重开，那是节流；新一波必须能重开，那是这个功能本身。
    #[test]
    fn a_new_group_burst_reopens_after_she_has_spoken() {
        let id = ConversationId::new();
        let now = Utc::now();
        let policy = AutonomyPolicy {
            group_idle: Duration::seconds(45),
            group_cooldown: Duration::seconds(15),
            max_autonomous_turns: 2,
            ..AutonomyPolicy::default()
        };
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Group).unwrap();

        // 第一波：她说了一句话（投递成功），模型给的是最常见的 `Wait`。
        lifecycle
            .observe_ambient_group(now - Duration::seconds(60))
            .unwrap();
        assert!(lifecycle.claim_autonomous(now, policy).unwrap());
        lifecycle
            .finish_autonomous_claim(now, true, ConversationTurnDirective::Wait, policy)
            .unwrap();
        assert!(
            !lifecycle
                .autonomous_due(now + Duration::seconds(1), policy)
                .unwrap(),
            "同一波不许重开"
        );

        // 第二波：10 分钟后再来一波**纯旁听**动静（没人点名她）。
        let later = now + Duration::minutes(10);
        lifecycle.observe_ambient_group(later).unwrap();
        assert!(
            lifecycle
                .autonomous_due(later + Duration::seconds(60), policy)
                .unwrap(),
            "她说过话，不该让这个群**永久**失去自主开口的能力——那正是被修掉的缺陷"
        );
    }

    /// **被点名的那条入站，不能给自主开口当由头。**
    ///
    /// 自主开口的由头是"群里有动静"，不是"有人跟她说话"。被点名有它自己的
    /// 请求/回复路径；如果它同时点亮开口支路，就会出现"刚答完一个问题，过一会儿
    /// 又以'群里很热闹'为理由自己起一轮"。
    ///
    /// 这条是两个字段的分工：`last_inbound_was_ambient`（这批动静是不是旁听来的）
    /// 与 `ambient_opening_spent`（这一波用没用过）。缺了前者，下面第一步就会红
    /// ——2026-10-01 修 BUG 的第一版正是漏了它，被
    /// `group_activity_cancels_pending_claim_and_preserves_members` 当场抓住。
    #[test]
    fn an_addressed_inbound_does_not_arm_the_group_opening() {
        let id = ConversationId::new();
        let person = PersonId::new();
        let now = Utc::now();
        let policy = AutonomyPolicy {
            group_idle: Duration::seconds(1),
            group_cooldown: Duration::seconds(1),
            ..AutonomyPolicy::default()
        };
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Group).unwrap();

        // 有人点名她（不是旁听动静），她没回。
        lifecycle
            .observe_inbound(ConversationKind::Group, person, now)
            .unwrap();

        // 安静窗口早就过了（测试把它调成 1 秒），但这一条**不是**旁听动静，
        // 所以不该因此获得一次自主开口。
        assert!(
            !lifecycle
                .autonomous_due(now + Duration::seconds(30), policy)
                .unwrap(),
            "被点名的入站不该被当成'群里很热闹'来给她开口由头"
        );

        // 对照：同样过了安静窗口，但换成一条**旁听**动静，就该能开口。
        lifecycle
            .observe_ambient_group(now + Duration::seconds(31))
            .unwrap();
        assert!(
            lifecycle
                .autonomous_due(now + Duration::seconds(60), policy)
                .unwrap(),
            "旁听动静才是自主开口的由头"
        );
    }

    /// 她真的说出话之后，这条会话走的是**另一条分支**（`last_outbound_at` 那条）。
    ///
    /// 值得单独钉住：两条分支的节流语义不同——"没说过话"受 `ambient_opening_spent`
    /// 约束，而"说过话"之后由 `directive` + `next_wake_at` 决定。把 `delivered` 写错成
    /// `false` 会让一次成功的开口不写 outbound，于是她永远停在第一条分支上。
    #[test]
    fn a_delivered_group_turn_moves_the_conversation_onto_the_outbound_branch() {
        let id = ConversationId::new();
        let now = Utc::now();
        let policy = AutonomyPolicy {
            group_idle: Duration::seconds(5),
            group_cooldown: Duration::seconds(5),
            ..AutonomyPolicy::default()
        };
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Group).unwrap();
        lifecycle
            .observe_ambient_group(now - Duration::seconds(6))
            .unwrap();
        assert!(lifecycle.claim_autonomous(now, policy).unwrap());
        lifecycle
            .finish_autonomous_claim(now, true, ConversationTurnDirective::Continue, policy)
            .unwrap();
        assert!(
            lifecycle.last_outbound_at().is_some(),
            "投递成功的一轮必须写 outbound——否则她永远停在'没说过话'那条分支上"
        );
        assert!(
            lifecycle
                .autonomous_due(now + Duration::seconds(6), policy)
                .unwrap(),
            "Continue + 冷却到点之后应当回到可判状态"
        );
    }

    #[test]
    fn group_follow_up_turns_can_be_zero_without_blocking_ambient_opening() {
        let id = ConversationId::new();
        let now = Utc::now();
        let policy = AutonomyPolicy {
            group_idle: Duration::seconds(5),
            group_cooldown: Duration::seconds(5),
            group_max_autonomous_turns: 0,
            ..AutonomyPolicy::default()
        };
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Group).unwrap();
        lifecycle
            .observe_ambient_group(now - Duration::seconds(6))
            .unwrap();
        assert!(
            lifecycle.autonomous_due(now, policy).unwrap(),
            "a new burst must still be allowed to open once when group follow-ups are off"
        );
        assert!(lifecycle.claim_autonomous(now, policy).unwrap());
        lifecycle
            .finish_autonomous_claim(now, true, ConversationTurnDirective::Continue, policy)
            .unwrap();
        assert!(
            !lifecycle
                .autonomous_due(now + Duration::seconds(6), policy)
                .unwrap(),
            "Continue must not schedule a group follow-up when the group cap is 0"
        );
    }

    #[test]
    fn group_activity_can_seed_one_autonomous_opening_without_prior_reply() {
        let id = ConversationId::new();
        let now = Utc::now();
        let policy = AutonomyPolicy {
            group_idle: Duration::seconds(5),
            ..AutonomyPolicy::default()
        };
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Group).unwrap();
        lifecycle
            .observe_ambient_group(now - Duration::seconds(6))
            .unwrap();

        assert!(lifecycle.autonomous_due(now, policy).unwrap());
        assert!(lifecycle.claim_autonomous(now, policy).unwrap());
        lifecycle
            .finish_autonomous_claim(now, false, ConversationTurnDirective::Wait, policy)
            .unwrap();
        assert!(
            !lifecycle
                .autonomous_due(now + Duration::seconds(30), policy)
                .unwrap()
        );
    }

    #[test]
    fn missing_outbound_directive_pauses_group_until_human_speaks() {
        let id = ConversationId::new();
        let person = PersonId::new();
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Group).unwrap();
        let policy = AutonomyPolicy {
            group_idle: Duration::seconds(5),
            group_cooldown: Duration::seconds(5),
            ..AutonomyPolicy::default()
        };
        let start = Utc::now();
        lifecycle
            .observe_inbound(ConversationKind::Group, person, start)
            .unwrap();
        lifecycle.record_outbound(start, None, policy).unwrap();
        // A normal reply without an explicit Continue must not re-fire after
        // the idle window: the model already answered, a duplicate follow-up
        // would repeat the same message with different wording.
        assert!(
            !lifecycle
                .claim_autonomous(start + Duration::seconds(60), policy)
                .unwrap()
        );
        // An explicit Continue still schedules the next turn after cooldown.
        lifecycle
            .observe_inbound(
                ConversationKind::Group,
                person,
                start + Duration::seconds(61),
            )
            .unwrap();
        lifecycle
            .record_outbound(
                start + Duration::seconds(62),
                Some(ConversationTurnDirective::Continue),
                policy,
            )
            .unwrap();
        assert!(
            lifecycle
                .claim_autonomous(start + Duration::seconds(68), policy)
                .unwrap()
        );
    }

    #[test]
    fn group_activity_cancels_pending_claim_and_preserves_members() {
        let id = ConversationId::new();
        let first = PersonId::new();
        let second = PersonId::new();
        let mut lifecycle = ConversationLifecycle::new(id, ConversationKind::Group).unwrap();
        let policy = AutonomyPolicy {
            group_idle: Duration::seconds(1),
            group_cooldown: Duration::seconds(1),
            ..AutonomyPolicy::default()
        };
        let start = Utc::now();
        lifecycle
            .observe_inbound(ConversationKind::Group, first, start)
            .unwrap();
        lifecycle
            .record_outbound(start, Some(ConversationTurnDirective::Continue), policy)
            .unwrap();
        assert!(
            lifecycle
                .claim_autonomous(start + Duration::seconds(2), policy)
                .unwrap()
        );
        lifecycle
            .observe_inbound(
                ConversationKind::Group,
                second,
                start + Duration::seconds(3),
            )
            .unwrap();
        assert!(!lifecycle.release_autonomous_claim().is_err());
        assert_eq!(
            lifecycle.active_people().collect::<Vec<_>>(),
            vec![first, second]
        );
        assert!(
            !lifecycle
                .claim_autonomous(start + Duration::seconds(5), policy)
                .unwrap()
        );
    }

    #[test]
    fn lifecycle_round_trips_without_platform_fields() {
        let lifecycle =
            ConversationLifecycle::new(ConversationId::new(), ConversationKind::Direct).unwrap();
        let encoded = serde_json::to_value(&lifecycle).unwrap();
        assert!(encoded.get("qq").is_none());
        let decoded: ConversationLifecycle = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.kind(), ConversationKind::Direct);
    }

    /// **少了新加的键，旧快照也要能读回来。**
    ///
    /// 这个结构体带 `deny_unknown_fields`：新增字段若没有 `#[serde(default)]`，
    /// 一份**没有该键**的旧快照会直接反序列化失败——而"键缺席"的正确语义只是
    /// "那一波还没用过 / 最近这条不是旁听来的"，两者都是保守默认（不会凭空多给
    /// 一次开口）。这条用例把那个保证钉住：删掉任一 `#[serde(default)]` 它就红。
    #[test]
    fn lifecycle_deserializes_a_snapshot_without_the_new_throttle_keys() {
        let lifecycle =
            ConversationLifecycle::new(ConversationId::new(), ConversationKind::Group).unwrap();
        let mut encoded = serde_json::to_value(&lifecycle).unwrap();
        let object = encoded
            .as_object_mut()
            .expect("lifecycle serializes to an object");
        assert!(
            object.remove("ambient_opening_spent").is_some(),
            "前提：序列化结果里本来有这个键，下面测的才是'它缺席'"
        );
        assert!(
            object.remove("last_inbound_was_ambient").is_some(),
            "前提：序列化结果里本来有这个键"
        );

        let decoded: ConversationLifecycle = serde_json::from_value(encoded)
            .expect("没有新键的旧快照必须仍然读得回来（deny_unknown_fields + serde(default)）");
        assert_eq!(decoded.kind(), ConversationKind::Group);
        // 缺失即保守：不额外放行开口。
        assert!(
            !decoded
                .autonomous_due(Utc::now() + Duration::hours(1), AutonomyPolicy::default())
                .unwrap(),
            "缺键时不该凭空获得一次开口机会"
        );
    }

    /// `System` has no cooldown/idle window by design, so both the read path
    /// (`autonomous_due`) and the write path (`apply_directive` via the public
    /// `record_outbound`) must treat "no window" as "no autonomous wake" rather
    /// than unwrapping it — a panic here would poison the host's registry.
    #[test]
    fn system_conversations_never_autonomously_continue_and_do_not_panic() {
        let start = Utc::now();
        let policy = AutonomyPolicy::default();
        let mut lifecycle =
            ConversationLifecycle::new(ConversationId::new(), ConversationKind::System).unwrap();
        lifecycle
            .record_outbound(start, Some(ConversationTurnDirective::Continue), policy)
            .expect("System 回合不应 panic");
        assert!(lifecycle.next_wake_at().is_none());
        assert!(
            !lifecycle
                .autonomous_due(start + Duration::days(7), policy)
                .expect("System 不应报错")
        );
    }

    #[test]
    fn wake_claim_can_bypass_idle_deadline_but_needs_inbound_context() {
        let start = Utc::now();
        let policy = AutonomyPolicy::default();
        let person = PersonId::new();
        let mut lifecycle =
            ConversationLifecycle::new(ConversationId::new(), ConversationKind::Direct).unwrap();

        assert!(!lifecycle.claim_autonomous_for_wake(start, policy).unwrap());
        lifecycle
            .observe_inbound(ConversationKind::Direct, person, start)
            .unwrap();
        assert!(lifecycle.claim_autonomous_for_wake(start, policy).unwrap());
        assert!(lifecycle.is_in_flight());
    }
}
