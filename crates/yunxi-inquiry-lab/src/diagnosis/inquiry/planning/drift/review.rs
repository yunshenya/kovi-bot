// SPDX-License-Identifier: GPL-3.0-only
//! A frozen acceptance table fitted to a particular sequential model.
use super::super::super::network::checksum;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Review {
    format: String,
    domain: String,
    dataset: String,
    model: String,
    allow: [[[bool; 3]; 2]; 2],
}

impl Review {
    pub(super) fn decode(raw: &[u8], digest: &str, network_digest: &str) -> super::Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid review checksum".into());
        }
        let table: Self = serde_json::from_slice(raw)?;
        let valid = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if table.format != "yunxi-drift-review/1"
            || table.domain != "synthetic"
            || !valid(&table.dataset)
            || !valid(&table.model)
            || table.model != network_digest.trim()
        {
            return Err("invalid drift review table".into());
        }
        Ok(table)
    }

    pub(super) fn accepts(&self, learning: bool, agreement: bool, confidence: f64) -> bool {
        if !(0.60..=1.).contains(&confidence) {
            return false;
        }
        let bin = [0.75, 0.90].partition_point(|&cut| cut <= confidence);
        self.allow[usize::from(learning)][usize::from(agreement)][bin]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        json!({
            "format": "yunxi-drift-review/1",
            "domain": "synthetic",
            "dataset": "a1".repeat(32),
            "model": "b2".repeat(32),
            "allow": [[[true, false, true], [false, true, false]],
                      [[false, false, true], [true, true, false]]],
        })
    }

    fn decode(value: &Value) -> super::super::Result<Review> {
        let bytes = serde_json::to_vec(value)?;
        let network = value["model"].as_str().unwrap();
        Review::decode(
            &bytes,
            &format!("{}\n", checksum(&bytes)),
            &format!("{network}\n"),
        )
    }

    #[test]
    fn requires_the_fitted_model_and_a_valid_synthetic_table() {
        let mut value = fixture();
        let raw = serde_json::to_vec(&value).unwrap();
        let digest = checksum(&raw);
        assert!(Review::decode(&raw, &digest, &"a1".repeat(32)).is_err());
        assert!(Review::decode(&raw, "bad", &"b2".repeat(32)).is_err());
        for (path, bad) in [
            ("/format", json!("yunxi-drift-review/2")),
            ("/domain", json!("live")),
            ("/dataset", json!("e".repeat(63))),
            ("/dataset", json!("g".repeat(64))),
            ("/model", json!("C".repeat(65))),
            ("/model", json!("q".repeat(64))),
            ("/allow/0/0", json!([true, true])),
            ("/allow/1/1/0", json!(1)),
        ] {
            let mut invalid = value.clone();
            *invalid.pointer_mut(path).unwrap() = bad;
            assert!(decode(&invalid).is_err(), "{path}");
        }
        value["extra"] = json!(true);
        assert!(decode(&value).is_err());
    }

    #[test]
    fn learning_and_agreement_select_distinct_rows_with_inclusive_lower_bounds() {
        let table = decode(&fixture()).unwrap();
        for (learning, agreement, [low, middle, high]) in [
            (false, false, [true, false, true]),
            (false, true, [false, true, false]),
            (true, false, [false, false, true]),
            (true, true, [true, true, false]),
        ] {
            for (confidence, expected) in [
                (f64::NAN, false),
                (f64::NEG_INFINITY, false),
                (0.60_f64.next_down(), false),
                (0.60, low),
                (0.75_f64.next_down(), low),
                (0.75, middle),
                (0.90_f64.next_down(), middle),
                (0.90, high),
                (1., high),
                (1_f64.next_up(), false),
                (f64::INFINITY, false),
            ] {
                assert_eq!(table.accepts(learning, agreement, confidence), expected);
            }
        }
    }
}
