//! Synthetic worlds only. The trainer cannot supply an arbitrary record path.
use crate::{HELP, Result, store::Export};
use serde_json::{Value, json};
use yunxi_lab::study::{EDGES, Task, VERSION};

fn schema() -> Value {
    let tasks = Task::ALL.map(|task| json!({"task":task, "features":task.features()}));
    json!({"schema":VERSION, "edges_ms":EDGES, "tasks":tasks})
}

pub(crate) fn run(mut args: impl Iterator<Item = String>) -> Result<Value> {
    let mode = args.next().ok_or(HELP)?;
    if mode == "schema" && args.next().is_none() {
        return Ok(schema());
    }
    let mut seed = 42;
    let mut blocks = 120;
    let mut export = None;
    let mut off = None;
    let mut candidate = None;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(HELP)?;
        match flag.as_str() {
            "--seed" => seed = value.parse()?,
            "--blocks" => blocks = value.parse()?,
            "--candidate-sha256" if mode == "shadow" && candidate.is_none() => {
                candidate = Some(value)
            }
            "--off" if mode == "shadow" && off.is_none() => off = Some(value),
            "--export" if export.is_none() => export = Some(value),
            _ => return Err(HELP.into()),
        }
    }
    if !(1..=256).contains(&blocks) {
        return Err(HELP.into());
    }
    match mode.as_str() {
        "shadow" => return crate::shadow::run(seed, blocks, export, off, candidate),
        "data" => (),
        _ => return Err(HELP.into()),
    }
    let name = export.ok_or(HELP)?;
    let mut batch = Export::default();
    let mut report = schema();
    let mut counts = Vec::new();
    for task in Task::ALL {
        let mut rows = 0;
        for group in task.groups(seed, blocks, false) {
            rows += group.samples.len();
            batch.push(&group)?;
        }
        counts.push(json!({"task":task,"rows":rows}));
    }
    report["data"] = json!({"seed":seed,"blocks":blocks,"counts":counts,
        "export":batch.finish(&name)?});
    Ok(report)
}
