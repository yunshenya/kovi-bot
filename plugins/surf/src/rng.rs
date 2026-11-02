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

/// SplitMix64 source for the live runtime (non-cryptographic, like
/// `Math.random()`). Tests use [`SeqRng`] instead.
#[derive(Clone, Debug)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> SplitMix64 {
        SplitMix64(seed)
    }
}

impl Rng for SplitMix64 {
    fn random(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        (z >> 11) as f64 / (1u64 << 53) as f64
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

    #[test]
    fn splitmix_in_unit_interval() {
        let mut r = SplitMix64::new(42);
        for _ in 0..1000 {
            let v = r.random();
            assert!((0.0..1.0).contains(&v));
        }
    }
}
