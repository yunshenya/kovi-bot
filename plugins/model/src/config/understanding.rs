use serde::{Deserialize, Serialize};

/// Core 接管回合的会话理解配置。
///
/// 背景：`understand()`（mood / gratitude / interests / 画像学习）一直只挂在 Host
/// 的两个入站处理器上，而普通私聊文本与"指向她"的群消息都归 Core——于是这些回合
/// 既没有情绪、也没有兴趣与关系等级的更新，README 承诺的"私聊会持续更新用户的
/// 兴趣、性格、关系等级和情绪历史"自切换起就不成立。
///
/// 打开之后，Core 接管的回合也会跑一次同样的会话理解：结果只喂给情绪、关系与
/// 画像（`project_interaction_cues` + `learn_user_profile_from_message`），不参与
/// 这一轮该不该回、回什么——理解是后台任务，不占回复延迟，也不改变消息去向。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct UnderstandingConfig {
    /// 是否为 Core 接管的回合也跑一次会话理解。
    ///
    /// 代价是每条这样的消息多一次有界分类调用（输入截断、输出上限 420 token，
    /// 与群聊那条相处证据判定同量级）。关掉它省下这次调用，代价是那些回合不再
    /// 更新情绪/兴趣/关系等级，相处证据也只剩"指向她的群消息"那一路。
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
}

impl Default for UnderstandingConfig {
    fn default() -> Self {
        Self {
            // 默认开启：这是被 Core 接管"顺手关掉"的既有行为，不是新增开销。
            core_owned_enabled: true,
            core_owned_timeout_secs: DEFAULT_CORE_OWNED_TIMEOUT_SECS,
        }
    }
}

/// 默认预算：与"Core 接管"这条链路一起上线时的取值，保持不变以免老部署行为漂移。
pub const DEFAULT_CORE_OWNED_TIMEOUT_SECS: u64 = 15;

/// 上限：一小时。比这更长的等待已经不属于"后台补一次读数"，而是任务堆积。
pub const MAX_CORE_OWNED_TIMEOUT_SECS: u64 = 3_600;

impl UnderstandingConfig {
    pub fn core_owned_enabled(&self) -> bool {
        self.core_owned_enabled
    }

    pub fn core_owned_timeout_secs(&self) -> u64 {
        self.core_owned_timeout_secs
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
