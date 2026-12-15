//! Independent synthetic experiments. Split whole worlds before expanding them
//! to message windows, candidate routes or paired counterfactual outcomes.
pub mod adaptation;
mod arrivals;
pub mod diagnosis;
mod practice;
pub mod recall;
mod routes;

use serde::{Deserialize, Serialize};

pub const VERSION: &str = "yunxi-study/1";
pub const EDGES: [u32; 8] = [500, 1000, 1500, 2000, 4000, 4500, 5000, 8000];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Task {
    T02,
    T21,
    T27,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Sample {
    pub family: &'static str,
    pub x: Vec<f64>,
    pub rule: f64,
    pub target: Target,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Status {
    Pass,
    Fail,
    Switched,
    Aborted,
    Unknown,
    Fault,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "kind")]
pub enum Target {
    Arrival {
        bins: [Option<u8>; 8],
        first_ms: i32,
        stop_ms: u32,
        same: bool,
    },
    Route {
        status: Status,
        elapsed: u32,
        cost: u32,
        oracle: bool,
        propensity: f64,
    },
    Practice {
        practiced: f64,
        control: f64,
        cost: f64,
        tests: u32,
    },
}

#[derive(Serialize)]
pub struct Group {
    pub task: Task,
    pub split: &'static str,
    pub group: u64,
    pub samples: Vec<Sample>,
}

impl Task {
    pub const ALL: [Self; 3] = [Self::T02, Self::T21, Self::T27];

    pub fn features(self) -> Vec<String> {
        let names: &[&str] = match self {
            Self::T02 => &arrivals::FEATURES,
            Self::T21 => &routes::FEATURES,
            Self::T27 => &practice::FEATURES,
        };
        let mut fields: Vec<_> = names.iter().map(|s| s.to_string()).collect();
        if self != Self::T27 {
            fields.extend(names.iter().map(|s| format!("{s}_valid")));
        }
        fields
    }

    /// Increasing the number of blocks only appends worlds. No reshuffle of a
    /// previously held-out prefix into training. The last three are extra OOD.
    pub fn groups(
        self,
        seed: u64,
        blocks: u32,
        held_out_only: bool,
    ) -> impl Iterator<Item = Group> {
        let namespace = Draw(seed).next();
        let replicas = match self {
            Self::T02 => 1,
            Self::T21 => 4,
            Self::T27 => 6,
        };
        (0..u64::from(blocks) * replicas * 23)
            .filter(move |i| !held_out_only || i % 23 >= 17)
            .map(move |i| {
                let split = partition(i);
                let group = Draw(namespace.wrapping_add((i << 2) | self as u64)).next();
                let shift = split == "shift";
                let samples = match self {
                    Self::T02 => arrivals::generate(group, shift),
                    Self::T21 => routes::generate(group, shift),
                    Self::T27 => practice::generate(group, shift),
                };
                Group {
                    task: self,
                    group,
                    split,
                    samples,
                }
            })
    }
}

fn partition(index: u64) -> &'static str {
    match index % 23 {
        0..=11 => "train",
        12..=14 => "validation",
        15..=16 => "calibration",
        17..=19 => "test",
        _ => "shift",
    }
}

/// Reserve the high word for a separate replay population. Partition before
/// drawing any measurements. No history can straddle the fitting boundary.
pub fn recall_trials(
    seed: u32,
    blocks: u32,
    held_out: bool,
) -> impl Iterator<Item = (u64, &'static str, recall::World)> {
    (0..23 * u64::from(blocks))
        .filter(move |i| matches!(partition(*i), "test" | "shift") == held_out)
        .map(move |i| {
            let id = (u64::from(seed) << 32) | i;
            let split = partition(i);
            (id, split, recall::World::new(id, split == "shift"))
        })
}

// SplitMix64; no process-global RNG is shared by training and evaluation.
struct Draw(u64);
impl Draw {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn index(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }
}
