//! 「相处信号 → 静默门控」配置。
//!
//! 背景：宿主对"被 @ / 被引用"的消息一律给一次回复回合，记忆与关系状态在这条
//! 路径上没有任何发言权（2026-09-13 群 641996763 的实测事故）。这一节的参数
//! 决定她能不能因为"这个人一直这样对她"而**主动不接**。
//!
//! 为什么默认 `enabled = false`：门控一旦生效，误判的表现是"她突然不理人"，
//! 而它与"被点名必回"这条地基契约冲突。因此默认只**计数 + 打影子日志**
//! （`[SILENCE] shadow=true` 会写明"如果打开，这条会被静默"），拿真实群里的
//! 日志确认判据不误伤之后再打开。
//!
//! 静默是冷却，不是封禁：有 TTL、有衰减、有每群每日上限
//! （防"一群人轮流测试把她变哑巴"），管理员可随时解除。
//!
//! 这一节还带第二个维度：`group_cooling_enabled` 控制群级降温——个人级看的是
//! "某个人怎么对她"，群级看的是"这个群还欢迎她主动开口吗"。它只降低未点名
//! 插话的抽样频率，被点名的回合永远不受影响；默认关闭，理由与个人级相同。

use serde::{Deserialize, Serialize};

/// 相处信号与静默门控的参数。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct SilenceConfig {
    /// 是否让静默真正生效。
    ///
    /// 默认 **true**：相处经验改变行为是这个功能的用途本身，"装上但不开"会让它
    /// 在真正需要的时候恰好没生效。要只看不动就显式写 `false`——那时只记账、只打
    /// `[SILENCE] shadow=true`，可见回复一条不少（拿真实日志核判据时用得上）。
    ///
    /// 之所以能默认开：判据经过实测校准（约 6 条强烈敌意或 22 条指向她的辱骂才越
    /// 0.6），且有四重边界——3 天半衰期自然回落、善意主动降温、管理员永远放行、
    /// 私聊不拦。上线前核对过线上关系表：没有任何一条活跃张力接近阈值，
    /// 不存在"一打开就有人被静默"的存量风险。
    enabled: bool,
    /// 指向她的一条消息要被记为"不友好经验"所需的负面特征数。
    ///
    /// 计分是"证据计数"而不是"情绪打分"：一条消息最多加一分，避免一句话里
    /// 连说三个脏字就算三次。
    negative_threshold: u32,
    /// 负面证据的时间衰减窗口（天）。
    ///
    /// 实际衰减由 Core 的关系漂移执行（张力半衰期 3 天）；这个值只作为
    /// "多算一次太旧的经验"的说明性上限。
    decay_days: i64,
    /// 静默期间对方主动、友好地说了多少条才提前解除。
    ///
    /// 为什么需要它：只有惩罚没有回暖的话，一次情绪冲突会让她永久冷掉一个人，
    /// 而人是会变的。当前由关系张力的善意降温实现（每次善意按 0.12 的混合率
    /// 往 0 拉），这个值是那条通道的目标条数。
    warm_recovery_count: u32,
    /// 群级降温开关：整个群长期把她当外人时，降低她在这个群**未点名**插话的
    /// 频率（命中只放弃这一次抽样机会，不是静默，也不影响任何被点名的回合）。
    /// 默认 false＝只记账、只打影子日志（`[GROUP_COOLING] shadow=true`）。
    ///
    /// 为什么与 `enabled` 分开：个人级门控改的是"不接这个人"，群级改的是
    /// "在这个群少主动开口"。两者证据不同（关系张力 vs 群气氛）、误伤面也不同，
    /// 必须能分别打开观察，否则一个开关会把两套判据的线上表现混在一起。
    ///
    /// 默认 **true**：与个人级门控同一个判断标准——装上但不开，会让它在需要
    /// 的时候恰好没作用。要只看不动就显式写 `false`，那时只打 `[GROUP_COOLING]`
    /// 影子日志。
    group_cooling_enabled: bool,
    /// Quiet commitment: a directed request to stop replying becomes a
    /// `boundary` (+ honoring `promise`) in the behavioral index. Default on —
    /// this is the speak-gate constraint, not a shadow log.
    quiet_commitment_enabled: bool,
    /// Default quiet window when the user did not state a duration (seconds).
    quiet_commitment_default_secs: u64,
    /// Upper bound on a stated or default quiet window (seconds).
    quiet_commitment_max_secs: u64,
    /// Allow one model-generated acknowledgement on the requesting turn, then
    /// silence. `false` suppresses even that first reply.
    quiet_commitment_acknowledge_once: bool,
    /// Same-turn quiet classification through the model gateway. Independent of
    /// the 8s relation-evidence path; timeout/error fail open to none.
    quiet_commitment_judge_enabled: bool,
    /// Gateway profile: `fast` / `cheap` use the live endpoint; any other
    /// value is sent as the request `model` name.
    quiet_commitment_judge_profile: String,
    /// Hard cap for the same-turn classification (milliseconds).
    quiet_commitment_judge_timeout_ms: u64,
    /// Overlay is written only when the model is at least this sure (0..=1).
    quiet_commitment_judge_min_confidence: f32,
    /// Open-thread follow-ups: remember unfinished topics and bring them back
    /// later. Kill switch — false skips extraction, resolution, and proactive
    /// follow-up. Hydration of already-stored rows still happens.
    open_thread_enabled: bool,
    /// Model confidence floor for a newly extracted open thread (0..=1).
    open_thread_min_confidence: f32,
    /// Cap of active open threads kept per person.
    open_thread_max_per_person: u32,
    /// Cap of active open threads kept in the process-local index.
    open_thread_max_total: u32,
    /// Default expiry when the model did not give one (days).
    open_thread_default_ttl_days: u64,
    /// Skip unsolicited follow-up when relationship_level is below this (0..=10).
    open_thread_min_relationship_level: u8,
    /// 相处证据是不是交给模型判（默认开）。
    ///
    /// 关掉之后**没有任何判据在跑**：字面词表已在 2026-09-14 删除（它维护不到底，
    /// 线上实测一句"滚吧"就漏了），这条通道只剩模型这一条来源。留着这个开关是为了
    /// 出问题时能立刻停掉这次调用，而不是留一条备用判据。
    ///
    /// 判定只对**指向她**的消息发起（结构化 `@` 她 / 正文叫她的名字），
    /// 且是后台任务：它不改变这条消息该走 Core 还是 Host、该不该回。
    relation_evidence_model_enabled: bool,
    /// Relation tension at which unsolicited / continuation chance starts
    /// falling. Below this, scale is 1. Conservative: one unfriendly nudge
    /// (0.15) is the first point on the curve, well below hard silence (0.6).
    interjection_tension_start: f32,
    /// Relation tension at which the scale reaches `interjection_tension_min_scale`.
    /// Kept at the hard-silence line so the two curves meet; `@` is not scaled.
    interjection_tension_end: f32,
    /// Floor for the tension multiplier (never 0). Leaves a recovery path
    /// into ambient sampling without waiting for the 0.6 hard gate.
    interjection_tension_min_scale: f32,
    /// Group cooling pressure at which unsolicited / continuation chance
    /// starts falling. Same conservative idea as the tension start.
    interjection_cooling_start: f32,
    /// Group cooling pressure at which the scale reaches
    /// `interjection_cooling_min_scale`. Matches `GROUP_COOLING_SKIP_THRESHOLD`.
    interjection_cooling_end: f32,
    /// Floor for the group-cooling multiplier (never 0). Replaces the old
    /// binary skip at 0.6 for Host/Core sampling; `@` is still never gated here.
    interjection_cooling_min_scale: f32,
}

