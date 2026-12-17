// SPDX-License-Identifier: GPL-3.0-only
//! The observation callback is the only way to acquire new evidence.
use super::{Context, Evidence, network::Network};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Scores {
    gain: [f64; 3],
    posterior: [f64; 15],
    blind: [f64; 3],
}

impl Scores {
    pub(super) fn compute(net: &Network, x: &[f64; 32]) -> Self {
        let (gain, posterior) = net.infer(x);
        Self {
            gain,
            posterior,
            blind: net.blind(x),
        }
    }
}

#[derive(Default, Serialize)]
pub(super) struct Decision {
    pub(super) path: Vec<u8>,
    pub(super) evidence: Evidence,
    pub(super) cause: Option<u8>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Adaptive,
    Blind,
    Frozen,
}

pub(super) fn choose(
    net: &Network,
    context: &Context,
    prices: [u16; 3],
    mode: Mode,
    mut read: impl FnMut(usize) -> u8,
) -> Decision {
    let mut d = Decision::default();
    let mut mask = 0u8;
    let mut initial = None;
    loop {
        let x = context.features(d.evidence);
        let (gain, posterior) = net.infer(&x);
        let values = match mode {
            Mode::Adaptive => gain,
            Mode::Blind => net.blind(&x),
            Mode::Frozen => *initial.get_or_insert(gain),
        };
        let Some(i) = net.decide(values, prices, mask) else {
            // Stopping never forces a diagnosis. No guessed cause is written
            // into the belief state that will execute the next five actions.
            d.cause = net.cause(posterior);
            return d;
        };
        let j = usize::from(i);
        assert!(d.evidence[j].is_none() && d.path.len() < 2);
        d.path.push(i);
        mask |= 1 << i;
        d.evidence[j] = Some(read(j));
    }
}
