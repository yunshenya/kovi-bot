use super::{
    AgendaUpdateProposal, BeliefSource, BeliefUpdateProposal, Episode, EvidenceKind,
    InterestUpdateProposal, MindReasonTag, MindScope, MindSnapshot, MindSource,
    MindValidationError, OpenQuestionUpdateProposal, PreferenceUpdateProposal,
};
use crate::{EventId, MemoryId, TraceContext};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Mutex;

pub const MAX_REFLECTION_EVENTS: usize = 32;
pub const MAX_REFLECTION_CONTEXT_ITEMS: usize = 32;
pub const MAX_REFLECTION_UPDATES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReflectionTrigger {
    Idle,
    Maintenance,
    ConversationLikelyEnded,
    HighSalienceEvent,
    MemoryPressure,
    AgendaPressure,
    DayBoundary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReflectionDepth {
    Light,
    Deep,
}

/// 反思时能看到的一条**记忆**。
///
/// 带 id 与来源，所以它可以被**引用为证据**——这正是它与旧的 `Vec<String>` 的区别：
/// 只有正文的投影无法被引用，于是"这条立场凭的是哪几条记忆"永远追溯不回去，
/// 上游为它做的三次召回也就白做。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflectionMemory {
    pub memory_id: MemoryId,
    pub summary: String,
    /// 这条记忆的来源；`None` = 未知（历史行、手工改过的行）。
    ///
    /// 被引用为证据时按 [`evidence_tier_of_memory_source`] 取档次，
    /// 未知一律走最保守的那一档。
    ///
    /// [`evidence_tier_of_memory_source`]: super::belief::evidence_tier_of_memory_source
    pub source: Option<MindSource>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflectionEvent {
    /// 这条经历的身份（去重用）。
    pub event_id: EventId,
    pub scope: MindScope,
    pub summary: String,
    pub salience: f32,
    pub occurred_at: DateTime<Utc>,
    /// **这条经历若是某条看法的根据，它指的是谁。**
    ///
    /// 与 `event_id` 分开，是因为两者的职责不同：`event_id` 是这条**观察记录**的身份
    /// （去重、以及情节与相处结论的来源追溯），而这里说的是"拿它当证据时，证据指向
    /// 什么"。用户消息这条路上两者并不相同：观察的身份是那个路由事件，可证据本身是
    /// **那条消息**——同一句话若引出多个世界事件，它们该算同一份证据，而不是几份。
    pub evidence_kind: EvidenceKind,
    /// **这条经历若是某条看法的根据，它算哪一档证据。**
    ///
    /// 在这之前，反思路径把**所有**经历都按 [`BeliefSource::Reflection`]（0.55）挂可靠度：
    /// 用户当面说的话、她自己做过的事、内部状态变化，在证据强度上完全一样。而那正
    /// 是 `reliability_of` 想区分的东西——"用户明说"是 0.9，"自己的经历"是 0.7，
    /// "她对自己经历的二次加工"才是 0.55。
    ///
    /// 由**事件的制造者**填（见 `MindRuntime::observe_event`）：它才知道这条经历是
    /// 别人说的、自己做的，还是内部派生出来的。反思这一侧只负责按它取可靠度。
    pub evidence_source: BeliefSource,
}

impl ReflectionEvent {
    pub fn validate(&self) -> Result<(), MindValidationError> {
        super::common::validate_summary(self.summary.clone(), "reflection event summary")?;
        super::common::validate_unit(self.salience, "reflection event salience")?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflectionInput {
    pub trigger: ReflectionTrigger,
    pub depth: ReflectionDepth,
    pub scope: MindScope,
    pub recent_events: Vec<ReflectionEvent>,
    pub salient_memories: Vec<ReflectionMemory>,
    pub open_loop_summaries: Vec<String>,
    pub goal_summaries: Vec<String>,
    pub mind: MindSnapshot,
    pub requested_at: DateTime<Utc>,
    pub trace: TraceContext,
}

impl ReflectionInput {
    pub fn validate(&self) -> Result<(), MindValidationError> {
        if self.recent_events.len() > MAX_REFLECTION_EVENTS {
            return Err(MindValidationError::TooManyItems {
                field: "reflection events",
                length: self.recent_events.len(),
                maximum: MAX_REFLECTION_EVENTS,
            });
        }
        // 记忆单独校验：它带 id 与来源，不是一串正文投影。
        if self.salient_memories.len() > MAX_REFLECTION_CONTEXT_ITEMS {
            return Err(MindValidationError::TooManyItems {
                field: "reflection memories",
                length: self.salient_memories.len(),
                maximum: MAX_REFLECTION_CONTEXT_ITEMS,
            });
        }
        for memory in &self.salient_memories {
            super::common::validate_summary(memory.summary.clone(), "reflection memories")?;
        }
        for (field, values) in [
            ("reflection open loops", &self.open_loop_summaries),
            ("reflection goals", &self.goal_summaries),
        ] {
            if values.len() > MAX_REFLECTION_CONTEXT_ITEMS {
                return Err(MindValidationError::TooManyItems {
                    field,
                    length: values.len(),
                    maximum: MAX_REFLECTION_CONTEXT_ITEMS,
                });
            }
            for value in values {
                super::common::validate_summary(value.clone(), field)?;
            }
        }
        for event in &self.recent_events {
            event.validate()?;
            if event.occurred_at > self.requested_at {
                return Err(MindValidationError::InvalidTimestamp {
                    reason: "reflection event occurs after request",
                });
            }
        }
        self.mind.validate()?;
        Ok(())
    }

    /// **这一轮为什么值得（或不值得）反思**——三条判据各自的取值。
    ///
    /// 抽出来的理由只有一个：`should_reflect` 与**日志**要读同一份判据。
    /// 2026-09-23 加：真机上"反思没跑"有几种完全不同的原因（没有高显著度事件 /
    /// 手上没有未结之事 / trigger 不是那四种），而它们在日志里长得一样——
    /// 只有把三条分别打出来，才能判断"她手上有多少未结之事"（§9.162 那条链的关键一格）。
    #[must_use]
    pub fn reflection_worthiness(&self) -> ReflectionWorthiness {
        ReflectionWorthiness {
            high_salience: self.recent_events.iter().any(|event| event.salience >= 0.7),
            unresolved: !self.mind.open_questions().is_empty()
                || !self.mind.agenda().is_empty()
                || !self.open_loop_summaries.is_empty()
                || !self.goal_summaries.is_empty(),
            urgent_trigger: matches!(
                self.trigger,
                ReflectionTrigger::HighSalienceEvent
                    | ReflectionTrigger::MemoryPressure
                    | ReflectionTrigger::AgendaPressure
                    | ReflectionTrigger::DayBoundary
            ),
        }
    }

    #[must_use]
    pub fn should_reflect(&self) -> bool {
        self.reflection_worthiness().worth_it()
    }
}

/// 三条判据的取值（见 [`ReflectionInput::reflection_worthiness`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReflectionWorthiness {
    /// 窗口里有高显著度事件（≥0.7）。
    pub high_salience: bool,
    /// 手上有未结之事：开放问题 / 议程 / 未结线索 / 活跃目标。
    pub unresolved: bool,
    /// trigger 本身就该反思（高显著度事件 / 记忆压力 / 议程压力 / 日界）。
    pub urgent_trigger: bool,
}

impl ReflectionWorthiness {
    #[must_use]
    pub const fn worth_it(self) -> bool {
        self.high_salience || self.unresolved || self.urgent_trigger
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReflectionProposal {
    pub base_snapshot_version: u64,
    pub scope: MindScope,
    pub episodes: Vec<Episode>,
    pub belief_updates: Vec<BeliefUpdateProposal>,
    pub preference_updates: Vec<PreferenceUpdateProposal>,
    pub interest_updates: Vec<InterestUpdateProposal>,
    pub open_question_updates: Vec<OpenQuestionUpdateProposal>,
    pub agenda_updates: Vec<AgendaUpdateProposal>,
    pub reason_tags: Vec<MindReasonTag>,
    pub proposed_at: DateTime<Utc>,
    pub trace: TraceContext,
}

impl ReflectionProposal {
    #[must_use]
    pub fn empty(input: &ReflectionInput) -> Self {
        Self {
            base_snapshot_version: input.mind.version(),
            scope: input.scope,
            episodes: Vec::new(),
            belief_updates: Vec::new(),
            preference_updates: Vec::new(),
            interest_updates: Vec::new(),
            open_question_updates: Vec::new(),
            agenda_updates: Vec::new(),
            reason_tags: Vec::new(),
            proposed_at: input.requested_at,
            trace: input.trace,
        }
    }

    pub fn validate(&self) -> Result<(), MindValidationError> {
        for (field, length) in [
            ("reflection episodes", self.episodes.len()),
            ("reflection belief updates", self.belief_updates.len()),
            (
                "reflection preference updates",
                self.preference_updates.len(),
            ),
            ("reflection interest updates", self.interest_updates.len()),
            (
                "reflection open-question updates",
                self.open_question_updates.len(),
            ),
            ("reflection agenda updates", self.agenda_updates.len()),
        ] {
            if length > MAX_REFLECTION_UPDATES {
                return Err(MindValidationError::TooManyItems {
                    field,
                    length,
                    maximum: MAX_REFLECTION_UPDATES,
                });
            }
        }
        if self.reason_tags.len() > MAX_REFLECTION_UPDATES {
            return Err(MindValidationError::TooManyItems {
                field: "reflection reason tags",
                length: self.reason_tags.len(),
                maximum: MAX_REFLECTION_UPDATES,
            });
        }
        for episode in &self.episodes {
            episode.validate()?;
        }
        for update in &self.belief_updates {
            update.validate()?;
        }
        for update in &self.preference_updates {
            update.validate()?;
        }
        for update in &self.interest_updates {
            update.validate()?;
        }
        for update in &self.open_question_updates {
            update.validate()?;
        }
        for update in &self.agenda_updates {
            update.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReflectionQueueConfig {
    pub capacity: usize,
}

impl Default for ReflectionQueueConfig {
    fn default() -> Self {
        Self { capacity: 64 }
    }
}

#[derive(Debug)]
pub struct ReflectionQueue {
    capacity: usize,
    pending: Mutex<VecDeque<ReflectionInput>>,
}

impl ReflectionQueue {
    pub fn new(config: ReflectionQueueConfig) -> Result<Self, MindValidationError> {
        if config.capacity == 0 || config.capacity > 1_024 {
            return Err(MindValidationError::InvalidProposal {
                reason: "reflection queue capacity must be within 1..=1024",
            });
        }
        Ok(Self {
            capacity: config.capacity,
            pending: Mutex::new(VecDeque::new()),
        })
    }

    pub fn enqueue(&self, input: ReflectionInput) -> Result<bool, MindValidationError> {
        input.validate()?;
        let mut pending = self.pending.lock().unwrap_or_else(|lock| lock.into_inner());
        if let Some(existing) = pending
            .iter_mut()
            .find(|queued| queued.scope == input.scope)
        {
            if input.requested_at >= existing.requested_at {
                *existing = input;
            }
            return Ok(false);
        }
        if pending.len() == self.capacity {
            pending.pop_front();
        }
        pending.push_back(input);
        Ok(true)
    }

    #[must_use]
    pub fn dequeue(&self) -> Option<ReflectionInput> {
        self.pending
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .pop_front()
    }

    /// Invalidates queued work for scopes that are entering a data-erasure
    /// barrier. The caller must still block new producers before calling this
    /// method; purging alone is not a write barrier.
    pub fn purge_scopes(&self, scopes: &[MindScope]) -> usize {
        if scopes.is_empty() {
            return 0;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|lock| lock.into_inner());
        let before = pending.len();
        pending.retain(|input| !scopes.contains(&input.scope));
        before - pending.len()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
