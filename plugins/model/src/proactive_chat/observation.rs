//! 主动链路的只读观测：每个动机开口了几次、占多少、被冷却/日上限拦下几次。
//!
//! 为什么单开一处：调参之前得先看清"好奇这一支到底有没有在用、被什么挡住"。这里只
//! 做两件事——把结果折成 `yunxi_metrics_daily` 的计数，以及打一条可 grep 的结构化
//! 日志。它**不参与任何判定**，也不写任何状态：判定在调用方，观测只是旁听。
//!
//! 为什么要记"本来会是哪个动机"：宿主那几道闸门跑在"这一轮要不要去问 Core"之前
//! （`can_send_*` 先于提交 tick），所以被拦下的那一次在现有顺序里**根本没有动机**。
//! 拦住时补一次只读投影（`projected_motive` → Core 的 `project_motive`，纯函数、
//! 不发模型调用、无副作用）才能把"被冷却/日上限挡下的好奇"数出来；否则调参时看到的
//! 是"好奇一次都没被拦"，而真相是"被拦的那几次压根没记上"。
//!
//! 观测只覆盖**私聊**：动机（`ProactiveMotive`）只有"对人说"那条路才有——
//! 群聊那条是"她自己起的话头"，判定不按动机归属，所以只有账本与记忆，没有这一档指标。

use yunxi_core::ProactiveMotive;

/// 一次主动尝试被拦下的原因。
///
/// 只分三类：前两类是调参要看的（冷却、当日上限），第三类留给"人设能量不足、系统
/// 负载高、最近刚聊过"——它们只进日志，不进指标，因为用途是排查而不是调参。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProactiveBlock {
    /// 冷却：全局、目标、或主人的专用冷却。
    Cooldown,
    /// 当日上限：全局或主人。
    DailyLimit,
    /// 其余压制（人设能量、系统负载、近期互动…）。
    Other,
    /// "因好奇开口"的独立子配额到顶（`[proactive] curiosity_share_percent`）。
    ///
    /// 单列一类而不是并进 `DailyLimit`：调参时要看的正是"到底是全局日上限在挡，还是
    /// 好奇子配额在挡"——并起来就分不清该调哪个。
    CuriosityQuota,
}

impl ProactiveBlock {
    const fn slug(self) -> &'static str {
        match self {
            Self::Cooldown => "cooldown",
            Self::DailyLimit => "daily_limit",
            Self::Other => "other",
            Self::CuriosityQuota => "curiosity_quota",
        }
    }
}

/// 门禁结论。返回原因而不是 `bool`，是因为被拦时**要按原因记账**；只关心通不通的
/// 调用方用 [`ProactiveGate::is_allowed`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProactiveGate {
    Allowed,
    Blocked(ProactiveBlock),
}

impl ProactiveGate {
    pub(super) const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }

    /// 被拦下的原因（放行时为 `None`）。
    pub(super) const fn block(self) -> Option<ProactiveBlock> {
        match self {
            Self::Allowed => None,
            Self::Blocked(reason) => Some(reason),
        }
    }
}

/// 一次主动尝试的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProactiveOutcome {
    /// 确认发出去了。
    Spoke(ProactiveMotive),
    /// 被拦下，没能开口。`motive` 是补算出的"本来会是哪个动机"；没有有据可依的理由
    /// 时为 `None`。
    Blocked {
        motive: Option<ProactiveMotive>,
        reason: ProactiveBlock,
    },
}

impl ProactiveOutcome {
    /// 落 `yunxi_metrics_daily` 的键。
    ///
    /// 全是字面量：`metrics::record_named` 要求名字 `'static`，缓冲区的键集合才是有界
    /// 的。`reason = Other` 不进指标（见 [`ProactiveBlock`] 的说明）。
    pub(super) const fn metric_key(self) -> Option<&'static str> {
        match self {
            Self::Spoke(motive) => Some(match motive {
                ProactiveMotive::FollowUp => "proactive_speak_follow_up",
                ProactiveMotive::CheckIn => "proactive_speak_check_in",
                ProactiveMotive::Share => "proactive_speak_share",
                ProactiveMotive::React => "proactive_speak_react",
                ProactiveMotive::Curiosity => "proactive_speak_curiosity",
            }),
            Self::Blocked { motive, reason } => match (motive, reason) {
                (_, ProactiveBlock::Other) => None,
                // 子配额只在好奇这一支上发生（判据按动机分支），所以不给别的组合留键。
                (Some(ProactiveMotive::Curiosity), ProactiveBlock::CuriosityQuota) => {
                    Some("proactive_blocked_curiosity_quota")
                }
                (_, ProactiveBlock::CuriosityQuota) => None,
                (None, ProactiveBlock::Cooldown) => Some("proactive_blocked_none_cooldown"),
                (None, ProactiveBlock::DailyLimit) => Some("proactive_blocked_none_daily_limit"),
                (Some(ProactiveMotive::FollowUp), ProactiveBlock::Cooldown) => {
                    Some("proactive_blocked_follow_up_cooldown")
                }
                (Some(ProactiveMotive::FollowUp), ProactiveBlock::DailyLimit) => {
                    Some("proactive_blocked_follow_up_daily_limit")
                }
                (Some(ProactiveMotive::CheckIn), ProactiveBlock::Cooldown) => {
                    Some("proactive_blocked_check_in_cooldown")
                }
                (Some(ProactiveMotive::CheckIn), ProactiveBlock::DailyLimit) => {
                    Some("proactive_blocked_check_in_daily_limit")
                }
                (Some(ProactiveMotive::Share), ProactiveBlock::Cooldown) => {
                    Some("proactive_blocked_share_cooldown")
                }
                (Some(ProactiveMotive::Share), ProactiveBlock::DailyLimit) => {
                    Some("proactive_blocked_share_daily_limit")
                }
                (Some(ProactiveMotive::React), ProactiveBlock::Cooldown) => {
                    Some("proactive_blocked_react_cooldown")
                }
                (Some(ProactiveMotive::React), ProactiveBlock::DailyLimit) => {
                    Some("proactive_blocked_react_daily_limit")
                }
                (Some(ProactiveMotive::Curiosity), ProactiveBlock::Cooldown) => {
                    Some("proactive_blocked_curiosity_cooldown")
                }
                (Some(ProactiveMotive::Curiosity), ProactiveBlock::DailyLimit) => {
                    Some("proactive_blocked_curiosity_daily_limit")
                }
            },
        }
    }

    /// 可 grep 的结构化日志。只写枚举与目标标识，不写正文。
    fn log_line(self, target: &str) -> String {
        match self {
            Self::Spoke(motive) => {
                format!("[PROACTIVE] outcome=spoke motive={motive} target={target}")
            }
            Self::Blocked { motive, reason } => {
                let motive = motive.map_or_else(|| "none".to_owned(), |motive| motive.to_string());
                format!(
                    "[PROACTIVE] outcome=blocked reason={} motive={motive} target={target}",
                    reason.slug()
                )
            }
        }
    }

    /// 观测的唯一入口：记一笔指标 + 打一条日志。
    pub(super) fn record(self, target: &str) {
        if let Some(key) = self.metric_key() {
            crate::metrics::record_named(key, 1);
        }
        kovi::log::info!("{}", self.log_line(target));
    }
}

