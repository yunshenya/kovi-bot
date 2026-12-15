// SPDX-License-Identifier: GPL-3.0-only
//! A single diagnostic decision between two stretches of ordinary operation.
//! Pre-draw all disturbances so interventions cannot resample a hard world.

use super::{
    Draw,
    adaptation::{Outcome, SENSE_QUALITY, Signal},
    partition,
};

pub const PAST: usize = 6;
pub const FUTURE: usize = 4;
const STEPS: usize = PAST + 1 + FUTURE;
const LAMPS: [u8; 4] = [0, 1, 2, 3];

struct Frame {
    target: u8,
    raw: Signal,
    stuck: Option<u8>,
    secondary: u8,
    reread: u8,
}

pub struct World {
    gap: usize,
    family: &'static str,
    original: [u8; 4],
    current: [u8; 4],
    frames: [Frame; STEPS],
    repeats: [u8; 2],
}

fn other(rng: &mut Draw, value: u8) -> u8 {
    (value + 1 + rng.index(3) as u8) % 4
}

fn reading(rng: &mut Draw, target: u8, quality: f64) -> u8 {
    if rng.chance(quality) {
        target
    } else {
        other(rng, target)
    }
}

fn permutation(rng: &mut Draw) -> [u8; 4] {
    let mut values = LAMPS;
    for i in (1..values.len()).rev() {
        values.swap(i, rng.index(i + 1));
    }
    values
}

impl World {
    pub fn new(id: u64, shift: bool) -> Self {
        let mut seeds = Draw(id ^ 0x43db_86f1_e26e_3ac5);
        let mut targets = Draw(seeds.next());
        let mut primary = Draw(seeds.next());
        let mut secondary = Draw(seeds.next());
        let mut device = Draw(seeds.next());
        let mut fault = Draw(seeds.next());
        let mut extra = Draw(seeds.next());
        let family = if shift {
            ["intermittent", "cycle", "combined"][fault.index(3)]
        } else {
            match fault.index(20) {
                0..=7 => "normal",
                8..=12 => "jam",
                13..=17 => "swap",
                _ => "both",
            }
        };
        let jam = matches!(family, "jam" | "both" | "intermittent" | "combined");
        let original = permutation(&mut device);
        let mut current = original;
        let [a, b, c, _] = permutation(&mut device).map(usize::from);
        match family {
            "swap" | "both" => current.swap(a, b),
            "cycle" | "combined" => {
                current.swap(a, b);
                current.swap(b, c);
            }
            _ => {}
        }

        let mut target = targets.index(4) as u8;
        let prior_change = targets.chance(0.5).then(|| 1 + targets.index(PAST - 1));
        let last = PAST + 2 + fault.index(3);
        // A held reading does not track the changing target. A later target
        // can therefore coincide with the stuck value by chance.
        let gap = PAST + 1 + fault.index(last - PAST);
        let mut held = None;
        let frames = std::array::from_fn(|t| {
            let change = match t.cmp(&PAST) {
                std::cmp::Ordering::Less => prior_change == Some(t),
                std::cmp::Ordering::Equal => targets.chance(0.4),
                std::cmp::Ordering::Greater => targets.chance(if shift { 0.5 } else { 0.3 }),
            };
            if change {
                target = other(&mut targets, target);
            }
            let quality = [0.65, 0.9][primary.index(2)];
            let raw = Signal {
                value: reading(&mut primary, target, quality),
                quality,
            };
            if t == PAST && jam {
                held = Some(other(&mut fault, target));
            }
            let stuck = held.filter(|_| t <= last && !(shift && t == gap));
            Frame {
                target,
                raw,
                stuck,
                secondary: reading(&mut secondary, target, SENSE_QUALITY),
                reread: reading(&mut extra, target, quality),
            }
        });
        let incident = &frames[PAST];
        let repeats = std::array::from_fn(|_| {
            let value = reading(&mut primary, incident.target, incident.raw.quality);
            match incident.stuck {
                Some(stuck) if !shift || fault.chance(0.5) => stuck,
                _ => value,
            }
        });
        Self {
            gap: if seeds.chance(0.35) { 12 } else { 0 },
            family,
            original,
            current,
            frames,
            repeats,
        }
    }

    /// Training augmentation only. Keep every draw of the ordinary world
    /// except the installed mapping in half of the two-way swap cases.
    pub fn diverse(id: u64) -> Self {
        let mut world = Self::new(id, false);
        let family = match world.family {
            "swap" => "ring",
            "both" => "ring_jam",
            _ => return world,
        };
        let mut rng = Draw(id ^ 0x7a4c_50db_0971_13ef);
        if rng.chance(0.5) {
            world.family = family;
            world.current = world.original;
            // Sattolo's algorithm draws one of the six four-cycles.
            // Excluding i from the draw rules out fixed points and disjoint swaps.
            for i in (1..world.current.len()).rev() {
                world.current.swap(i, rng.index(i));
            }
        }
        world
    }

