// SPDX-License-Identifier: GPL-3.0-only
//! The lab keeps the change schedule on the recording side of the boundary.
use super::{Incident, Model, Record, Result, World, record};
use serde::Serialize;
use std::io::Write;

#[derive(Serialize)]
struct Event {
    stream: u32,
    tick: u32,
    world: u64,
    from_id: u8,
    to_id: u8,
    mix: f64,
    family: &'static str,
    expected: u8,
    emitted: u8,
    passed: bool,
    #[serde(flatten)]
    record: Option<Record>,
}

pub(crate) fn generate(out: &mut impl Write, seed: u32, streams: u32, compact: bool) -> Result<()> {
    let model = Model::load()?;
    for stream in 0..streams {
        for tick in 0..180 {
            let (world, from_id, to_id, mix, w) = World::hidden(seed, stream, tick, false);
            let event = Incident::begin(&w, &model);
            let (expected, emitted) = event.receipt();
            let passed = event.passed();
            let record = (!compact && !passed)
                .then(|| record(&w, &model, &event, event.context(w.original())));
            serde_json::to_writer(
                &mut *out,
                &Event {
                    stream,
                    tick,
                    world,
                    from_id,
                    to_id,
                    mix,
                    family: w.family(),
                    expected,
                    emitted,
                    passed,
                    record,
                },
            )?;
            writeln!(out)?;
        }
    }
    Ok(())
}

mod balance;
mod budget;
mod observer;
mod plastic;
mod repeat;
mod threshold;
use repeat::{Purchases, Rule};

use super::{Adaptive, Choice, Context, Decision, History as Drift, PRICES, Policies, Prices};
use budget::{Budget, Terms};
use observer::{History, Observer, Snapshot};
use serde::Deserialize;
use threshold::Calibration;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Learned {
    context: Observer,
    budget: Budget,
}

#[derive(Serialize)]
struct Paid {
    before: u16,
    after: u16,
    premium: u16,
    #[serde(flatten)]
    choice: Choice,
}

#[derive(Serialize)]
struct Run {
    prices: Prices,
    adaptive: Paid,
    local: Paid,
    slow: Paid,
    reset: Paid,
    greedy: Paid,
    drift: Paid,
    #[serde(skip_serializing_if = "Option::is_none")]
    selective: Option<Paid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scaled: Option<Paid>,
}

