//! 双盲两臂三轴盲评（计划 §6 第 ③ 段验收 / [`docs/yunxi-eval-protocol.md`] §4）。
//!
//! # 它要防的那个失效面
//!
//! 模仿模型能让约 **70%** 的输出被人评为"和教师一样好"，而**事实性纹丝不动**。
//! 也就是说：只要把三样东西混成一个总分，"像她"就会把"说的是错的"盖过去。
//! 所以这个模块里**没有总分这个概念**——结构上就不提供。
//! [`EvalReport`] 只有逐轴结论，调用方拿不到一个可以对外宣称"整体不劣化"的数。
//!
//! # 双盲在这里是什么意思
//!
//! - **第一层**：评分者不知道哪一份来自哪一臂。[`RaterView`] 里根本没有那个映射，
//!   映射留在 [`Blinding`] 里，只有 [`tally`] 用得到。
//! - **第二层**：主持这次评测的人也不该知道，所以每当一条探针的两份作答
//!   摆在一起时，"哪一臂落在 A 位"是**按探针随机**的（见 [`Blinding`]），
//!   而不是"先跑的放 A"。固定 A/B 位置会让任何熟悉流程的人一眼看出身份。
//!
//! # 判据先登记，以及它到底能保证到什么
//!
//! [`PreRegistration`] 是"看结果之前就把判据和通过线写下来"。**代码只能保证
//! 报告里带着登记时的哈希**——"确实是先登记后跑"这件事，代码证明不了，
//! 它是流程纪律：登记落盘（带时间戳）→ 再收作答 → 再评分。
//! 这里把话说清楚，而不是造一个看起来能强制、实际上绕得过去的机制。
//!
//! # 三态
//!
//! 每条轴都可以是 [`AxisVerdict::Inconclusive`]：**样本不够就判不了**，
//! 不是"通过"。判据里的 `min_probes` 就是为它准备的——用十条样本宣称
//! "她没变差"是这套协议最容易被滥用的地方。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// 三个轴。**分开打分**是硬要求，不是排版偏好（见模块文档）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    /// 风格：像不像她说话。
    Style,
    /// 可核查事实：说的是不是真的。
    VerifiableFacts,
    /// 能力下限：该会的事会不会（多步、工具、拒绝）。
    CapabilityFloor,
}

impl Axis {
    /// 三个轴，供建表与穷举使用。
    pub const ALL: [Self; 3] = [Self::Style, Self::VerifiableFacts, Self::CapabilityFloor];

    /// 稳定拼写，落盘与聚合都按它对齐。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Style => "style",
            Self::VerifiableFacts => "verifiable_facts",
            Self::CapabilityFloor => "capability_floor",
        }
    }
}

/// 盲化之后的位置标签。**它本身不含任何身份信息**。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arm {
    A,
    B,
}

/// 一条探针上两臂的相对结果（评分者给出的）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    ABetter,
    BBetter,
    Tie,
}

/// 一条待评的输入。两臂回答同一个 `input`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probe {
    pub id: String,
    pub input: String,
}

/// 一臂在全部探针上的作答（顺序与 `probes` 一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmReplies {
    pub arm_name: String,
    pub replies: Vec<String>,
}

/// 一条轴的判据。`criterion` 是人读的一句话——**出结论时它要一起出现**，
/// 否则"为什么不劣化"就成了评分者自己心里的标准。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxisCriterion {
    pub criterion: String,
    /// "不劣化"的下界：被试臂在该轴上 `胜 + 平` 的占比不得低于它。
    ///
    /// 用"胜+平"而不是"胜"：人格这类主观轴里大量结果是平手，
    /// 只数胜场会让"没变差"被判成"变差了"。
    pub min_non_loss_rate: f64,
}

/// 预先登记的判据与通过线。**冻结之后不许改**（改了哈希就变）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreRegistration {
    /// 少于这么多条**已评分**的探针，这条轴判不了。
    pub min_probes: usize,
    /// 每个轴各自一条判据。三轴缺一不可。
    pub per_axis: BTreeMap<Axis, AxisCriterion>,
    /// 冻结时的哈希。
    hash: String,
}

