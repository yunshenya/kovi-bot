// SPDX-License-Identifier: GPL-3.0-only
//! cargo run -q --locked -p yunxi-runtime --example naturalness_audit -- cases.json [ratings.json] < numeric.json
//! cases 为不带标签的短句数组。ratings 为 {id, text, label} 数组，编号从 1 开始，
//! label 为 natural / unnatural / skip。可先不传 ratings 冻结预测，再校验两次 predictions 一致。
//! 只接受独立合成句及单个模型的数值字段。输出不含句子、权重或个人信息。
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use yunxi_runtime::continuous::neural_expression::{
    NATURALNESS_HIDDEN, NATURALNESS_IN_DIM, NaturalnessAssessment, NaturalnessVerdict,
    NeuralNaturalnessCritic,
};

type Result<T> = std::result::Result<T, &'static str>;

fn read(mut stream: impl Read) -> Result<Vec<u8>> {
    const LIMIT: u64 = 1 << 20;
    let mut buf = Vec::new();
    stream
        .by_ref()
        .take(LIMIT + 1)
        .read_to_end(&mut buf)
        .map_err(|_| "读取失败")?;
    if buf.len() as u64 > LIMIT {
        return Err("单个输入超过 1 MiB");
    }
    Ok(buf)
}

fn dataset<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let file = std::fs::File::open(path).map_err(|_| "无法打开验收文件")?;
    serde_json::from_slice(&read(file)?).map_err(|_| "验收文件字段不完整或格式错误")
}

fn numeric_only(data: &[u8]) -> Result<NeuralNaturalnessCritic> {
    let invalid = "只接受单个自然度模型的版本与 457 个有限数值参数";
    let v: Value = serde_json::from_slice(data).map_err(|_| invalid)?;
    if v.as_object().is_none_or(|obj| obj.len() != 5) {
        return Err(invalid);
    }
    // 直接从原始字节反序列化。重复键、缺少字段和非数值权重均须失败。
    let model: NeuralNaturalnessCritic = serde_json::from_slice(data).map_err(|_| invalid)?;
    if model.w1.len() != NATURALNESS_HIDDEN * NATURALNESS_IN_DIM
        || model.w2.len() != NATURALNESS_HIDDEN
        || model.b1.len() != NATURALNESS_HIDDEN
        || !model
            .w1
            .iter()
            .chain(&model.w2)
            .chain(&model.b1)
            .chain([&model.b2])
            .all(|n| n.is_finite())
    {
        return Err(invalid);
    }
    Ok(model)
}

#[derive(Serialize)]
struct Prediction {
    id: usize,
    serving: NaturalnessAssessment,
    comparison: NaturalnessVerdict,
}

