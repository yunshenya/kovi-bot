// SPDX-License-Identifier: GPL-3.0-only
//! 她自己排的事（`[plans]`）。
//!
//! 只放两道闸门：每天最多叫醒几次、哪些小时算安静时段。任务本身（做什么、
//! 什么时候、怎么算做完）在她的 `surf_plans` 表里，不在配置里——那是她自己的
//! 日历，改配置不该能替她排事。

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct PlansConfig {
    /// 她自己排的事每天最多叫醒几次（按「今天开始跑过的计划」计）。
    max_self_runs_per_day: u32,
    /// 安静时段起止（Asia/Shanghai，`HH:MM`）。这段时间不启动她自己排的新回合；
    /// 主人当场安排的事不受影响。
    quiet_start: String,
    quiet_end: String,
}

impl Default for PlansConfig {
    fn default() -> Self {
        Self {
            max_self_runs_per_day: 20,
            quiet_start: "01:00".to_string(),
            quiet_end: "07:00".to_string(),
        }
    }
}

impl PlansConfig {
    /// 折成 surf 侧的类型；不合法的时间退回默认值，不让一个手误把调度关掉。
    pub fn limits(&self) -> surf::plan::Limits {
        surf::plan::Limits::from_config(
            self.max_self_runs_per_day,
            &self.quiet_start,
            &self.quiet_end,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_a_twenty_run_budget_and_a_night_window() {
        let limits = PlansConfig::default().limits();
        assert_eq!(limits.max_self_runs_per_day, 20);
        assert_eq!(limits.quiet_start_min, 60);
        assert_eq!(limits.quiet_end_min, 420);
    }

    #[test]
    fn bad_times_fall_back_instead_of_disabling_the_schedule() {
        let config = PlansConfig {
            max_self_runs_per_day: 0,
            quiet_start: "夜里".into(),
            quiet_end: "25:00".into(),
        };
        let limits = config.limits();
        assert_eq!(limits.max_self_runs_per_day, 20);
        assert_eq!(limits.quiet_start_min, 60);
        assert_eq!(limits.quiet_end_min, 420);
    }
}
