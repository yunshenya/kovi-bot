// SPDX-License-Identifier: GPL-3.0-only
//! Suspend recall immediately but require persistent disagreement to erase it.
use super::super::super::super::network::checksum;
use super::{Result, State};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Calibration {
    format: String,
    model: String,
    dataset: String,
    patience: u8,
}

#[derive(Clone)]
pub(super) struct Confirm {
    patience: u8,
    site: Option<u8>,
    streak: u8,
}

#[derive(Serialize)]
pub(super) struct Confirmed {
    pub(super) active: bool,
    pub(super) erased: bool,
    pub(super) suspended: bool,
    pub(super) resumed: bool,
    pub(super) selected: [f64; 3],
}

impl Confirm {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/revisit/confirm.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/revisit/confirm.sha256"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/revisit/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str, network_digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid confirmation checksum".into());
        }
        let c: Calibration = serde_json::from_slice(raw)?;
        let valid = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if c.format != "yunxi-confirm/1"
            || !valid(&c.model)
            || c.model != network_digest.trim()
            || !valid(&c.dataset)
            || !(2..=12).contains(&c.patience)
        {
            return Err("invalid confirmation calibration".into());
        }
        Ok(Self {
            patience: c.patience,
            site: None,
            streak: 0,
        })
    }

    pub(super) fn advance(&mut self, site: u8, state: &State, threshold: f64) -> Confirmed {
        if self.site != Some(site) {
            self.site = Some(site);
            self.streak = 0;
        }
        // The immediate-erasure control has its own state. Use the shadow
        // archive here until this policy independently confirms erasure.
        let live = state.old.is_some() && self.streak < self.patience;
        let mut erased = false;
        let mut resumed = false;
        if live {
            if state.weight < threshold {
                self.streak += 1;
                erased = self.streak == self.patience;
            } else {
                resumed = self.streak > 0;
                self.streak = 0;
            }
        }
        let active = live && !erased;
        let suspended = active && self.streak > 0;
        Confirmed {
            active,
            erased,
            suspended,
            resumed,
            selected: if active && !suspended {
                state.soft
            } else {
                state.fresh
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture(patience: u8) -> Value {
        json!({
            "format":"yunxi-confirm/1",
            "model":"ac".repeat(32),
            "dataset":"d5".repeat(32),
            "patience":patience,
        })
    }

    fn decode(value: &Value) -> Result<Confirm> {
        let raw = serde_json::to_vec(value)?;
        Confirm::decode(
            &raw,
            &format!("{}\n", checksum(&raw)),
            value["model"].as_str().unwrap(),
        )
    }

    #[test]
    fn verifies_the_model_binding_and_patience_before_use() {
        let mut spec = fixture(2);
        let raw = serde_json::to_vec(&spec).unwrap();
        let digest = checksum(&raw);
        assert!(Confirm::decode(&raw, "bad", &"ac".repeat(32)).is_err());
        assert!(Confirm::decode(&raw, &digest, &"12".repeat(32)).is_err());
        assert_eq!(decode(&spec).unwrap().patience, 2);
        assert_eq!(decode(&fixture(12)).unwrap().patience, 12);
        assert!(Confirm::load().is_ok());
        for (key, invalid) in [
            ("format", json!("yunxi-confirm/2")),
            ("model", json!("q".repeat(64))),
            ("model", json!("1".repeat(63))),
            ("dataset", json!("!".repeat(64))),
            ("dataset", json!("1".repeat(65))),
            ("patience", json!(1)),
            ("patience", json!(13)),
            ("patience", json!(2.5)),
        ] {
            let mut bad = spec.clone();
            bad[key] = invalid;
            assert!(decode(&bad).is_err(), "{key}");
        }
        spec["extra"] = json!(true);
        assert!(decode(&spec).is_err());
    }

    fn shadow(weight: f64) -> State {
        State {
            x: [0.; 13],
            old: Some([0., 1., 0.]),
            weight,
            active: false,
            erased: false,
            fresh: [1., 0., 0.],
            soft: [1. - weight, weight, 0.],
            selected: [1., 0., 0.],
            fixed: [0.2, 0.8, 0.],
        }
    }

    #[test]
    fn only_consecutive_weak_weights_erase_and_recovery_is_a_single_event() {
        let mut c = decode(&fixture(3)).unwrap();
        for (weight, expected, recall) in [
            (0.9, [true, false, false, false], true),
            (0.45_f64.next_down(), [true, false, true, false], false),
            (0.2, [true, false, true, false], false),
            (0.45, [true, false, false, true], true),
            (0.8, [true, false, false, false], true),
            (0.3, [true, false, true, false], false),
            (0.3, [true, false, true, false], false),
            (0.3, [false, true, false, false], false),
            (0.3, [false, false, false, false], false),
            (0.99, [false, false, false, false], false),
        ] {
            let state = shadow(weight);
            let v = c.advance(1, &state, 0.45);
            assert_eq!([v.active, v.erased, v.suspended, v.resumed], expected);
            assert_eq!(v.selected, if recall { state.soft } else { state.fresh });
        }
    }

    #[test]
    fn no_archive_means_no_suspension_and_streaks_are_local_to_a_visit() {
        let mut c = decode(&fixture(2)).unwrap();
        let first = State {
            old: None,
            ..shadow(0.)
        };
        let v = c.advance(2, &first, 0.25);
        assert!(!v.active && !v.erased && !v.suspended && !v.resumed);
        let weak = shadow(0.2);
        assert!(c.advance(0, &weak, 0.25).suspended);
        let next = c.advance(1, &weak, 0.25);
        assert!(next.suspended && !next.erased);
        assert!(c.advance(1, &weak, 0.25).erased);
        let restored = c.advance(0, &shadow(0.3), 0.25);
        assert!(restored.active && !restored.resumed && !restored.suspended);
    }
}
