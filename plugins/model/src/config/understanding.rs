use serde::{Deserialize, Serialize};

/// Core 接管回合的会话理解配置。
///
/// 背景：`understand()`（mood / gratitude / interests / 画像学习）一直只挂在 Host
/// 的两个入站处理器上，而普通私聊文本与"指向她"的群消息都归 Core——于是这些回合
/// 既没有情绪、也没有兴趣与关系等级的更新，README 承诺的"私聊会持续更新用户的
/// 兴趣、性格、关系等级和情绪历史"自切换起就不成立。
///
/// 打开之后，Core 接管的回合也会跑一次同样的会话理解：情绪/画像仍走后台投影，
/// 规划器最多短等同一份结果来把本轮升格为工具轮（强制创建提醒/持续任务等）。
/// 分类失败落中性，不回退词表。普通回复回合带不带 `web.search` 等工具与这里无关，
/// 由 `tools.reply_offer_enabled` 单独管。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct UnderstandingConfig {
    /// 是否为 Core 接管的回合也跑一次会话理解。
    ///
    /// 代价是每条这样的消息多一次有界分类调用（输入截断、输出上限 420 token，
    /// 与群聊那条相处证据判定同量级）。关掉它省下这次调用，代价是那些回合不再
    /// 更新情绪/兴趣/关系等级，相处证据也只剩"指向她的群消息"那一路；会话理解
    /// 判出的工具轮升格与"必须真的建提醒/持续任务"的轮末守卫也随之落中性。
    /// 普通回复回合的工具清单照常下发（`tools.reply_offer_enabled`）。
    core_owned_enabled: bool,
    /// 后台补跑理解的超时（秒）。超过就放弃这一条的读数。
    ///
    /// **为什么可配**：这是"预算 vs 模型延迟"的取舍，而模型延迟在不同部署上差一个
    /// 数量级。2026-09-18 线上实测这台：`unlabeled`（理解走这条）最大 **18.9 秒**，
    /// 而 `core_reply` 最大 **36.6 秒**——原来写死的 15 秒因此每 9 条 Core 接管的消息
    /// 就吃掉约 2 条的读数（2/9）。默认仍是 15（不改既有行为），延迟大的部署自己调高。
    ///
    /// 调高的代价是单条任务多等一会儿：它是后台任务、不占回复延迟，任务数由消息到达
    /// 速率决定，所以这里只防"零"与"离谱值"，不设过窄的上界。
    core_owned_timeout_secs: u64,
    /// 未点名回合的理解把握闸门。关掉则只走占位符与改判门槛，不再因
    /// `understanding_confidence` 静默。
    turn_confidence_gate_enabled: bool,
    /// 未点名且模型自评理解把握低于此值时保持沉默（0..=1）。
    min_understanding_confidence: f32,
    /// 窗口里还有未看的图 / 未展开的转发时，未点名回合直接沉默。
    /// 被点名的回合不受这条约束，可以自然追问。
    uncaptioned_blocks_unaddressed: bool,
    /// Core/Mind 提案沉默时，未点名改判必须带原因和置信。关掉则维持旧行为。
    silence_override_gate_enabled: bool,
    /// 未点名改判开口的最低置信（0..=1）。缺字段或低于此值就维持沉默。
    silence_override_min_confidence: f32,
}

impl Default for UnderstandingConfig {
    fn default() -> Self {
        Self {
            // 默认开启：这是被 Core 接管"顺手关掉"的既有行为，不是新增开销。
            core_owned_enabled: true,
            core_owned_timeout_secs: DEFAULT_CORE_OWNED_TIMEOUT_SECS,
            turn_confidence_gate_enabled: true,
            min_understanding_confidence: DEFAULT_MIN_UNDERSTANDING_CONFIDENCE,
            uncaptioned_blocks_unaddressed: true,
            silence_override_gate_enabled: true,
            silence_override_min_confidence: DEFAULT_SILENCE_OVERRIDE_MIN_CONFIDENCE,
        }
    }
}

/// 默认预算：与"Core 接管"这条链路一起上线时的取值，保持不变以免老部署行为漂移。
pub const DEFAULT_CORE_OWNED_TIMEOUT_SECS: u64 = 15;

/// 上限：一小时。比这更长的等待已经不属于"后台补一次读数"，而是任务堆积。
pub const MAX_CORE_OWNED_TIMEOUT_SECS: u64 = 3_600;
/// 未点名自评把握的默认门槛：宁可少接一句，也不解析一张没看见的图。
pub const DEFAULT_MIN_UNDERSTANDING_CONFIDENCE: f32 = 0.55;
/// 未点名改判开口的默认门槛，高于理解门槛——推翻 Core 的沉默要更有把握。
pub const DEFAULT_SILENCE_OVERRIDE_MIN_CONFIDENCE: f32 = 0.7;