#[cfg(test)]
mod tests {
    use super::{ProactiveBlock, ProactiveGate, ProactiveOutcome};
    use std::collections::HashSet;
    use yunxi_core::ProactiveMotive;

    const MOTIVES: [ProactiveMotive; 5] = [
        ProactiveMotive::FollowUp,
        ProactiveMotive::CheckIn,
        ProactiveMotive::Share,
        ProactiveMotive::React,
        ProactiveMotive::Curiosity,
    ];

    /// 每个（动机 × 原因）组合都要有自己的键：两个人共用一个键，调参时看到的就是
    /// 一锅粥，而"好奇被冷却挡了几次"正是要靠这个键回答的。
    #[test]
    fn every_motive_and_reason_pair_has_its_own_metric_key() {
        let mut keys = HashSet::new();
        let mut blocked_pairs = 0;
        for motive in [None].into_iter().chain(MOTIVES.into_iter().map(Some)) {
            for reason in [
                ProactiveBlock::Cooldown,
                ProactiveBlock::DailyLimit,
                ProactiveBlock::Other,
                ProactiveBlock::CuriosityQuota,
            ] {
                let outcome = ProactiveOutcome::Blocked { motive, reason };
                // 冷却/日上限：6 种动机归属（5 个动机 + 未归属）全都有键；子配额只在
                // 好奇这一支上发生；`Other` 一律不进指标。
                let expected = match reason {
                    ProactiveBlock::Cooldown | ProactiveBlock::DailyLimit => true,
                    ProactiveBlock::CuriosityQuota => motive == Some(ProactiveMotive::Curiosity),
                    ProactiveBlock::Other => false,
                };
                match outcome.metric_key() {
                    Some(key) => {
                        assert!(
                            expected,
                            "不该记账的组合却有指标键：{motive:?} / {reason:?}"
                        );
                        assert!(keys.insert(key), "指标键重复：{key}");
                        blocked_pairs += 1;
                    }
                    None => assert!(
                        !expected,
                        "该记账的组合却没有指标键：{motive:?} / {reason:?}"
                    ),
                }
            }
        }
        // 6 种动机归属里，未归属只有冷却/日上限两类（2），5 个动机各有冷却/日上限（10），
        // 外加"好奇 × 子配额"（1）。
        assert_eq!(blocked_pairs, 13);

        for motive in MOTIVES {
            let key = ProactiveOutcome::Spoke(motive)
                .metric_key()
                .expect("开口必须有指标键");
            assert!(keys.insert(key), "指标键重复：{key}");
        }
        assert_eq!(keys.len(), 18);
    }

    /// 被拦下的日志要能直接看出"本来会是哪个动机"，否则排查时又要回代码里推。
    #[test]
    fn blocked_log_line_names_the_attempted_motive() {
        let line = ProactiveOutcome::Blocked {
            motive: Some(ProactiveMotive::Curiosity),
            reason: ProactiveBlock::DailyLimit,
        }
        .log_line("private:42");
        assert!(line.contains("outcome=blocked"), "{line}");
        assert!(line.contains("reason=daily_limit"), "{line}");
        assert!(line.contains("motive=curiosity"), "{line}");
        assert!(line.contains("target=private:42"), "{line}");

        let unattributed = ProactiveOutcome::Blocked {
            motive: None,
            reason: ProactiveBlock::Cooldown,
        }
        .log_line("private:42");
        assert!(unattributed.contains("motive=none"), "{unattributed}");
    }

    #[test]
    fn gate_reports_the_reason_it_blocked_on() {
        assert!(ProactiveGate::Allowed.is_allowed());
        assert_eq!(ProactiveGate::Allowed.block(), None);
        let blocked = ProactiveGate::Blocked(ProactiveBlock::Cooldown);
        assert!(!blocked.is_allowed());
        assert_eq!(blocked.block(), Some(ProactiveBlock::Cooldown));
    }
}
