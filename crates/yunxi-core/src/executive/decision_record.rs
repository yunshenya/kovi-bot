//! Bounded decision metadata. No prompt or hidden reasoning is retained.

use super::DecisionRecordId;
use crate::executive::plan::DecisionDisposition;
use crate::model::{CognitiveTier, IntrinsicModelVersion};
use crate::{ActionId, EventId};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub const MAX_REASON_TAGS: usize = 32;

/// 一次决策**为什么**是这样的——落盘词汇。
///
/// # 只留真正会被写出来的取值
///
/// 2026-09-19 按"有没有生产者"逐项过了一遍，删掉 16 个**零构造点**的取值
/// （`GoalPreempted` / `GoalAged` / `ConfidenceLow` / `ExpectationViolated` /
/// `PlanRevised` / `BudgetLow` / `BudgetReserved` / `SocialInterruptHigh` /
/// `ReflectionDeferred` / `ReflectionRequired` / `CandidateDominated` /
/// `DirectPreemptsProactive` / `Outgoing{ Superseded, Deferred, Rewritten, Merged }`）。
/// 它们各自的机制要么已被取代（置信度 → `calibration.rs`；注意力预算、候选评估、
/// 冲突线已删），要么归别人所有（出站票据在宿主的 `model/interrupt.rs`；反思节拍
/// 在宿主的 `mind_runtime`；目标/计划的优先级投影没有生产端），要么在决策记录写成
/// 的那一刻根本还不知道（`ExpectationViolated` 要等结算，而决策记录在规划时就写了）。
///
/// 随后删掉执行层那份目标/计划投影时，`PlanStale` 的判据（"这份计划过期了"）也一起
/// 没了——**它是被那次删除变成孤儿的**，所以在同一次清理里一并删掉。规矩照旧：先查库
/// （`plan_stale` 在 `yunxi_decision_records` 与快照里都是 0 行），确认没有历史拼写
/// 才动手。
///
/// **删掉"现在没人写"的取值，不等于"这条线不需要可观测性"。** Core 还在铺，这些取值
/// 里有一部分是等对应的机制真正接上之后再回来的；届时应届的是"给一条真实信号接上
/// 记录"，而不是把删掉的拼写重新加回来——拼写可以再定，历史数据不能回溯。
///
/// **删它们是数据安全的**：查过生产库，`yunxi_decision_records.record` 与
/// `yunxi_executive_snapshots.recent_decisions` 里**从来没有出现过任何一个非空
/// 取值**（1837 行全是 `[]`），所以不存在"旧拼写读不出来"的兼容问题。以后要删
/// 取值，先做这一步查询；有数据就得先归一化，那是另一件事。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutiveReasonTag {
    ExpectationPending,
    CognitiveTierIntrinsic,
    CognitiveTierDowngraded,
    StrongModelUnavailable,
    IntrinsicModelUnavailable,
    IntrinsicFallbackUsed,
    ReflexOnly,
    /// Core 判过：这一轮没有产生表达冲动（她压根没想说什么）。
    NoExpressionImpulse,
    /// Core 判过：有冲动，但社交风险压过了它（"想说"没赢过"应该说"）。
    ExpressionSuppressed,
    /// Core 判过：她刚说过话，同一会话的冷却还没过。
    ExpressionCooldown,
    /// Core 判过：这条不是冲她来的，而她也没有非提不可的事。
    NotAddressedToHer,
    /// Core 判过：这一轮不该有输出（对方要求她停、或宿主不给回）。
    ReplyNotAllowed,
    /// Core 判过：这一轮没有可投递的落点。
    NoDeliverableTarget,
    /// Core 判过：她今天剩下的社交电量不够开这个口（"机器忙"是另一条：
    /// [`Self::ExpressionSystemBusy`]）。
    ExpressionLowSocialEnergy,
    /// Core 判过：有人可找，但这个人名下没有任何一条有据可依的理由。
    ///
    /// 与 [`Self::NoExpressionImpulse`] 分开是有意的：它答的不是"她有多想说"，
    /// 而是"这次开口根本没有理由"——调参时要动的东西完全不同。
    NoGroundedReason,
    /// Core 判过：她想说，但时机不对，已经落成一件未结之事。
    ExpressionDeferred,
    /// Core 判过：她主动想开口，但这一轮的社交风险压过了理由。
    /// Core 判过：当日主动开口的配额已经用完。
    ExpressionDailyLimitReached,
    /// Core 判过：系统负载过高，这一轮不再花力气开口。
    ExpressionSystemBusy,
    /// 知觉已经判过"这条必须处理"，所以即使表达候选是沉默/等待，这一轮也
    /// **必须进入模型复核**，不能在局部判定处直接消失。它记录的是复核义务，
    /// 不是 Core 凭空生成回复的承诺。
    ExpressionProtected,
    /// Core 已经判过"她要开口"，而这一轮的计划里没有任何表达。
    ///
    /// 这不是错误，是**一次反向反馈**：模型看得见比表达判定更多的东西（记忆、
    /// 心智快照、工具结果），所以可以接受候选，也可以不形成可见表达。但"Core
    /// 候选开口、最终没说"必须留下痕迹，才能审计双向边界。
    ExpressionDropped,
    /// Core 的候选是等待或沉默，模型基于完整上下文请求改判。
    ///
    /// 这不是模型直接越权执行：计划仍然经过 Core 的权限、能力、预算与仲裁。
    ExpressionReconsidered,
}