#[derive(Serialize)]
struct Forecast {
    #[serde(flatten)]
    original: Snapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    balanced: Option<[f64; 3]>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Comparison {
    Earlier(Run),
    Balanced(balance::Run),
}

#[derive(Serialize)]
struct Scored {
    #[serde(flatten)]
    event: Event,
    snapshot: Forecast,
    #[serde(skip_serializing_if = "Option::is_none")]
    runs: Option<[Comparison; 3]>,
}

#[derive(Clone, Copy)]
struct Wallet {
    cash: u16,
    purchases: Purchases,
}

struct Accounts {
    prices: Prices,
    wallets: [Wallet; 8],
}

impl Accounts {
    fn new(prices: Prices, limit: u16) -> Self {
        let wallet = Wallet {
            cash: limit,
            purchases: Purchases::default(),
        };
        Self {
            prices,
            wallets: [wallet; 8],
        }
    }
}

enum Policy<'a> {
    Standard,
    Greedy,
    Drift,
    Scaled(&'a Rule),
    Selective(&'a Rule),
    Dynamic(&'a Calibration),
}

struct Study {
    controller: Model,
    net: Adaptive<Learned>,
    old: Policies,
}

struct Failure<'a> {
    world: &'a World,
    incident: &'a Incident,
    context: &'a Context,
    snapshot: Snapshot,
    drift: [f64; 6],
    future_devices: u32,
}

impl Study {
    fn load() -> Result<Self> {
        Ok(Self {
            controller: Model::load()?,
            old: Policies::load()?,
            net: Adaptive::decode_as(
                include_bytes!("../../../../../../../../../training/inquiry/blind/model.json"),
                include_str!("../../../../../../../../../training/inquiry/blind/model.sha256"),
                "yunxi-blind/1",
                |m: &Learned| m.context.valid() && m.budget.valid(),
            )?,
        })
    }

    fn choose(
        &self,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        index: usize,
        prior: [f64; 3],
        policy: Policy<'_>,
    ) -> Paid {
        let prices = accounts.prices;
        let wallet = &mut accounts.wallets[index];
        let before = wallet.cash;
        let left = failure.future_devices;
        let tick = 179 - left;
        let c = failure.context;
        let features = c.features([None; 3]);
        let recent = wallet.purchases.recent(tick, &features);
        let standard = || self.net.observer.budget.premium(prices, left, before);
        let terms = match policy {
            Policy::Dynamic(calibration) => calibration.terms(prior, prices, left, before, recent),
            Policy::Scaled(rule) | Policy::Selective(rule) => Terms {
                premium: (u32::from(standard()) * u32::from(rule.scale) / 100) as u16,
                surcharge: if matches!(policy, Policy::Selective(_)) {
                    recent.map(|seen| if seen { rule.fee } else { 0 })
                } else {
                    [0; 3]
                },
            },
            _ => Terms {
                premium: if matches!(policy, Policy::Greedy) {
                    0
                } else {
                    standard()
                },
                surcharge: [0; 3],
            },
        };
        let premium = terms.premium;
        let w = failure.world;
        let read = |i| c.read(w, i);
        let cash = &mut wallet.cash;
        let (decision, prediction, confidence) = if matches!(policy, Policy::Drift) {
            budget::decide(&self.old.net, c, failure.drift, prices, terms, cash, read)
        } else {
            let [a, b, d] = prior;
            let history = [a, b, d, a * a, b * b, d * d];
            budget::decide(&self.net, c, history, prices, terms, cash, read)
        };
        wallet.purchases.record(tick, &features, &decision.path);
        let [obs, cross, test] = decision.evidence;
        let actions = failure.incident.continuation(
            w,
            &self.controller,
            obs,
            cross,
            test.map(|r| (c.test, r)),
        );
        Paid {
            before,
            after: *cash,
            premium,
            choice: Choice {
                decision,
                prediction,
                confidence,
                actions,
            },
        }
    }

    fn run(&self, accounts: &mut Accounts, failure: &Failure<'_>, rule: Option<&Rule>) -> Run {
        let prices = accounts.prices;
        let s = failure.snapshot;
        let mut choose = |i, p, policy| self.choose(accounts, failure, i, p, policy);
        Run {
            prices,
            adaptive: choose(0, s.adaptive, Policy::Standard),
            local: choose(1, s.local, Policy::Standard),
            slow: choose(2, s.slow, Policy::Standard),
            reset: choose(3, s.reset, Policy::Standard),
            greedy: choose(4, s.adaptive, Policy::Greedy),
            drift: choose(5, s.reset, Policy::Drift),
            selective: rule.map(|r| choose(6, s.adaptive, Policy::Selective(r))),
            scaled: rule.map(|r| choose(7, s.adaptive, Policy::Scaled(r))),
        }
    }
}

enum Design<'a> {
    Original,
    Repeat(&'a Rule),
    Balance(&'a Rule, &'a Calibration),
}

pub(crate) fn evaluate(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    study(out, seed, streams, Design::Original)
}

pub(crate) fn repeat(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    study(out, seed, streams, Design::Repeat(&Rule::load()?))
}

pub(crate) fn balance(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    study(
        out,
        seed,
        streams,
        Design::Balance(&Rule::load()?, &Calibration::load()?),
    )
}

fn study(out: &mut impl Write, seed: u32, streams: u32, design: Design<'_>) -> Result<()> {
    let study = Study::load()?;
    let filter = &study.old.net.observer;
    for stream in 0..streams {
        let mut history = History::default();
        let mut previous = Drift::new(filter);
        let (rule, mut tracker) = match design {
            Design::Original => (None, None),
            Design::Repeat(r) => (Some(r), None),
            Design::Balance(r, c) => (None, Some((c, r, c.plastic.initial()))),
        };
        let mut accounts = [
            Accounts::new(PRICES[2], 600),
            Accounts::new(PRICES[2], 1200),
            Accounts::new(PRICES[0], 600),
        ];
        for tick in 0..180 {
            let snapshot = history.snapshot(&study.net.observer.context);
            let drift = previous.snapshot(filter).features();
            let frame = tracker
                .as_ref()
                .map(|(calibration, rule, state)| balance::Frame {
                    calibration,
                    rule,
                    prior: calibration.plastic.predict(state),
                });
            let (world, from_id, to_id, mix, w) = World::hidden(seed, stream, tick, true);
            let e = Incident::begin(&w, &study.controller);
            let (expected, emitted) = e.receipt();
            let passed = e.passed();
            let (runs, record) = if passed {
                (None, None)
            } else {
                let c = e.context(w.original());
                let failure = Failure {
                    world: &w,
                    incident: &e,
                    context: &c,
                    snapshot,
                    drift,
                    future_devices: 179 - tick,
                };
                let runs = accounts.each_mut().map(|a| match &frame {
                    Some(f) => Comparison::Balanced(f.run(&study, a, &failure)),
                    None => Comparison::Earlier(study.run(a, &failure, rule)),
                });
                (Some(runs), Some(record(&w, &study.controller, &e, c)))
            };
            serde_json::to_writer(
                &mut *out,
                &Scored {
                    event: Event {
                        stream,
                        tick,
                        world,
                        from_id,
                        to_id,
                        mix,
                        family: w.family(),
                        expected,
                        emitted,
                        passed,
                        record,
                    },
                    snapshot: Forecast {
                        original: snapshot,
                        balanced: frame.map(|f| f.prior),
                    },
                    runs,
                },
            )?;
            writeln!(out)?;
            let symbol = 2 * usize::from(expected != emitted) + usize::from(passed);
            history.advance(symbol);
            if let Some((c, _, state)) = &mut tracker {
                c.plastic.advance(state, symbol);
            }
            previous.advance(filter, passed, expected != emitted);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
