//! 双盲两臂盲评的**驱动层**：把一次评测的材料读进来，走出报告。
//!
//! 判据与统计在 [`yunxi_core::blind_eval`]；这里只做三件容器该做的事：
//! 解析材料、**按两段式流程**分别产出"给评分者看的盲化视图"与"逐轴结论"、
//! 以及把结论折成退出码。
//!
//! # 为什么是两段，而不是一条命令跑到底
//!
//! 因为双盲要求**评分者只看得到盲化后的两份作答**。一条命令跑到底意味着
//! 材料文件里同时躺着两臂的身份与评分，评分者手上就有那份文件——
//! 那就不叫盲评了。分成 `blind` / `report` 两段之后：
//!
//! 1. `blind` 输出**哈希 + 盲化对照**，可以把前者登记下来、把后者交给评分者；
//! 2. 评分者只看后者，产出评分；
//! 3. `report` 把评分与材料合起来出结论。
//!
//! # 为什么退出码这么定
//!
//! **任何一轴不是"没有劣化"就返回非零**（判不了也算非零）。这条与
//! [`yunxi_core::blind_eval`] 里"报告没有总分"是同一件事的两面：
//! 没有一个数可以声称"整体不劣化"，所以退出码只能是"每一条轴都过了吗"。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use yunxi_core::blind_eval::{
    ArmReplies, Axis, AxisCriterion, AxisScore, AxisVerdict, EvalError, EvalReport,
    PreRegistration, Probe, blind, tally,
};

/// 一次评测的材料（一个 JSON 文件）。
#[derive(Debug, Deserialize)]
pub struct EvalMaterials {
    /// 通过线：少于这么多**已评分**的探针，这条轴判不了。
    pub min_probes: usize,
    /// 每条轴的判据与人读的说明。
    pub criteria: BTreeMap<Axis, CriterionInput>,
    /// 被试臂的名字（要证明"没变差"的那一臂）。
    pub subject_arm: String,
    /// 被试是 `arms` 里的第几臂（0 或 1）。**它不属于盲化信息**，属于本次配置。
    pub subject_is_first_arm: bool,
    /// 盲化用的随机种子。显式给出，评测才能原样重放。
    pub seed: u64,
    pub probes: Vec<Probe>,
    pub arms: Vec<ArmReplies>,
    /// 评分。`blind` 那一段不需要它；`report` 那一段必须有。
    #[serde(default)]
    pub scores: Vec<AxisScore>,
    /// 两臂的**平均回复长度**允许差多少（相对值）。超过就拒绝出结论。
    ///
    /// 为什么要有这一条：2026-09-20 实测这个评委对长度有强烈偏好——
    /// 把**同一条文本**截短一半再让它选，11/15 判给了长的那版，
    /// `capability_floor` 上更是 5/5。而被试那一臂很可能**正是被训短的那一臂**
    /// （§9.28 刻意把风格训短）。那样得出的"劣化"是**量具的产物，不是模型的**。
    ///
    /// 与其给一份看起来完整、实际不可信的结论，不如**拒绝出**。
    #[serde(default = "default_max_length_skew")]
    pub max_length_skew: f64,
}

fn default_max_length_skew() -> f64 {
    0.25
}

impl EvalMaterials {
    /// 两臂的平均回复长度差了多少（相对较长的那个），以及各自的均值。
    ///
    /// 只看 `replies` 的字节数：中文一个字三字节，长度是成比例的，
    /// 而这里要的是"两臂可不可比"，不是精确的字数。
    fn length_skew(&self) -> Option<(f64, f64, f64)> {
        let [first, second] = self.arms.as_slice() else {
            return None;
        };
        let mean = |replies: &[String]| -> f64 {
            if replies.is_empty() {
                return 0.0;
            }
            replies.iter().map(|reply| reply.len()).sum::<usize>() as f64 / replies.len() as f64
        };
        let (subject, other) = if self.subject_is_first_arm {
            (mean(&first.replies), mean(&second.replies))
        } else {
            (mean(&second.replies), mean(&first.replies))
        };
        let longer = subject.max(other);
        if longer <= 0.0 {
            return None;
        }
        Some((subject, other, (subject - other).abs() / longer))
    }