impl UnderstandingConfig {
    pub fn core_owned_enabled(&self) -> bool {
        self.core_owned_enabled
    }

    pub fn core_owned_timeout_secs(&self) -> u64 {
        self.core_owned_timeout_secs
    }

    pub fn turn_confidence_gate_enabled(&self) -> bool {
        self.turn_confidence_gate_enabled
    }

    pub fn min_understanding_confidence(&self) -> f32 {
        self.min_understanding_confidence
    }

    pub fn uncaptioned_blocks_unaddressed(&self) -> bool {
        self.uncaptioned_blocks_unaddressed
    }

    pub fn silence_override_gate_enabled(&self) -> bool {
        self.silence_override_gate_enabled
    }

    pub fn silence_override_min_confidence(&self) -> f32 {
        self.silence_override_min_confidence
    }

    #[cfg(test)]
    pub(crate) fn set_turn_gates_for_test(
        &mut self,
        turn_confidence_gate_enabled: bool,
        min_understanding_confidence: f32,
        uncaptioned_blocks_unaddressed: bool,
        silence_override_gate_enabled: bool,
        silence_override_min_confidence: f32,
    ) {
        self.turn_confidence_gate_enabled = turn_confidence_gate_enabled;
        self.min_understanding_confidence = min_understanding_confidence;
        self.uncaptioned_blocks_unaddressed = uncaptioned_blocks_unaddressed;
        self.silence_override_gate_enabled = silence_override_gate_enabled;
        self.silence_override_min_confidence = silence_override_min_confidence;
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.core_owned_timeout_secs >= 1,
            "understanding.core_owned_timeout_secs 至少为 1 秒（0 = 每次理解都必然超时）"
        );
        anyhow::ensure!(
            self.core_owned_timeout_secs <= MAX_CORE_OWNED_TIMEOUT_SECS,
            "understanding.core_owned_timeout_secs 不应超过 {MAX_CORE_OWNED_TIMEOUT_SECS} 秒"
        );
        for (name, value) in [
            (
                "min_understanding_confidence",
                self.min_understanding_confidence,
            ),
            (
                "silence_override_min_confidence",
                self.silence_override_min_confidence,
            ),
        ] {
            anyhow::ensure!(
                value.is_finite() && (0.0..=1.0).contains(&value),
                "understanding.{name} 必须在 0 到 1 之间"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_CORE_OWNED_TIMEOUT_SECS, MAX_CORE_OWNED_TIMEOUT_SECS, UnderstandingConfig,
    };

    /// 默认值就是上线时的常量：加这个参数不该悄悄改老部署的行为。
    #[test]
    fn the_default_budget_matches_the_shipped_constant() {
        assert_eq!(
            UnderstandingConfig::default().core_owned_timeout_secs(),
            DEFAULT_CORE_OWNED_TIMEOUT_SECS
        );
    }

    /// 闸门默认开着，关掉就是杀开关。
    #[test]
    fn turn_gates_default_to_on_with_bounded_thresholds() {
        let config = UnderstandingConfig::default();
        assert!(config.turn_confidence_gate_enabled());
        assert!(config.uncaptioned_blocks_unaddressed());
        assert!(config.silence_override_gate_enabled());
        assert!((config.min_understanding_confidence() - 0.55).abs() < f32::EPSILON);
        assert!((config.silence_override_min_confidence() - 0.7).abs() < f32::EPSILON);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn turn_gate_thresholds_must_stay_in_unit_interval() {
        let invalid = |min_understanding: f32, override_min: f32| {
            let mut config = UnderstandingConfig::default();
            config.set_turn_gates_for_test(true, min_understanding, true, true, override_min);
            config.validate()
        };
        assert!(invalid(-0.1, 0.7).is_err());
        assert!(invalid(0.55, 1.1).is_err());
        assert!(invalid(0.0, 1.0).is_ok());
    }

    /// 0 秒必须被拒绝：那等于"每次理解都必然超时"，是个静默失效的配置。
    #[test]
    fn a_zero_budget_is_refused() {
        let with_budget = |secs: u64| UnderstandingConfig {
            core_owned_timeout_secs: secs,
            ..UnderstandingConfig::default()
        };
        assert!(with_budget(0).validate().is_err(), "0 秒应当被拒绝");
        assert!(with_budget(45).validate().is_ok(), "45 秒应当被接受");
        assert!(
            with_budget(MAX_CORE_OWNED_TIMEOUT_SECS + 1)
                .validate()
                .is_err(),
            "超过上限应当被拒绝"
        );
    }
}