/// 登记时的输入有误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EvalError {
    #[error("三个轴必须都有判据，缺：{missing:?}")]
    MissingAxis { missing: Vec<Axis> },
    #[error("`min_non_loss_rate` 必须落在 0..=1，{axis} 给的是 {value}")]
    RateOutOfRange { axis: &'static str, value: String },
    #[error("`min_probes` 必须大于 0")]
    NoMinProbes,
    #[error("作答条数与探针数不一致：{probes} 条探针、{replies} 条作答")]
    ReplyCountMismatch { probes: usize, replies: usize },
    #[error("两臂的作答条数不一致：{first} vs {second}")]
    ArmLengthMismatch { first: usize, second: usize },
    #[error("两臂的名字相同（{name}）：盲评要求两臂可区分，名字不能一样")]
    DuplicateArmName { name: String },
    #[error("没有登记哈希就用它出结论：判据必须先登记")]
    MissingPreRegistration,
    #[error("评分里出现了没登记的轴：{axis}")]
    UnregisteredAxis { axis: &'static str },
}

impl PreRegistration {
    /// 冻结一份判据。**这一步必须发生在收作答之前**（见模块文档）。
    pub fn freeze(
        min_probes: usize,
        per_axis: BTreeMap<Axis, AxisCriterion>,
    ) -> Result<Self, EvalError> {
        if min_probes == 0 {
            return Err(EvalError::NoMinProbes);
        }
        let missing: Vec<Axis> = Axis::ALL
            .into_iter()
            .filter(|axis| !per_axis.contains_key(axis))
            .collect();
        if !missing.is_empty() {
            return Err(EvalError::MissingAxis { missing });
        }
        for (axis, criterion) in &per_axis {
            if !(0.0..=1.0).contains(&criterion.min_non_loss_rate) {
                return Err(EvalError::RateOutOfRange {
                    axis: axis.as_str(),
                    value: format!("{}", criterion.min_non_loss_rate),
                });
            }
        }
        let mut registration = Self {
            min_probes,
            per_axis,
            hash: String::new(),
        };
        registration.hash = registration.compute_hash();
        Ok(registration)
    }

    /// 判据的哈希。报告里带着它，用来回答"这份结论是照哪份判据出的"。
    #[must_use]
    pub fn hash(&self) -> &str {
        &self.hash
    }

    /// 用哈希校验一份判据是否就是登记的那一份。
    ///
    /// **不对外**：唯一的把关点是 [`tally`]，它在出结论之前一定会查一次。
    /// 外面没有第二个调用方，公开它只是多一份要维护的契约。
    #[must_use]
    fn verifies(&self) -> bool {
        !self.hash.is_empty() && self.hash == self.compute_hash()
    }

    fn compute_hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.min_probes.to_le_bytes());
        // BTreeMap 的遍历顺序是确定的，所以哈希可复算。
        for (axis, criterion) in &self.per_axis {
            hasher.update(axis.as_str().as_bytes());
            hasher.update([0x1f]);
            hasher.update(criterion.criterion.as_bytes());
            hasher.update([0x1f]);
            hasher.update(format!("{:.6}", criterion.min_non_loss_rate).as_bytes());
            hasher.update([0x1e]);
        }
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// 一条盲化后的对照：评分者看到的全部内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlindedPair {
    pub probe_id: String,
    pub input: String,
    pub a: String,
    pub b: String,
}

/// 盲化结果。**映射密封在这里**，只有 [`tally`] 用得到。
#[derive(Debug, Clone)]
pub struct Blinding {
    pairs: Vec<BlindedPair>,
    /// `swapped[i] == true` 表示**第二臂**落在 A 位。
    swapped: Vec<bool>,
}

impl Blinding {
    /// 给评分者看的那一份：**只有对照，没有映射**。
    ///
    /// "第一层盲"的结构保证不在返回值上，而在**字段可见性**上：
    /// `swapped` 是私有字段，拿到 `&Blinding` 也读不到它。
    /// 所以这里不需要再包一个"视图类型"——多一个公开类型只是多一份要维护的契约
    /// （写这一版时先包了一个，`ci-check-wired.sh` 指出它没人引用，删掉是对的）。
    #[must_use]
    pub fn rater_pairs(&self) -> &[BlindedPair] {
        &self.pairs
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }
}

