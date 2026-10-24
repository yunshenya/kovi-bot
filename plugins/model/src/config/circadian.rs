//! `[circadian]`：双过程睡眠模型的可调参数。
//!
//! **没有开关**：作息和人一样一直在运行，紧急回退靠回滚部署。
//! `qq_call.outgoing_quiet_hours` 仍是主动开口 / 外呼的显式覆盖，与这里取并集。
//! 每次读取都走 `config::get()`，所以热重载后下一个节拍即生效。

use crate::circadian::model::CircadianParams;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct CircadianConfig {
    /// 睡眠中点（本地小时）。默认 5.0 ⇒ 无负荷时约 1:00 睡、9:00 醒。
    sleep_midpoint_hour: f64,
    /// 本地时区相对 UTC 的小时数（Asia/Shanghai = 8）。
    utc_offset_hours: i32,
    /// 每日相位抖动幅度（分钟），每个节律日抽一次并持久化。
    daily_jitter_minutes: f64,
    /// 入睡阈值基线 H₀。
    upper_threshold: f64,
    /// 醒来阈值基线 L₀。
    lower_threshold: f64,
    /// 过程 C 对两条阈值的调制幅度 a。
    circadian_amplitude: f64,
    /// 醒着时睡眠压力上涨的半衰期（小时）。
    wake_rise_half_life_hours: f64,
    /// 睡着时睡眠压力回落的半衰期（小时）。
    sleep_decay_half_life_hours: f64,
    /// 每条点名 / 私聊消息带来的额外睡眠压力（推向 1 的比例）。
    load_per_message: f64,
    /// 每条消息带来的唤醒度。
    arousal_per_message: f64,
    /// 唤醒度上限（也是被叫醒时的唤醒度）。
    arousal_cap: f64,
    /// 唤醒度半衰期（分钟）。
    arousal_half_life_minutes: f64,
    /// 警觉度低于它读作"困"：主动开口暂停、插话变少。
    drowsy_alertness: f64,
    /// 睡着时主人（bot 管理员）在这个窗口内叫她这么多次就会醒。
    urgent_owner_mentions: u32,
    /// 睡着时其他人在窗口内叫她这么多次就会醒。
    urgent_other_mentions: u32,
    /// 叫醒判据的窗口（秒）。
    urgent_window_secs: u64,
    /// 醒来后最多回几个会话（其余只当"看过了"）。
    wake_reply_max_scopes: usize,
    /// 节拍间隔（秒）。
    tick_secs: u64,
}

impl Default for CircadianConfig {
    fn default() -> Self {
        let p = CircadianParams::default();
        Self {
            sleep_midpoint_hour: p.sleep_midpoint_hour,
            utc_offset_hours: p.utc_offset_hours,
            daily_jitter_minutes: p.daily_jitter_minutes,
            upper_threshold: p.upper_threshold,
            lower_threshold: p.lower_threshold,
            circadian_amplitude: p.circadian_amplitude,
            wake_rise_half_life_hours: p.wake_rise_half_life_hours,
            sleep_decay_half_life_hours: p.sleep_decay_half_life_hours,
            load_per_message: p.load_per_message,
            arousal_per_message: p.arousal_per_message,
            arousal_cap: p.arousal_cap,
            arousal_half_life_minutes: p.arousal_half_life_minutes,
            drowsy_alertness: p.drowsy_alertness,
            urgent_owner_mentions: 2,
            urgent_other_mentions: 5,
            urgent_window_secs: 300,
            wake_reply_max_scopes: 4,
            tick_secs: 60,
        }
    }
}

impl CircadianConfig {
    #[must_use]
    pub(crate) fn params(&self) -> CircadianParams {
        CircadianParams {
            sleep_midpoint_hour: self.sleep_midpoint_hour,
            utc_offset_hours: self.utc_offset_hours,
            daily_jitter_minutes: self.daily_jitter_minutes,
            upper_threshold: self.upper_threshold,
            lower_threshold: self.lower_threshold,
            circadian_amplitude: self.circadian_amplitude,
            wake_rise_half_life_hours: self.wake_rise_half_life_hours,
            sleep_decay_half_life_hours: self.sleep_decay_half_life_hours,
            load_per_message: self.load_per_message,
            arousal_per_message: self.arousal_per_message,
            arousal_cap: self.arousal_cap,
            arousal_half_life_minutes: self.arousal_half_life_minutes,
            drowsy_alertness: self.drowsy_alertness,
        }
    }

