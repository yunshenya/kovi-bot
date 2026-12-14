//! A small algebra of allowed transformations. No provider, scenario or reference answers.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Unix minutes. The source offset is in minutes east of UTC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: u64,
    pub occurred: i64,
    pub received: i64,
    pub offset: i32,
    pub outcome: String,
}

/// Calendar day -> completed, failed and cancelled counts.
pub type Histogram = BTreeMap<i64, [u32; 3]>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Batch {
    pub root: u64,
    pub family: String,
    pub rows: Vec<Record>,
    pub published: Histogram,
    pub counter: Histogram,
    pub work: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Clock {
    Occurred,
    Received,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Method {
    Scan,
    Index,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Recipe {
    pub clock: Clock,
    pub local: bool,
    pub unique: bool,
    pub normalize: bool,
    pub method: Method,
}

impl Recipe {
    fn project(self, row: &Record) -> Option<(i64, usize)> {
        let minute = match self.clock {
            Clock::Occurred => row.occurred,
            Clock::Received => row.received,
        };
        let minute = if self.local {
            minute.checked_add(i64::from(row.offset))?
        } else {
            minute
        };
        let index = match row.outcome.as_str() {
            "ok" => 0,
            "fail" => 1,
            "cancel" => 2,
            "1" if self.normalize => 0,
            "0" if self.normalize => 1,
            "-1" if self.normalize => 2,
            _ => return None,
        };
        Some((minute.div_euclid(1440), index))
    }

    pub fn evaluate(self, rows: &[Record]) -> Histogram {
        let mut counts = Histogram::new();
        let mut seen = BTreeSet::new();
        let mut add = |row: &Record, filter: Option<i64>| {
            if let Some((day, index)) = self.project(row)
                && filter.is_none_or(|d| d == day)
                && (!self.unique || seen.insert(row.id))
            {
                counts.entry(day).or_default()[index] += 1;
            }
        };
        match self.method {
            Method::Index => rows.iter().for_each(|r| add(r, None)),
            Method::Scan => {
                let days: BTreeSet<_> = rows
                    .iter()
                    .filter_map(|r| self.project(r).map(|p| p.0))
                    .collect();
                for day in days {
                    rows.iter().for_each(|r| add(r, Some(day)));
                }
            }
        }
        counts
    }

    /// Logical visits to aggregate rows, excluding discovery of partition keys.
    pub fn work(self, rows: &[Record]) -> usize {
        match self.method {
            Method::Index => rows.len(),
            Method::Scan => rows.len().saturating_mul(self.evaluate(rows).len().max(1)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitions_preserve_identity_across_format_and_epoch() {
        let first = Record {
            id: 42,
            occurred: 29,
            received: 65,
            offset: -30,
            outcome: "0".into(),
        };
        let second = Record {
            id: 43,
            occurred: 30,
            outcome: "cancel".into(),
            ..first.clone()
        };
        let rows = [first.clone(), second, first];
        let mut recipe = Recipe {
            clock: Clock::Occurred,
            local: true,
            unique: true,
            normalize: true,
            method: Method::Scan,
        };
        let expected = Histogram::from([(-1, [0, 1, 0]), (0, [0, 0, 1])]);
        assert_eq!(recipe.evaluate(&rows), expected);
        assert_eq!(recipe.work(&rows), 6);
        recipe.method = Method::Index;
        assert_eq!(recipe.evaluate(&rows), expected);
        assert_eq!(recipe.work(&rows), 3);
        recipe.clock = Clock::Received;
        assert_eq!(recipe.evaluate(&rows), Histogram::from([(0, [0, 1, 1])]));
    }
}