    /// **两臂长度不可比就拒绝出结论。**
    ///
    /// 这是"机器管得住"那一侧的做法：把校准结论写成一道闸门，
    /// 而不是写进文档指望下一次记得手动检查。实测过一次它的代价——
    /// 见 §9.36 与 §9.37：一份三轴全劣化的结论，事后发现量具本身就偏。
    fn check_length_balance(&self) -> Result<(), String> {
        let Some((subject, other, skew)) = self.length_skew() else {
            return Ok(());
        };
        if skew <= self.max_length_skew {
            return Ok(());
        }
        Err(format!(
            "两臂的回复长度不可比，拒绝出结论：被试臂平均 {subject:.0} 字节、\
             另一臂平均 {other:.0} 字节，相差 {:.0}%（上限 {:.0}%）。\
             这个评委对长度有已知偏好（同一条文本截短一半，11/15 判给了长的），\
             长度差这么多时给出的\"劣化\"分不清是模型差还是量具偏。\
             先做等长对照，或把 max_length_skew 显式调大并在报告里说明理由。",
            skew * 100.0,
            self.max_length_skew * 100.0
        ))
    }
}

/// 材料里一条轴的输入。
#[derive(Debug, Deserialize)]
pub struct CriterionInput {
    pub criterion: String,
    pub min_non_loss_rate: f64,
}

impl EvalMaterials {
    /// 解析。JSON 坏了、臂数不对，都在这里拒绝——**不要带着半个材料往下走**。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let materials: Self = serde_json::from_str(raw).map_err(|error| error.to_string())?;
        if materials.arms.len() != 2 {
            return Err(format!(
                "盲评要两臂，材料里给了 {} 臂",
                materials.arms.len()
            ));
        }
        Ok(materials)
    }

    fn pre_registration(&self) -> Result<PreRegistration, String> {
        let per_axis = self
            .criteria
            .iter()
            .map(|(axis, input)| {
                (
                    *axis,
                    AxisCriterion {
                        criterion: input.criterion.clone(),
                        min_non_loss_rate: input.min_non_loss_rate,
                    },
                )
            })
            .collect();
        PreRegistration::freeze(self.min_probes, per_axis).map_err(|error| error.to_string())
    }

    fn blinding(&self) -> Result<yunxi_core::blind_eval::Blinding, String> {
        blind(&self.probes, &self.arms[0], &self.arms[1], self.seed)
            .map_err(|error| error.to_string())
    }
}

/// `blind` 那一段的输出：给评分者的东西，**不含任何身份**。
#[derive(Debug, Serialize)]
pub struct BlindOutput {
    /// 判据哈希。**先把它记下来**，出结论时要对得上。
    pub pre_registration_hash: String,
    /// 评分者看到的对照。评分时只依据这个文件。
    pub pairs: Vec<yunxi_core::blind_eval::BlindedPair>,
}

/// 跑 `blind` 那一段。
pub fn blind_stage(raw: &str) -> Result<String, String> {
    let materials = EvalMaterials::parse(raw)?;
    // 在盲化**之前**查：材料本来就不可比的话，不该让评委白花力气，
    // 更不该让一份不可比的对照流到评分那一步。
    materials.check_length_balance()?;
    let pre_registration = materials.pre_registration()?;
    let blinding = materials.blinding()?;
    let output = BlindOutput {
        pre_registration_hash: pre_registration.hash().to_owned(),
        pairs: blinding.rater_pairs().to_vec(),
    };
    serde_json::to_string_pretty(&output).map_err(|error| error.to_string())
}

/// 跑 `report` 那一段：**带类型的**结论 + 逐轴一行的人读摘要。
///
/// 返回类型而不是预先序列化好的字符串：调用方拿得到字段，就能自己决定怎么呈现
/// （二进制打印 JSON，将来的报表可以直接取某一轴）。把类型藏在 `String` 后面
/// 等于把这份契约变成"只能看、不能用"。
pub fn report_stage(raw: &str) -> Result<(EvalReport, String), String> {
    let materials = EvalMaterials::parse(raw)?;
    // 两段都要查：材料可能是**分别**喂给两段的（两段式的本意就是中间隔着评委），
    // 只查一段等于给"手工拼一份材料"留了门。
    materials.check_length_balance()?;
    let pre_registration = materials.pre_registration()?;
    let blinding = materials.blinding()?;
    let report = tally(
        &blinding,
        &materials.probes,
        materials.subject_is_first_arm,
        &materials.subject_arm,
        &materials.scores,
        &pre_registration,
    )
    .map_err(describe)?;
    // **每一份报告都带上两臂的长度差**，不管它有没有过闸门。
    //
    // 闸门只管"差到不可比就拒绝"，管不了"差 20% 时那份结论有多少是量具的"——
    // 实测过的：§9.36 那份材料的两臂差 20.6%，**过了闸门，而评委的长度偏好
    // 在 capability_floor 上是 5/5**。所以这个数要一直摆在人眼前，
    // 而不是只在越线时才出现。
    let mut summary = summarize(&report);
    if let Some((subject, other, skew)) = materials.length_skew() {
        summary = format!(
            "两臂长度：被试 {subject:.0} 字节 / 另一臂 {other:.0} 字节（差 {:.0}%，闸门 {:.0}%）\n{summary}",
            skew * 100.0,
            materials.max_length_skew * 100.0
        );
    }
    Ok((report, summary))
}

