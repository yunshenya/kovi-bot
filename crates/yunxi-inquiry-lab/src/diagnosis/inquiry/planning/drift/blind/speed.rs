// SPDX-License-Identifier: GPL-3.0-only
//! Forecast before each device. Only a completed device advances the posterior.
use serde::{Deserialize, Serialize};
use std::array::from_fn;

const SHOCK: usize = 6;
const RAMP: usize = 12;
const PURE: usize = 2 + SHOCK;
const ROWS: usize = PURE + RAMP * 2;
type Triple = [f64; 3];
type Mass = [Triple; ROWS];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Speed {
    emission: [[f64; 12]; 3],
    persistent: f64,
    hazard: f64,
    ramp: f64,
    floor: f64,
    fixed: f64,
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Forecast {
    pub(super) p: Triple,
    pub(super) mode: Triple,
    pub(super) rate: f64,
    pub(super) fixed: Triple,
}

pub(super) struct State {
    mass: Mass,
    forecast: Forecast,
}

impl Speed {
    pub(super) fn valid(&self) -> bool {
        self.persistent > 0.
            && self.persistent < 1.
            && [0.06, 0.09, 0.12, 0.15, 0.18].contains(&self.hazard)
            && [0.1, 0.25, 0.4, 0.55, 0.7].contains(&self.ramp)
            && [0.1, 0.35, 0.6, 0.85].contains(&self.floor)
            && [0.4, 0.65, 0.85, 1.].contains(&self.fixed)
            && self.emission.iter().all(|row| {
                row.iter().all(|v| *v > 0. && *v < 1.)
                    && (row.iter().sum::<f64>() - 1.).abs() < 1e-10
            })
    }

    pub(super) fn initial(&self) -> State {
        let mut mass = [[0.; 3]; ROWS];
        // Rows 0 and 1 represent a persistent and a mobile regime.
        mass[0] = [self.persistent / 3.; 3];
        mass[1] = [(1. - self.persistent) / 3.; 3];
        let prior = [1. / 3.; 3];
        State {
            forecast: self.readout(&mass, prior, prior),
            mass,
        }
    }

    pub(super) fn predict(&self, state: &State) -> Forecast {
        state.forecast
    }

    fn readout(&self, mass: &Mass, p: Triple, fixed: Triple) -> Forecast {
        let sum = |rows: &[Triple]| rows.iter().map(|r| r.iter().sum::<f64>()).sum::<f64>();
        let mode = [sum(&mass[..2]), sum(&mass[2..PURE]), sum(&mass[PURE..])];
        let mut raw = from_fn::<_, 3, _>(|k| mass[..PURE].iter().map(|v| v[k]).sum::<f64>());
        for (i, row) in mass[PURE..].iter().enumerate() {
            let f = (i % RAMP) as f64 / RAMP as f64;
            let offset = 1 + i / RAMP;
            for (j, out) in raw.iter_mut().enumerate() {
                *out += (1. - f) * row[j] + f * row[(j + 3 - offset) % 3];
            }
        }
        let rate = 1.
            - (1. - self.floor)
                * (mode[0] + 0.5 * mode[2])
                * raw.iter().map(|v| v * v).sum::<f64>();
        let blend = |old: Triple, r: f64| from_fn(|k| old[k] + (raw[k] - old[k]) * r);
        Forecast {
            p: blend(p, rate),
            mode,
            rate,
            fixed: blend(fixed, self.fixed),
        }
    }

    pub(super) fn advance(&self, state: &mut State, symbol: usize) {
        let obs = self.emission.map(|row| row[symbol]);
        let w = &mut state.mass;
        for row in &mut w[..PURE] {
            for (v, factor) in row.iter_mut().zip(obs) {
                *v *= factor;
            }
        }
        // The two banks of ramp ages cover each directed regime pair.
        for (i, row) in w[PURE..].iter_mut().enumerate() {
            let f = (i % RAMP) as f64 / RAMP as f64;
            let offset = 1 + i / RAMP;
            for (j, v) in row.iter_mut().enumerate() {
                *v *= (1. - f) * obs[j] + f * obs[(j + offset) % 3];
            }
        }
        let total = w.iter().map(|r| r.iter().sum::<f64>()).sum::<f64>();
        for v in w.iter_mut().flatten() {
            *v /= total;
        }
        let stationary = w[0];
        let mobile = w[1];
        let moves = mobile.map(|v| v * self.hazard / 2.);
        for k in 0..3 {
            w[0][k] = stationary[k] * 0.999 + mobile[k] * 0.001 / 3.;
            w[1][k] = mobile[k] * (1. - 0.001 / 3.) + stationary[k] * 0.001 - 2. * moves[k]
                + w[PURE - 1][k]
                + w[PURE + RAMP - 1][(k + 2) % 3]
                + w[ROWS - 1][(k + 1) % 3];
        }
        w[2..PURE].rotate_right(1);
        w[2] = from_fn(|k| (moves[(k + 2) % 3] + moves[(k + 1) % 3]) * (1. - self.ramp));
        for bank in w[PURE..].chunks_exact_mut(RAMP) {
            bank.rotate_right(1);
            bank[0] = moves.map(|v| v * self.ramp);
        }
        state.forecast = self.readout(w, state.forecast.p, state.forecast.fixed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> Speed {
        Speed {
            emission: from_fn(|j| from_fn(|i| if i == j { 0.45 } else { 0.05 })),
            persistent: 0.3,
            hazard: 0.15,
            ramp: 0.55,
            floor: 0.35,
            fixed: 0.65,
        }
    }

    #[test]
    fn only_fitted_rates_and_normalized_emissions_are_accepted() {
        assert!(model().valid());
        for persistent in [0., 1., f64::NAN] {
            assert!(
                !Speed {
                    persistent,
                    ..model()
                }
                .valid()
            );
        }
        assert!(
            !Speed {
                hazard: 0.13,
                ..model()
            }
            .valid()
        );
        assert!(
            !Speed {
                ramp: 0.59,
                ..model()
            }
            .valid()
        );
        assert!(
            !Speed {
                floor: 0.45,
                ..model()
            }
            .valid()
        );
        assert!(
            !Speed {
                fixed: 0.95,
                ..model()
            }
            .valid()
        );
        let mut m = model();
        m.emission[1][0] = 0.;
        m.emission[1][1] += 0.05;
        assert!(!m.valid());
        m.emission[1][0] = 0.05;
        assert!(!m.valid());
    }

    #[test]
    fn forecast_matches_dense_transition_matrix() {
        // Independent 96-state transition matrix in test_tempo_filter.py.
        let symbols = [
            0, 0, 3, 5, 0, 1, 6, 2, 2, 2, 8, 10, 7, 4, 1, 11, 1, 1, 1, 9, 0, 2, 2, 1,
        ];
        let m = model();
        let mut s = m.initial();
        let check = |a: Triple, b: Triple| {
            for (x, y) in a.into_iter().zip(b) {
                assert!((x - y).abs() < 1e-12);
            }
        };
        check(m.predict(&s).mode, [1., 0., 0.]);
        check(m.predict(&s).p, [1. / 3.; 3]);
        for symbol in symbols {
            m.advance(&mut s, symbol);
            let f = m.predict(&s);
            for a in [f.mode, f.p, f.fixed] {
                assert!((a.iter().sum::<f64>() - 1.).abs() < 1e-12);
            }
        }
        let f = m.predict(&s);
        check(
            f.p,
            [0.06080200870079136, 0.4782060277676685, 0.4609919635315402],
        );
        check(
            f.mode,
            [0.2915463766108256, 0.3245323957953807, 0.3839212275937938],
        );
        check(
            f.fixed,
            [0.07497818396324396, 0.4542334124644221, 0.4707884035723341],
        );
        assert!((f.rate - 0.8579812312365348).abs() < 1e-12);
    }
}