fn predict(model: &NeuralNaturalnessCritic, cases: &[String]) -> Result<Vec<Prediction>> {
    if cases.is_empty() {
        return Err("没有待评句子");
    }
    let mut seen = HashSet::new();
    cases
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let key = text
                .chars()
                .filter(|c| !c.is_whitespace())
                .map(|c| match c {
                    '０'..='９' => char::from(b'0' + (c as u32 - '０' as u32) as u8),
                    _ => c.to_ascii_lowercase(),
                })
                .collect::<String>();
            if key.is_empty() || !seen.insert(key) {
                return Err("空句或重复样本，请将数字字形对照另行测试");
            }
            let serving = model.assess_text(text);
            if ![serving.raw, serving.score, serving.without_density_bonus]
                .iter()
                .all(|x| x.is_finite())
            {
                return Err("网络输出异常");
            }
            Ok(Prediction {
                id: i + 1,
                serving,
                comparison: model.compare_naturalness(text),
            })
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rating {
    id: usize,
    text: String,
    label: Label,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Label {
    Natural,
    Unnatural,
    Skip,
}

#[derive(Default, Serialize)]
struct Counts {
    true_natural: usize,
    false_natural: usize,
    true_unnatural: usize,
    false_unnatural: usize,
    abstain_natural: usize,
    abstain_unnatural: usize,
}
impl Counts {
    fn record(&mut self, natural: bool, predicted: Option<bool>) {
        let cell = match (natural, predicted) {
            (true, Some(true)) => &mut self.true_natural,
            (false, Some(true)) => &mut self.false_natural,
            (false, Some(false)) => &mut self.true_unnatural,
            (true, Some(false)) => &mut self.false_unnatural,
            (true, None) => &mut self.abstain_natural,
            (false, None) => &mut self.abstain_unnatural,
        };
        *cell += 1;
    }
    fn summary(&self) -> Value {
        let correct = self.true_natural + self.true_unnatural;
        let errors = self.false_natural + self.false_unnatural;
        let decided = correct + errors;
        let n = decided + self.abstain_natural + self.abstain_unnatural;
        let ratio = |a: usize, b: usize| (b > 0).then(|| a as f64 / b as f64);
        let sensitivity = ratio(self.true_natural, self.true_natural + self.false_unnatural);
        let specificity = ratio(
            self.true_unnatural,
            self.true_unnatural + self.false_natural,
        );
        json!({"counts":self,"evaluated":n,"decided":decided,"errors":errors,
          "coverage":ratio(decided,n),"error_on_decided":ratio(errors,decided),
          "balanced_accuracy_on_decided":sensitivity.zip(specificity).map(|(a,b)|(a+b)/2.)})
    }
}

fn evaluate(cases: &[String], predictions: &[Prediction], ratings: Vec<Rating>) -> Result<Value> {
    if ratings.len() != cases.len() || predictions.len() != cases.len() {
        return Err("句子、标注与预测数量不一致");
    }
    let mut seen = HashSet::new();
    let (mut natural, mut unnatural) = (0, 0);
    let mut counts: [Counts; 4] = Default::default();
    for rating in ratings {
        let i = rating.id.checked_sub(1).ok_or("编号从 1 开始")?;
        if !seen.insert(i) || cases.get(i) != Some(&rating.text) || predictions[i].id != rating.id {
            return Err("编号重复、越界或句子与原盲评不符");
        }
        let label = match rating.label {
            Label::Skip => continue,
            Label::Natural => {
                natural += 1;
                true
            }
            Label::Unnatural => {
                unnatural += 1;
                false
            }
        };
        let p = &predictions[i];
        let sign = |v: f64| (v != 0.5).then_some(v > 0.5);
        counts[0].record(label, sign(p.serving.raw));
        counts[1].record(label, sign(p.serving.without_density_bonus));
        counts[2].record(
            label,
            (!p.serving.abstained).then_some(p.serving.score > 0.5),
        );
        counts[3].record(label, p.comparison.label());
    }
    if natural == 0 || unnatural == 0 {
        return Err("有效标注须覆盖自然与不自然两类");
    }
    Ok(
        json!({"natural":natural,"unnatural":unnatural,"skipped":cases.len()-natural-unnatural,
        "raw":counts[0].summary(),"without_density_bonus":counts[1].summary(),
        "serving":counts[2].summary(),"comparison":counts[3].summary()}),
    )
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if !(1..=2).contains(&args.len()) {
        return Err("用法 naturalness_audit cases.json [ratings.json] < numeric.json");
    }
    let model = numeric_only(&read(std::io::stdin().lock())?)?;
    let cases: Vec<String> = dataset(Path::new(&args[0]))?;
    let predictions = predict(&model, &cases)?;
    // 到此为止不打开标注文件。下面的统计只读预测，不能重新评分或改权重。
    let evaluation = args
        .get(1)
        .map(|p| evaluate(&cases, &predictions, dataset(Path::new(p))?))
        .transpose()?;
    println!(
        "{}",
        json!({"model_version":model.model_version,"predictions":predictions,"evaluation":evaluation})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_numeric_full_shape_models_and_unique_cases_are_accepted() {
        let m = NeuralNaturalnessCritic::init_seeded(1);
        assert_eq!(numeric_only(&serde_json::to_vec(&m).unwrap()).unwrap(), m);
        let mut wrong = json!(m);
        wrong["replay"] = json!(["unrelated"]);
        assert!(numeric_only(&serde_json::to_vec(&wrong).unwrap()).is_err());
        let mut wrong = json!(m);
        wrong["b1"] = json!([]);
        assert!(numeric_only(&serde_json::to_vec(&wrong).unwrap()).is_err());
        assert!(predict(&m, &["同一排 1 号".into(), "同一排１号".into()]).is_err());
        assert!(predict(&m, &[" ".into()]).is_err());
        let rows = predict(&m, &["新的测试句子".into()]).unwrap();
        let serialized = serde_json::to_string(&rows).unwrap();
        assert!(!serialized.contains("新的测试句子") && !serialized.contains("w1"));
    }

    fn sample() -> (Vec<String>, Vec<Prediction>, Vec<Rating>) {
        use NaturalnessVerdict::*;
        let mut cases = Vec::new();
        let mut ratings = Vec::new();
        let mut predictions = Vec::new();
        for (label, comparison) in [
            (Label::Natural, Natural),
            (Label::Unnatural, Natural),
            (Label::Natural, Unnatural),
            (Label::Unnatural, Uncertain),
            (Label::Skip, Unnatural),
            (Label::Natural, Natural),
        ] {
            let id = cases.len() + 1;
            let text = format!("独立题{id}");
            cases.push(text.clone());
            ratings.push(Rating { id, text, label });
            predictions.push(Prediction {
                id,
                comparison,
                serving: NaturalnessAssessment {
                    raw: 0.98,
                    without_density_bonus: 0.02,
                    score: 0.5,
                    abstained: true,
                },
            });
        }
        (cases, predictions, ratings)
    }

    #[test]
    fn report_excludes_skips_and_separates_abstentions_from_both_error_types() {
        let (cases, predictions, mut ratings) = sample();
        ratings.reverse();
        let v = evaluate(&cases, &predictions, ratings).unwrap();
        assert_eq!(v["skipped"], 1);
        assert_eq!(v["natural"], 3);
        assert_eq!(v["unnatural"], 2);
        assert_eq!(v["serving"]["coverage"], 0.);
        assert!(v["serving"]["error_on_decided"].is_null());
        assert_eq!(v["raw"]["errors"], 2);
        assert_eq!(v["without_density_bonus"]["errors"], 3);
        let c = &v["comparison"];
        assert_eq!(c["evaluated"], 5);
        assert_eq!(c["coverage"], 0.8);
        assert_eq!(
            c["counts"],
            json!({"true_natural":2,"true_unnatural":0,
            "false_natural":1,"false_unnatural":1,"abstain_natural":0,"abstain_unnatural":1})
        );
        assert_eq!(c["error_on_decided"], 0.5);
        assert_eq!(c["balanced_accuracy_on_decided"], 1. / 3.);
    }

    #[test]
    fn ratings_must_cover_the_original_sentences_exactly_once() {
        for kind in [
            "duplicate",
            "wrong",
            "missing",
            "one_class",
            "zero",
            "outside",
        ] {
            let (cases, predictions, mut ratings) = sample();
            match kind {
                "duplicate" => {
                    ratings[1].id = 1;
                    ratings[1].text = cases[0].clone();
                }
                "wrong" => ratings[0].text = cases[2].clone(),
                "missing" => {
                    ratings.pop();
                }
                "one_class" => ratings.iter_mut().for_each(|r| r.label = Label::Natural),
                "zero" => ratings[0].id = 0,
                "outside" => ratings[0].id = 100,
                _ => unreachable!(),
            }
            assert!(evaluate(&cases, &predictions, ratings).is_err(), "{kind}");
        }
    }
}
