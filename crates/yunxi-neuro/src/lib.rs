//! **芸汐神经认知基底** (yunxi-neuro): 共享编码器 + 可插拔任务头，覆盖认知管线全流程。
//!
//! # 设计目标
//!
//! - **极小推理开销**: 目标 CPU <1ms/head, 总模型 <5MB，零重型运行时依赖
//! - **共享编码器**: 一次前向得到紧凑向量，多个任务头复用（降低总推理成本）
//! - **可插拔头**: 每个头独立训练、独立部署、独立 off/shadow/active 模式
//! - **版本安全**: 编码器与每个头各自版本化，schema 变化拒绝加载
//! - **确定性训练**: 固定随机种子，可复现评估
//!
//! # 架构：共享基底 + 任务头
//!
//! ```text
//! 回合信号 (perception/attention/state/memory/relationship)
//!     ↓
//! [共享编码器] → 紧凑特征向量 (dim ~16-32)
//!     ↓ ↓ ↓ ↓
//!     ↓ ↓ ↓ └─→ [记忆召回重排头] (future)
//!     ↓ ↓ └───→ [情绪动态头] (future)
//!     ↓ └─────→ [注意力/显著度头] (future)
//!     └───────→ [回合决策头] speak/silent + tone + length (✅ Phase 1)
//! ```
//!
//! **为什么是共享编码器**:  
//! - 认知管线各阶段看的是**同一回合**的不同投影，底层信号高度重叠
//! - 编码一次、多头复用，总推理成本 < 各头独立时的和
//! - 多任务学习可改善泛化（辅助信号互补）
//!
//! **与 TurnGate 的关系**:  
//! - TurnGate: 字符 n-gram + 结构化特征、线性模型、双 head (completion/response)
//! - Neuro: 数值认知特征、小型 MLP、共享编码 + 多任务头
//!
//!   两者并行，互相对比，不绑定。TurnGate 专注文本信号，Neuro 专注认知状态。
//!
//! # 模块结构
//!
//! - `encoder`: 共享特征编码器（MLP: raw signals → compact vector）
//! - `heads`: 任务头 trait + 具体实现（turn_decision 等）
//! - `mlp`: 手写 MLP，前向 + 反向传播，focal loss 支持
//! - `features`: 从回放账本/认知状态提取原始数值特征
//! - `runtime`: 多头推理运行时，per-head shadow/active 路由

#![allow(clippy::needless_range_loop)]
#![allow(clippy::should_implement_trait)]

mod baseline;
mod encoder;
mod features;
mod heads;
mod metrics;
mod mlp;
mod runtime;
mod serialization;
mod synthetic;
mod train;

pub use baseline::{
    ClassMetrics, LookupCellKey, LookupTableBaseline, TrivialFeatureBaseline, calibrated_baselines,
    evaluate_binary, evaluate_scores, strongest_baseline_f1, train_lookup_table_baseline,
    train_trivial_feature_baseline, wilson_interval,
};
pub use encoder::{EncoderConfig, EncoderMode, SharedEncoder};
pub use features::{
    BURST_LEN_CAP, ExportedTurnColumns, FEATURE_DIM, FEATURE_SCHEMA_VERSION, FeatureSchema,
    GROUP_ACTIVITY_CAP, MSG_CHARS_CAP, PRE_DECISION_COLUMN_COUNT, PRE_STATE_DELTA_CAP,
    REPLAY_V3_DIM, SECS_SINCE_CAP, TurnFeatures, TurnReplayRow, extract_features_from_replay,
    features_for_serving, trivial_baseline_features,
};
pub use heads::turn_decision::TurnSubtask;
pub use heads::{
    HeadMetrics, HeadMode, NeuroHead, TurnDecision, TurnDecisionConfig, TurnDecisionHead,
    TurnDecisionOutput,
};
pub use metrics::{
    ReliabilityBin, average_precision, default_threshold_grid, reliability_table,
    resolve_window_days, split_holdout, tune_binary_threshold,
};
pub use mlp::{FocalLossConfig, Mlp, Rng, TrainingConfig};
pub use runtime::{HeadConfig, NeuroConfig, NeuroRuntime};
pub use serialization::{
    LoadedModel, ModelMetadata, inspect_model_file, load_complete_model, load_trained_model,
    save_complete_model,
};
pub use synthetic::generate_noisy_turn_rows;
pub use train::train_speak_epoch;

/// 模型文件的扩展名。
pub const MODEL_FILE_EXT: &str = ".neuro.bin";

/// 当前编码器 schema 版本（变更需提升）。
pub const ENCODER_SCHEMA_VERSION: &str = "encoder-v1";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoder_schema_version_is_stable() {
        // 编码器版本是持久化契约：已训练权重按它校验，变更必须有意识。
        assert_eq!(ENCODER_SCHEMA_VERSION, "encoder-v1");
    }

    #[test]
    fn feature_schema_version_is_replay_v4() {
        assert_eq!(FEATURE_SCHEMA_VERSION, "replay-v4");
        assert_eq!(FeatureSchema::current().version, FEATURE_SCHEMA_VERSION);
        assert_eq!(FeatureSchema::current().feature_count(), FEATURE_DIM);
        assert_eq!(FEATURE_DIM, REPLAY_V3_DIM + PRE_DECISION_COLUMN_COUNT * 2);
    }
}
