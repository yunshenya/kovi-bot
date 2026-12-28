// SPDX-License-Identifier: GPL-3.0-only
//! 只读的短句风格对照。与在役分、冲突评估、训练和晋升完全分开。
//! 标定句只描述两端，不能当成验收标签。进程只缓存固定合成句的特征。
use super::*;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NaturalnessVerdict {
    Natural,
    Unnatural,
    Uncertain,
    InsufficientContrast,
    Unsupported,
}

impl NaturalnessVerdict {
    pub fn label(self) -> Option<bool> {
        match self {
            Self::Natural => Some(true),
            Self::Unnatural => Some(false),
            _ => None,
        }
    }
}

type Features = [f64; NATURALNESS_IN_DIM];

const DIALOGUE: [&str; 9] = [
    "行，咱俩一起去。",
    "锅里还有粥，自己盛啊。",
    "我在楼梯口等着。",
    "那你想几点走？",
    "明儿见。",
    "有点冷，围巾借你。",
    "谁拿走了我的书？",
    "到站叫我一声吧。",
    "还有两站，快啦。",
];
const ARTIFICIAL: [&str; 9] = [
    "这是一份关于这份清单的清单。",
    "办理成功办理成功办理成功。",
    "已经了解，我已经完全了解了了解。",
    "该指令目前处于接收状态。",
    "现对此项要求作出相应答复。",
    "**操作**：请确认下一步。",
    "## 简报\n1. 已执行\n2. 已登记",
    "详细内容请见以下：",
    "今日计划之中的计划是安排计划。",
];

fn projected(text: &str) -> Features {
    let mut x = extract_expression_features(text);
    x[SPECIFICITY] = 0.;
    x
}

fn identifier(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '０'..='９')
}

// 比较保留一个占位与移除标识符两种形态。连续数字及英文字母的具体长度不参与。
fn variants(text: &str) -> [String; 3] {
    let mut masked = String::new();
    let mut inside = false;
    for c in text.trim().chars() {
        if !identifier(c) {
            masked.push(c);
            inside = false;
        } else if !inside {
            masked.push('0');
            inside = true;
        }
    }
    let plain = masked.replace('0', "");
    let neutral = plain.replace(['!', '！'], "。");
    [masked, plain, neutral]
}

impl NeuralNaturalnessCritic {
    /// 同一组冻结权重分别对照两组固定短句。用 logit 保留饱和区间的次序，
    /// 两组的四分位区间重叠或间距不到一个 logit 时不提供判断。
    pub fn compare_naturalness(&self, text: &str) -> NaturalnessVerdict {
        use NaturalnessVerdict::*;
        let text = text.trim();
        if !text.chars().any(|c| matches!(c, '\u{3400}'..='\u{9fff}'))
            || text.chars().nth(120).is_some()
            || DIALOGUE.contains(&text)
            || ARTIFICIAL.contains(&text)
        {
            return Unsupported;
        }
        if self.w1.len() != NATURALNESS_HIDDEN * NATURALNESS_IN_DIM
            || self.w2.len() != NATURALNESS_HIDDEN
            || self.b1.len() != NATURALNESS_HIDDEN
        {
            return InsufficientContrast;
        }
        static ANCHORS: OnceLock<[[Features; 9]; 2]> = OnceLock::new();
        let anchors = ANCHORS.get_or_init(|| [DIALOGUE.map(projected), ARTIFICIAL.map(projected)]);
        let [good, bad] = anchors.each_ref().map(|rows| {
            let mut values = rows.each_ref().map(|x| self.forward_logit(x).2);
            values.sort_by(f64::total_cmp);
            values
        });
        let (upper, lower) = (good[2], bad[6]);
        if !good.iter().chain(&bad).all(|v| v.is_finite()) || upper - lower < 1.0 {
            return InsufficientContrast;
        }
        // 同一短句的三个变体必须一致。只因句尾感叹号翻转时也不下判断。
        let mut high = f64::NEG_INFINITY;
        let mut low = f64::INFINITY;
        let forms = variants(text);
        for (i, s) in forms.iter().enumerate() {
            if i > 0 && s == &forms[i - 1] {
                continue;
            }
            let score = self.forward_logit(&projected(s)).2;
            if !score.is_finite() {
                return InsufficientContrast;
            }
            high = high.max(score);
            low = low.min(score);
        }
        if low >= upper {
            Natural
        } else if high <= lower {
            Unnatural
        } else {
            Uncertain
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use NaturalnessVerdict::*;

    #[test]
    fn comparison_requires_structure_beyond_identifier_density() {
        let mut critic = NeuralNaturalnessCritic::init_seeded(15);
        critic.w1.fill(0.);
        critic.w2.fill(0.);
        critic.w1[SPECIFICITY] = 60.;
        critic.w2[0] = 1.;
        critic.b2 = -10.;
        for t in [
            "公交来了，快走。",
            "公交来了，快走。1234567",
            "公交来了，快走。１２３４５６７",
            "**标题**：结果如下",
        ] {
            assert_eq!(critic.compare_naturalness(t), InsufficientContrast);
            assert!(critic.assess_text(t).abstained);
        }
        for t in [DIALOGUE[3], ARTIFICIAL[0], "", "ABC-123", &"文".repeat(121)] {
            assert_eq!(critic.compare_naturalness(t), Unsupported);
        }
        assert_eq!(variants("第１２３４路 L2 号车"), variants("第9路 K 号车"));
        // 屏蔽密度不能只做在输入句上，参照两端也须同样处理。
        assert_eq!(projected("明天有 7840 个数据点。")[SPECIFICITY], 0.);
    }

    #[test]
    fn only_stable_projected_evidence_can_be_reported() {
        let mut c = NeuralNaturalnessCritic::init_seeded(16);
        c.w1.fill(0.);
        c.w2.fill(0.);
        c.w2[0] = 1.;
        // 信息熵和对话停顿有独立区分度，感叹号不可靠，数字有强烈偏差。
        for (i, w) in [
            (9, 40.),
            (8, 6.),
            (7, 4.),
            (6, -100.),
            (13, -35.),
            (15, -35.),
            (SPECIFICITY, 60.),
        ] {
            c.w1[i] = w;
        }
        c.b2 = -50.;
        let original = c.clone();
        for (s, expected) in [
            ("前面有家花店，我们进去吧。", Natural),
            // 只换标点就会跨过两端的阈值。不能挑最高分判为自然。
            ("前面有家花店，我们进去吧！", Uncertain),
            ("前面有家花店，我们去看看吧。", Uncertain),
            ("我乘６３路，东门下车。", Natural),
            ("我乘63路，东门下车。", Natural),
            ("我乘7777777路，东门下车。", Natural),
            ("请确认请确认请确认请确认", Unnatural),
            ("请确认以下事项：", Unnatural),
            ("好呀！", Uncertain),
        ] {
            assert_eq!(c.compare_naturalness(s), expected, "{s}");
            assert!(c.assess_text(s).abstained, "{s}");
            assert_eq!(c.score_text(s), 0.5);
            assert_eq!(c.gate_and_denoise(s).output, s);
        }
        assert_eq!(c, original);
        c.w1[9] = f64::NAN;
        assert_eq!(c.compare_naturalness("这是哪？"), InsufficientContrast);
    }
}
