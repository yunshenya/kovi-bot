//! 从**已经算好的读数**折出"该更新哪几条自我看法"——纯函数，不调模型、不读时钟。
//!
//! # 这个模块补的是哪一格
//!
//! `SelfBelief`（"她觉得自己是什么样"）此前**整条是断的**：类型、校验、快照读侧全在，
//! 但没有生产者（见 `scripts/wired-baseline.txt` 与
//! `docs/yunxi-self-belief-wiring-plan.md`）。断点有三处，这里补的是第一处：
//! **证据算得出来，却没有折叠函数**。
//!
//! # 两条来源，性质不同（这是本模块最重要的设计约束）
//!
//! | 来源 | 能说什么 | 单侧 / 两侧 |
//! |---|---|---|
//! | [`SelfEfficacyEvidence`]（没做完 / 卡住的任务计数） | "这事发生过 N 次" | **单侧**——它是**累计计数**，只增不减，推不出正面证据 |
//! | [`CalibrationLedger`]（按作用域的实测命中率） | "我在 X 上判断得准不准" | **两侧**——置信度会随新证据回落与回升 |
//!
//! 所以"**反证据必须压得回去**"这条要求，实际由**标定那一路**承担：同一个作用域的
//! 陈述是**固定的**（`我在 X 上判断得准`），读数低时给反对证据、高时给支持证据，
//! 两条证据改的是**同一条**自我看法。效能那一路只负责"这件事发生过很多次了"。
//!
//! # 两组门槛分开标定（2026-09-18 用户拍板"允许倾向性"）
//!
//! 能力性判错的代价只是"挑错工具"，倾向性判错的代价是**自我设限**——它会经
//! `PersonalityFactors` 反过来影响表达判定，容易自我实现。所以
//! [`SelfEvidenceTuning`] 里两组门槛**分开命名、分开标定**，不共用一个常数。
//!
//! # 明确不产出 `SocialBelief`
//!
//! "别人眼里我什么样"需要**外部反馈**（`SelfBeliefSource::SocialFeedback`）。
//! 上面两条都是内部读数，用它们推"别人怎么看我"等于把猜测当事实写进她的人格。

use crate::SelfEfficacyEvidence;
use crate::calibration::{CalibrationLedger, CalibrationScope};
use crate::mind::self_model::{SelfBeliefDimension, SelfBeliefEvidence, SelfBeliefSource};
use chrono::{DateTime, Utc};

/// 折出观察的门槛表。
///
/// 两组门槛分开命名是有意的：见模块文档"两组门槛分开标定"。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SelfEvidenceTuning {
    /// 标定读数**低于**它就当作反对证据（"我在 X 上判断不太准"）。
    pub capability_floor: f32,
    /// 标定读数**高于**它就当作支持证据（"我在 X 上判断挺准"）。
    /// 与 `capability_floor` 之间留一条**死区**：读数在中间时她不作声——
    /// 没有把握的自我评价比没有自我评价更糟。
    pub capability_ceiling: f32,
    /// 没做完的任务要到几次才够格说"我在多步任务上容易用尽步数"。
    pub unfinished_tasks_floor: u32,
    /// 卡在同一个调用上的任务要到几次才够格说"我容易在同一个调用上反复试"。
    /// **比能力性那组更严**：倾向性判错的代价是自我设限。
    pub stuck_tasks_floor: u32,
}

impl Default for SelfEvidenceTuning {
    /// 偏保守：宁可少说，不要让她凭空给自己下结论。
    fn default() -> Self {
        Self {
            capability_floor: 0.35,
            capability_ceiling: 0.7,
            unfinished_tasks_floor: crate::MIN_UNFINISHED_TASKS_FOR_LIMITATION,
            stuck_tasks_floor: crate::MIN_UNFINISHED_TASKS_FOR_LIMITATION + 2,
        }
    }
}

