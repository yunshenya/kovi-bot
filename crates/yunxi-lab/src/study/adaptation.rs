// SPDX-License-Identifier: GPL-3.0-only
//! Sequential lamp task. Draw the entire environment before any policy runs,
//! so a probe can reveal information but never change the next observation.

use super::{Draw, partition};
use serde::Serialize;

pub const STEPS: usize = 16;
pub const SENSE_QUALITY: f64 = 0.94;
const LAMPS: [u8; 4] = [0, 1, 2, 3];
const REGULAR: [&str; 4] = ["stable", "switch", "rewire", "burst"];
const TRANSFER: [&str; 3] = ["rapid", "compound", "return"];

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Receipt {
    pub action: u8,
    pub relay: u8,
    pub quality: f64,
    pub age: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Signal {
    pub value: u8,
    pub quality: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Probe {
    Sense,
    Test(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub relay: u8,
    pub passed: bool,
}

#[derive(Clone, Copy)]
struct Frame {
    target: u8,
    wiring: [u8; 4],
    raw: Signal,
    observed: Signal,
    auxiliary: u8,
}

pub struct World {
    family: &'static str,
    archive: [Receipt; 12],
    frames: [Frame; STEPS],
}

fn shuffle<T>(rng: &mut Draw, items: &mut [T]) {
    for end in (1..items.len()).rev() {
        items.swap(end, rng.index(end + 1));
    }
}

fn other(rng: &mut Draw, lamp: u8) -> u8 {
    (lamp + 1 + rng.index(3) as u8) % 4
}

fn sample(rng: &mut Draw, lamp: u8, quality: f64) -> u8 {
    if rng.chance(quality) {
        lamp
    } else {
        other(rng, lamp)
    }
}

impl World {
    pub fn new(id: u64, shift: bool) -> Self {
        // Keep sensor, archive and environment draws on separate streams.
        let mut seeds = Draw(id ^ 0xa7f3_6071_b823_4625);
        let mut rng = Draw(seeds.next());
        let mut records = Draw(seeds.next());
        let mut primary = Draw(seeds.next());
        let mut secondary = Draw(seeds.next());
        let families: &[&str] = if shift { &TRANSFER } else { &REGULAR };
        let family = families[rng.index(families.len())];
        let mut wiring = LAMPS;
        shuffle(&mut rng, &mut wiring);
        let mut archive = std::array::from_fn(|i| {
            let quality = [0.7, 0.9][records.index(2)];
            Receipt {
                action: (i % 4) as u8,
                relay: sample(&mut records, wiring[i % 4], quality),
                quality,
                age: 4 + (i / 4) as u32,
            }
        });
        shuffle(&mut records, &mut archive);

        let mut target = rng.index(4) as u8;
        let mut changes = [false; STEPS];
        let onset = 3 + rng.index(9);
        let mut swaps = [false; STEPS];
        let mut jam_length = 0;
        match family {
            "switch" if rng.chance(0.5) => {
                changes[3 + rng.index(4)] = true;
                changes[9 + rng.index(5)] = true;
            }
            "switch" => changes[onset] = true,
            "rewire" => swaps[onset] = true,
            "burst" => jam_length = 2,
            "rapid" => {
                for start in [2, 5, 8, 11] {
                    changes[start + rng.index(3)] = true;
                }
            }
            "compound" => {
                changes[onset] = true;
                swaps[onset] = true;
                jam_length = 3;
            }
            "return" => {
                swaps[3 + rng.index(4)] = true;
                swaps[9 + rng.index(5)] = true;
            }
            "stable" => {}
            _ => unreachable!(),
        }
        let first = rng.index(4);
        let second = usize::from(other(&mut rng, first as u8));
        let mut stuck = None;
        let frames = std::array::from_fn(|step| {
            if changes[step] {
                target = other(&mut rng, target);
            }
            if swaps[step] {
                wiring.swap(first, second);
            }
            let quality = [0.65, 0.9][primary.index(2)];
            let raw = Signal {
                value: sample(&mut primary, target, quality),
                quality,
            };
            let mut observed = raw;
            if (onset..onset + jam_length).contains(&step) {
                observed.value = *stuck.get_or_insert_with(|| other(&mut rng, target));
            }
            Frame {
                target,
                wiring,
                raw,
                observed,
                auxiliary: sample(&mut secondary, target, SENSE_QUALITY),
            }
        });
        Self {
            family,
            archive,
            frames,
        }
    }

    /// Scoring metadata kept out of the observation stream.
    pub fn family(&self) -> &'static str {
        self.family
    }

    pub fn archive(&self) -> &[Receipt] {
        &self.archive
    }

    pub fn observe(&self, step: usize) -> Signal {
        self.frames[step].observed
    }

    /// Matched intervention without the jam. All other draws remain fixed.
    pub fn independent(&self, step: usize) -> Signal {
        self.frames[step].raw
    }

    pub fn probe(&self, step: usize, probe: Probe) -> u8 {
        let f = &self.frames[step];
        match probe {
            Probe::Sense => f.auxiliary,
            Probe::Test(action) => f.wiring[usize::from(action)],
        }
    }

    pub fn execute(&self, step: usize, action: u8) -> Outcome {
        let f = &self.frames[step];
        let relay = f.wiring[usize::from(action)];
        Outcome {
            relay,
            passed: relay == f.target,
        }
    }

    /// Supervision and diagnostics only. Online feedback is limited to Outcome.
    pub fn truth(&self, step: usize) -> (u8, [u8; 4]) {
        let f = &self.frames[step];
        (f.target, f.wiring)
    }
}

/// Allocate whole trajectories before expanding policy branches or steps.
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

    #[test]
    fn split_before_expanding_steps_and_interventions() {
        let mut seen = BTreeSet::new();
        for seed in [11, 12] {
            let mut counts = BTreeMap::new();
            for held_out in [false, true] {
                for (id, split, world) in trials(seed, 8, held_out) {
                    assert_eq!(id >> 32, u64::from(seed));
                    assert!(seen.insert(id));
                    assert_eq!(held_out, matches!(split, "test" | "shift"));
                    assert_eq!(split == "shift", TRANSFER.contains(&world.family()));
                    *counts.entry(split).or_insert(0) += 1;
                    assert_eq!(world.archive(), World::new(id, split == "shift").archive());
                }
            }
            assert_eq!(
                counts,
                BTreeMap::from([
                    ("train", 96),
                    ("validation", 24),
                    ("calibration", 16),
                    ("test", 24),
                    ("shift", 24)
                ])
            );
        }
    }

    #[test]
    fn target_changes_and_rewiring_are_distinct_events() {
        let mut schedules = BTreeMap::<_, BTreeSet<_>>::new();
        for id in 0..512 {
            let w = World::new(id, id % 2 == 1);
            let mut changes = Vec::new();
            let mut swaps = Vec::new();
            for step in 1..STEPS {
                let (before, old) = w.truth(step - 1);
                let (after, new) = w.truth(step);
                if before != after {
                    changes.push(step);
                }
                if old != new {
                    assert_eq!(old.iter().zip(new).filter(|(a, b)| **a != *b).count(), 2);
                    swaps.push(step);
                }
            }
            match w.family() {
                "stable" | "burst" => assert!(changes.is_empty() && swaps.is_empty()),
                "switch" => assert!((1..=2).contains(&changes.len()) && swaps.is_empty()),
                "rapid" => assert!(changes.len() == 4 && swaps.is_empty()),
                "rewire" => assert!(changes.is_empty() && swaps.len() == 1),
                "compound" => {
                    assert_eq!(changes.len(), 1);
                    assert_eq!(changes, swaps);
                }
                "return" => {
                    assert!(changes.is_empty() && swaps.len() == 2);
                    assert_eq!(w.truth(0), w.truth(STEPS - 1));
                }
                _ => panic!("unexpected family"),
            }
            schedules
                .entry(w.family())
                .or_default()
                .insert((changes, swaps));
        }
        for family in REGULAR.into_iter().chain(TRANSFER) {
            if !matches!(family, "stable" | "burst") {
                assert!(schedules[family].len() > 2);
            }
        }
    }

    #[test]
    fn paired_sensor_intervention_is_local_to_the_burst() {
        let mut onset = BTreeSet::new();
        for id in 0..512 {
            let w = World::new(id, id % 2 == 1);
            let width = match w.family() {
                "burst" => 2,
                "compound" => 3,
                _ => 0,
            };
            let altered: Vec<_> = (0..STEPS)
                .filter(|&t| w.independent(t) != w.observe(t))
                .collect();
            assert!(altered.len() <= width);
            if width == 0 {
                continue;
            }
            let start = if width == 3 {
                (1..STEPS).find(|&t| w.truth(t) != w.truth(t - 1)).unwrap()
            } else {
                (3..=11)
                    .find(|&t| {
                        let window = t..t + width;
                        altered.iter().all(|i| window.contains(i))
                            && window.into_iter().all(|i| {
                                w.observe(i).value == w.observe(t).value
                                    && w.observe(i).value != w.truth(i).0
                            })
                    })
                    .unwrap()
            };
            if altered.len() == width {
                onset.insert((width, start));
            }
            for t in 0..STEPS {
                assert_eq!(w.independent(t).quality, w.observe(t).quality);
                if (start..start + width).contains(&t) {
                    assert_eq!(w.observe(t).value, w.observe(start).value);
                    assert_ne!(w.observe(t).value, w.truth(t).0);
                } else {
                    assert_eq!(w.observe(t), w.independent(t));
                }
            }
        }
        for length in [2, 3] {
            assert!(onset.iter().filter(|(w, _)| *w == length).count() >= 4);
        }
    }

    #[test]
    fn matched_probes_and_actions_respect_the_sealed_device() {
        for id in 0..64 {
            let w = World::new(id, id % 2 == 1);
            let replay = World::new(id, id % 2 == 1);
            for t in 0..STEPS {
                let (target, wiring) = w.truth(t);
                let mut sorted = wiring;
                sorted.sort();
                assert_eq!(sorted, LAMPS);
                for a in LAMPS {
                    let relay = wiring[usize::from(a)];
                    assert_eq!(w.probe(t, Probe::Test(a)), relay);
                    assert_eq!(
                        w.execute(t, a),
                        Outcome {
                            relay,
                            passed: relay == target
                        }
                    );
                }
                assert_eq!(w.probe(t, Probe::Sense), replay.probe(t, Probe::Sense));
                assert_eq!(w.observe(t), replay.observe(t));
                assert_eq!(w.truth(t), replay.truth(t));
            }
        }
    }

    #[test]
    fn history_and_sensors_have_no_oracle_channel() {
        let mut counts = [[0_u32; 2]; 5];
        let mut joint_errors = 0;
        let mut orders = BTreeSet::new();
        for id in 0..1024 {
            let w = World::new(id, id % 2 == 1);
            let mut ages = [[false; 3]; 4];
            for r in w.archive() {
                let a = usize::from(r.action);
                ages[a][(r.age - 4) as usize] = true;
                let at = usize::from(r.quality == 0.9);
                assert_eq!(r.quality, [0.7, 0.9][at]);
                counts[at][usize::from(r.relay == w.truth(0).1[a])] += 1;
            }
            assert_eq!(ages, [[true; 3]; 4]);
            orders.insert(w.archive()[0].action);
            for t in 0..STEPS {
                let target = w.truth(t).0;
                let first = w.independent(t);
                let second = w.probe(t, Probe::Sense);
                let at = usize::from(first.quality == 0.9);
                assert_eq!(first.quality, [0.65, 0.9][at]);
                counts[2 + at][usize::from(first.value == target)] += 1;
                counts[4][usize::from(second == target)] += 1;
                joint_errors += u32::from(first.value != target && second != target);
            }
        }
        assert_eq!(orders.len(), 4);
        for ([miss, hit], expected) in counts.into_iter().zip([0.7, 0.9, 0.65, 0.9, 0.94]) {
            assert!(miss > 0 && hit > 0);
            assert!((f64::from(hit) / f64::from(miss + hit) - expected).abs() < 0.03);
        }
        let rate = f64::from(joint_errors) / (1024 * STEPS) as f64;
        assert!((rate - 0.225 * 0.06).abs() < 0.006);
    }
}