/// 决策记录里"选了哪一类动作"（台账 §5.2）。
///
/// **这是落盘词汇**：它存在 `yunxi_decision_records.record` 与
/// `yunxi_executive_snapshots.snapshot` 的 JSONB 里，所以取值必须稳定。
///
/// **一个概念只有一个拼写**：第五步把产出取值改成收口后的 `speak` / `act`，并且
/// 用一次数据归一化把库里已有的旧拼写全部改写过来（`scripts/migrate-step5-decision-vocabulary.sql`）。
/// 数据干净之后，Core 这一侧**不留任何读兼容**——没有别名，也没有历史变体：
/// 旧拼写读不出来是**故意的**，它意味着"库里还有没归一化的值"，那是数据问题，
/// 该在数据层修，不该让类型系统长期背着第二套词汇。四个承诺类取值
/// （`create_open_loop` / `resolve_open_loop` / `start_goal` / `cancel_goal`）同理：
/// 第三步之后没有任何代码产出它们，生产库 0 行，随这次清理一起删除。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionActionKind {
    /// 表达（台账 §1）。
    #[serde(rename = "speak")]
    Speak,
    /// 作为（台账 §1）。
    #[serde(rename = "act")]
    Act,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub id: DecisionRecordId,
    pub event_id: EventId,
    pub disposition: DecisionDisposition,
    pub selected_action: Option<DecisionActionKind>,
    pub selected_action_id: Option<ActionId>,
    pub reason_tags: Vec<ExecutiveReasonTag>,
    pub relevant_agenda_items: Vec<crate::AgendaItemId>,
    pub confidence: f32,
    /// **实际**答了这一轮的那一档；`None` 表示这一轮的执行来源无法归因。
    ///
    /// 它以前是非可选的，于是记录代码只能拿**调用前**的能力快照顶上，
    /// 把"我打算走强档"写成"强档答了"——强档失败、本体接手的那一轮因此
    /// 被记成 `Standard / fallback_used=false`。宁可如实记"不知道"，
    /// 也不要给模型评估与训练样本归因喂一个编出来的档位。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_cognitive_tier: Option<CognitiveTier>,
    pub fallback_used: bool,
    pub intrinsic_model_version: Option<IntrinsicModelVersion>,
    pub created_at: DateTime<Utc>,
}

pub type DecisionRecordSnapshot = DecisionRecord;