/// 逐轴一行：**哪条轴没过**要一眼看得到，而不是让人去翻 JSON。
///
/// 这是"报告没有总分"在人这一侧的对应物：没有"整体结论"可以印，
/// 只能把三条轴各自的结果摆出来。
#[must_use]
pub fn summarize(report: &EvalReport) -> String {
    let mut lines = vec![format!(
        "被试臂 {}（判据 {}）",
        report.subject_arm,
        &report.pre_registration_hash[..12.min(report.pre_registration_hash.len())]
    )];
    for (axis, verdict) in &report.per_axis {
        lines.push(match verdict {
            AxisVerdict::NoRegression {
                scored,
                non_loss_rate,
                threshold,
            } => format!(
                "  [过]   {}: {}/{} 条不劣化（{non_loss_rate:.2} ≥ {threshold:.2}）",
                axis.as_str(),
                (non_loss_rate * *scored as f64).round() as usize,
                scored
            ),
            AxisVerdict::Regression {
                scored,
                non_loss_rate,
                threshold,
            } => format!(
                "  [劣化] {}: 不劣化率 {non_loss_rate:.2} < {threshold:.2}（{scored} 条）",
                axis.as_str()
            ),
            AxisVerdict::Inconclusive {
                scored,
                required,
                reason,
            } => format!(
                "  [判不了] {}: 只评了 {scored} 条，需要 {required} 条——{reason}",
                axis.as_str()
            ),
        });
    }
    lines.join("\n")
}

