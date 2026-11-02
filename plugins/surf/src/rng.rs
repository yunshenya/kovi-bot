// SPDX-License-Identifier: GPL-3.0-only
//! Injectable `Math.random()`. surfcore draws randomness inline; the port takes
//! it as a parameter so behaviour is reproducible in tests (virtual clock +
//! fixed RNG in the parity harness).

/// Source of uniform `[0, 1)` draws, like `Math.random()`.
pub trait Rng {
    fn random(&mut self) -> f64;
}

/// Replays a fixed sequence. Panics when exhausted so that an unexpected
/// extra draw is a test failure rather than silent divergence.
#[derive(Clone, Debug, Default)]
pub struct SeqRng {
    values: Vec<f64>,
    pos: usize,
}

impl SeqRng {
    pub fn new(values: Vec<f64>) -> SeqRng {
        SeqRng { values, pos: 0 }
    }

    /// Number of draws consumed so far.
    pub fn consumed(&self) -> usize {
        self.pos
    }
}

impl Rng for SeqRng {
    fn random(&mut self) -> f64 {
        let v = *self.values.get(self.pos).expect("RNG sequence exhausted");
        self.pos += 1;
        v
    }
}

/// `Math.floor(min + Math.random() * (max - min + 1))` with min/max swapped
/// when reversed. surfcore `src/bridge.js:9931`.
pub fn rand_int(rng: &mut dyn Rng, min: f64, max: f64) -> f64 {
    let (min, max) = if min > max { (max, min) } else { (min, max) };
    (min + rng.random() * (max - min + 1.0)).floor()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rand_int_swaps_bounds() {
        let mut r = SeqRng::new(vec![0.0, 0.999_999]);
        assert_eq!(rand_int(&mut r, 5.0, 1.0), 1.0);
        assert_eq!(rand_int(&mut r, 1.0, 5.0), 5.0);
    }
}
