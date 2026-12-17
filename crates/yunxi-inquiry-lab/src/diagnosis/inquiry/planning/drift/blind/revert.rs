// SPDX-License-Identifier: GPL-3.0-only
//! Test a proposed class for up to four devices while the original observer keeps running.
use super::super::super::super::network::{Head, checksum};
use super::{Result, gate};
use serde::{Deserialize, Serialize};

type Triple = [f64; 3];

#[derive(Clone, Copy, Serialize)]
pub(super) struct Forecast {
    pub(super) p: Triple,
    pub(super) hold: Triple,
    pub(super) age: usize,
    pub(super) target: usize,
    pub(super) event: &'static str,
    pub(super) gain: f64,
    pub(super) mode: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    net: Box<Head<1>>,
    open: Triple,
    keep: f64,
    pub(super) cutoffs: [f64; 6],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Balance {
    source: String,
    open: Triple,
    keep: f64,
}

fn thresholds(open: Triple, keep: f64) -> bool {
    const OPEN: [f64; 12] = [
        -0.2, -0.15, -0.1, -0.05, 0., 0.05, 0.1, 0.15, 0.2, 0.3, 0.5, 2.,
    ];
    const KEEP: [f64; 7] = [-0.2, -0.1, -0.05, 0., 0.05, 0.1, 0.2];
    open.iter().all(|v| OPEN.contains(v)) && KEEP.contains(&keep)
}

pub(super) struct State(Option<Window>);

struct Window {
    original: usize,
    target: usize,
    age: usize,
    undone: bool,
}

impl Window {
    // Keep the roles fixed when new receipts change either observer's top class.
    fn inputs(&self, mut x: [f64; 32], candidate: Triple) -> [f64; 32] {
        let order = [self.original, self.target, 3 - self.original - self.target];
        x[3..6].copy_from_slice(&candidate);
        x[15] = self.age as f64 / 3.;
        for start in [0, 3, 6, 9, 17, 20, 23, 26, 29] {
            let ranked = order.map(|i| x[start + i]);
            x[start..start + 3].copy_from_slice(&ranked);
        }
        x
    }
}

impl Model {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/revert/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/revert/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid revert checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/pivot/model.sha256"
        ));
        if model.format != "yunxi-revert/1"
            || model.domain != "synthetic"
            || model.source != source.trim()
            || model.dataset.len() != 64
            || !model.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || !model.net.finite()
            || !thresholds(model.open, model.keep)
            || !model.cutoffs.iter().all(|v| v.is_finite())
            || !model.cutoffs.is_sorted()
        {
            return Err("invalid revert model".into());
        }
        Ok(model)
    }

    pub(super) fn balanced() -> Result<Self> {
        Self::load()?.with_balance(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/revert/balance.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/revert/balance.sha256"
            )),
        )
    }

    // Change the calibration objective only. Network weights and the timing
    // experiment's reservation values stay identical in both conditions.
    fn with_balance(mut self, raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid balance checksum".into());
        }
        let plan: Balance = serde_json::from_slice(raw)?;
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/revert/model.sha256"
        ));
        if plan.source != source.trim() || !thresholds(plan.open, plan.keep) {
            return Err("invalid balance calibration".into());
        }
        self.open = plan.open;
        self.keep = plan.keep;
        Ok(self)
    }

    pub(super) fn initial(&self) -> State {
        State(None)
    }

    pub(super) fn predict(&self, state: &mut State, x: &[f64; 32], candidate: Triple) -> Forecast {
        let base = [x[0], x[1], x[2]];
        let current = gate::argmax(base);
        let mut trial = state.0.take().unwrap_or_else(|| Window {
            original: current,
            target: gate::argmax(candidate),
            age: 0,
            undone: false,
        });
        let mut result = Forecast {
            p: base,
            hold: base,
            age: trial.age,
            target: trial.target,
            event: "idle",
            gain: 0.,
            mode: gate::argmax([x[12], x[13], x[14]]),
        };
        if trial.original == trial.target {
            return result;
        }
        [result.gain] = self.net.eval(&trial.inputs(*x, candidate));
        result.event = if trial.age == 0 {
            if result.gain < self.open[result.mode] {
                result.event = "skip";
                return result;
            }
            "open"
        } else if trial.undone {
            "rest"
        } else if current != trial.target && result.gain < self.keep {
            trial.undone = true;
            "undo"
        } else {
            "keep"
        };
        // The paired control holds the same proposal for the entire window.
        // After a reversal use today's untouched base, even if it changed.
        result.hold = gate::prefer(base, trial.target);
        if !trial.undone {
            result.p = result.hold;
        }
        if trial.age < 3 {
            trial.age += 1;
            state.0 = Some(trial);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const A: Triple = [0.2, 0.1, 0.7];
    const B: Triple = [0.7, 0.2, 0.1];
    const C: Triple = [0.1, 0.7, 0.2];

    fn fixture() -> Value {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/pivot/model.sha256"
        ));
        // Read only the latest log likelihood of the original class.
        let mut hidden = [[0.; 32]; 32];
        hidden[5][17] = 1.;
        let mut output = [0.; 32];
        output[5] = 1.;
        json!({
            "format": "yunxi-revert/1", "domain": "synthetic",
            "dataset": "ab".repeat(32), "source": source.trim(),
            "open": [0.1, 0., -0.1], "keep": 0., "cutoffs": [-0.2, 0., 0., 0.1, 0.2, 0.6],
            "net": {
                "hidden": {"weight": hidden, "bias": vec![0.; 32]},
                "output": {"weight": [output], "bias": [0.]}
            }
        })
    }

    fn decode(value: &Value) -> Result<Model> {
        let raw = serde_json::to_vec(value)?;
        Model::decode(&raw, &checksum(&raw))
    }

    fn inputs(base: Triple, mode: usize, latest: Triple) -> [f64; 32] {
        let mut x = [0.; 32];
        x[..3].copy_from_slice(&base);
        x[12 + mode] = 1.;
        x[17..20].copy_from_slice(&latest);
        x
    }

    #[test]
    fn checks_source_model_calibration_and_ordered_cutoffs() {
        let mut m = fixture();
        assert!(Model::decode(&serde_json::to_vec(&m).unwrap(), "wrong").is_err());
        for (key, bad) in [
            ("/format", json!("yunxi-revert/2")),
            ("/domain", json!("live")),
            ("/source", json!("b".repeat(64))),
            ("/dataset", json!("b".repeat(63))),
            ("/dataset", json!("z".repeat(64))),
            ("/open/2", json!(0.25)),
            ("/keep", json!(-0.15)),
            ("/cutoffs/0", json!(0.01)),
            ("/cutoffs/5", json!(0.19)),
            ("/cutoffs", json!(vec![0.; 5])),
            ("/net/output/bias", json!([0., 0.])),
            ("/net/hidden/weight/0", json!([])),
        ] {
            let mut invalid = m.clone();
            *invalid.pointer_mut(key).unwrap() = bad;
            assert!(decode(&invalid).is_err(), "{key}");
        }
        m["open"] = json!([-0.2, 0.15, 2.]);
        m["keep"] = json!(0.2);
        decode(&m).unwrap();
        m["unobserved"] = json!(1);
        assert!(decode(&m).is_err());
    }

    #[test]
    fn balance_changes_only_the_calibrated_thresholds() {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/revert/model.sha256"
        ));
        let plan = json!({"source": source.trim(), "open": [-0.15, 0.5, 2.], "keep": 0.05});
        let replace = |v: &Value| -> Result<Model> {
            let raw = serde_json::to_vec(v)?;
            Model::load()?.with_balance(&raw, &checksum(&raw))
        };
        let original = Model::load().unwrap();
        assert!(
            Model::load()
                .unwrap()
                .with_balance(&serde_json::to_vec(&plan).unwrap(), "bad")
                .is_err()
        );
        for (key, bad) in [
            ("source", json!("a".repeat(64))),
            ("open", json!([-0.15, 0.51, 2.])),
            ("keep", json!(-0.15)),
            ("cutoffs", json!(vec![0.; 6])),
        ] {
            let mut invalid = plan.clone();
            invalid[key] = bad;
            assert!(replace(&invalid).is_err(), "{key}");
        }
        let other = replace(&plan).unwrap();
        assert_eq!((other.open, other.keep), ([-0.15, 0.5, 2.], 0.05));
        let fitted: Balance = serde_json::from_slice(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/revert/balance.json"
        )))
        .unwrap();
        let balanced = Model::balanced().unwrap();
        assert_eq!((balanced.open, balanced.keep), (fitted.open, fitted.keep));
        for model in [other, balanced] {
            assert_eq!(model.cutoffs, original.cutoffs);
            let x = inputs(C, 2, [-1., 1., 1.]);
            assert_eq!(model.net.eval(&x), original.net.eval(&x));
        }
    }

    #[test]
    fn aligns_roles_for_all_receipts_and_updates_age() {
        let x = std::array::from_fn(|i| i as f64);
        let mut w = Window {
            original: 2,
            target: 0,
            age: 1,
            undone: false,
        };
        assert_eq!(
            w.inputs(x, C),
            [
                2.,
                0.,
                1.,
                0.2,
                0.1,
                0.7,
                8.,
                6.,
                7.,
                11.,
                9.,
                10.,
                12.,
                13.,
                14.,
                1. / 3.,
                16.,
                19.,
                17.,
                18.,
                22.,
                20.,
                21.,
                25.,
                23.,
                24.,
                28.,
                26.,
                27.,
                31.,
                29.,
                30.,
            ]
        );
        w.age = 3;
        assert_eq!(w.inputs(x, B)[15], 1.);
    }

    #[test]
    fn gates_only_disagreements_by_current_mode() {
        let m = decode(&fixture()).unwrap();
        let mut state = m.initial();
        let idle = m.predict(&mut state, &inputs(A, 1, [1.; 3]), [0.1, 0.1, 0.8]);
        assert_eq!(
            (idle.event, idle.age, idle.target, idle.mode),
            ("idle", 0, 2, 1)
        );
        assert_eq!((idle.gain, idle.p, idle.hold), (0., A, A));
        let skip = m.predict(&mut state, &inputs(A, 0, [0.; 3]), B);
        assert_eq!(
            (skip.event, skip.age, skip.target, skip.mode),
            ("skip", 0, 0, 0)
        );
        assert_eq!((skip.gain, skip.p, skip.hold), (0., A, A));
        let open = m.predict(&mut state, &inputs(A, 1, [0.; 3]), C);
        assert_eq!(
            (open.event, open.age, open.target, open.mode),
            ("open", 0, 1, 1)
        );
        assert_eq!(
            (open.gain, open.p, open.hold),
            (0., gate::prefer(A, 1), open.p)
        );
        let low = m.predict(&mut m.initial(), &inputs(A, 2, [1., 1., -0.05]), B);
        assert_eq!(low.event, "open");
        assert!((low.gain + 0.05_f64.tanh()).abs() < 1e-12);
    }

    #[test]
    fn reversal_follows_the_live_base_without_reopening() {
        let m = decode(&fixture()).unwrap();
        let mut state = m.initial();
        let open = m.predict(&mut state, &inputs(A, 0, [0., 0., 1.]), B);
        assert_eq!(open.event, "open");
        let cancel = m.predict(&mut state, &inputs(C, 2, [1., 1., -1.]), A);
        assert_eq!(
            (cancel.event, cancel.age, cancel.target, cancel.mode),
            ("undo", 1, 0, 2)
        );
        assert_eq!((cancel.p, cancel.hold), (C, gate::prefer(C, 0)));
        assert!((cancel.gain + 1_f64.tanh()).abs() < 1e-12);
        for (age, base) in [(2, A), (3, C)] {
            let rest = m.predict(&mut state, &inputs(base, 1, [-1., -1., 1.]), B);
            assert_eq!((rest.event, rest.age, rest.target), ("rest", age, 0));
            assert_eq!((rest.p, rest.hold), (base, gate::prefer(base, 0)));
            assert!((rest.gain - 1_f64.tanh()).abs() < 1e-12);
        }
        let next = m.predict(&mut state, &inputs(B, 2, [1., -1., -1.]), C);
        assert_eq!((next.event, next.age, next.target), ("open", 0, 1));
    }

    #[test]
    fn keeps_on_convergence_or_tie_and_can_undo_on_last_tick() {
        let m = decode(&fixture()).unwrap();
        let mut state = m.initial();
        let open = m.predict(&mut state, &inputs(A, 0, [1.; 3]), B);
        assert_eq!(open.event, "open");
        let converged = m.predict(&mut state, &inputs(B, 2, [-1.; 3]), C);
        assert_eq!((converged.event, converged.age), ("keep", 1));
        assert_eq!((converged.p, converged.hold), (B, B));
        let tie = m.predict(&mut state, &inputs(C, 0, [0.; 3]), C);
        assert_eq!((tie.event, tie.age, tie.target), ("keep", 2, 0));
        assert_eq!((tie.p, tie.hold), (gate::prefer(C, 0), tie.p));
        let end = m.predict(&mut state, &inputs(A, 1, [-1.; 3]), B);
        assert_eq!((end.event, end.age, end.target), ("undo", 3, 0));
        assert_eq!((end.p, end.hold), (A, gate::prefer(A, 0)));
        assert!(state.0.is_none());
    }
}