    /// Training only. Let some faults clear temporarily after the first
    /// reading, without changing any targets or the device mapping.
    pub fn practice(id: u64) -> Self {
        let mut world = Self::diverse(id);
        let family = match world.family {
            "jam" => "fading",
            "both" => "fading_swap",
            "ring_jam" => "fading_ring",
            _ => return world,
        };
        let mut recovery = Draw(id ^ 0xc13d_7840_95a2_ef67);
        if !recovery.chance(0.5) {
            return world;
        }
        world.family = family;
        // Noise draws must not advance the recovery schedule.
        let mut primary = Draw(recovery.next());
        let incident = &world.frames[PAST];
        for value in &mut world.repeats {
            if recovery.chance(0.75) {
                *value = reading(&mut primary, incident.target, incident.raw.quality);
            }
        }
        for frame in &mut world.frames[PAST + 1..] {
            if frame.stuck.is_some() && recovery.chance(0.75) {
                frame.stuck = None;
            }
        }
        world
    }

    /// A stream shares a changing fault distribution across fresh devices.
    /// Only the recorder gets the phase and identifier. Draw the schedule once
    /// per stream, independently of all device measurements and outcomes.
    pub fn sequence(seed: u32, stream: u32, tick: u32, held: bool) -> (u64, &'static str, Self) {
        assert!(stream < 1_000 && tick < 96);
        let namespace = u64::from(seed) << 32;
        let mut clock = Draw((namespace | u64::from(stream)) ^ 0xae13_9bfe_14a7_2f05);
        let start = 21 + clock.index(10) as u32;
        let end = 62 + clock.index(12) as u32;
        let phase = match stream % 4 {
            0 => "steady",
            _ if tick < start => "stable",
            _ if tick >= end => "return",
            1 => "sensor",
            2 => "mapping",
            _ => "mixed",
        };

        let base = namespace | (u64::from(stream * 96 + tick) << 14) | (u64::from(held) << 13);
        let (id, world) = Self::sample_device(base, phase, held);
        (id, phase, world)
    }

    /// Six visits to three sites. The policy sees the site and ordinary
    /// device feedback. Only scoring uses the visit type, regimes and mix.
    pub fn revisit(
        seed: u32,
        stream: u32,
        tick: u32,
        held: bool,
    ) -> (u64, u8, &'static str, u8, u8, f64, Self) {
        const ROUTE: [usize; 6] = [0, 1, 2, 0, 1, 0];
        fn order(mut rng: Draw) -> [u8; 3] {
            let mut group = [0, 1, 2];
            group.swap(2, rng.index(3));
            group.swap(1, rng.index(2));
            group
        }

        assert!(stream < 1_000 && tick < 180);
        let namespace = u64::from(seed) << 32;
        let key = namespace | u64::from(stream);
        let mut clock = Draw(key ^ 0x19b7_9298_e1f4_5fb1);
        let mut starts = [0; 6];
        for (i, t) in starts.iter_mut().enumerate().skip(1) {
            *t = 30 * i as u32 - 4 + clock.index(9) as u32;
        }
        let visit = starts.partition_point(|&t| t <= tick) - 1;
        let sites = order(Draw(key ^ 0x6faa_740f_5a7e_ebc1));
        let mut end = order(Draw(key ^ 0xd02a_8418_fa63_8b17));
        let mut changes = Draw(key ^ 0x7208_46cb_3d58_1771);
        let mut from = end[ROUTE[visit]];
        let mut phase = "first";
        // Reconstruct earlier endpoints in order. The last visit to A must
        // start at the fourth visit's endpoint even after intervening B.
        for (i, &place) in ROUTE.iter().enumerate().take(visit + 1).skip(3) {
            phase = match (stream % 4, i) {
                (1, _) | (3, 4) => "replace",
                (2, _) | (3, 3) => "gradual",
                _ => "repeat",
            };
            from = end[place];
            if phase != "repeat" {
                end[place] = (from + 1 + changes.index(2) as u8) % 3;
            }
        }
        let to = end[ROUTE[visit]];
        let mix = if phase == "gradual" {
            let last = if held { 19 } else { 15 };
            f64::from((tick - starts[visit]).min(last)) / f64::from(last)
        } else {
            1.
        };
        let (id, world) = Self::sample_regime(seed, stream * 180 + tick, held, from, to, mix);
        (id, sites[ROUTE[visit]], phase, from, to, mix, world)
    }

