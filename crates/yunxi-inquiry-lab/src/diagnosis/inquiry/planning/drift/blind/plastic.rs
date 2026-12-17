// SPDX-License-Identifier: GPL-3.0-only
//! Posterior mass for persistent and mobile regimes, before the next receipt.
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plastic {
    emission: [[f64; 4]; 3],
    persistent: f64,
    dwell: usize,
    hazard: f64,
}

pub(super) struct State(Vec<[f64; 3]>);

impl Plastic {
    pub(super) fn valid(&self) -> bool {
        let probability = |v: f64| v > 0. && v < 1.;
        probability(self.persistent)
            && matches!(self.dwell, 3 | 6 | 9)
            && [0.07, 0.10, 0.13, 0.16, 0.19].contains(&self.hazard)
            && self.emission.iter().all(|row| {
                row.iter().copied().all(probability) && (row.iter().sum::<f64>() - 1.).abs() < 1e-10
            })
    }

    pub(super) fn initial(&self) -> State {
        let mut rows = vec![[0.; 3]; self.dwell + 2];
        rows[0] = [self.persistent / 3.; 3];
        rows[1] = [(1. - self.persistent) / 3.; 3];
        State(rows)
    }

    pub(super) fn predict(&self, state: &State) -> [f64; 3] {
        std::array::from_fn(|k| state.0.iter().map(|row| row[k]).sum())
    }

    pub(super) fn advance(&self, state: &mut State, symbol: usize) {
        let rows = &mut state.0;
        for row in rows.iter_mut() {
            for (v, distribution) in row.iter_mut().zip(&self.emission) {
                *v *= distribution[symbol];
            }
        }
        let total = rows.iter().map(|row| row.iter().sum::<f64>()).sum::<f64>();
        for v in rows.iter_mut().flatten() {
            *v /= total;
        }

        // Row 0 is persistent. Row 1 may change now. Rows 2.. are
        // alternative recent changes with a remaining minimum dwell time.
        let steady = rows[0];
        let mobile = rows[1];
        let moves = mobile.map(|v| v * self.hazard);
        for k in 0..3 {
            let out = steady[k] * 0.001;
            let back = mobile[k] * 0.001 / 3.;
            rows[0][k] = steady[k] - out + back;
            rows[1][k] = mobile[k] + out - back - moves[k] + rows[2][k];
        }
        rows[2..].rotate_left(1);
        rows[self.dwell + 1] =
            std::array::from_fn(|k| (moves[(k + 1) % 3] + moves[(k + 2) % 3]) / 2.);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(dwell: usize) -> Plastic {
        Plastic {
            emission: [
                [0.7, 0.1, 0.1, 0.1],
                [0.1, 0.6, 0.2, 0.1],
                [0.1, 0.2, 0.1, 0.6],
            ],
            persistent: 0.4,
            dwell,
            hazard: 0.13,
        }
    }

    #[test]
    fn only_fitted_dwell_rates_and_normalized_emissions_are_accepted() {
        for hazard in [0.07, 0.10, 0.13, 0.16, 0.19] {
            assert!(
                Plastic {
                    hazard,
                    ..fixture(3)
                }
                .valid()
            );
        }
        for dwell in [0, 1, 4, 8, 10, usize::MAX] {
            assert!(!fixture(dwell).valid());
        }
        for v in [0., 0.11, 1., f64::NAN, f64::INFINITY] {
            assert!(
                !Plastic {
                    hazard: v,
                    ..fixture(6)
                }
                .valid()
            );
        }
        for v in [0., 1., f64::NAN, f64::INFINITY] {
            assert!(
                !Plastic {
                    persistent: v,
                    ..fixture(9)
                }
                .valid()
            );
        }
        for row in [[0.2; 4], [0., 0.2, 0.1, 0.7], [0.2, 0.3, 0.5, f64::NAN]] {
            let mut m = fixture(9);
            m.emission[2] = row;
            assert!(!m.valid());
        }
    }

    #[test]
    fn duration_posterior_matches_full_transition_matrix() {
        // Independent dense-state propagation over (remaining dwell, regime).
        for (dwell, expected) in [
            (
                3,
                [0.072281076043862, 0.07281822701195576, 0.8549006969441826],
            ),
            (
                6,
                [
                    0.013480766838145804,
                    0.01389402893153878,
                    0.9726252042303155,
                ],
            ),
            (
                9,
                [
                    0.008000135136536867,
                    0.00991827231519337,
                    0.9820815925482697,
                ],
            ),
        ] {
            let m = fixture(dwell);
            assert!(m.valid());
            let mut s = m.initial();
            assert_eq!(m.predict(&s), [1. / 3.; 3]);
            for item in [0, 3, 1, 1, 2, 2, 1, 1, 0, 2, 3, 3, 3, 3, 3] {
                m.advance(&mut s, item);
                let p = m.predict(&s);
                assert!((p.iter().sum::<f64>() - 1.).abs() < 1e-13);
                assert!(p.into_iter().all(|x| x > 0.));
            }
            for (a, b) in m.predict(&s).into_iter().zip(expected) {
                assert!((a - b).abs() < 1e-13);
            }
        }
    }
}