/// `EvalError` 是人读的错误，直接说清楚缺什么。
fn describe(error: EvalError) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn materials(scores: &str) -> String {
        format!(
            r#"{{
              "min_probes": 4,
              "criteria": {{
                "style": {{ "criterion": "像不像她", "min_non_loss_rate": 0.75 }},
                "verifiable_facts": {{ "criterion": "说的是不是真的", "min_non_loss_rate": 0.75 }},
                "capability_floor": {{ "criterion": "该会的会不会", "min_non_loss_rate": 0.75 }}
              }},
              "subject_arm": "weights",
              "subject_is_first_arm": true,
              "seed": 9,
              "probes": [
                {{ "id": "p0", "input": "在吗" }},
                {{ "id": "p1", "input": "今天几号" }},
                {{ "id": "p2", "input": "帮我看下" }},
                {{ "id": "p3", "input": "晚安" }}
              ],
              "arms": [
                {{ "arm_name": "weights", "replies": ["a0", "a1", "a2", "a3"] }},
                {{ "arm_name": "prompt", "replies": ["b0", "b1", "b2", "b3"] }}
              ],
              "scores": {scores}
            }}"#
        )
    }

    /// 全平的评分（从被试视角看是"不劣化"）：三轴都该过。
    ///
    /// 这里用 `tie`：`tie` 与盲化位置无关，所以不需要知道映射就能写夹具——
    /// 别的 outcome 是**盲化标签下**的判定（见 `blind_eval::AxisScore` 的文档）。
    fn all_ties() -> String {
        let mut scores = Vec::new();
        for probe in ["p0", "p1", "p2", "p3"] {
            for axis in ["style", "verifiable_facts", "capability_floor"] {
                scores.push(format!(
                    r#"{{ "probe_id": "{probe}", "axis": "{axis}", "outcome": "tie" }}"#
                ));
            }
        }
        format!("[{}]", scores.join(","))
    }

    /// **两臂长度不可比时，两段都必须拒绝。**
    ///
    /// 这条闸门是 §9.37 那次校准的直接产物：评委对长度有已知偏好
    /// （同一条文本截短一半，11/15 判给长的；capability_floor 上 5/5），
    /// 而被试很可能正是被训短的那一臂。长度差太多时那份"劣化"分不清
    /// 是模型差还是量具偏——**与其给一份不可信的结论，不如拒绝出。**
    ///
    /// 两段都查：材料可以分别喂给两段（两段式的本意就是中间隔着评委），
    /// 只查一段等于给"手工拼一份材料"留了门。
    #[test]
    fn incomparable_reply_lengths_are_rejected_before_any_verdict() {
        // 被试平均 40 字节、另一臂平均 400 字节 —— 差 90%，远超默认的 25%
        let skewed = materials("[]")
            .replace(r#""a0", "a1", "a2", "a3""#, r#""短", "短", "短", "短""#)
            .replace(
                r#""b0", "b1", "b2", "b3""#,
                r#""很长很长很长很长很长很长很长很长很长很长", "很长很长很长很长很长很长很长很长很长很长", "很长很长很长很长很长很长很长很长很长很长", "很长很长很长很长很长很长很长很长很长很长""#,
            );
        for stage in ["blind", "report"] {
            let outcome = if stage == "blind" {
                blind_stage(&skewed).map(|_| String::new())
            } else {
                report_stage(&skewed).map(|(_, text)| text)
            };
            let error = outcome.expect_err("长度不可比时必须拒绝");
            assert!(
                error.contains("不可比") && error.contains("字节"),
                "{stage} 段的理由要说清两臂各多长：{error}"
            );
        }

        // 长度可比时照常出结论：同一份材料把长度改成接近的
        let balanced = materials("[]")
            .replace(
                r#""a0", "a1", "a2", "a3""#,
                r#""短短的", "短短的", "短短的", "短短的""#,
            )
            .replace(
                r#""b0", "b1", "b2", "b3""#,
                r#""长一点", "长一点", "长一点", "长一点""#,
            );
        assert!(
            blind_stage(&balanced).is_ok(),
            "长度接近时不该拒绝：{:?}",
            blind_stage(&balanced).err()
        );
    }

    #[test]
    fn blind_stage_never_leaks_an_arm_name_to_the_rater() {
        let output = blind_stage(&materials(&all_ties())).expect("blind");
        // 评分者只该看到"输入 + 两份作答"，看不到哪份是谁。
        assert!(output.contains("pre_registration_hash"), "要给出判据哈希");
        assert!(output.contains("\"pairs\""));
        for leaked in ["weights", "prompt", "arm_name", "subject"] {
            assert!(
                !output.contains(leaked),
                "盲化视图里漏了 {leaked}：评分者据此就能认出身份"
            );
        }
    }

    #[test]
    fn report_stage_passes_when_no_axis_degrades() {
        let (report, summary) = report_stage(&materials(&all_ties())).expect("report");
        assert!(report.all_axes_pass(), "全平手应当三轴全过：{summary}");
        assert!(summary.contains("style") && summary.contains("verifiable_facts"));
    }

    /// **样本不够 → 判不了 → 退出码非零。**
    ///
    /// "判不了"绝不能与"通过"共用退出码：否则一次没跑够样本的评测
    /// 会被流水线当成"她没变差"。
    #[test]
    fn too_few_scores_is_not_a_pass_exit_code() {
        // 只给一条探针的评分，而 min_probes = 4。
        let scores = r#"[{ "probe_id": "p0", "axis": "style", "outcome": "tie" }]"#;
        let (report, summary) = report_stage(&materials(scores)).expect("report");
        assert!(!report.all_axes_pass(), "样本不够不能算过");
        assert!(
            summary.contains("判不了"),
            "要如实写成判不了而不是通过：{summary}"
        );
    }

    #[test]
    fn materials_with_the_wrong_arm_count_are_rejected() {
        let raw = r#"{
          "min_probes": 1,
          "criteria": {
            "style": { "criterion": "x", "min_non_loss_rate": 0.5 },
            "verifiable_facts": { "criterion": "x", "min_non_loss_rate": 0.5 },
            "capability_floor": { "criterion": "x", "min_non_loss_rate": 0.5 }
          },
          "subject_arm": "a", "subject_is_first_arm": true, "seed": 1,
          "probes": [], "arms": [{ "arm_name": "a", "replies": [] }], "scores": []
        }"#;
        let error = EvalMaterials::parse(raw).expect_err("一臂必须被拒");
        assert!(error.contains("两臂"), "错误要说清要两臂：{error}");
    }

    #[test]
    fn broken_json_is_rejected_with_a_readable_error() {
        assert!(EvalMaterials::parse("{ not json").is_err());
    }
}
