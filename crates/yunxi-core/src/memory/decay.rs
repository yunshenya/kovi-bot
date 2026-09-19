//! 衰减与强化：一条记忆的强度随时间的走向。
//!
//! v2 的记忆链最后一格（`… → long_term_memory → decay & reinforcement`）。这两件事必须在
//! 一起：衰减只认**最后一次重算的时刻**（[`decayed_strength`] 的 `strength_updated_at`），
//! 而强化正是推进那个时刻的动作（[`reinforced_strength`]）。拿"发生时间"当衰减起点，等于把
//! "很久以前发生、但最近被反复召回"的记忆按全部年龄一次抹掉——刚抬起来的那一档白抬。
//!
//! 保护带之上的强度不参与衰减：有些事不该被时间冲淡。

use crate::EncodingStrength;
use crate::memory_trace::{MAX_REINFORCEMENT_GAIN, TraceTuning};
use std::time::Duration;

/// 一次强化把长期记忆的强度抬多少。
///
/// 它按这次经历的强度按比例给，而不是一个固定值：一次很重的同类事件比一次
/// 轻描淡写的更能让那条记忆站得住。上界 [`MAX_REINFORCEMENT_GAIN`]。
#[must_use]
pub fn reinforcement_gain(strength: EncodingStrength) -> u8 {
    (strength.strength() * f32::from(MAX_REINFORCEMENT_GAIN))
        .round()
        .clamp(1.0, f32::from(MAX_REINFORCEMENT_GAIN)) as u8
}

/// 折成"长期记忆的稳定强度"。
///
/// Core 提供**规则**，宿主决定**节拍**：它已经有保留期清理
/// （`memory_store::cleanup`），在那里顺带做最省事。长期记忆的强度按
/// [`TraceTuning::memory_strength_half_life`] 朝零衰减，于是"淡忘"发生在
/// "删除"之前——过了 [`crate::MEMORY_PROTECTED_IMPORTANCE`] 的那条不在此列，
/// 那是"永远不该忘"的意思。
///
/// # `elapsed` 从哪来
///
/// **从"这条强度上一次被重算"到现在的距离**，不是从事情发生到现在。
/// 一条记忆身上有三个时刻，它们回答的是三个不同的问题，不可互换：
///
/// - `occurred_at`：这件事**发生**在什么时候——衡量内容有多旧，用来排序、
///   算新鲜度、判保留期；
/// - `created_at`：这条记忆**落库**在什么时候——不可变，只在缺失时兜底；
/// - `strength_updated_at`：这条强度**最后一次被重算**在什么时候——每次强化
///   都会推进它，**衰减只认它**。
///
/// 拿 `occurred_at` 当衰减起点，等于把"很久以前发生、但最近被反复召回"的记忆
/// 按全部年龄一次抹掉，[`reinforced_strength`] 抬起来的那一档白抬。宿主侧的
/// 列语义与写入顺序见 [`crate::platform::ports::MemoryStore::reinforce`]。
#[must_use]
pub fn decayed_strength(importance: u8, elapsed: Duration, tuning: TraceTuning) -> u8 {
    if importance >= crate::MEMORY_PROTECTED_IMPORTANCE {
        return importance;
    }
    let retention = crate::executive::plan::exponential_retention(
        elapsed,
        tuning.memory_strength_half_life.as_secs_f64(),
    ) as f32;
    (f32::from(importance) * retention.clamp(0.0, 1.0))
        .round()
        .clamp(0.0, f32::from(crate::MAX_MEMORY_IMPORTANCE)) as u8
}

/// 强化之后的强度：在现有值上抬一档，不超过上界。
#[must_use]
pub fn reinforced_strength(importance: u8, gain: u8) -> u8 {
    importance
        .saturating_add(gain)
        .min(crate::MAX_MEMORY_IMPORTANCE)
}
