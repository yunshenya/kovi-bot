//! 决策 shadow（第 3 步的反事实通道）的配置。
//!
//! # 为什么它需要一个配置节
//!
//! 这条通道一肩挑两件事，而两件事对"问多勤"的要求差着两个量级：
//!
//! 1. **测量**：把"她说/等/沉默"的分歧率量出来。要把比例定到 ±10%，第一道门大约需要
//!    几十条读数（§9.77 的样本量那行）——按 2 条/小时要一两天。
//! 2. **吞吐**：开关打开后，**晋升寄生在这条通道上**（§9.82）——问 2 条/小时就只能补
//!    2 次/小时，效果小到看不见；要拿到 §9.80 那个量级，提问速率得提到被挡下那一批的
//!    量级（上百条/小时）。
//!
//! 这两件事都只是"问一句、记一格"，不改她的任何判定。但**问多勤是花钱的**，
//! 所以它是一个配置，而不是写死在代码里的常量。
//!
//! # 默认值与今天完全一致
//!
//! `ask_per_hour = 2`、`ask_burst = 1` —— 就是 2026-09-21 起一直在跑的那组数。
//! 换配置**不需要发版**：服务端改 `bot.conf.toml` 后 `POST /api/config/reload` 即可。

use serde::{Deserialize, Serialize};

/// 反事实提问的令牌桶参数。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct ShadowConfig {
    /// 每小时补几个令牌（两道门各自一把桶，所以总量是它的两倍）。
    ask_per_hour: u32,
    /// 桶容量：一次最多连着问几条。
    ask_burst: u32,
}

/// 突发的上限：桶再大也只是"一次多问几条"，但它乘的是每条几千 token 的上下文，
/// 所以给一个硬上限，免得配置里一个笔误把账单放大两个量级。
const MAX_ASK_BURST: u32 = 64;

impl Default for ShadowConfig {
    fn default() -> Self {
        // **与今天在跑的那组数逐字相同**（`ShadowAskPolicy` 原来的写死默认）：
        // 加这一节不该改变任何行为。
        Self {
            ask_per_hour: 2,
            ask_burst: 1,
        }
    }
}

impl ShadowConfig {
    /// **仅供测试**：就地改限额（见 `ModelConfig::set_shadow_limits_for_test`）。
    #[cfg(test)]
    pub(crate) fn with_limits_for_test(mut self, ask_burst: u32, ask_per_hour: u32) -> Self {
        self.ask_burst = ask_burst;
        self.ask_per_hour = ask_per_hour;
        self
    }

    pub fn ask_per_hour(&self) -> u32 {
        self.ask_per_hour
    }

    pub fn ask_burst(&self) -> u32 {
        self.ask_burst
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.ask_burst > MAX_ASK_BURST {
            return Err(anyhow::anyhow!(
                "shadow.ask_burst 不能大于 {MAX_ASK_BURST}（它是「一次一连问几条」的容量，每条都要带几千 token 的上下文）"
            ));
        }
        Ok(())
    }
}

/// 覆盖配置把提问限额写成 0 时，启动日志要能看见。
///
/// `0` 仍是合法的关断（`validate` 不拒绝它）。没有这句警告时，
/// 现象只是「读数忽然不涨了」，因为没有提问就没有提问日志。
#[must_use]
pub fn shadow_probe_off_warning(ask_burst: u32, ask_per_hour: u32) -> Option<String> {
    if ask_burst == 0 || ask_per_hour == 0 {
        Some(format!(
            "决策 shadow 反事实提问已关闭：ask_burst={ask_burst} ask_per_hour={ask_per_hour}。\
             0 是合法关断，但覆盖配置写成 0 时不会再有提问日志，读数会停在原地。"
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ASK_BURST, ShadowConfig};

    /// **默认必须与今天在跑的那组数逐字相同。**
    ///
    /// 加一节配置、把写死的常量搬进来，最容易出的错就是"顺手改了个数"——
    /// 那会在一次普通发布里悄悄把提问频率提高或降低，而症状只是"读数变多/变少"，
    /// 没人会把它跟配置联系起来。
    ///
    /// 变异：把默认改成 4/2 ⇒ 这条红。
    #[test]
    fn the_shadow_defaults_match_what_is_already_running() {
        let config = ShadowConfig::default();
        assert_eq!(config.ask_per_hour(), 2);
        assert_eq!(config.ask_burst(), 1);
        assert!(config.validate().is_ok());
    }

    /// 突发的硬上限：配置笔误不该把账单放大两个量级。
    ///
    /// 变异：去掉 `validate` 里那个判断 ⇒ 这条红。
    #[test]
    fn an_absurd_burst_is_rejected_instead_of_silently_accepted() {
        let config = ShadowConfig {
            ask_burst: MAX_ASK_BURST + 1,
            ..ShadowConfig::default()
        };
        assert!(config.validate().is_err());
    }

    /// **`ask_per_hour = 0` 是合法的，含义是"关掉"**——而它在生产上的现象是
    /// "读数忽然不涨了"，因为**没有提问就没有提问日志**。所以那个值不能被 `validate`
    /// 拒掉（拒掉会让配置改不回去），但必须有人看得见：生效值打在维护轮那一行里
    /// （`shadow_promotion_status`），启动时就能看到 `0/小时（等于关掉）`。
    ///
    /// 变异：把 `validate` 改成拒绝 0 ⇒ 这条红（"关不掉"比"悄悄关掉"更糟）。
    #[test]
    fn a_zero_rate_is_a_legal_way_to_turn_the_probe_off() {
        let config = ShadowConfig {
            ask_per_hour: 0,
            ask_burst: 1,
        };
        assert!(
            config.validate().is_ok(),
            "0 要能写进去（那是关掉，不是非法值）"
        );
        let warning = super::shadow_probe_off_warning(config.ask_burst(), config.ask_per_hour())
            .expect("写成 0 时启动必须能看见一句警告");
        assert!(
            warning.contains("已关闭") && warning.contains("ask_per_hour=0"),
            "{warning}"
        );
        assert!(
            super::shadow_probe_off_warning(0, 2).is_some(),
            "突发为 0 同样发不出提问"
        );
        assert!(
            super::shadow_probe_off_warning(
                ShadowConfig::default().ask_burst(),
                ShadowConfig::default().ask_per_hour()
            )
            .is_none(),
            "默认限额不该告警"
        );
    }

    /// 部分配置（真实部署里继承下来的那份就是这样）⇒ 缺的键落到默认。
    ///
    /// **不 `install`、只解析**：`install` 是进程级替换，并行跑的其他用例会读到
    /// 这份配置，而它是"别的节全是默认值"的一份——那会真的影响别的用例（踩过，见
    /// `ModelConfig::set_shadow_limits_for_test` 的注释）。
    #[test]
    fn a_partial_section_keeps_the_default_that_is_not_written() {
        let config = crate::config::validate_candidate("[shadow]\nask_per_hour = 12\n")
            .expect("候选配置应合法");
        assert_eq!(config.shadow().ask_per_hour(), 12);
        assert_eq!(config.shadow().ask_burst(), 1, "没写的那个键仍是默认值");
    }
}