    /// Unannounced changes on a continuous stream. Only the recorder sees
    /// the identifier, previous regime, destination and mixture probability.
    pub fn hidden(seed: u32, stream: u32, tick: u32, held: bool) -> (u64, u8, u8, f64, Self) {
        assert!(stream < 1_000 && tick < 180);
        let kind = stream % 4;
        let (shortest, longest) = match (kind, held) {
            (0, _) => (180, 180),
            (1, true) => (15, 32),
            (2, true) => (8, 18),
            (2, false) => (11, 21),
            (3, true) => (18, 34),
            _ => (22, 38),
        };
        // Separate clocks and destinations from device draws. Reconstruct
        // the prefix so random access gives the same result as streaming.
        let key = (u64::from(seed) << 32) | u64::from(stream);
        let mut clock = Draw(key ^ 0xf32b_2427_0899_7ac5);
        let mut rules = Draw(key ^ 0x162f_56a2_8deb_7fab);
        let mut to = rules.index(3) as u8;
        let mut from = to;
        let mut elapsed = tick;
        let mut gradual = false;
        loop {
            let length = shortest + clock.index(longest - shortest + 1);
            if elapsed < length as u32 {
                break;
            }
            elapsed -= length as u32;
            from = to;
            to = (from + 1 + rules.index(2) as u8) % 3;
            gradual = kind == 3 && !gradual;
        }
        let mix = if gradual {
            let last = if held { 15 } else { 11 };
            f64::from(elapsed.min(last)) / f64::from(last)
        } else {
            1.
        };
        let (id, world) = Self::sample_regime(seed, stream * 180 + tick, held, from, to, mix);
        (id, from, to, mix, world)
    }

    fn sample_regime(seed: u32, event: u32, held: bool, from: u8, to: u8, mix: f64) -> (u64, Self) {
        let base = (u64::from(seed) << 32) | (u64::from(event) << 14) | (u64::from(held) << 13);
        let regime = if Draw(base ^ 0xedb4_af94_3d23_c296).chance(mix) {
            to
        } else {
            from
        };
        let kind = ["stable", "sensor", "mapping"][usize::from(regime)];
        Self::sample_device(base, kind, held)
    }

    // Reserve disjoint candidate IDs for each event and each split.
    // Rejection depends on the sampled family, never on a policy result.
    fn sample_device(base: u64, phase: &str, held: bool) -> (u64, Self) {
        let draw = Draw(base ^ 0xdacc_47f2_a2fa_f8c9).index(100);
        let wanted = match phase {
            "mixed" if held => return (base, Self::new(base, true)),
            "mixed" => None,
            "mapping" if held => Some(if draw < 70 { "cycle" } else { "combined" }),
            "mapping" => Some(match draw {
                0..=49 => "ring",
                50..=79 => "ring_jam",
                _ => "swap",
            }),
            "sensor" => Some(match draw {
                0..=84 => "jam",
                85..=94 => "normal",
                _ => "both",
            }),
            _ => Some(match draw {
                0..=83 => "normal",
                84..=91 => "jam",
                _ => "swap",
            }),
        };
        for id in base..base + 8192 {
            let world = match phase {
                "mapping" | "mixed" if !held => Self::practice(id),
                _ => Self::new(id, phase == "mapping"),
            };
            let keep = match wanted {
                Some(family) => world.family == family,
                None => matches!(
                    world.family,
                    "ring" | "fading" | "fading_ring" | "fading_swap"
                ),
            };
            if keep {
                return (id, world);
            }
        }
        panic!("exhausted candidate device IDs for {phase}");
    }

    /// Evaluation stratum only. Attribution is scored by replaying actions.
    pub fn family(&self) -> &'static str {
        self.family
    }

    /// Additional ticks with no observation between warm-up and the incident.
    pub fn gap(&self) -> usize {
        self.gap
    }

    pub fn original(&self) -> [u8; 4] {
        self.original
    }

    /// Intervention bits are local to the incident. Bit 1 repairs the raw
    /// measurement, while bit 2 removes only the overriding sensor fault.
    pub fn observe(&self, t: usize, repair: u8) -> Signal {
        let frame = &self.frames[t];
        let mut signal = frame.raw;
        if t == PAST && repair & 1 != 0 {
            signal.value = frame.target;
        }
        if let Some(stuck) = frame.stuck
            && !(t == PAST && repair & 2 != 0)
        {
            signal.value = stuck;
        }
        signal
    }

    /// Bit 4 restores only the wiring for this execution. The policy owns bit 8.
    pub fn execute(&self, t: usize, action: u8, repair: u8) -> Outcome {
        let relay = if t == PAST && repair & 4 != 0 {
            self.original[usize::from(action)]
        } else {
            self.test(t, action)
        };
        Outcome {
            relay,
            passed: relay == self.frames[t].target,
        }
    }

    pub fn repeats(&self) -> [u8; 2] {
        self.repeats
    }

    pub fn reread(&self, t: usize) -> u8 {
        if t == PAST {
            return self.repeats[0];
        }
        let f = &self.frames[t];
        f.stuck.unwrap_or(f.reread)
    }

    pub fn secondary(&self, t: usize) -> u8 {
        self.frames[t].secondary
    }

    pub fn test(&self, t: usize, action: u8) -> u8 {
        self.wiring(t)[usize::from(action)]
    }

    fn wiring(&self, t: usize) -> [u8; 4] {
        if t < PAST {
            self.original
        } else {
            self.current
        }
    }

    /// For the scorer only, never included in sensor readings.
    pub fn truth(&self, t: usize) -> (u8, [u8; 4]) {
        (self.frames[t].target, self.wiring(t))
    }
}

