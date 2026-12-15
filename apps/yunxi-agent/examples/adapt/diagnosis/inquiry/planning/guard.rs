// SPDX-License-Identifier: GPL-3.0-only
//! Frozen calibration for first purchases and for accepting a diagnostic claim.
use super::super::network::checksum;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Guard {
    format: String,
    domain: String,
    planner: String,
    dataset: String,
    allow: [[bool; 4]; 3],
    threshold: [f64; 2],
}

impl Guard {
    pub(super) fn decode(
        bytes: &[u8],
        expected: &str,
        planner_checksum: &str,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        if checksum(bytes) != expected.trim() {
            return Err("invalid guard checksum".into());
        }
        let guard: Self = serde_json::from_slice(bytes)?;
        let digest = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if guard.format != "yunxi-guard/1"
            || guard.domain != "synthetic"
            || guard.planner != planner_checksum.trim()
            || !digest(&guard.planner)
            || !digest(&guard.dataset)
            || !guard.threshold.iter().all(|t| (0.5..=1.).contains(t))
        {
            return Err("invalid guard calibration".into());
        }
        Ok(guard)
    }

    pub(super) fn allows(&self, first: u8, surplus: f64) -> bool {
        if !surplus.is_finite() || surplus <= 0. {
            return false;
        }
        let bin = [0.10, 0.25, 0.50].partition_point(|&cut| cut <= surplus);
        self.allow
            .get(usize::from(first))
            .is_some_and(|row| row[bin])
    }

    pub(super) fn accepts(&self, mismatch: bool, trust: f64) -> bool {
        // A threshold of one marks insufficient calibration support.
        let threshold = self.threshold[usize::from(mismatch)];
        threshold < 1. && (threshold..=1.).contains(&trust)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        json!({
            "format":"yunxi-guard/1", "domain":"synthetic",
            "planner":"a1".repeat(32), "dataset":"b2".repeat(32),
            "allow":[[true,false,true,false],[false,false,true,true],[true,true,true,true]],
            "threshold":[0.65,1.]
        })
    }

    fn decode(m: &Value) -> Result<Guard, Box<dyn std::error::Error>> {
        let raw = serde_json::to_vec(m)?;
        let planner = m["planner"].as_str().unwrap();
        Guard::decode(
            &raw,
            &format!("{}\n", checksum(&raw)),
            &format!("{planner}\n"),
        )
    }

    #[test]
    fn binds_calibration_to_planner_and_validates_both_rows() {
        let mut m = fixture();
        let bytes = serde_json::to_vec(&m).unwrap();
        assert!(Guard::decode(&bytes, "bad", &"a1".repeat(32)).is_err());
        assert!(Guard::decode(&bytes, &checksum(&bytes), &"ab".repeat(32)).is_err());
        for (path, bad) in [
            ("/format", json!("yunxi-guard/2")),
            ("/domain", json!("live")),
            ("/dataset", json!("a".repeat(63))),
            ("/planner", json!("z".repeat(64))),
            ("/allow/1", json!([true, false, true])),
            ("/allow/2/3", json!(1)),
            ("/threshold/0", json!(0.49)),
            ("/threshold/1", json!(1.01)),
        ] {
            let mut invalid = m.clone();
            *invalid.pointer_mut(path).unwrap() = bad;
            assert!(decode(&invalid).is_err(), "{path}");
        }
        m["extra"] = json!(true);
        assert!(decode(&m).is_err());
    }

    #[test]
    fn surplus_bins_are_left_inclusive_and_require_a_valid_probe() {
        let guard = decode(&fixture()).unwrap();
        for (s, expected) in [
            (0.1_f64.next_down(), [true, false, true]),
            (0.1, [false, false, true]),
            (0.25_f64.next_down(), [false, false, true]),
            (0.25, [true, true, true]),
            (0.5_f64.next_down(), [true, true, true]),
            (0.5, [false, true, true]),
            (f64::MAX, [false, true, true]),
        ] {
            assert_eq!([0, 1, 2].map(|i| guard.allows(i, s)), expected);
        }
        for s in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1., 0.] {
            assert!(!guard.allows(2, s));
        }
        assert!(!guard.allows(3, 0.3));
    }

    #[test]
    fn insufficient_support_overrides_even_perfect_trust() {
        let mut m = fixture();
        let guard = decode(&m).unwrap();
        assert!(!guard.accepts(false, 0.65_f64.next_down()));
        assert!(guard.accepts(false, 0.65));
        assert!(guard.accepts(false, 1.));
        assert!(!guard.accepts(true, 1.));
        assert!(!guard.accepts(false, f64::NAN));
        assert!(!guard.accepts(false, 1.01));
        m["threshold"] = json!([1., 0.5]);
        let swapped = decode(&m).unwrap();
        assert!(!swapped.accepts(false, 1.));
        assert!(swapped.accepts(true, 0.5));
    }
}
