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
