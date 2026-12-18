mod controls;
mod episode;
mod evaluate;
mod inference;
mod jarvis;
mod shadow;
mod store;
mod study;

use episode::{Episode, practice};
use serde_json::{Value, json};
use std::{
    env,
    io::{self, BufRead},
    time::Duration,
};
use store::Store;
use yunxi_contracts::SCHEMA;
use yunxi_lab::Case;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const HELP:&str="yunxi-agent lab [--scenario discovery|recovery|transfer|shift|reversal|sparse|noise|normal|optimize|impossible|outside|lost|delayed|revoked|verifierfault] [--seed N] [--from ACCEPTED_SLOT] [--state SLOT] [--steps N | --live] [--export NAME]
yunxi-agent lab --resume SLOT [--steps N | --live] [--export NAME]
yunxi-agent lab --inspect SLOT | --cancel SLOT
yunxi-agent lab --evaluate [--seed N] [--trials N] [--export NAME]
yunxi-agent study schema
yunxi-agent study data [--seed N] [--blocks 1..256] --export NAME
yunxi-agent study shadow [--seed N] [--blocks 1..256] [--off T02|T21|T27|all] [--export NAME] [--candidate-sha256 HEX < models.json]
yunxi-agent loop --benchmark | --shadow | --train-habit | --train-jepa
yunxi-agent jarvis [--bind 127.0.0.1:7098] [--state-dir ./runtime/jarvis] [--poll-secs 15] [--watch-url URL]... [--watch-service UNIT]... [--token TOKEN]
SLOT / NAME: ASCII letters, digits, '_' and '-' under target/yunxi-lab.
Live commands on stdin: status, pause, resume, cancel, quit.";

#[derive(Default)]
struct Options {
    case: Option<Case>,
    seed: Option<u64>,
    slot: Option<String>,
    from: Option<String>,
    control: Option<String>,
    live: bool,
    steps: Option<usize>,
    export: Option<String>,
    evaluate: bool,
    trials: Option<u32>,
}
impl Options {
    fn parse() -> Result<Self> {
        let mut args = env::args().skip(1);
        if args.next().as_deref() != Some("lab") {
            return Err(HELP.into());
        }
        let mut opt = Self::default();
        while let Some(flag) = args.next() {
            let mut value = || args.next().ok_or("missing option value");
            match flag.as_str() {
                "--scenario" => opt.case = Some(serde_json::from_value(Value::String(value()?))?),
                "--from" => opt.from = Some(value()?),
                "--seed" => opt.seed = Some(value()?.parse()?),
                "--steps" => opt.steps = Some(value()?.parse()?),
                "--export" => opt.export = Some(value()?),
                "--state" | "--resume" | "--cancel" | "--inspect" if opt.slot.is_none() => {
                    opt.slot = Some(value()?);
                    if flag != "--state" {
                        opt.control = Some(flag);
                    }
                }
                "--evaluate" => opt.evaluate = true,
                "--trials" => opt.trials = Some(value()?.parse()?),
                "--live" => opt.live = true,
                _ => return Err(format!("unknown or conflicting option {flag}").into()),
            }
        }
        if (opt.evaluate && (opt.case.is_some() || opt.slot.is_some()))
            || (opt.from.is_some()
                && (opt.evaluate || opt.control.is_some() || opt.slot == opt.from))
            || (!opt.evaluate && opt.trials.is_some())
            || (opt.control.is_some() && (opt.case.is_some() || opt.seed.is_some()))
            || ((opt.steps.is_some() || opt.live)
                && (opt.slot.is_none()
                    || (opt.live && opt.steps.is_some())
                    || matches!(opt.control.as_deref(), Some("--cancel" | "--inspect"))))
            || (opt.export.is_some()
                && matches!(opt.control.as_deref(), Some("--inspect" | "--cancel")))
            || !matches!(opt.trials, None | Some(1..=1000))
        {
            return Err(HELP.into());
        }
        Ok(opt)
    }
}

fn load(store: &Store) -> Result<Episode> {
    store.load()?.ok_or("checkpoint not found".into())
}

fn save(store: Option<&Store>, ep: &Episode) -> Result<()> {
    if let Some(store) = store {
        store.save(ep)?;
    }
    Ok(())
}

// Timer-driven even in the absence of messages. Sleep indefinitely once work runs
// out or while paused, retaining a local control path independent of all adapters.
async fn live(ep: &mut Episode, store: &Store) -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    std::thread::spawn(move || {
        for command in io::stdin().lock().lines() {
            if tx.blocking_send(command).is_err() {
                break;
            }
        }
    });
    eprintln!("live: status, pause, resume, cancel, quit");
    let period = Duration::from_millis(250);
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut connected = true;
    while connected || ep.active() {
        tokio::select! {
            line=rx.recv(), if connected => match line.transpose()?.as_deref() {
                Some("pause")=>ep.agent.pause(),
                Some("resume")=>ep.agent.resume(),
                Some("cancel")=>ep.agent.cancel(),
                Some("status")=>{println!("{}", ep.summary());continue;}
                None=>{connected=false;continue;}
                Some("quit")=>break,
                Some(_)=>{eprintln!("unknown control");continue;}
            },
            _=timer.tick(), if ep.active()=>ep.step()?,
        }
        store.save(ep)?;
    }
    Ok(())
}