pub fn trials(
    seed: u32,
    blocks: u32,
    held_out: bool,
) -> impl Iterator<Item = (u64, &'static str, World)> {
    (0..23 * u64::from(blocks))
        .filter(move |i| matches!(partition(*i), "test" | "shift") == held_out)
        .map(move |i| {
            let id = (u64::from(seed) << 32) | i;
            let split = partition(i);
            (id, split, World::new(id, split == "shift"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn near(hit: u32, total: u32, rate: f64) {
        assert!((f64::from(hit) / f64::from(total) - rate).abs() < 0.04);
    }

    #[test]
    fn hidden_changes_have_no_fixed_clock_or_destination() {
        let seeds: BTreeSet<_> = (0..32).map(|s| World::hidden(s, 0, 0, false).2).collect();
        assert_eq!(seeds.len(), 3);
        let practice = [(180, 180), (22, 38), (11, 21), (22, 38)];
        let transfer = [(180, 180), (15, 32), (8, 18), (18, 34)];
        for (held, limits, last) in [(false, practice, 11), (true, transfer, 15)] {
            for (kind, (min, max)) in limits.into_iter().enumerate() {
                let mut lengths = BTreeSet::new();
                let mut transitions = BTreeSet::new();
                let mut initial = BTreeSet::new();
                for stream in (872 + kind as u32..1_000).step_by(4) {
                    let mut start = 0;
                    let mut segment = 0;
                    let mut current = (0, 0);
                    for tick in 0..180 {
                        let (id, from, to, mix, w) = World::hidden(u32::MAX, stream, tick, held);
                        assert_eq!(id >> 32, u64::from(u32::MAX));
                        assert_eq!(id as u32 >> 13, (stream * 180 + tick) * 2 + u32::from(held));
                        assert!(to < 3);
                        if tick == 0 {
                            assert_eq!(from, to);
                            initial.insert(to);
                        } else if (from, to) != current {
                            assert_eq!(from, current.1);
                            assert_ne!(from, to);
                            transitions.insert((from, to));
                            lengths.insert(tick - start);
                            start = tick;
                            segment += 1;
                        }
                        current = (from, to);
                        let ramp = kind == 3 && segment % 2 == 1;
                        let expected = f64::from((tick - start).min(last)) / f64::from(last);
                        assert_eq!(mix, if ramp { expected } else { 1. });
                        if !held && mix == 1. && to == 2 {
                            assert!(matches!(w.family, "ring" | "ring_jam" | "swap"));
                            assert_eq!(w.truth(PAST), World::practice(id).truth(PAST));
                        }
                    }
                    assert!(180 - start <= max);
                    if kind == 0 {
                        lengths.insert(180 - start);
                    }
                }
                assert_eq!(initial.len(), 3);
                assert_eq!(transitions.len(), if kind == 0 { 0 } else { 6 });
                assert_eq!(lengths, (min..=max).collect());
            }
        }
    }

    #[test]
    fn hidden_devices_follow_the_mixture_even_through_short_final_segments() {
        // In transfer a three-cycle identifies the mapping regime exactly.
        // Check the *new* regime frequency, avoiding cancellation when
        // mixing to and from a three-cycle with the same probability.
        let mut bins = [[0.; 3]; 4];
        let mut truncated = 0;
        for stream in (3..515).step_by(4) {
            for tick in 0..180 {
                let (id, from, to, mix, w) = World::hidden(79, stream, tick, true);
                let mapped = matches!(w.family, "cycle" | "combined");
                if mix == 1. || mix == 0. {
                    let regime = if mix == 1. { to } else { from };
                    assert_eq!(mapped, regime == 2);
                    if regime == 0 {
                        assert!(matches!(w.family, "normal" | "jam" | "swap"));
                    } else if regime == 1 {
                        assert!(matches!(w.family, "normal" | "jam" | "both"));
                    }
                } else if from == 2 || to == 2 {
                    let bin = &mut bins[(mix * 4.) as usize];
                    bin[0] += 1.;
                    bin[1] += mix;
                    bin[2] += f64::from(mapped == (to == 2));
                    truncated += usize::from(tick == 179);
                } else {
                    assert!(!mapped);
                }
                let source = World::new(id, mapped);
                assert_eq!(w.family, source.family);
                assert_eq!(w.truth(PAST), source.truth(PAST));
                assert_eq!(w.repeats(), source.repeats());
            }
        }
        assert!(truncated > 0);
        for [n, expected, observed] in bins {
            assert!(n > 500. && (observed - expected).abs() / n < 0.05);
        }
    }

    #[test]
    fn revisit_jitters_boundaries_and_keeps_each_sites_own_endpoint() {
        let mut offsets = [const { BTreeSet::new() }; 5];
        let mut assignments = [const { BTreeSet::new() }; 3];
        for stream in 900..1_000 {
            let mut visits = Vec::new();
            for tick in 0..180 {
                let (id, site, phase, from, to, mix, w) =
                    World::revisit(u32::MAX, stream, tick, false);
                assert_eq!(id >> 32, u64::from(u32::MAX));
                assert_eq!(id as u32 >> 13, (stream * 180 + tick) * 2);
                let allowed = |regime| match regime {
                    0 => matches!(w.family, "normal" | "jam" | "swap"),
                    1 => matches!(w.family, "jam" | "normal" | "both"),
                    2 => matches!(w.family, "ring" | "ring_jam" | "swap"),
                    _ => false,
                };
                assert!((mix < 1. && allowed(from)) || (mix > 0. && allowed(to)));
                if visits.last().is_none_or(|&(_, prev, _, _, _)| prev != site) {
                    visits.push((tick, site, phase, from, to));
                }
                let &(start, _, kind, a, b) = visits.last().unwrap();
                assert_eq!((phase, from, to), (kind, a, b));
                let elapsed = tick - start;
                assert_eq!(
                    mix,
                    if kind == "gradual" {
                        f64::from(elapsed.min(15)) / 15.
                    } else {
                        1.
                    }
                );
            }
            assert_eq!(visits.len(), 6);
            let mut ends = BTreeMap::new();
            for (i, &(tick, site, phase, from, to)) in visits.iter().enumerate() {
                assert!(site < 3 && to < 3);
                if i > 0 {
                    offsets[i - 1].insert(tick + 4 - 30 * i as u32);
                }
                if i < 3 {
                    assert_eq!(phase, "first");
                    assert_eq!(from, to);
                    assert!(!ends.values().any(|v| *v == from));
                    assignments[i].insert((site, from));
                } else {
                    assert_eq!(site, visits[[0, 1, 0][i - 3]].1);
                    let kinds = [
                        ["repeat"; 3],
                        ["replace"; 3],
                        ["gradual"; 3],
                        ["gradual", "replace", "repeat"],
                    ];
                    assert_eq!(phase, kinds[stream as usize % 4][i - 3]);
                    assert_eq!(from == to, phase == "repeat");
                }
                assert_eq!(ends.insert(site, to), (i >= 3).then_some(from));
            }
        }
        for seen in offsets {
            assert_eq!(seen, (0..9).collect());
        }
        for seen in assignments {
            assert_eq!(seen.len(), 9);
        }
    }

    #[test]
    fn revisit_changes_device_frequencies_throughout_the_longer_transfer_ramp() {
        // Only the held mapping regime can install a three-cycle. Its
        // frequency should track the continuous mixture in both directions.
        let mut counts = [[0.; 3]; 4];
        for stream in (2..514).step_by(4) {
            let mut last = None;
            let mut start = 0;
            for tick in 82..180 {
                let (id, site, phase, from, to, mix, w) = World::revisit(27, stream, tick, true);
                assert_eq!((id as u32) >> 13, 2 * (stream * 180 + tick) + 1);
                if last != Some(site) {
                    last = Some(site);
                    start = tick;
                }
                if phase == "first" {
                    continue;
                }
                assert_eq!(mix, f64::from((tick - start).min(19)) / 19.);
                let p = (1. - mix) * f64::from(from == 2) + mix * f64::from(to == 2);
                let mapped = matches!(w.family, "cycle" | "combined");
                if p == 0. || p == 1. {
                    assert_eq!(mapped, p == 1.);
                } else {
                    // Count draws from the destination in either direction.
                    // Pooling raw mapping rates can cancel nonlinear ramps.
                    let bin = &mut counts[(4. * mix) as usize];
                    bin[0] += 1.;
                    bin[1] += mix;
                    bin[2] += f64::from(mapped == (to == 2));
                }
                assert_eq!(w.truth(PAST), World::new(id, mapped).truth(PAST));
            }
        }
        for [n, expected, observed] in counts {
            assert!(n > 500. && (observed - expected).abs() / n < 0.05);
        }
    }

    #[test]
    fn sequence_reserves_disjoint_ids_and_jitters_both_switches() {
        let mut starts = BTreeSet::new();
        let mut ends = BTreeSet::new();
        for stream in 840..1_000 {
            let phases: Vec<_> = (0..96)
                .map(|tick| {
                    let (id, phase, _) = World::sequence(u32::MAX, stream, tick, true);
                    assert_eq!(id >> 32, u64::from(u32::MAX));
                    assert_eq!((id as u32) >> 14, stream * 96 + tick);
                    assert_eq!(id & 8192, 8192);
                    phase
                })
                .collect();
            if stream % 4 == 0 {
                assert_eq!(phases, ["steady"; 96]);
                continue;
            }
            let start = phases.partition_point(|&phase| phase == "stable");
            let end = phases.partition_point(|&phase| phase != "return");
            let drift = ["", "sensor", "mapping", "mixed"][(stream % 4) as usize];
            assert!(phases[..start].iter().all(|&p| p == "stable"));
            assert!(phases[start..end].iter().all(|&p| p == drift));
            assert!(phases[end..].iter().all(|&p| p == "return"));
            starts.insert(start);
            ends.insert(end);
        }
        assert_eq!(starts, (21..=30).collect());
        assert_eq!(ends, (62..=73).collect());
    }

    #[test]
    fn sequence_replays_intact_devices_and_reserves_three_cycles_for_transfer() {
        for held in [false, true] {
            let mut groups = BTreeMap::new();
            for stream in 0..160 {
                for tick in 0..96 {
                    let (id, phase, w) = World::sequence(131, stream, tick, held);
                    assert_eq!(id & 8192 != 0, held);
                    let transfer = matches!(phase, "mapping" | "mixed");
                    if phase == "mixed" && held {
                        assert_eq!(id & 8191, 0);
                    }
                    let source = if transfer && !held {
                        World::practice(id)
                    } else {
                        World::new(id, transfer)
                    };
                    assert_eq!(source.family, w.family);
                    assert_eq!(source.gap, w.gap);
                    assert_eq!(source.repeats, w.repeats);
                    for t in 0..STEPS {
                        assert_eq!(source.truth(t), w.truth(t));
                        assert_eq!(source.observe(t, 0), w.observe(t, 0));
                        assert_eq!(source.secondary(t), w.secondary(t));
                    }
                    let counts = groups.entry(phase).or_insert_with(BTreeMap::new);
                    *counts.entry(w.family).or_insert(0_u32) += 1;
                }
            }
            let check = |phase, rates: &[(&str, f64)]| {
                let counts = &groups[phase];
                let total = counts.values().sum();
                assert_eq!(counts.len(), rates.len());
                for &(key, rate) in rates {
                    near(counts[key], total, rate);
                }
            };
            for phase in ["steady", "stable", "return"] {
                check(phase, &[("normal", 0.84), ("jam", 0.08), ("swap", 0.08)]);
            }
            check("sensor", &[("jam", 0.85), ("normal", 0.10), ("both", 0.05)]);
            if held {
                check("mapping", &[("cycle", 0.70), ("combined", 0.30)]);
                check(
                    "mixed",
                    &[
                        ("intermittent", 1. / 3.),
                        ("cycle", 1. / 3.),
                        ("combined", 1. / 3.),
                    ],
                );
            } else {
                check(
                    "mapping",
                    &[("ring", 0.5), ("ring_jam", 0.3), ("swap", 0.2)],
                );
                check(
                    "mixed",
                    &[
                        ("ring", 5. / 12.),
                        ("fading", 5. / 12.),
                        ("fading_ring", 1. / 12.),
                        ("fading_swap", 1. / 12.),
                    ],
                );
            }
        }
    }

    #[test]
    fn split_whole_worlds_without_changing_history_or_announcing_switches() {
        let mut seen = BTreeSet::new();
        let mut groups = BTreeMap::<_, [u32; 3]>::new();
        for held in [false, true] {
            for (id, split, world) in trials(37, 384, held) {
                assert!(seen.insert(id));
                assert_eq!(id >> 32, 37);
                assert_eq!(held, matches!(split, "test" | "shift"));
                let shift = split == "shift";
                let family = world.family();
                assert_eq!(
                    shift,
                    matches!(family, "intermittent" | "cycle" | "combined")
                );
                let paired = World::new(id, !shift);
                for t in 0..PAST {
                    assert_eq!(world.truth(t), paired.truth(t));
                    assert_eq!(world.observe(t, 0), paired.observe(t, 0));
                }
                let row = groups.entry(family).or_default();
                row[0] += 1;
                for t in PAST..STEPS {
                    row[1 + usize::from(t > PAST)] +=
                        u32::from(world.truth(t).0 != world.truth(t - 1).0);
                }
            }
        }
        assert_eq!(seen.len(), 384 * 23);
        for (family, rate) in [
            ("normal", 0.4),
            ("jam", 0.25),
            ("swap", 0.25),
            ("both", 0.1),
            ("intermittent", 1. / 3.),
            ("cycle", 1. / 3.),
            ("combined", 1. / 3.),
        ] {
            let [n, incident, future] = groups[family];
            let shift = matches!(family, "intermittent" | "cycle" | "combined");
            near(n, 384 * if shift { 3 } else { 20 }, rate);
            near(incident, n, 0.4);
            near(future, n * FUTURE as u32, if shift { 0.5 } else { 0.3 });
        }
    }

    #[test]
    fn diverse_alters_only_half_the_swaps_with_single_four_cycles() {
        let mut counts = [[0; 2]; 2];
        let mut cycles = BTreeMap::new();
        for id in 0..16384 {
            let ordinary = World::new(id, false);
            let augmented = World::diverse(id);
            assert_eq!(augmented.original, ordinary.original);
            assert_eq!(augmented.gap, ordinary.gap);
            assert_eq!(augmented.repeats, ordinary.repeats);
            for (a, b) in augmented.frames.iter().zip(&ordinary.frames) {
                assert_eq!(
                    (a.target, a.raw, a.stuck, a.secondary, a.reread),
                    (b.target, b.raw, b.stuck, b.secondary, b.reread)
                );
            }
            for t in 0..PAST {
                assert_eq!(augmented.truth(t), ordinary.truth(t));
            }
            let changed = augmented.current != ordinary.current;
            if let Some(i) = ["swap", "both"].iter().position(|&f| ordinary.family == f) {
                counts[i][0] += 1;
                counts[i][1] += u32::from(changed);
            }
            if !changed {
                assert_eq!(augmented.family, ordinary.family);
                continue;
            }
            assert!(matches!(
                (ordinary.family, augmented.family),
                ("swap", "ring") | ("both", "ring_jam")
            ));
            // Four changed outputs alone would also admit two disjoint swaps.
            let next = augmented
                .current
                .map(|r| ordinary.original.iter().position(|&old| r == old).unwrap());
            let mut i = 0;
            for step in 1..=4 {
                i = next[i];
                assert_eq!(i == 0, step == 4);
            }
            *cycles.entry(next).or_default() += 1;
        }
        for [total, changed] in counts {
            near(changed, total, 0.5);
        }
        assert_eq!(cycles.len(), 6);
        for n in cycles.values() {
            near(*n, counts[0][1] + counts[1][1], 1. / 6.);
        }
    }

    #[test]
    fn practice_preserves_first_evidence_targets_and_wiring_in_every_family() {
        let mut counts = [[0; 2]; 3];
        for id in 0..32768 {
            let base = World::diverse(id);
            let w = World::practice(id);
            let changed = base.family != w.family;
            let eligible = ["jam", "both", "ring_jam"];
            if let Some(i) = eligible.iter().position(|&f| base.family == f) {
                counts[i][0] += 1;
                counts[i][1] += u32::from(changed);
                if changed {
                    assert_eq!(w.family, ["fading", "fading_swap", "fading_ring"][i]);
                }
            } else {
                assert!(!changed);
            }
            assert_eq!(w.gap, base.gap);
            if !changed {
                assert_eq!(w.repeats, base.repeats);
            }
            for t in 0..STEPS {
                assert_eq!(w.truth(t), base.truth(t));
                let (a, b) = (&w.frames[t], &base.frames[t]);
                assert_eq!(
                    (a.raw, a.secondary, a.reread),
                    (b.raw, b.secondary, b.reread)
                );
                if !changed || t <= PAST || a.stuck.is_some() {
                    assert_eq!(a.stuck, b.stuck);
                }
            }
        }
        for [total, changed] in counts {
            near(changed, total, 0.5);
        }
    }

    #[test]
    fn temporary_recoveries_are_independent_noisy_and_confined_to_faults() {
        let mut repeats = [[0; 5]; 2];
        let mut future = [[0; 2]; FUTURE];
        let mut both_clear = 0;
        for id in 0..32768 {
            let w = World::practice(id);
            if !matches!(w.family, "fading" | "fading_swap" | "fading_ring") {
                continue;
            }
            let f = &w.frames[PAST];
            let held = f.stuck.unwrap();
            assert_ne!(held, f.target);
            let [a, b] = w.repeats;
            let counts = &mut repeats[usize::from(f.raw.quality == 0.9)];
            counts[0] += 1;
            counts[1] += u32::from(a == f.target);
            counts[2] += u32::from(b == f.target);
            counts[3] += u32::from(a == f.target && b == f.target);
            counts[4] += u32::from(a == held);

            let base = World::diverse(id);
            for (i, counts) in future.iter_mut().enumerate() {
                let t = PAST + 1 + i;
                if base.frames[t].stuck.is_some() {
                    counts[0] += 1;
                    counts[1] += u32::from(w.frames[t].stuck.is_none());
                }
            }
            // The original fault always lasts at least two further ticks.
            both_clear +=
                u32::from(w.frames[PAST + 1].stuck.is_none() && w.frames[PAST + 2].stuck.is_none());
        }
        for ([n, a, b, both, held], q) in repeats.into_iter().zip([0.65, 0.9]) {
            let hit = 0.75 * q;
            near(a, n, hit);
            near(b, n, hit);
            near(both, n, hit * hit);
            // A restored but noisy measurement can still match the stuck value.
            near(held, n, 0.25 + 0.75 * (1. - q) / 3.);
        }
        for [n, clear] in future {
            near(clear, n, 0.75);
        }
        near(both_clear, future[0][0], 0.75 * 0.75);
    }

    #[test]
    fn raw_noise_and_stuck_sensor_are_separate_local_interventions() {
        let mut exposed_error = false;
        for id in 0..256 {
            let w = World::new(id, id % 2 == 1);
            for (t, frame) in w.frames.iter().enumerate() {
                let actual = w.observe(t, 0);
                if t != PAST {
                    assert_eq!(actual, w.observe(t, 15));
                    continue;
                }
                assert_eq!(actual, w.observe(t, 12));
                assert_eq!(w.observe(t, 2), frame.raw);
                assert_eq!(w.observe(t, 3).value, frame.target);
                if matches!(w.family(), "jam" | "both" | "intermittent" | "combined") {
                    assert_ne!(actual.value, frame.target);
                    assert_eq!(w.observe(t, 1), actual);
                    exposed_error |= frame.raw.value != frame.target;
                } else {
                    assert_eq!(actual, frame.raw);
                    assert_eq!(w.observe(t, 1).value, frame.target);
                }
            }
        }
        assert!(exposed_error);
    }

    #[test]
    fn hardware_diagnosis_preserves_the_factual_device_after_replay() {
        for id in 0..128 {
            let w = World::new(id, id % 2 == 1);
            let changed = match w.family() {
                "swap" | "both" => 2,
                "cycle" | "combined" => 3,
                _ => 0,
            };
            let initial = w.original();
            let installed = w.truth(PAST).1;
            assert_eq!(
                initial
                    .iter()
                    .zip(installed)
                    .filter(|(a, b)| **a != *b)
                    .count(),
                changed
            );
            for t in 0..STEPS {
                let (target, map) = w.truth(t);
                assert_eq!(map, if t < PAST { initial } else { installed });
                let mut sorted = map;
                sorted.sort();
                assert_eq!(sorted, LAMPS);
                for action in LAMPS {
                    let a = usize::from(action);
                    for repair in [0, 4, 11, 15] {
                        let relay = if t == PAST && repair & 4 != 0 {
                            initial[a]
                        } else {
                            map[a]
                        };
                        assert_eq!(
                            w.execute(t, action, repair),
                            Outcome {
                                relay,
                                passed: relay == target
                            }
                        );
                        assert_eq!(w.test(t, action), map[a]);
                    }
                }
            }
        }
    }

    #[test]
    fn repeated_reads_share_the_fault_but_not_independent_measurement_noise() {
        let mut partial = false;
        let mut independent = [0_u32; 3];
        let mut backup_hits = 0;
        let mut lengths = BTreeSet::new();
        for id in 0..1024 {
            let w = World::new(id, id % 2 == 1);
            let first = w.observe(PAST, 0).value;
            assert_eq!(w.reread(PAST), w.repeats()[0]);
            let jammed = w.frames.iter().filter(|r| r.stuck.is_some()).count();
            match w.family() {
                "jam" | "both" => {
                    lengths.insert(jammed);
                    assert_eq!(w.repeats(), [first; 2]);
                }
                "intermittent" | "combined" => {
                    assert!((2..=4).contains(&jammed));
                    partial |= w.repeats().contains(&first) && w.repeats()[0] != w.repeats()[1];
                }
                _ => assert_eq!(jammed, 0),
            }
            for (t, frame) in w.frames.iter().enumerate() {
                backup_hits += u32::from(w.secondary(t) == frame.target);
                if frame.stuck.is_some() && t != PAST {
                    assert_eq!(w.reread(t), first);
                    assert_eq!(w.observe(t, 0).value, first);
                } else if frame.stuck.is_none() {
                    independent[0] += 1;
                    independent[1] += u32::from(w.reread(t) == frame.target);
                    independent[2] += u32::from(w.reread(t) == w.observe(t, 0).value);
                }
            }
        }
        assert!(partial);
        assert_eq!(lengths, BTreeSet::from([3, 4, 5]));
        near(backup_hits, 1024 * STEPS as u32, 0.94);
        near(independent[1], independent[0], 0.775);
        // Mean of q² + (1−q)² / 3 over the two instrument qualities.
        near(independent[2], independent[0], 0.6383333333333333);
    }
}
