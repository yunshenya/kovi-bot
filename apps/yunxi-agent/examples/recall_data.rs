//! Synthetic training/verification records. No production data path.
use serde::Serialize;
use std::io::{self, Write};
use yunxi_lab::study::{recall::Snapshot, recall_trials};

#[derive(Serialize)]
struct Trial {
    world: u64,
    split: &'static str,
    family: &'static str,
    snapshot: Snapshot,
    labels: [u8; 3],
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let held_out = match args.next().as_deref() {
        Some("fit") => false,
        Some("test") => true,
        _ => return Err("expected fit|test SEED BLOCKS".into()),
    };
    let seed = args.next().ok_or("missing seed")?.parse()?;
    let blocks = args.next().ok_or("missing block count")?.parse()?;
    if args.next().is_some() || !(1..=1000).contains(&blocks) {
        return Err("expected 1..1000 blocks".into());
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    for (world, split, trial) in recall_trials(seed, blocks, held_out) {
        let row = Trial {
            world,
            split,
            family: trial.family(),
            snapshot: trial.snapshot(),
            labels: trial.labels(),
        };
        serde_json::to_writer(&mut out, &row)?;
        writeln!(out)?;
    }
    out.flush()?;
    Ok(())
}