async fn run(mut opt: Options) -> Result<Value> {
    let seed = opt.seed.unwrap_or(42);
    if opt.evaluate {
        return evaluate::run(seed, opt.trials.unwrap_or(64), opt.export.as_deref());
    }
    let case = opt.case.unwrap_or(Case::Discovery);
    let restart = case == Case::Recovery && opt.slot.is_none();
    if restart {
        opt.slot = Some(format!(
            "recovery-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
    }
    let mut store = opt.slot.as_deref().map(Store::open).transpose()?;
    let mut ep = if let Some(control) = &opt.control {
        let mut ep = load(store.as_ref().expect("slot"))?;
        match control.as_str() {
            "--inspect" => return Ok(ep.summary()),
            "--cancel" => {
                ep.agent.cancel();
                save(store.as_ref(), &ep)?;
                return Ok(ep.summary());
            }
            _ => ep.agent.resume(),
        }
        ep
    } else if let Some(source) = &opt.from {
        Episode::after(case, seed, &load(&Store::open(source)?)?)?
    } else if matches!(case, Case::Transfer | Case::Shift | Case::Reversal) {
        Episode::after(case, seed, &practice(seed)?)?
    } else {
        Episode::new(case, seed, Default::default())
    };
    save(store.as_ref(), &ep)?;
    let mut restarted_at = None;
    if opt.live {
        live(&mut ep, store.as_ref().expect("slot")).await?;
    } else {
        let mut steps = 0;
        while ep.active() {
            if Some(steps) == opt.steps {
                ep.agent.pause();
                save(store.as_ref(), &ep)?;
                break;
            }
            ep.step()?;
            steps += 1;
            save(store.as_ref(), &ep)?;
            if restart && restarted_at.is_none() && ep.agent.pending().is_some() {
                restarted_at = Some(ep.world.tick());
                drop(store.take());
                store = Some(Store::open(opt.slot.as_deref().expect("recovery slot"))?);
                ep = load(store.as_ref().expect("reopened"))?;
            }
        }
    }
    let mut report = json!({"schema":SCHEMA,"source":"synthetic","slot":opt.slot,"reloaded_after":restarted_at,"run":ep.summary()});
    let mut rows: Vec<_> = ep.export("observed").collect();
    let without;
    if ep.prior.is_some()
        && matches!(
            ep.agent.state(),
            yunxi_runtime::State::Accepted | yunxi_runtime::State::Unresolved(_)
        )
    {
        without = Episode::new(ep.case, ep.seed, Default::default()).finish()?;
        report["without_memory"] = without.summary();
        rows.extend(without.export("without_memory"));
    }
    if let Some(name) = opt.export {
        report["export"] = json!(Store::export(&name, &rows)?);
    }
    Ok(report)
}

#[tokio::main]
async fn main() -> Result<()> {
    if env::args().len() == 1 || (env::args().nth(1).as_deref() == Some("--help")) {
        println!("{HELP}");
        return Ok(());
    }
    if env::args().nth(1).as_deref() == Some("jarvis") {
        jarvis::run_cli(env::args().skip(2)).await?;
        return Ok(());
    }
    let value = if env::args().nth(1).as_deref() == Some("study") {
        study::run(env::args().skip(2))?
    } else if env::args().nth(1).as_deref() == Some("loop") {
        let mut args = env::args().skip(2);
        match (args.next().as_deref(), args.next()) {
            (Some("--benchmark"), None) => {
                let report = yunxi_runtime::continuous::run_human_likeness_benchmark();
                if report.failed > 0 {
                    return Err(format!(
                        "human-likeness benchmark failed: {} scenario(s)",
                        report.failed
                    )
                    .into());
                }
                serde_json::to_value(report)?
            }
            (Some("--shadow"), None) => {
                let report = yunxi_runtime::continuous::run_default_shadow_comparison();
                serde_json::to_value(report)?
            }
            (Some("--train-habit"), None) => {
                let report = yunxi_runtime::continuous::run_habit_training_pipeline();
                serde_json::to_value(report)?
            }
            (Some("--train-jepa"), None) => {
                let report = yunxi_runtime::continuous::run_intact_jepa_benchmark();
                serde_json::to_value(report)?
            }
            _ => return Err(HELP.into()),
        }
    } else {
        run(Options::parse()?).await?
    };
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