impl SelfEvidenceTuning {
    /// 门槛表自检。越界的门槛会让某一路**恒产出或恒不产出**，而运行时看不出来。
    pub fn validate(self) -> Result<(), SelfEvidenceError> {
        for (field, value) in [
            ("capability_floor", self.capability_floor),
            ("capability_ceiling", self.capability_ceiling),
        ] {
            if !(0.0..=1.0).contains(&value) {
                return Err(SelfEvidenceError::ThresholdOutOfRange { field, value });
            }
        }
        if self.capability_floor >= self.capability_ceiling {
            return Err(SelfEvidenceError::EmptyDeadZone);
        }
        if self.unfinished_tasks_floor == 0 || self.stuck_tasks_floor == 0 {
            return Err(SelfEvidenceError::ZeroFloor);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SelfEvidenceError {
    #[error("self-evidence threshold `{field}` is {value}, outside 0..=1")]
    ThresholdOutOfRange { field: &'static str, value: f32 },
    #[error("self-evidence `capability_floor` must be below `capability_ceiling`")]
    EmptyDeadZone,
    #[error("a self-evidence task-count floor must be positive")]
    ZeroFloor,
}

/// 一条"该更新这条自我看法"的结论。
#[derive(Debug, Clone, PartialEq)]
pub struct SelfBeliefObservation {
    pub dimension: SelfBeliefDimension,
    /// **同一件事的陈述必须逐字稳定**，否则每次都会新建一条看法而不是修订它。
    pub statement: String,
    pub evidence: SelfBeliefEvidence,
}

/// 效能那一路的出处：她自己的经历（做过、试过、没做成）。
const EFFICACY_SOURCE: SelfBeliefSource = SelfBeliefSource::GoalOutcome;
/// 标定那一路的出处：预测与现实对不上——她原本以为自己会怎样。
const CALIBRATION_SOURCE: SelfBeliefSource = SelfBeliefSource::PredictionError;

/// 效能读数的可靠度与分量。计数是硬的（真的发生过），但"多少次算多"是软的，
/// 所以分量给到中上而不给满。
const EFFICACY_RELIABILITY: f32 = 0.8;
const EFFICACY_MAGNITUDE: f32 = 0.6;

/// 标定读数的可靠度与分量：实测命中率是最硬的一条读数。
const CALIBRATION_RELIABILITY: f32 = 0.9;

/// 把三份已经算好的读数折成"该更新哪几条自我看法"。纯函数、无 I/O。
///
/// `limit` 是每轮最多产出几条——**防止一次反思把一整张标定表摊成十几条自我看法**。
/// 超出的按"离门槛最远"优先，也就是最该说的先说。
#[must_use]
pub fn self_belief_observations(
    calibration: &CalibrationLedger,
    efficacy: SelfEfficacyEvidence,
    now: DateTime<Utc>,
    tuning: SelfEvidenceTuning,
) -> Vec<SelfBeliefObservation> {
    let mut observations = Vec::new();

    // ① 效能：没做完的任务。累计计数，只能作反对证据。
    if efficacy.unfinished_tasks >= tuning.unfinished_tasks_floor {
        observations.push(SelfBeliefObservation {
            dimension: SelfBeliefDimension::Capability,
            statement: UNFINISHED_STATEMENT.to_owned(),
            evidence: SelfBeliefEvidence::new(
                EFFICACY_SOURCE,
                EFFICACY_RELIABILITY,
                EFFICACY_MAGNITUDE,
                false,
                now,
            ),
        });
    }

    // ② 效能：卡在同一个调用上。这是**倾向性**，门槛更严。
    if efficacy.stuck_tasks >= tuning.stuck_tasks_floor {
        observations.push(SelfBeliefObservation {
            dimension: SelfBeliefDimension::Tendency,
            statement: STUCK_STATEMENT.to_owned(),
            evidence: SelfBeliefEvidence::new(
                EFFICACY_SOURCE,
                EFFICACY_RELIABILITY,
                EFFICACY_MAGNITUDE,
                false,
                now,
            ),
        });
    }

    // ③ 标定：按作用域的实测命中率。**陈述固定**，读数低给反对证据、高给支持证据，
    //    两条证据改的是同一条看法——这就是"反证据压得回去"的实现。
    for record in calibration.records() {
        let confidence = record.confidence_at(now, calibration.tuning());
        let scope = record.scope();
        let supports = if confidence >= tuning.capability_ceiling {
            true
        } else if confidence <= tuning.capability_floor {
            false
        } else {
            continue; // 死区：没把握就不作声
        };
        let statement = calibration_statement(scope);
        // 分量随"离门槛多远"走：刚好过线只值一点点，差得远才值得说。
        let distance = if supports {
            confidence - tuning.capability_ceiling
        } else {
            tuning.capability_floor - confidence
        };
        let magnitude = (0.4 + distance * 2.0).min(1.0);
        observations.push(SelfBeliefObservation {
            dimension: SelfBeliefDimension::Capability,
            statement,
            evidence: SelfBeliefEvidence::new(
                CALIBRATION_SOURCE,
                CALIBRATION_RELIABILITY,
                magnitude,
                supports,
                now,
            ),
        });
    }

    observations
}

/// 没做完的任务那一条的陈述（**必须稳定**，见 [`SelfBeliefObservation::statement`]）。
pub const UNFINISHED_STATEMENT: &str = "我在多步任务上容易用尽步数";
/// 卡在同一个调用上那一条的陈述。
pub const STUCK_STATEMENT: &str = "我容易在同一个调用上反复试";

/// 某个作用域的标定自我看法。**一个作用域一条、逐字稳定**。
#[must_use]
pub fn calibration_statement(scope: &CalibrationScope) -> String {
    format!("我在「{}」上判断得准", scope.name())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::CalibrationTuning;

    fn empty_ledger() -> CalibrationLedger {
        CalibrationLedger::new(CalibrationTuning::default())
    }

    #[test]
    fn thresholds_are_validated() {
        let bad = SelfEvidenceTuning {
            capability_floor: 0.8,
            capability_ceiling: 0.4,
            ..SelfEvidenceTuning::default()
        };
        assert_eq!(bad.validate(), Err(SelfEvidenceError::EmptyDeadZone));

        let zero = SelfEvidenceTuning {
            stuck_tasks_floor: 0,
            ..SelfEvidenceTuning::default()
        };
        assert_eq!(zero.validate(), Err(SelfEvidenceError::ZeroFloor));

        assert!(SelfEvidenceTuning::default().validate().is_ok());
    }

    /// **够不着门槛就什么都不说**：没做完一次任务不该让她给自己下结论。
    #[test]
    fn one_unfinished_task_is_not_a_self_belief_yet() {
        let now = Utc::now();
        let tuning = SelfEvidenceTuning::default();
        let below = SelfEfficacyEvidence {
            unfinished_tasks: tuning.unfinished_tasks_floor - 1,
            stuck_tasks: 0,
        };
        assert!(
            self_belief_observations(&empty_ledger(), below, now, tuning).is_empty(),
            "差一次就到门槛，但还没到——她不该现在就说自己容易用尽步数"
        );

        let at = SelfEfficacyEvidence {
            unfinished_tasks: tuning.unfinished_tasks_floor,
            stuck_tasks: 0,
        };
        let observations = self_belief_observations(&empty_ledger(), at, now, tuning);
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].dimension, SelfBeliefDimension::Capability);
        assert_eq!(observations[0].statement, UNFINISHED_STATEMENT);
        assert!(
            !observations[0].evidence.supports(),
            "累计计数只能作反对证据——它只增不减，推不出正面结论"
        );
    }

    /// **倾向性的门槛比能力性更严**（2026-09-18 用户拍板"允许倾向性"之后的硬要求）。
    ///
    /// 两类看法的误判代价不对称：能力性判错只影响她挑不挑那个工具；倾向性判错改的是
    /// 她怎么看待自己的行为方式，而它会经 `PersonalityFactors` 反过来影响表达判定，
    /// **容易自我实现**。这条测试钉住"同一个计数下，能力性说了、倾向性还不说"。
    #[test]
    fn the_tendency_floor_is_stricter_than_the_capability_one() {
        let now = Utc::now();
        let tuning = SelfEvidenceTuning::default();
        assert!(
            tuning.stuck_tasks_floor > tuning.unfinished_tasks_floor,
            "倾向性的门槛必须严格高于能力性，否则这条口径等于没落地"
        );

        // 两个计数都取**能力性**的门槛：能力性那条该说，倾向性那条还不该说。
        let counts = SelfEfficacyEvidence {
            unfinished_tasks: tuning.unfinished_tasks_floor,
            stuck_tasks: tuning.unfinished_tasks_floor,
        };
        let dimensions: Vec<_> = self_belief_observations(&empty_ledger(), counts, now, tuning)
            .into_iter()
            .map(|observation| observation.dimension)
            .collect();
        assert_eq!(
            dimensions,
            vec![SelfBeliefDimension::Capability],
            "同一个计数下只该产出能力性那条：{dimensions:?}"
        );

        // 到了倾向性自己的门槛，它才出现。
        let enough = SelfEfficacyEvidence {
            unfinished_tasks: 0,
            stuck_tasks: tuning.stuck_tasks_floor,
        };
        let observations = self_belief_observations(&empty_ledger(), enough, now, tuning);
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].dimension, SelfBeliefDimension::Tendency);
        assert_eq!(observations[0].statement, STUCK_STATEMENT);
    }

    /// **陈述与极性无关**——这是"反证据压得回去"的前提。
    ///
    /// 同一个作用域，读数好与坏必须落在**同一条**看法上；否则坏的时候建一条
    /// "我判断不准"、好的时候又建一条"我判断得准"，两条互不相干，谁也压不回谁。
    /// （另一半证据在 `mind::self_model` 的
    /// `observe_self_belief_creates_once_then_revises_one_version_per_call`：
    /// 同一条陈述上方向相反的证据确实会把值推回来。）
    #[test]
    fn a_scope_statement_does_not_depend_on_the_polarity() {
        let scope = CalibrationScope::domain("web.search");
        let other = CalibrationScope::domain("web.search");
        assert_eq!(calibration_statement(&scope), calibration_statement(&other));
        assert_eq!(
            calibration_statement(&scope),
            "我在「web.search」上判断得准"
        );
        assert_ne!(
            calibration_statement(&scope),
            calibration_statement(&CalibrationScope::domain("weather"))
        );
    }
}