impl Default for SilenceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            negative_threshold: 3,
            decay_days: 30,
            warm_recovery_count: 2,
            group_cooling_enabled: true,
            quiet_commitment_enabled: true,
            quiet_commitment_default_secs: 4 * 60 * 60,
            quiet_commitment_max_secs: 24 * 60 * 60,
            quiet_commitment_acknowledge_once: true,
            quiet_commitment_judge_enabled: true,
            quiet_commitment_judge_profile: "fast".to_string(),
            quiet_commitment_judge_timeout_ms: 1500,
            quiet_commitment_judge_min_confidence: 0.7,
            open_thread_enabled: true,
            open_thread_min_confidence: 0.7,
            open_thread_max_per_person: 3,
            open_thread_max_total: 24,
            open_thread_default_ttl_days: 14,
            open_thread_min_relationship_level: 1,
            relation_evidence_model_enabled: true,
            interjection_tension_start: 0.15,
            interjection_tension_end: 0.6,
            interjection_tension_min_scale: 0.25,
            interjection_cooling_start: 0.2,
            interjection_cooling_end: 0.6,
            interjection_cooling_min_scale: 0.25,
        }
    }
}

impl SilenceConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn negative_threshold(&self) -> u32 {
        self.negative_threshold
    }

    pub fn decay_days(&self) -> i64 {
        self.decay_days
    }

    pub fn warm_recovery_count(&self) -> u32 {
        self.warm_recovery_count
    }

    /// 群级降温是否真正生效。false 时判据照跑，只打影子日志。
    pub fn group_cooling_enabled(&self) -> bool {
        self.group_cooling_enabled
    }

    /// 相处证据是否交给模型判。false 时这条通道没有任何判据在跑（字面词表已删）。
    pub fn relation_evidence_model_enabled(&self) -> bool {
        self.relation_evidence_model_enabled
    }

    pub fn interjection_tension_start(&self) -> f32 {
        self.interjection_tension_start
    }

    pub fn interjection_tension_end(&self) -> f32 {
        self.interjection_tension_end
    }

    pub fn interjection_tension_min_scale(&self) -> f32 {
        self.interjection_tension_min_scale
    }

    pub fn interjection_cooling_start(&self) -> f32 {
        self.interjection_cooling_start
    }

    pub fn interjection_cooling_end(&self) -> f32 {
        self.interjection_cooling_end
    }

    pub fn interjection_cooling_min_scale(&self) -> f32 {
        self.interjection_cooling_min_scale
    }

    pub fn quiet_commitment_enabled(&self) -> bool {
        self.quiet_commitment_enabled
    }

    pub fn quiet_commitment_default_secs(&self) -> u64 {
        self.quiet_commitment_default_secs
    }

    pub fn quiet_commitment_max_secs(&self) -> u64 {
        self.quiet_commitment_max_secs
    }

    pub fn quiet_commitment_acknowledge_once(&self) -> bool {
        self.quiet_commitment_acknowledge_once
    }

    pub fn quiet_commitment_judge_enabled(&self) -> bool {
        self.quiet_commitment_judge_enabled
    }

    pub fn quiet_commitment_judge_profile(&self) -> &str {
        self.quiet_commitment_judge_profile.as_str()
    }

    pub fn quiet_commitment_judge_timeout_ms(&self) -> u64 {
        self.quiet_commitment_judge_timeout_ms
    }

    pub fn quiet_commitment_judge_min_confidence(&self) -> f32 {
        self.quiet_commitment_judge_min_confidence
    }

    pub fn open_thread_enabled(&self) -> bool {
        self.open_thread_enabled
    }

    pub fn open_thread_min_confidence(&self) -> f32 {
        self.open_thread_min_confidence
    }

    pub fn open_thread_max_per_person(&self) -> u32 {
        self.open_thread_max_per_person
    }

    pub fn open_thread_max_total(&self) -> u32 {
        self.open_thread_max_total
    }

    pub fn open_thread_default_ttl_days(&self) -> u64 {
        self.open_thread_default_ttl_days
    }

    pub fn open_thread_min_relationship_level(&self) -> u8 {
        self.open_thread_min_relationship_level
    }

    #[cfg(test)]
    pub(crate) fn set_enabled_for_test(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    #[cfg(test)]
    pub(crate) fn set_group_cooling_enabled_for_test(&mut self, enabled: bool) {
        self.group_cooling_enabled = enabled;
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.negative_threshold == 0 {
            return Err(anyhow::anyhow!("静默门控的负面经验阈值必须大于0"));
        }
        if self.decay_days <= 0 {
            return Err(anyhow::anyhow!("静默信号的衰减窗口必须大于0天"));
        }
        if self.warm_recovery_count == 0 {
            return Err(anyhow::anyhow!("提前解除静默所需的友好条数必须大于0"));
        }
        if self.quiet_commitment_enabled {
            if self.quiet_commitment_default_secs == 0 {
                return Err(anyhow::anyhow!("quiet commitment 的默认时长必须大于 0 秒"));
            }
            if self.quiet_commitment_max_secs < self.quiet_commitment_default_secs {
                return Err(anyhow::anyhow!("quiet commitment 的上限必须不短于默认时长"));
            }
            if self.quiet_commitment_judge_enabled {
                if self.quiet_commitment_judge_timeout_ms == 0 {
                    return Err(anyhow::anyhow!(
                        "quiet commitment 的判定超时必须大于 0 毫秒"
                    ));
                }
                if self.quiet_commitment_judge_profile.trim().is_empty() {
                    return Err(anyhow::anyhow!("quiet commitment 的判定 profile 不能为空"));
                }
                if !self.quiet_commitment_judge_min_confidence.is_finite()
                    || !(0.0..=1.0).contains(&self.quiet_commitment_judge_min_confidence)
                {
                    return Err(anyhow::anyhow!(
                        "quiet commitment 的判定置信门槛必须在 0 到 1 之间"
                    ));
                }
            }
        }
        if self.open_thread_enabled {
            if !self.open_thread_min_confidence.is_finite()
                || !(0.0..=1.0).contains(&self.open_thread_min_confidence)
            {
                return Err(anyhow::anyhow!(
                    "open_thread 的判定置信门槛必须在 0 到 1 之间"
                ));
            }
            if self.open_thread_max_per_person == 0 {
                return Err(anyhow::anyhow!("open_thread 每人上限必须大于 0"));
            }
            if self.open_thread_max_total < self.open_thread_max_per_person {
                return Err(anyhow::anyhow!("open_thread 总上限必须不小于每人上限"));
            }
            if self.open_thread_default_ttl_days == 0 {
                return Err(anyhow::anyhow!("open_thread 默认保留天数必须大于 0"));
            }
            if self.open_thread_min_relationship_level > 10 {
                return Err(anyhow::anyhow!(
                    "open_thread 的最低关系等级必须在 0 到 10 之间"
                ));
            }
        }
        for (name, start, end, min_scale) in [
            (
                "interjection_tension",
                self.interjection_tension_start,
                self.interjection_tension_end,
                self.interjection_tension_min_scale,
            ),
            (
                "interjection_cooling",
                self.interjection_cooling_start,
                self.interjection_cooling_end,
                self.interjection_cooling_min_scale,
            ),
        ] {
            if !(0.0..=1.0).contains(&start)
                || !(0.0..=1.0).contains(&end)
                || !(0.0..=1.0).contains(&min_scale)
            {
                return Err(anyhow::anyhow!(
                    "silence.{name}_start/end/min_scale 必须在 0 到 1 之间"
                ));
            }
            if start >= end {
                return Err(anyhow::anyhow!(
                    "silence.{name}_start 必须小于 {name}_end（当前 {start} >= {end}）"
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::SilenceConfig;

    #[test]
    fn defaults_are_bounded_and_the_gate_is_on() {
        let config = SilenceConfig::default();
        // 个人级门控默认生效：装上但不开，会让这个功能在需要时恰好没作用。
        assert!(config.enabled());
        // 群级降温是另一个维度、独立开关，同样默认开启。
        assert!(config.group_cooling_enabled());
        assert!(config.quiet_commitment_enabled());
        assert!(config.quiet_commitment_acknowledge_once());
        assert!(config.quiet_commitment_judge_enabled());
        assert_eq!(config.quiet_commitment_judge_profile(), "fast");
        assert_eq!(config.quiet_commitment_judge_timeout_ms(), 1500);
        assert!((config.quiet_commitment_judge_min_confidence() - 0.7).abs() < f32::EPSILON);
        assert!(config.open_thread_enabled());
        assert!((config.open_thread_min_confidence() - 0.7).abs() < f32::EPSILON);
        assert_eq!(config.open_thread_max_per_person(), 3);
        assert_eq!(config.open_thread_max_total(), 24);
        assert_eq!(config.open_thread_default_ttl_days(), 14);
        assert_eq!(config.open_thread_min_relationship_level(), 1);
        assert!(
            (config.interjection_tension_start() - 0.15).abs() < f32::EPSILON
                && (config.interjection_tension_end() - 0.6).abs() < f32::EPSILON
                && (config.interjection_tension_min_scale() - 0.25).abs() < f32::EPSILON,
            "张力插话降权默认必须保守：从一条不友好开始滑，0.6 仍留 25% 机会"
        );
        assert!(config.validate().is_ok());
        // 有界：必须有衰减窗口与回暖通道，否则静默会变成永久冷处理。
        assert!(config.decay_days() > 0);
        assert!(config.warm_recovery_count() > 0);
    }

    #[test]
    fn zero_valued_parameters_are_rejected_instead_of_silently_behaving_oddly() {
        for broken in [
            SilenceConfig {
                negative_threshold: 0,
                ..SilenceConfig::default()
            },
            SilenceConfig {
                decay_days: 0,
                ..SilenceConfig::default()
            },
            SilenceConfig {
                warm_recovery_count: 0,
                ..SilenceConfig::default()
            },
            SilenceConfig {
                quiet_commitment_default_secs: 0,
                ..SilenceConfig::default()
            },
        ] {
            assert!(broken.validate().is_err());
        }
    }
}
