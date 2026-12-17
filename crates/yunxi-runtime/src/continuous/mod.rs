// SPDX-License-Identifier: GPL-3.0-only
//! WP-F 连续感知行动环（Continuous Perception-Action Loop）。
//!
//! 将芸汐从“一问一答的回合制聊天机器人”升级为“活在连续时间流里的女孩”：
//! - 跨空间统一的全局自我状态（作息与精力、情绪惯性、今日经历流、全局注意力焦点、内心便签）；
//! - 仅保留三类反射（被直呼、主人私聊、紧急停止/撤权）；
//! - 快瞥一眼（语义/规则门）+ 慢沉浸思考（双层动作预算：0–2 内部认知 + 0–1 外部动作）；
//! - 极简固定六段情境卡（输入规模恒定，不随运行时长线性增长）；
//! - 硬约束与代次围栏（WP-C）全在程序分发层强制执行。

pub mod action;
pub mod loop_engine;
pub mod replay_suite;
pub mod scheduler;
pub mod self_state;
pub mod situation_card;

pub use action::{
    DispatchOutcome, DispatchRejection, ExternalAction, HardConstraintConfig,
    HardConstraintDispatcher, InternalAction, ReactKind, ThoughtProposal,
};
pub use loop_engine::{
    ContinuousAgent, ContinuousConfig, LoopMetrics, LoopTraceEntry, ScriptedThinker, Thinker,
};
pub use replay_suite::{BenchmarkReport, ScenarioResult, run_human_likeness_benchmark};
pub use scheduler::{
    GlanceGate, GlanceVerdict, PerceptionEvent, ReflexKind, SchedulerConfig, SemanticRuleGlance,
    SpaceRuntimeState, TriggerReason,
};
pub use self_state::{
    AttentionFocus, EpisodeItem, GlobalSelfState, MoodInertia, MoodKind, SelfEvent, WorkingNote,
};
pub use situation_card::{CardInput, MemoryBlurb, SituationCard, render_situation_card};
