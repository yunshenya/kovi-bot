// SPDX-License-Identifier: GPL-3.0-only
//! Forecast a change from strictly earlier receipts at three time scales.
use super::super::super::super::network::Head;
use super::speed::Forecast;
use serde::Deserialize;
use std::array::from_fn;

const BANDS: [f64; 3] = [0.3, 0.085, 0.025];
const PRIOR: [f64; 3] = [1. / 3.; 3];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lead {
    net: Box<Head<7>>,
    jump: f64,
    ramp: f64,
    shift: f64,
    fixed: f64,
}

pub(super) struct State {
    averages: [[f64; 8]; 3],
    mismatch: bool,
    p: [f64; 3],
    fixed: [f64; 3],
}

fn current(tempo: Forecast, mismatch: bool) -> [f64; 8] {
    // The frozen tempo control has rate 1, giving the unblended posterior.
    let [a, b, c] = tempo.fixed;
    let [s, j, r] = tempo.mode;
    [a, b, c, s, j, r, a * a + b * b + c * c, f64::from(mismatch)]
}

fn softmax(v: [f64; 3]) -> [f64; 3] {
    let peak = v.into_iter().fold(f64::NEG_INFINITY, f64::max);
    let weights = v.map(|x| (x - peak).exp());
    let total = weights.iter().sum::<f64>();
    weights.map(|x| x / total)
}

impl Lead {
    pub(super) fn valid(&self) -> bool {
        self.net.finite()
            && [-0.6, -0.3, 0., 0.3].contains(&self.jump)
            && [-1., -0.75, -0.5, -0.25, 0., 0.125, 0.25, 0.375, 0.5].contains(&self.ramp)
            && [-3., -2., -1., -0.5, 0., 0.5, 1., 2.].contains(&self.shift)
            && [0.4, 0.6, 0.75, 0.85, 0.9, 0.95, 1.].contains(&self.fixed)
    }

    pub(super) fn initial(&self) -> State {
        let u = 1. / 3.;
        State {
            averages: [[u, u, u, 1., 0., 0., u, 0.]; 3],
            mismatch: false,
            p: PRIOR,
            fixed: PRIOR,
        }
    }

    pub(super) fn predict(&self, state: &State, tempo: Forecast) -> Forecast {
        let mut x = [0.; 32];
        x[..8].copy_from_slice(&current(tempo, state.mismatch));
        x[8..].copy_from_slice(state.averages.as_flattened());
        let y = self.net.eval(&x);
        let mode = softmax([y[0], y[1] + self.jump, y[2] + self.ramp]);
        let q = softmax(from_fn(|i| x[i].ln() + y[i + 3]));
        let rate = 0.05 + 0.95 * (1. + ((y[6] + self.shift) / 2.).tanh()) / 2.;
        let blend = |old: [f64; 3], r: f64| from_fn(|i| old[i] + r * (q[i] - old[i]));
        Forecast {
            p: blend(state.p, rate),
            mode,
            rate,
            fixed: blend(state.fixed, self.fixed),
        }
    }

    pub(super) fn advance(&self, state: &mut State, tempo: Forecast, symbol: usize) {
        assert!(symbol < 12, "bad lead receipt");
        let forecast = self.predict(state, tempo);
        let x = current(tempo, state.mismatch);
        for (avg, a) in state.averages.iter_mut().zip(BANDS) {
            for (u, v) in avg.iter_mut().zip(x) {
                *u += a * (v - *u);
            }
        }
        state.mismatch = symbol == 1 || symbol >= 7;
        state.p = forecast.p;
        state.fixed = forecast.fixed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Lead {
        let identity: [[f64; 32]; 32] = from_fn(|i| from_fn(|j| f64::from(i == j)));
        let weights: [[f64; 32]; 7] =
            from_fn(|i| from_fn(|j| (f64::from(((i * 11 + j * 3) % 17) as u8) - 8.) / 13.));
        serde_json::from_value(json!({
            "net": {
                "hidden": {"weight":identity,"bias":vec![0.;32]},
                "output": {"weight":weights,"bias":vec![0.;7]}
            },
            "jump":0.3, "ramp":-0.25,"shift":-0.5,"fixed":0.6
        }))
        .unwrap()
    }

    #[test]
    fn rejects_unfitted_mode_and_gain_settings() {
        let mut m = fixture();
        assert!(m.valid());
        for i in 0..4 {
            let v = match i {
                0 => &mut m.jump,
                1 => &mut m.ramp,
                2 => &mut m.shift,
                _ => &mut m.fixed,
            };
            *v = 0.33;
            assert!(!m.valid());
            m = fixture();
        }
    }

    #[test]
    fn history_and_rates_match_explicit_exponential_weights() {
        let m = fixture();
        let mut state = m.initial();
        let step = |fixed, mode| Forecast {
            p: PRIOR,
            fixed,
            mode,
            rate: 1.,
        };
        for (s, modes, symbol) in [
            (PRIOR, [1., 0., 0.], 1),
            ([0.7, 0.2, 0.1], [0.5, 0.2, 0.3], 6),
            ([0.4, 0.2, 0.4], [0.2, 0.1, 0.7], 7),
            ([0.15, 0.5, 0.35], [0.25, 0.6, 0.15], 0),
        ] {
            m.advance(&mut state, step(s, modes), symbol);
        }
        // Reference from a dense weighted sum of lagged inputs in test_lead_filter.py.
        let x = step([0.1, 0.25, 0.65], [0.12, 0.8, 0.08]);
        let f = m.predict(&state, x);
        let check = |v: [f64; 3], w: [f64; 3]| {
            for (a, b) in v.into_iter().zip(w) {
                assert!((a - b).abs() < 1e-12);
            }
        };
        check(
            f.p,
            [0.2863368676760732, 0.3628229532377147, 0.3508401790862122],
        );
        check(
            f.fixed,
            [0.17559149517639705, 0.3930858992801968, 0.4313226055434062],
        );
        check(
            f.mode,
            [
                0.46494309124537087,
                0.29337679678770295,
                0.24168011196692626,
            ],
        );
        assert!((f.rate - 0.42048009662506813).abs() < 1e-12);
    }
}
