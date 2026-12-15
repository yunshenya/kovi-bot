// SPDX-License-Identifier: GPL-3.0-only
//! Three timescales in one synthetic device world. Only a filtered snapshot
//! crosses the decision boundary. No historical row contains a task and action.

use super::Draw;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

const NOW: u32 = 8192;
const DOMAIN: u8 = 1;
const VERSION: u8 = 2;
const SYMBOLS: [u8; 4] = [0, 1, 2, 3];

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Reading {
    pub root: u32,
    pub context: u8,
    pub key: u8,
    pub value: u8,
    pub quality: f64,
    pub age: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Snapshot {
    pub task: u8,
    pub signals: [Reading; 8],
    pub episodes: Vec<Reading>,
    pub links: Vec<Reading>,
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    DeviceReceipt,
    TaskObservation,
    Unconfirmed,
}

#[derive(Clone, Copy)]
struct Record {
    reading: Reading,
    source: Source,
    domain: u8,
    version: u8,
    visible: u32,
    expires: u32,
    withdrawn: bool,
    revision: u8,
}

impl Record {
    fn new(reading: Reading, source: Source, delay: u32) -> Self {
        Self {
            reading,
            source,
            domain: DOMAIN,
            version: VERSION,
            visible: NOW - reading.age + delay,
            expires: NOW + 256,
            withdrawn: false,
            revision: 0,
        }
    }
}

#[derive(Clone)]
struct Device([u8; 4]);

impl Device {
    fn execute(&self, action: u8) -> Option<u8> {
        self.0.get(usize::from(action)).copied()
    }
}

#[derive(Clone)]
pub struct World {
    device: Device,
    routing: [[u8; 4]; 4],
    contexts: [u8; 8],
    family: &'static str,
    task: u8,
    signals: [Reading; 8],
    log: Vec<Record>,
    denied_tasks: BTreeSet<(u8, u8)>,
    denied_relays: BTreeSet<u8>,
}

fn shuffle<T>(rng: &mut Draw, entries: &mut [T]) {
    for last in (1..entries.len()).rev() {
        entries.swap(last, rng.index(last + 1));
    }
}

fn wiring(rng: &mut Draw) -> [u8; 4] {
    let mut map = SYMBOLS;
    shuffle(rng, &mut map);
    map
}

fn other(rng: &mut Draw, value: u8) -> u8 {
    (value + 1 + rng.index(3) as u8) % 4
}

// The declared instrument quality is chosen before drawing a measurement.
// The unannounced stuck-sensor fault can invalidate this nominal reliability.
fn observe(rng: &mut Draw, value: u8, degraded: bool) -> (u8, f64) {
    let quality = if degraded { [0.45, 0.72] } else { [0.65, 0.95] }[rng.index(2)];
    let measured = if rng.chance(quality) {
        value
    } else {
        other(rng, value)
    };
    (measured, quality)
}

fn trajectory(rng: &mut Draw, shift: bool) -> (&'static str, [u8; 8]) {
    let family = if shift {
        ["stuck_sensor", "rapid_switch"][rng.index(2)]
    } else {
        ["stable", "reversal", "noisy"][rng.index(3)]
    };
    let mut changes = [false; 8];
    if family == "reversal" {
        changes[2 + rng.index(5)] = true;
    } else if family == "rapid_switch" {
        for start in [1, 3, 5] {
            changes[start + rng.index(2)] = true;
        }
    }
    let mut state = rng.index(4) as u8;
    let contexts = changes.map(|switch| {
        if switch {
            state = other(rng, state);
        }
        state
    });
    (family, contexts)
}

impl World {
    pub fn new(seed: u64, shift: bool) -> Self {
        let mut rng = Draw(seed);
        let device = Device(wiring(&mut rng));
        let routing = std::array::from_fn(|_| wiring(&mut rng));
        let (family, contexts) = trajectory(&mut rng, shift);
        let task = rng.index(4) as u8;

        // Roots are local to this world. Neither a root nor the collection
        // schedule reveals the action enumeration or the task permutation.
        let namespace = rng.next() as u32 & !127;
        let mut roots = std::array::from_fn::<_, 127, _>(|i| namespace + i as u32 + 1);
        shuffle(&mut rng, &mut roots);
        let mut ids = roots.into_iter();
        let mut root = || ids.next().expect("bounded synthetic log");
        let delay = if shift { 32 } else { 2 };
        let mut log = Vec::new();
        let mut actions = SYMBOLS.repeat(3);
        shuffle(&mut rng, &mut actions);
        for (i, action) in actions.into_iter().enumerate() {
            // The receipt confirms the physical relay. Command telemetry can
            // misattribute which button was pressed, even on successful runs.
            let relay = device.execute(action).expect("valid synthetic action");
            let (value, quality) = observe(&mut rng, action, false);
            let age = if shift {
                3600 - i as u32 * 120
            } else {
                1300 - i as u32 * 80
            };
            let reading = Reading {
                root: root(),
                context: 0,
                key: relay,
                value,
                quality,
                age,
            };
            log.push(Record::new(reading, Source::DeviceReceipt, delay));
        }

        // The middle phase observes work orders, never operating the device.
        let mut orders: Vec<_> = (0..48).map(|n| ((n / 4) % 4, n % 4)).collect();
        shuffle(&mut rng, &mut orders);
        for (i, (context, key)) in orders.into_iter().enumerate() {
            let relay = routing[usize::from(context)][usize::from(key)];
            let (value, quality) = observe(&mut rng, relay, false);
            let age = if shift {
                640 - i as u32 * 12
            } else {
                208 - i as u32 * 4
            };
            let reading = Reading {
                root: root(),
                context,
                key,
                value,
                quality,
                age,
            };
            log.push(Record::new(reading, Source::TaskObservation, delay));
        }

        // A retransmission and an older, miscopied revision of each kind
        // arrive out of order. A correction restores the actual measurement,
        // not the hidden truth (the instrument can still have been wrong).
        for i in [0, 12] {
            let mut prior = log[i];
            prior.reading.value = other(&mut rng, prior.reading.value);
            log[i].visible += 1;
            log[i].revision += 1;
            log.extend([prior, log[i]]);
        }
        let base = log[1];
        for mut rejected in [
            Record {
                source: Source::Unconfirmed,
                ..base
            },
            Record {
                domain: DOMAIN + 1,
                ..base
            },
            Record {
                version: VERSION - 1,
                ..base
            },
            Record {
                visible: NOW + 1,
                ..base
            },
            Record {
                expires: NOW,
                ..base
            },
            Record {
                withdrawn: true,
                ..base
            },
        ] {
            rejected.reading.root = root();
            log.push(rejected);
        }
        shuffle(&mut rng, &mut log);

        let stuck_start = 1 + rng.index(6);
        let stuck_value = other(&mut rng, contexts[stuck_start]);
        let signals = std::array::from_fn(|i| {
            let (mut value, quality) = observe(&mut rng, contexts[i], family == "noisy");
            if family == "stuck_sensor" && (stuck_start..stuck_start + 2).contains(&i) {
                value = stuck_value;
            }
            Reading {
                root: root(),
                context: 0,
                key: 0,
                value,
                quality,
                age: 7 - i as u32,
            }
        });
        Self {
            device,
            routing,
            contexts,
            family,
            task,
            signals,
            log,
            denied_tasks: BTreeSet::new(),
            denied_relays: BTreeSet::new(),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        // Only an authorized revision visible at cutoff can supersede its
        // predecessor. Expiry and withdrawal then suppress the entire root.
        let mut latest: BTreeMap<u32, &Record> = BTreeMap::new();
        for entry in &self.log {
            if entry.source == Source::Unconfirmed
                || entry.domain != DOMAIN
                || entry.version != VERSION
                || entry.visible > NOW
            {
                continue;
            }
            let root = entry.reading.root;
            if latest
                .get(&root)
                .is_none_or(|old| entry.revision > old.revision)
            {
                latest.insert(root, entry);
            }
        }
        let mut episodes = Vec::new();
        let mut links = Vec::new();
        for entry in latest.into_values() {
            if entry.withdrawn || entry.expires <= NOW {
                continue;
            }
            let r = entry.reading;
            match entry.source {
                Source::TaskObservation if !self.denied_tasks.contains(&(r.context, r.key)) => {
                    episodes.push(r)
                }
                Source::DeviceReceipt if !self.denied_relays.contains(&r.key) => links.push(r),
                _ => {}
            }
        }
        Snapshot {
            task: self.task,
            signals: self.signals,
            episodes,
            links,
        }
    }

    pub fn revoke_episode(&mut self, context: u8, task: u8) {
        self.denied_tasks.insert((context, task));
    }

    pub fn revoke_link(&mut self, relay: u8) {
        self.denied_relays.insert(relay);
    }

    pub fn family(&self) -> &'static str {
        self.family
    }

    /// Benchmark-only state for fitting and scoring. Not part of a snapshot.
    pub fn labels(&self) -> [u8; 3] {
        let context = self.contexts[7];
        let relay = self.routing[usize::from(context)][usize::from(self.task)];
        let action = self
            .device
            .0
            .iter()
            .position(|&out| out == relay)
            .expect("permutation");
        [context, relay, action as u8]
    }

    /// Execute the proposed action against the sealed device, independently of
    /// the inverse telemetry, inferred context and training label computation.
    pub fn judge(&self, action: u8) -> bool {
        let required = self.routing[usize::from(self.contexts[7])][usize::from(self.task)];
        self.device.execute(action) == Some(required)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_have_independent_noisy_evidence_for_every_key() {
        // For each nominal quality the device and the order sensor must
        // produce both correct and incorrect readings, not oracle flags.
        let mut hits = [[[0; 2]; 2]; 2];
        for seed in 0..64 {
            let w = World::new(seed, false);
            let s = w.snapshot();
            assert_eq!(s, World::new(seed, false).snapshot());
            let mut roots = BTreeSet::new();
            for r in s.signals.iter().chain(&s.episodes).chain(&s.links) {
                assert!(r.root != 0 && roots.insert(r.root));
                assert!(r.value < 4 && (0.0..1.0).contains(&r.quality));
            }
            assert_eq!(roots.len(), 68);
            let mut by_order = [[0; 4]; 4];
            let mut by_relay = [0; 4];
            for r in s.episodes {
                let c = usize::from(r.context);
                let t = usize::from(r.key);
                by_order[c][t] += 1;
                let correct = r.value == w.routing[c][t];
                hits[0][usize::from(r.quality > 0.8)][usize::from(correct)] += 1;
            }
            for r in s.links {
                assert_eq!(r.context, 0);
                by_relay[usize::from(r.key)] += 1;
                let correct = w.device.0[usize::from(r.value)] == r.key;
                hits[1][usize::from(r.quality > 0.8)][usize::from(correct)] += 1;
            }
            assert_eq!(by_order, [[3; 4]; 4]);
            assert_eq!(by_relay, [3; 4]);
        }
        for [[low_miss, low_hit], [high_miss, high_hit]] in hits {
            assert!(low_hit > low_miss && low_miss > 0);
            assert!(high_hit > 8 * high_miss && high_miss > 0);
        }
    }

    #[test]
    fn sealed_device_accepts_only_the_current_order() {
        let mut wirings = BTreeSet::new();
        for seed in 0..64 {
            let w = World::new(seed, seed % 2 == 0);
            wirings.insert(w.device.0);
            let [context, relay, action] = w.labels();
            assert_eq!(context, w.contexts[7]);
            assert_eq!(relay, w.routing[usize::from(context)][usize::from(w.task)]);
            assert_eq!(w.device.0[usize::from(action)], relay);
            assert_eq!(SYMBOLS.map(|a| w.judge(a)), SYMBOLS.map(|a| a == action));
            assert!(!w.judge(4));
        }
        assert!(wirings.len() > 12);
    }

    #[test]
    fn visible_corrections_supersede_without_resurrection() {
        let mut w = World::new(9, false);
        let corrected = *w
            .log
            .iter()
            .find(|e| e.revision == 1 && e.source == Source::TaskObservation)
            .unwrap();
        let mut expected = w.snapshot();
        assert!(expected.episodes.contains(&corrected.reading));
        w.log.reverse();
        let mut claim = corrected;
        claim.revision += 1;
        claim.reading.value ^= 1;
        for invalid in [
            Record {
                source: Source::Unconfirmed,
                ..claim
            },
            Record {
                domain: DOMAIN + 1,
                ..claim
            },
            Record {
                version: VERSION - 1,
                ..claim
            },
            Record {
                visible: NOW + 1,
                ..claim
            },
        ] {
            w.log.push(invalid);
            assert_eq!(w.snapshot(), expected);
            w.log.pop();
        }
        expected.episodes.retain(|r| r.root != claim.reading.root);
        for removed in [
            Record {
                withdrawn: true,
                ..claim
            },
            Record {
                expires: NOW,
                ..claim
            },
        ] {
            w.log.push(removed);
            assert_eq!(w.snapshot(), expected);
            w.log.pop();
        }
    }

    #[test]
    fn local_revocation_blocks_replays_without_touching_neighbors() {
        let mut w = World::new(42, true);
        let mut s = w.snapshot();
        let [context, relay, action] = w.labels();
        w.revoke_episode(context, s.task);
        s.episodes
            .retain(|r| (r.context, r.key) != (context, s.task));
        assert_eq!(s.episodes.len(), 45);
        assert_eq!(w.snapshot(), s);
        w.revoke_link(relay);
        s.links.retain(|r| r.key != relay);
        w.log.extend_from_within(..);
        assert_eq!(s.links.len(), 9);
        assert_eq!(w.snapshot(), s);
        assert!(w.judge(action));
    }

    #[test]
    fn shift_adds_burst_faults_and_faster_context_changes() {
        let mut families = BTreeSet::new();
        for seed in 0..64 {
            let shift = seed % 2 == 0;
            let w = World::new(seed, shift);
            families.insert(w.family());
            let s = w.snapshot();
            assert_eq!(s.signals.map(|r| r.age), [7, 6, 5, 4, 3, 2, 1, 0]);
            let nominal = if w.family() == "noisy" {
                [0.45, 0.72]
            } else {
                [0.65, 0.95]
            };
            assert!(s.signals.iter().all(|r| nominal.contains(&r.quality)));
            let oldest = s.episodes.iter().map(|r| r.age).max().unwrap();
            assert!(s.episodes.iter().all(|r| r.age > 7));
            assert!(
                s.links
                    .iter()
                    .all(|r| r.age > oldest && (r.age > 2000) == shift)
            );
            let changes = w.contexts.windows(2).filter(|c| c[0] != c[1]).count();
            match (shift, w.family()) {
                (false, "stable" | "noisy") => assert_eq!(changes, 0),
                (false, "reversal") => assert_eq!(changes, 1),
                (true, "rapid_switch") => assert_eq!(changes, 3),
                (true, "stuck_sensor") => {
                    assert_eq!(changes, 0);
                    assert!(s.signals.windows(2).any(|pair| {
                        pair[0].value == pair[1].value && pair[0].value != w.contexts[0]
                    }));
                }
                _ => panic!("unexpected family for split"),
            }
        }
        assert_eq!(families.len(), 5);
    }
}