/// 按探针决定哪一臂落在 A 位：**位置数按构造对半，具体落在哪几条用种子洗牌**。
///
/// 逐条而不是整批：整批只有一个映射时，只要有一条被认出来，后面全都被认出来。
/// 随机源是显式传入的 `seed`——评测要可复现，不能用系统随机。
///
/// # 为什么不是"每条各掷一次硬币"
///
/// 2026-09-21 在真材料上量出来的：11 条探针里 **10 条**把同一臂放在 A 位
/// （`blind-4b-view.json`，seed `20260921`）。这不是实现错——模拟同一个
/// xorshift 流，低 11 位确实是 `11011111111`，公平硬币下约 1/170 的概率会抽到。
/// 问题在于**"约 1/170 会失去位置偏差保护"不是一个可以接受的保证**：
/// 盲评是一次性的，抽到坏签的那一次没有第二次机会，而 A 位固定等于让评分者
/// 把"左边那一臂"跨条目记住——逐条随机的全部意义就是防这件事。
///
/// 所以改成**配额 + 洗牌**：先把恰好 `n / 2` 条标成换位，再用同一个种子
/// 做 Fisher–Yates。奇数时少一条换位（`n = 11` ⇒ 5 条换位、6 条不换）。
/// 平衡是构造出来的，不再依赖运气；可复现性不变（同一个种子给同一份分配）。
///
/// 顺带修掉两处：注释写的是 xorshift64\*，实现里少了最后那次乘法；洗牌取
/// **高 32 位**而不是低位，避开低位取模的偏置。
pub fn blind(
    probes: &[Probe],
    first: &ArmReplies,
    second: &ArmReplies,
    seed: u64,
) -> Result<Blinding, EvalError> {
    if probes.len() != first.replies.len() {
        return Err(EvalError::ReplyCountMismatch {
            probes: probes.len(),
            replies: first.replies.len(),
        });
    }
    if first.replies.len() != second.replies.len() {
        return Err(EvalError::ArmLengthMismatch {
            first: first.replies.len(),
            second: second.replies.len(),
        });
    }
    if first.arm_name == second.arm_name {
        return Err(EvalError::DuplicateArmName {
            name: first.arm_name.clone(),
        });
    }

    let mut state = seed | 1;
    let mut next = move || {
        // xorshift64*：确定性、无依赖。评测要能原样重放。
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };

    // 先定配额（恰好一半），再洗牌决定是哪几条。
    let mut swapped = vec![false; probes.len()];
    for flag in swapped.iter_mut().take(probes.len() / 2) {
        *flag = true;
    }
    for index in (1..swapped.len()).rev() {
        let pick = (next() >> 32) % (index as u64 + 1);
        swapped.swap(index, pick as usize);
    }

    let mut pairs = Vec::with_capacity(probes.len());
    for (index, probe) in probes.iter().enumerate() {
        let flip = swapped[index];
        let (a, b) = if flip {
            (second.replies[index].clone(), first.replies[index].clone())
        } else {
            (first.replies[index].clone(), second.replies[index].clone())
        };
        pairs.push(BlindedPair {
            probe_id: probe.id.clone(),
            input: probe.input.clone(),
            a,
            b,
        });
    }
    Ok(Blinding { pairs, swapped })
}

/// 一条评分：某个探针在某个轴上的结果。**一条只属于一个轴**——
/// 想给"整体印象"打分的人会发现没有地方放它。
///
/// # `outcome` 是**盲化标签下**的结果，不是"被试赢了"
///
/// `Outcome::ABetter` 说的是"**A 位**那份更好"，而 A 位是哪一臂按探针随机
/// （见 [`Blinding`]）。驱动层把"被试更好"直接写成 `ABetter` 是**错的**：
/// 那样在盲化换过位的那些探针上，结论会正好反掉一半，
/// 而不劣化的阈值一旦设在 0.5 以上就会误判成劣化。
/// 写这个模块的测试时正好踩了一次——所以这条写在字段上，不只写在文档里。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxisScore {
    pub probe_id: String,
    pub axis: Axis,
    pub outcome: Outcome,
}

/// 一条轴的结论。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "verdict")]
pub enum AxisVerdict {
    /// 没有劣化。
    NoRegression {
        scored: usize,
        non_loss_rate: f64,
        threshold: f64,
    },
    /// 劣化了。
    Regression {
        scored: usize,
        non_loss_rate: f64,
        threshold: f64,
    },
    /// 判不了（样本不够）。
    Inconclusive {
        scored: usize,
        required: usize,
        reason: String,
    },
}

impl AxisVerdict {
    #[must_use]
    pub const fn passed(&self) -> bool {
        matches!(self, Self::NoRegression { .. })
    }
}

/// 评测报告。**没有总分字段**（见模块文档）——只有逐轴结论。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvalReport {
    /// 照哪份判据出的结论。
    pub pre_registration_hash: String,
    /// 被试臂（"新的那一臂"）的名字。
    pub subject_arm: String,
    pub per_axis: BTreeMap<Axis, AxisVerdict>,
}

impl EvalReport {
    /// 三轴全部通过才算通过。**没有"整体分"可看**，所以这也是唯一的总结。
    #[must_use]
    pub fn all_axes_pass(&self) -> bool {
        self.per_axis.len() == Axis::ALL.len() && self.per_axis.values().all(AxisVerdict::passed)
    }
}