    #[must_use]
    pub fn urgent_owner_mentions(&self) -> u32 {
        self.urgent_owner_mentions
    }
    #[must_use]
    pub fn urgent_other_mentions(&self) -> u32 {
        self.urgent_other_mentions
    }
    #[must_use]
    pub fn urgent_window_secs(&self) -> u64 {
        self.urgent_window_secs
    }
    #[must_use]
    pub fn wake_reply_max_scopes(&self) -> usize {
        self.wake_reply_max_scopes
    }
    #[must_use]
    pub fn tick_secs(&self) -> u64 {
        self.tick_secs.clamp(5, 600)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        let finite = [
            self.sleep_midpoint_hour,
            self.daily_jitter_minutes,
            self.upper_threshold,
            self.lower_threshold,
            self.circadian_amplitude,
            self.wake_rise_half_life_hours,
            self.sleep_decay_half_life_hours,
            self.load_per_message,
            self.arousal_per_message,
            self.arousal_cap,
            self.arousal_half_life_minutes,
            self.drowsy_alertness,
        ];
        anyhow::ensure!(
            finite.iter().all(|v| v.is_finite()),
            "[circadian] 参数必须是有限数"
        );
        anyhow::ensure!(
            (0.0..24.0).contains(&self.sleep_midpoint_hour),
            "[circadian] sleep_midpoint_hour 应在 0..24"
        );
        anyhow::ensure!(
            (-14..=14).contains(&self.utc_offset_hours),
            "[circadian] utc_offset_hours 应在 -14..=14"
        );
        anyhow::ensure!(
            (0.0..=180.0).contains(&self.daily_jitter_minutes),
            "[circadian] daily_jitter_minutes 应在 0..=180"
        );
        anyhow::ensure!(
            0.0 < self.lower_threshold
                && self.lower_threshold < self.upper_threshold
                && self.upper_threshold < 1.0,
            "[circadian] 需要 0 < lower_threshold < upper_threshold < 1"
        );
        anyhow::ensure!(
            (0.0..0.5).contains(&self.circadian_amplitude)
                && self.lower_threshold - self.circadian_amplitude > 0.0
                && self.upper_threshold + self.circadian_amplitude < 1.0
                && self.arousal_cap < 1.0,
            "[circadian] circadian_amplitude / arousal_cap 过大：阈值会越出 (0, 1)，她可能永远睡不着或醒不来"
        );
        anyhow::ensure!(
            self.wake_rise_half_life_hours > 0.5
                && self.sleep_decay_half_life_hours > 0.25
                && self.arousal_half_life_minutes > 0.5,
            "[circadian] 半衰期过小"
        );
        anyhow::ensure!(
            (0.0..0.1).contains(&self.load_per_message),
            "[circadian] load_per_message 应在 0..0.1"
        );
        anyhow::ensure!(
            self.arousal_per_message >= 0.0 && self.arousal_cap >= 0.0,
            "[circadian] 唤醒度参数不能为负"
        );
        anyhow::ensure!(
            (0.0..1.0).contains(&self.drowsy_alertness),
            "[circadian] drowsy_alertness 应在 0..1"
        );
        anyhow::ensure!(
            self.urgent_owner_mentions >= 1 && self.urgent_other_mentions >= 1,
            "[circadian] 叫醒次数至少 1"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate_and_match_the_pure_model() {
        let config = CircadianConfig::default();
        config.validate().unwrap();
        assert_eq!(config.params(), CircadianParams::default());
    }

    #[test]
    fn rejects_thresholds_that_could_trap_her_awake() {
        let config = CircadianConfig {
            upper_threshold: 0.95,
            ..CircadianConfig::default()
        };
        assert!(config.validate().is_err());
    }
}