impl DecisionRecord {
    #[must_use]
    pub fn new(event_id: EventId, disposition: DecisionDisposition, now: DateTime<Utc>) -> Self {
        Self {
            id: DecisionRecordId::new(),
            event_id,
            disposition,
            selected_action: None,
            selected_action_id: None,
            reason_tags: Vec::new(),
            relevant_agenda_items: Vec::new(),
            confidence: 0.0,
            // 还没归因。以前这里写 `Reflex`，等于一条刚建出来的记录先声称
            // 自己是确定性兜底；归因要么由执行来源填上，要么如实留空。
            selected_cognitive_tier: None,
            fallback_used: false,
            intrinsic_model_version: None,
            created_at: now,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err("decision confidence must be within 0..=1");
        }
        if self.reason_tags.len() > MAX_REASON_TAGS {
            return Err("decision reason tags exceed the bound");
        }
        if let Some(version) = &self.intrinsic_model_version {
            version.validate()?;
        }
        // "降级"和"本体版本"只在真的走本体时成立。把这条写成不变量，
        // 是为了让"档位与执行来源不一致"在写入前就炸，而不是等到评估
        // 训练样本时才发现归因错了。
        if self.fallback_used && self.selected_cognitive_tier != Some(CognitiveTier::Intrinsic) {
            return Err("decision record marks a fallback outside the intrinsic tier");
        }
        if self.intrinsic_model_version.is_some()
            && self.selected_cognitive_tier != Some(CognitiveTier::Intrinsic)
        {
            return Err("decision record carries an intrinsic version outside the intrinsic tier");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecisionRecordRetention {
    pub max_records: usize,
    pub ttl: Duration,
}

impl Default for DecisionRecordRetention {
    fn default() -> Self {
        Self {
            max_records: 32,
            ttl: Duration::hours(24),
        }
    }
}

#[derive(Debug)]
pub struct DecisionRecordStore {
    retention: DecisionRecordRetention,
    records: VecDeque<DecisionRecord>,
}

impl Default for DecisionRecordStore {
    fn default() -> Self {
        Self::new(DecisionRecordRetention::default()).expect("default retention is valid")
    }
}

impl DecisionRecordStore {
    pub fn new(retention: DecisionRecordRetention) -> Result<Self, &'static str> {
        if retention.max_records == 0
            || retention.max_records > 256
            || retention.ttl <= Duration::zero()
        {
            return Err("decision retention is invalid");
        }
        Ok(Self {
            retention,
            records: VecDeque::new(),
        })
    }

    pub fn record(
        &mut self,
        record: DecisionRecord,
        now: DateTime<Utc>,
    ) -> Result<bool, &'static str> {
        record.validate()?;
        self.purge(now);
        if self
            .records
            .iter()
            .any(|existing| existing.event_id == record.event_id)
        {
            return Ok(false);
        }
        if self.records.len() >= self.retention.max_records {
            self.records.pop_front();
        }
        self.records.push_back(record);
        Ok(true)
    }

    pub fn purge(&mut self, now: DateTime<Utc>) -> usize {
        let before = self.records.len();
        let ttl = self.retention.ttl;
        self.records.retain(|record| now - record.created_at < ttl);
        before - self.records.len()
    }

    #[must_use]
    pub fn recent(&self) -> Vec<DecisionRecord> {
        self.records.iter().cloned().collect()
    }

    /// Remove records selected by a bounded lifecycle or data-erasure
    /// predicate while preserving insertion order for the remaining records.
    pub fn remove_where(&mut self, mut predicate: impl FnMut(&DecisionRecord) -> bool) -> usize {
        let before = self.records.len();
        self.records.retain(|record| !predicate(record));
        before - self.records.len()
    }

    /// Restore only records that are still within the configured retention
    /// window.  Event-id deduplication is kept identical to the live append
    /// path so a replayed event cannot acquire a second decision.
    pub fn restore(
        &mut self,
        records: impl IntoIterator<Item = DecisionRecord>,
        now: DateTime<Utc>,
    ) -> Result<(), &'static str> {
        let mut restored = VecDeque::new();
        for record in records {
            record.validate()?;
            if now - record.created_at >= self.retention.ttl {
                continue;
            }
            if restored
                .iter()
                .any(|existing: &DecisionRecord| existing.event_id == record.event_id)
            {
                continue;
            }
            if restored.len() >= self.retention.max_records {
                restored.pop_front();
            }
            restored.push_back(record);
        }
        self.records = restored;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_record_does_not_claim_a_tier_it_did_not_execute() {
        let record = DecisionRecord::new(EventId::new(), DecisionDisposition::Silent, Utc::now());
        assert_eq!(record.selected_cognitive_tier, None);
        assert!(!record.fallback_used);
        assert_eq!(record.intrinsic_model_version, None);
    }

    #[test]
    fn an_inconsistent_attribution_is_rejected_before_it_is_stored() {
        let version =
            IntrinsicModelVersion::new("mini", "v1", "hash").expect("version should validate");

        let mut downgraded_outside_intrinsic =
            DecisionRecord::new(EventId::new(), DecisionDisposition::Silent, Utc::now());
        downgraded_outside_intrinsic.selected_cognitive_tier = Some(CognitiveTier::Standard);
        downgraded_outside_intrinsic.fallback_used = true;
        assert!(downgraded_outside_intrinsic.validate().is_err());

        let mut version_outside_intrinsic =
            DecisionRecord::new(EventId::new(), DecisionDisposition::Silent, Utc::now());
        version_outside_intrinsic.selected_cognitive_tier = Some(CognitiveTier::Standard);
        version_outside_intrinsic.intrinsic_model_version = Some(version.clone());
        assert!(version_outside_intrinsic.validate().is_err());

        let mut honest =
            DecisionRecord::new(EventId::new(), DecisionDisposition::Silent, Utc::now());
        honest.selected_cognitive_tier = Some(CognitiveTier::Intrinsic);
        honest.fallback_used = true;
        honest.intrinsic_model_version = Some(version);
        assert!(honest.validate().is_ok());
    }
}