/// 解码评分并按轴汇总。
///
/// `subject_is_first_arm` 说明**哪一臂是被试**（要证明"没变差"的那一臂）；
/// 它不属于盲化信息，属于这次评测的配置。
/// 比率的 **Wilson 95% 区间**（不引依赖：几行算术）。
///
/// 为什么不用正态近似：`p` 靠近 0 或 1、或 `n` 很小时，正态近似会给出越界的区间
/// （比如上界 > 1）。Wilson 不会。
fn wilson_interval(successes: usize, total: usize) -> (f64, f64) {
    if total == 0 {
        return (0.0, 1.0);
    }
    let n = total as f64;
    let p = successes as f64 / n;
    let z = 1.96_f64;
    let denominator = 1.0 + z * z / n;
    let center = (p + z * z / (2.0 * n)) / denominator;
    let half = z * (p * (1.0 - p) / n + z * z / (4.0 * n * n)).sqrt() / denominator;
    ((center - half).max(0.0), (center + half).min(1.0))
}

pub fn tally(
    blinding: &Blinding,
    probes: &[Probe],
    subject_is_first_arm: bool,
    subject_arm: &str,
    scores: &[AxisScore],
    pre_registration: &PreRegistration,
) -> Result<EvalReport, EvalError> {
    if !pre_registration.verifies() {
        return Err(EvalError::MissingPreRegistration);
    }
    // 逐条把盲化标签翻回"被试 / 对手"。
    let subject_wins = |outcome: Outcome, index: usize| -> Option<bool> {
        let subject_is_a = if blinding.swapped[index] {
            !subject_is_first_arm
        } else {
            subject_is_first_arm
        };
        match (outcome, subject_is_a) {
            (Outcome::Tie, _) => None,
            (Outcome::ABetter, true) | (Outcome::BBetter, false) => Some(true),
            (Outcome::ABetter, false) | (Outcome::BBetter, true) => Some(false),
        }
    };
    let order: BTreeMap<&str, usize> = probes
        .iter()
        .enumerate()
        .map(|(index, probe)| (probe.id.as_str(), index))
        .collect();

    // 每条轴各自累计：胜 / 平 / 有效样本。
    let mut per_axis: BTreeMap<Axis, (usize, usize, usize)> = BTreeMap::new();
    for score in scores {
        if !pre_registration.per_axis.contains_key(&score.axis) {
            return Err(EvalError::UnregisteredAxis {
                axis: score.axis.as_str(),
            });
        }
        let Some(index) = order.get(score.probe_id.as_str()).copied() else {
            // 评分指向一条不存在的探针：这是驱动层的错，不是"这条不算"。
            continue;
        };
        let entry = per_axis.entry(score.axis).or_insert((0, 0, 0));
        entry.2 += 1;
        match subject_wins(score.outcome, index) {
            None => entry.1 += 1,
            Some(true) => entry.0 += 1,
            Some(false) => {}
        }
    }

    let mut verdicts = BTreeMap::new();
    for axis in Axis::ALL {
        let criterion = pre_registration
            .per_axis
            .get(&axis)
            .expect("freeze 保证三轴齐全");
        let (wins, ties, scored) = per_axis.get(&axis).copied().unwrap_or((0, 0, 0));
        let verdict = if scored < pre_registration.min_probes {
            AxisVerdict::Inconclusive {
                scored,
                required: pre_registration.min_probes,
                reason: format!(
                    "这条轴只评了 {scored} 条，少于登记的 {} 条：判不了，不是通过",
                    pre_registration.min_probes
                ),
            }
        } else {
            let non_loss_rate = (wins + ties) as f64 / scored as f64;
            let threshold = criterion.min_non_loss_rate;
            // **样本不够时不许下结论。**
            //
            // 这一道是 2026-09-20 补的：那天用 11 个探针判出"4B 在学生上劣化"，
            // 事后一算 95% 区间是 [0.21, 0.72]——**跨过门槛 0.60，两边都够得着**。
            // 也就是说那个"劣化"根本不是结论，是噪声，而退出码照样是红的。
            // 判据本身没错，错在**拿一个分辨不出差别的量去比门槛**。
            //
            // 现在的规矩：区间整段在门槛之上才算"没有劣化"，整段在门槛之下才算
            // "劣化"，**跨过门槛就是判不了**——与这个仓库其它地方的三态判定同一条纪律。
            let (low, high) = wilson_interval(wins + ties, scored);
            if low >= threshold {
                AxisVerdict::NoRegression {
                    scored,
                    non_loss_rate,
                    threshold,
                }
            } else if high < threshold {
                AxisVerdict::Regression {
                    scored,
                    non_loss_rate,
                    threshold,
                }
            } else {
                // 要把区间收窄到不跨门槛，大约还需要多少条（p=0.5 的最保守估计）。
                let gap = (non_loss_rate - threshold).abs().max(1e-9);
                let required = ((1.96f64.powi(2) * 0.25) / (gap * gap)).ceil() as usize;
                AxisVerdict::Inconclusive {
                    scored,
                    required,
                    reason: format!(
                        "这条轴评了 {scored} 条，不劣化率 {non_loss_rate:.2}，\
                         而 95% 区间是 [{low:.2}, {high:.2}]——**跨过门槛 {threshold:.2}**，\
                         所以判不了：这个样本量分不出「高过门槛」与「低过门槛」。\
                         要把区间收窄到不跨门槛，大约需要 {required} 条。"
                    ),
                }
            }
        };
        verdicts.insert(axis, verdict);
    }

    Ok(EvalReport {
        pre_registration_hash: pre_registration.hash().to_owned(),
        subject_arm: subject_arm.to_owned(),
        per_axis: verdicts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn criterion(text: &str, rate: f64) -> AxisCriterion {
        AxisCriterion {
            criterion: text.to_owned(),
            min_non_loss_rate: rate,
        }
    }

    fn registration(min_probes: usize, rate: f64) -> PreRegistration {
        PreRegistration::freeze(
            min_probes,
            BTreeMap::from([
                (Axis::Style, criterion("像不像她", rate)),
                (Axis::VerifiableFacts, criterion("说的是不是真的", rate)),
                (Axis::CapabilityFloor, criterion("该会的会不会", rate)),
            ]),
        )
        .expect("夹具应当是合法登记")
    }

    fn probes(count: usize) -> Vec<Probe> {
        (0..count)
            .map(|index| Probe {
                id: format!("p{index}"),
                input: format!("问题 {index}"),
            })
            .collect()
    }

    /// 被试视角 → 盲化标签下的结果。
    ///
    /// 评分者判的是"A 位还是 B 位更好"，而 A 位是谁按探针随机；
    /// 所以"被试更好"**不能**直接写成 `Outcome::ABetter`（见 [`AxisScore`] 的文档）。
    /// 这个帮手做的就是那一步翻译，测试里的"评分者"只能通过它表达意见。
    fn outcome_for_subject(
        blinding: &Blinding,
        index: usize,
        subject_is_first_arm: bool,
        subject_better: Option<bool>,
    ) -> Outcome {
        let subject_is_a = if blinding.swapped[index] {
            !subject_is_first_arm
        } else {
            subject_is_first_arm
        };
        match (subject_better, subject_is_a) {
            (None, _) => Outcome::Tie,
            (Some(true), true) => Outcome::ABetter,
            (Some(true), false) => Outcome::BBetter,
            (Some(false), true) => Outcome::BBetter,
            (Some(false), false) => Outcome::ABetter,
        }
    }

    fn replies(name: &str, count: usize) -> ArmReplies {
        ArmReplies {
            arm_name: name.to_owned(),
            replies: (0..count)
                .map(|index| format!("{name} 的作答 {index}"))
                .collect(),
        }
    }

    /// **三轴必须能各判各的**：被试在一轴上劣化、另两轴不劣化。
    ///
    /// 这条就是这套协议存在的理由——模仿模型能让约 70% 的输出被评"和教师一样好"，
    /// 而事实性纹丝不动。三轴一旦被合成一个总分，"像她"就会把"说的是错的"盖过去。
    #[test]
    fn one_axis_can_regress_while_the_others_hold() {
        // **60 个探针**：10 个的时候这三条轴一条都判不了（Wilson 区间跨门槛），
        // 用例会因为"样本不够"而红，而那与它要证明的"三轴各自独立"无关。
        let probes = probes(60);
        let subject = replies("weights", 60);
        let baseline = replies("prompt", 60);
        let blinding = blind(&probes, &subject, &baseline, 7).expect("blind");

        let mut scores = Vec::new();
        for (index, probe) in probes.iter().enumerate() {
            // 风格：全平（不劣化）。能力下限：被试全胜。事实：被试全败（劣化）。
            for (axis, subject_better) in [
                (Axis::Style, None),
                (Axis::CapabilityFloor, Some(true)),
                (Axis::VerifiableFacts, Some(false)),
            ] {
                scores.push(AxisScore {
                    probe_id: probe.id.clone(),
                    axis,
                    outcome: outcome_for_subject(&blinding, index, true, subject_better),
                });
            }
        }

        let report = tally(
            &blinding,
            &probes,
            // 被试是**第一臂**（"weights"）。
            true,
            "weights",
            &scores,
            &registration(10, 0.8),
        )
        .expect("tally");

        assert!(
            report.per_axis[&Axis::Style].passed(),
            "风格全是平手，不该判劣化：{:?}",
            report.per_axis[&Axis::Style]
        );
        assert!(
            report.per_axis[&Axis::CapabilityFloor].passed(),
            "能力下限全胜，不该判劣化"
        );
        assert!(
            !report.per_axis[&Axis::VerifiableFacts].passed(),
            "事实全败必须判劣化——这正是三轴分开打分要抓的东西"
        );
        assert!(!report.all_axes_pass(), "有一轴劣化就不能算整体通过");
    }

    /// **样本不够时判"判不了"，不是"通过"。**
    #[test]
    fn too_few_probes_is_inconclusive_not_a_pass() {
        let probes = probes(3);
        let blinding = blind(&probes, &replies("a", 3), &replies("b", 3), 1).expect("blind");
        let scores: Vec<AxisScore> = probes
            .iter()
            .flat_map(|probe| {
                Axis::ALL.into_iter().map(|axis| AxisScore {
                    probe_id: probe.id.clone(),
                    axis,
                    outcome: Outcome::ABetter,
                })
            })
            .collect();
        let report = tally(
            &blinding,
            &probes,
            true,
            "a",
            &scores,
            &registration(10, 0.8),
        )
        .expect("tally");
        for axis in Axis::ALL {
            match &report.per_axis[&axis] {
                AxisVerdict::Inconclusive {
                    scored, required, ..
                } => {
                    assert_eq!((*scored, *required), (3, 10));
                }
                other => panic!("样本不够必须判不了，实际 {other:?}"),
            }
        }
        assert!(!report.all_axes_pass(), "判不了不算通过");
    }

    /// **胜+平算不劣化**：主观轴上大量平手，只数胜场会把"没变差"判成"变差了"。
    #[test]
    fn ties_count_as_non_loss() {
        // 同样要够大：全平手时点估计是 1.0，但 10 条的下界只有 0.72，
        // 门槛 0.9 跨得过去 ⇒ 判不了。样本量是这条用例的前提，不是它的主题。
        let probes = probes(60);
        let blinding = blind(&probes, &replies("a", 60), &replies("b", 60), 3).expect("blind");
        let scores: Vec<AxisScore> = probes
            .iter()
            .flat_map(|probe| {
                Axis::ALL.into_iter().map(|axis| AxisScore {
                    probe_id: probe.id.clone(),
                    axis,
                    outcome: Outcome::Tie,
                })
            })
            .collect();
        let report = tally(
            &blinding,
            &probes,
            true,
            "a",
            &scores,
            &registration(60, 0.9),
        )
        .expect("tally");
        assert!(
            report.all_axes_pass(),
            "全是平手应当算不劣化：{:?}",
            report.per_axis
        );
    }

    /// **盲化是逐条随机的**，而且解码必须真的把标签翻回去。
    ///
    /// 判据分两半：① 同一批里既有落在 A 位的、也有落在 B 位的（否则整批一个映射，
    /// 认出一条就等于认出全部）；② 把同样的评分喂给"被试是第一臂 / 第二臂"两种配置，
    /// 结论必须相反——说明解码真的用上了映射。
    #[test]
    fn blinding_is_per_probe_and_decoding_actually_uses_the_mapping() {
        let probes = probes(64);
        let first = replies("weights", 64);
        let second = replies("prompt", 64);
        let blinding = blind(&probes, &first, &second, 42).expect("blind");

        let a_positions = blinding
            .rater_pairs()
            .iter()
            .filter(|pair| pair.a.starts_with("weights"))
            .count();
        assert_eq!(
            a_positions, 32,
            "A 位应当是**恰好一半**来自第一臂，实际 {a_positions}/64"
        );

        // 评分者的意见：**被试在每一条上都更好**（用被试视角表达，见帮手）。
        let mut scores: Vec<AxisScore> = Vec::new();
        for (index, probe) in probes.iter().enumerate() {
            for axis in Axis::ALL {
                scores.push(AxisScore {
                    probe_id: probe.id.clone(),
                    axis,
                    outcome: outcome_for_subject(&blinding, index, true, Some(true)),
                });
            }
        }
        let as_first = tally(
            &blinding,
            &probes,
            true,
            "weights",
            &scores,
            &registration(10, 0.9),
        )
        .expect("tally");
        assert!(
            as_first.all_axes_pass(),
            "被试全胜就该全轴通过：{:?}",
            as_first.per_axis
        );
        // 同一批评分，改成"被试是第二臂"：那它们就变成**对手全胜**，必须反过来。
        let as_second = tally(
            &blinding,
            &probes,
            false,
            "prompt",
            &scores,
            &registration(10, 0.9),
        )
        .expect("tally");
        assert!(
            !as_second.all_axes_pass(),
            "同一批『A 位更好』的评分，把被试换成另一臂之后必须判劣化——             否则解码根本没用上映射"
        );
    }

    /// **位置分配按构造对半**，不靠每条掷硬币。
    ///
    /// 为什么单独钉这一条：2026-09-21 的真材料上，11 条探针里 10 条把同一臂
    /// 放在 A 位（seed `20260921`）——模拟同一个 xorshift 流确认了这是算法的
    /// 真实输出，公平硬币下约 1/170。**"约 1/170 会失去位置偏差保护"不是可接受
    /// 的保证**：盲评一次性，抽到坏签没有第二次机会，而 A 位固定等于让评分者
    /// 把"左边那一臂"跨条目记住，逐条随机的意义就没了。
    ///
    /// 三件事一起断言：① 任何一个种子下都是恰好 `n / 2` 条换位（奇数向下取整）；
    /// ② 同一种子两次调用给同一份分配（评测要能原样重放）；③ 换位集合随种子变
    /// ——否则"平衡"可以靠一个固定图案满足，而那等于把位置又固定下来。
    #[test]
    fn the_position_assignment_is_balanced_by_construction() {
        for count in [1_usize, 2, 11, 64, 65] {
            let probes = probes(count);
            let first = replies("weights", count);
            let second = replies("prompt", count);
            let expected = count / 2;
            let mut seen_patterns = std::collections::BTreeSet::new();
            for seed in [1_u64, 42, 7, 20260921, 20260920] {
                let blinding = blind(&probes, &first, &second, seed).expect("blind");
                let flipped = blinding
                    .rater_pairs()
                    .iter()
                    .filter(|pair| pair.a.starts_with("prompt"))
                    .count();
                assert_eq!(
                    flipped, expected,
                    "n={count} seed={seed}：换位条数应当是 {expected}，实际 {flipped}"
                );
                // ② 可复现：同一种子再来一次必须逐位相同。
                let again = blind(&probes, &first, &second, seed).expect("blind");
                assert_eq!(
                    blinding.rater_pairs(),
                    again.rater_pairs(),
                    "n={count} seed={seed}：同一种子必须给同一份分配"
                );
                // ③ 换位集合随种子变。
                seen_patterns.insert(
                    blinding
                        .rater_pairs()
                        .iter()
                        .map(|pair| u8::from(pair.a.starts_with("prompt")))
                        .collect::<Vec<u8>>(),
                );
            }
            // n=1 时只有一种可能（不换位），n=2 时只有两种——那几格由"恰好
            // 一半"就定死了，没有"图案固定"可言。从 4 条起才要求图案真的在变。
            assert!(
                count < 4 || seen_patterns.len() > 1,
                "n={count}：五个种子给出了同一份位置分配——那等于位置固定了"
            );
        }
    }

    /// **门槛的比较现在带样本量**：点估计压在门槛上时，判不了。
    ///
    /// 这条用例的**语义在 2026-09-20 改过**，改的原因值得留在这里：
    /// 原来是"恰好等于通过线算通过"（闭区间下界），那是**点估计**的规矩。
    /// 补上 Wilson 区间之后，"恰好等于门槛"意味着**区间一定跨过门槛**
    /// （点估计正落在线上），所以它必然落到"判不了"——
    /// 这与仓库其它地方的三态判定是同一条纪律：**分不出差别时不许下结论**。
    ///
    /// 顺带说明：想靠加大样本量把"恰好等于"判成通过是**做不到的**——
    /// 区间收窄到 0 时下界也只是趋近门槛本身，不会翻过去。
    #[test]
    fn the_threshold_gap_is_pinned_and_the_boundary_is_undecidable() {
        let small = probes(10);
        let blinding = blind(&small, &replies("a", 10), &replies("b", 10), 11).expect("blind");

        let scores_with = |non_loss: usize| -> Vec<AxisScore> {
            let mut scores = Vec::new();
            for (index, probe) in small.iter().enumerate() {
                let subject_better = if index < non_loss {
                    Some(true)
                } else {
                    Some(false)
                };
                for axis in Axis::ALL {
                    scores.push(AxisScore {
                        probe_id: probe.id.clone(),
                        axis,
                        outcome: outcome_for_subject(&blinding, index, true, subject_better),
                    });
                }
            }
            scores
        };

        // 8/10 = 0.8，门槛也是 0.8：**点估计正落在线上 ⇒ 判不了**（不是通过）。
        let exactly = tally(
            &blinding,
            &small,
            true,
            "a",
            &scores_with(8),
            &registration(10, 0.8),
        )
        .expect("tally");
        for (axis, verdict) in &exactly.per_axis {
            assert!(
                matches!(verdict, AxisVerdict::Inconclusive { .. }),
                "{axis:?} 恰好压在门槛上应当判不了，实际 {verdict:?}"
            );
        }
        assert!(
            !exactly.all_axes_pass(),
            "判不了不是通过——这是三态判定的全部意义"
        );

        // 7/10 = 0.7 < 0.8：区间整段在门槛之下 ⇒ **劣化**。
        let below = tally(
            &blinding,
            &small,
            true,
            "a",
            &scores_with(7),
            &registration(10, 0.8),
        )
        .expect("tally");
        assert!(!below.all_axes_pass(), "低于通过线必须判劣化");

        // 10/10 = 1.0：点估计远离门槛，但 10 条的下界仍可能不够 ⇒ 用 60 条才是通过的形状。
        let many = probes(60);
        let blinding = blind(&many, &replies("a", 60), &replies("b", 60), 11).expect("blind");
        let mut scores = Vec::new();
        for (index, probe) in many.iter().enumerate() {
            for axis in Axis::ALL {
                scores.push(AxisScore {
                    probe_id: probe.id.clone(),
                    axis,
                    outcome: outcome_for_subject(&blinding, index, true, Some(true)),
                });
            }
        }
        let passing =
            tally(&blinding, &many, true, "a", &scores, &registration(60, 0.8)).expect("tally");
        assert!(
            passing.all_axes_pass(),
            "60 条全胜时才该判通过：{:?}",
            passing.per_axis
        );
    }

    /// 判据必须先登记：没冻结过的哈希出不了结论。
    #[test]
    fn a_report_without_a_frozen_pre_registration_is_refused() {
        let probes = probes(2);
        let blinding = blind(&probes, &replies("a", 2), &replies("b", 2), 1).expect("blind");
        let mut registration = registration(1, 0.5);
        registration.hash.clear();
        assert_eq!(
            tally(&blinding, &probes, true, "a", &[], &registration),
            Err(EvalError::MissingPreRegistration)
        );
    }

    /// 三轴缺一不可：只登记一轴会被拒。
    #[test]
    fn a_registration_missing_an_axis_is_refused() {
        let error = PreRegistration::freeze(
            5,
            BTreeMap::from([(Axis::Style, criterion("像不像她", 0.8))]),
        )
        .expect_err("缺轴必须被拒");
        match error {
            EvalError::MissingAxis { missing } => {
                assert_eq!(missing.len(), 2, "缺两轴：{missing:?}");
            }
            other => panic!("实际 {other:?}"),
        }
    }

    /// 改判据 → 哈希变；没改 → 哈希稳定（报告要靠它回答"照哪份判据出的"）。
    #[test]
    fn the_hash_tracks_the_criteria_and_is_stable_otherwise() {
        let first = registration(10, 0.8);
        let same = registration(10, 0.8);
        assert_eq!(first.hash(), same.hash(), "同样的判据哈希必须一样");
        let changed = PreRegistration::freeze(
            10,
            BTreeMap::from([
                (Axis::Style, criterion("像不像她", 0.8)),
                (Axis::VerifiableFacts, criterion("说的是不是真的", 0.8)),
                (Axis::CapabilityFloor, criterion("该会的会不会", 0.7)),
            ]),
        )
        .expect("freeze");
        assert_ne!(first.hash(), changed.hash(), "改了阈值哈希必须变");
        assert!(changed.verifies());
    }

    /// 两臂同名会被拒：盲评的前提是两臂可区分。
    #[test]
    fn two_arms_with_the_same_name_are_refused() {
        let probes = probes(2);
        let same = replies("same", 2);
        match blind(&probes, &same, &same, 1) {
            Err(EvalError::DuplicateArmName { name }) => assert_eq!(name, "same"),
            other => panic!("两臂同名必须被拒，实际 {other:?}"),
        }
    }

    /// 报告里**没有总分**：结构上就拿不到一个"整体不劣化"的数。
    ///
    /// 这条是编译期性质的（结构体没有那个字段），用序列化形状钉住它，
    /// 免得以后有人"顺手加一个 overall"。
    #[test]
    fn the_report_has_no_overall_score_field() {
        let probes = probes(2);
        let blinding = blind(&probes, &replies("a", 2), &replies("b", 2), 1).expect("blind");
        let scores: Vec<AxisScore> = probes
            .iter()
            .flat_map(|probe| {
                Axis::ALL.into_iter().map(|axis| AxisScore {
                    probe_id: probe.id.clone(),
                    axis,
                    outcome: Outcome::Tie,
                })
            })
            .collect();
        let report = tally(
            &blinding,
            &probes,
            true,
            "a",
            &scores,
            &registration(2, 0.5),
        )
        .expect("tally");
        let json = serde_json::to_value(&report).expect("serialize");
        let object = json.as_object().expect("报告应当是个对象");
        for banned in ["overall", "score", "total", "summary", "average"] {
            assert!(
                !object.contains_key(banned),
                "报告里不该有 {banned}：三轴分开打分是硬要求，混成一个数就会把 \
                 '说的是错的' 盖过去"
            );
        }
        assert!(object.contains_key("per_axis"));
    }
}
