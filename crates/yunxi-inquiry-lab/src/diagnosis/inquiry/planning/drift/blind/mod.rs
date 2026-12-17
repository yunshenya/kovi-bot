// SPDX-License-Identifier: GPL-3.0-only
//! The lab keeps the change schedule on the recording side of the boundary.
use super::{Incident, Model, Record, Result, World, record};
use serde::Serialize;
use std::io::Write;
use yunxi_lab::study::diagnosis::{FUTURE, PAST};

// These are the ordinary follow-up signals, independent of chosen commands.
// A successful initial command has no continuation and therefore no echo.
fn echo(w: &World, passed: bool) -> Option<u8> {
    (!passed).then(|| {
        let initial = w.observe(PAST, 0).value;
        (1..=FUTURE)
            .filter(|i| w.observe(PAST + i, 0).value == initial)
            .count() as u8
    })
}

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
    // Distinguish an absent field in legacy records from an unobserved value.
    #[serde(skip_serializing_if = "Option::is_none")]
    echo: Option<Option<u8>>,
    #[serde(flatten)]
    record: Option<Record>,
}

pub(crate) fn generate(
    out: &mut impl Write,
    seed: u32,
    streams: u32,
    compact: bool,
    include_echo: bool,
) -> Result<()> {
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
                    echo: include_echo.then(|| echo(&w, passed)),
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
mod gate;
mod horizon;
mod joint;
mod joint_trial;
mod launch;
mod launch_trial;
mod lead;
mod observer;
mod opportunity;
mod orient;
mod orient_trial;
mod outlook;
mod outlook_trial;
mod pathway;
mod pathway_trial;
mod pivot;
mod pivot_trial;
mod plastic;
mod realize;
mod realize_trial;
mod regret;
mod regret_trial;
mod repeat;
mod reserve;
mod revert;
mod revert_trial;
mod review;
mod revise;
mod revise_trial;
mod scarcity;
mod scarcity_trial;
mod sequence;
mod sequence_trial;
mod speed;
mod switch_trial;
mod tempo;
mod threshold;
mod trust;
mod trust_trial;
use repeat::{Purchases, Rule};

use super::{Adaptive, Choice, Context, Decision, History as Drift, PRICES, Policies, Prices};
use budget::{Budget, Terms};
use observer::{History, Observer, Snapshot};
use opportunity::Opportunity;
use reserve::{Reserve, Schedule};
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
    #[serde(skip_serializing_if = "Option::is_none")]
    tempo: Option<speed::Forecast>,
    #[serde(skip_serializing_if = "Option::is_none")]
    horizon: Option<speed::Forecast>,
    #[serde(skip_serializing_if = "Option::is_none")]
    switch: Option<gate::Forecast>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revise: Option<revise::Forecast>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trust: Option<trust::Forecast>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pivot: Option<pivot::Forecast>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<review::Forecast>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revert: Option<revert::Forecast>,
    #[serde(skip_serializing_if = "Option::is_none")]
    joint: Option<joint::Forecast>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Comparison {
    Earlier(Run),
    Balanced(balance::Run),
    Tempo(tempo::Run),
    Horizon(horizon::Run),
    Recheck(horizon::Recheck),
    Switch(switch_trial::Run),
    Revise(revise_trial::Run),
    Calibration(revise_trial::Recheck),
    Trust(trust_trial::Run),
    Pivot(pivot_trial::Run),
    Revert(revert_trial::Run),
    Joint(joint_trial::Run),
    Cost(joint_trial::Cost),
    Scarcity(scarcity_trial::Run),
    Outlook(outlook_trial::Run),
    Regret(regret_trial::Run),
    Realize(realize_trial::Run),
    Sequence(sequence_trial::Run),
    Pathway(pathway_trial::Run),
    Launch(launch_trial::Run),
    Orient(orient_trial::Run),
}

#[derive(Serialize)]
struct Scored {
    #[serde(flatten)]
    event: Event,
    snapshot: Forecast,
    #[serde(skip_serializing_if = "Option::is_none")]
    runs: Option<Vec<Comparison>>,
}

#[derive(Clone, Copy)]
struct Wallet {
    cash: u16,
    purchases: Purchases,
}

const WALLETS: usize = 16;

struct Accounts {
    prices: Prices,
    limit: u16,
    wallets: [Wallet; WALLETS],
}

impl Accounts {
    fn new(prices: Prices, limit: u16) -> Self {
        let wallet = Wallet {
            cash: limit,
            purchases: Purchases::default(),
        };
        Self {
            prices,
            limit,
            wallets: [wallet; WALLETS],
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

enum Inquiry<'a> {
    Tempo(&'a Opportunity),
    NetOnly(&'a Opportunity),
    Horizon(&'a Reserve, reserve::Pacing<'a>),
    Pivot(&'a reserve::Policy, reserve::Pacing<'a>),
    Quota(&'a reserve::Policy, revert_trial::Quota<'a>),
    Joint(&'a reserve::Policy, &'a joint::Pair),
    Unit(&'a reserve::Policy, &'a joint::Pair),
    Slot(&'a joint::Pair, revert_trial::Quota<'a>),
    Scarcity(&'a scarcity::Model, scarcity::Mode),
    Fixed(&'a scarcity::Model, u16, bool),
    Outlook(&'a outlook::Model, &'a scarcity::Model, outlook::Mode),
    Regret(&'a regret_trial::Models, regret::Mode),
    Realize(&'a realize_trial::Models, realize::Mode),
    Sequence(&'a sequence_trial::Models, sequence::Mode),
    Pathway(&'a pathway::Model, &'a scarcity::Model, pathway::Mode),
    Launch(&'a launch_trial::Models, launch::Mode),
    Orient(
        &'a orient::Model,
        &'a scarcity::Model,
        &'a outlook::Model,
        orient::Mode,
    ),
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
                include_bytes!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../training/inquiry/blind/model.json"
                )),
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../training/inquiry/blind/model.sha256"
                )),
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
        Paid {
            before,
            after: *cash,
            premium,
            choice: self.finish(failure, decision, prediction, confidence),
        }
    }

    // Share the diagnostic and five-action controller across both experiments.
    fn inquire(
        &self,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        i: usize,
        forecast: speed::Forecast,
        pricing: Inquiry<'_>,
    ) -> Paid {
        let prices = accounts.prices;
        let cash = &mut accounts.wallets[i].cash;
        let before = *cash;
        let context = failure.context;
        let left = failure.future_devices;
        let read = |k| context.read(failure.world, k);
        let (mut decision, premium) = match pricing {
            Inquiry::Tempo(m) | Inquiry::NetOnly(m) => m.acquire(
                context,
                forecast,
                prices,
                left,
                cash,
                matches!(pricing, Inquiry::NetOnly(_)),
                read,
            ),
            Inquiry::Horizon(m, pacing) => {
                m.acquire(context, forecast, prices, left, cash, pacing, read)
            }
            Inquiry::Quota(m, quota) => quota.acquire(
                accounts.limit,
                cash,
                prices[2],
                || m.test_value(context, forecast),
                read,
            ),
            Inquiry::Joint(policy, pair) | Inquiry::Unit(policy, pair) => {
                let (_, premium) = policy.terms(prices, left, *cash, reserve::Pacing::Dynamic);
                if matches!(pricing, Inquiry::Unit(..)) {
                    pair.acquire::<1>(context, forecast.p, prices, premium, cash, read)
                } else {
                    pair.acquire::<3>(context, forecast.p, prices, premium, cash, read)
                }
            }
            Inquiry::Slot(pair, quota) => quota.acquire(
                accounts.limit,
                cash,
                prices[2],
                || pair.values(&context.features([None; 3]), forecast.p)[2],
                read,
            ),
            Inquiry::Scarcity(m, mode) => {
                m.acquire(context, forecast, prices, left, cash, mode, read)
            }
            Inquiry::Outlook(m, base, mode) => {
                m.acquire(context, forecast, prices, left, cash, (base, mode), read)
            }
            Inquiry::Regret(models, mode) => models.regret.acquire(
                context,
                forecast,
                prices,
                left,
                cash,
                (&models.scarcity, &models.outlook, mode),
                read,
            ),
            Inquiry::Realize(models, mode) => models.realize.acquire(
                context,
                forecast,
                prices,
                left,
                cash,
                (&models.prior.scarcity, &models.prior.outlook, mode),
                read,
            ),
            Inquiry::Launch(models, mode) => models
                .policy
                .acquire(context, forecast, prices, left, cash, models, mode, read),
            Inquiry::Orient(model, base, observer, mode) => model.acquire(
                context,
                forecast,
                prices,
                left,
                cash,
                (base, observer, mode),
                read,
            ),
            Inquiry::Pathway(model, base, mode) => {
                model.acquire(context, forecast, prices, left, cash, (base, mode), read)
            }
            Inquiry::Sequence(models, mode) => {
                let base = &models.prior.prior;
                models.sequence.acquire(
                    context,
                    forecast,
                    prices,
                    left,
                    cash,
                    (&base.scarcity, &base.outlook, mode),
                    read,
                )
            }
            Inquiry::Fixed(m, failures, pooled) => {
                let (bid, cutoffs) = m.fixed(context, forecast, pooled);
                revert_trial::Quota {
                    failures,
                    cutoffs: Some(cutoffs),
                }
                .acquire(accounts.limit, cash, prices[2], || bid, read)
            }
            Inquiry::Pivot(m, pacing) => {
                m.acquire(context, forecast, prices, left, cash, pacing, read)
            }
        };
        let [a, b, c] = forecast.p;
        let features = context.features(decision.evidence);
        let (prediction, confidence) = self
            .net
            .diagnosis(&features, &[a, b, c, a * a, b * b, c * c]);
        let threshold = self.net.threshold;
        decision.cause = (threshold < 1. && confidence >= threshold).then_some(prediction);
        Paid {
            before,
            after: *cash,
            premium,
            choice: self.finish(failure, decision, prediction, confidence),
        }
    }

    fn finish(
        &self,
        failure: &Failure<'_>,
        decision: Decision,
        prediction: u8,
        confidence: f64,
    ) -> Choice {
        let [obs, cross, test] = decision.evidence;
        let actions = failure.incident.continuation(
            failure.world,
            &self.controller,
            obs,
            cross,
            test.map(|r| (failure.context.test, r)),
        );
        Choice {
            decision,
            prediction,
            confidence,
            actions,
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

#[derive(Clone, Copy)]
enum Experiment<'a> {
    Joint,
    Cost,
    Scarcity(&'a scarcity::Model),
    Outlook(&'a outlook::Model, &'a scarcity::Model),
    Regret(&'a regret_trial::Models),
    Realize(&'a realize_trial::Models),
    Sequence(&'a sequence_trial::Models),
    Pathway(&'a pathway_trial::Models),
    Launch(&'a launch_trial::Models),
    Orient(&'a orient_trial::Models),
}

#[derive(Clone, Copy)]
enum Correction<'a> {
    Pivot,
    Review(&'a review::Model),
    Revert(&'a review::Model, &'a revert::Model),
    Joint(
        &'a review::Model,
        &'a revert::Model,
        &'a joint::Model,
        Experiment<'a>,
    ),
}

#[derive(Clone, Copy)]
enum Trial<'a> {
    Horizon,
    Recheck(&'a Schedule),
    Switch(&'a gate::Gate),
    Revise(&'a gate::Gate, &'a revise::Model, revise_trial::Mode),
    Trust(&'a gate::Gate, &'a revise::Model, &'a trust::Model),
    Pivot(
        &'a gate::Gate,
        &'a revise::Model,
        &'a trust::Model,
        &'a pivot::Model,
        Correction<'a>,
    ),
}

enum Design<'a> {
    Original,
    Repeat(&'a Rule),
    Balance(&'a Rule, &'a Calibration),
    Tempo(
        &'a Calibration,
        &'a Opportunity,
        Option<(&'a Reserve, Trial<'a>)>,
    ),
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

pub(crate) fn tempo(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    study(
        out,
        seed,
        streams,
        Design::Tempo(&Calibration::load()?, &Opportunity::load()?, None),
    )
}

pub(crate) fn horizon(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    trial(out, seed, streams, Trial::Horizon)
}

pub(crate) fn recheck(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    trial(out, seed, streams, Trial::Recheck(&Schedule::load()?))
}

pub(crate) fn switch(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    trial(out, seed, streams, Trial::Switch(&gate::Gate::load()?))
}

pub(crate) fn revise(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    revision(out, seed, streams, revise_trial::Mode::Main)
}

pub(crate) fn revise_recheck(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    revision(out, seed, streams, revise_trial::Mode::Recheck)
}

fn revision(out: &mut impl Write, seed: u32, streams: u32, mode: revise_trial::Mode) -> Result<()> {
    trial(
        out,
        seed,
        streams,
        Trial::Revise(&gate::Gate::load()?, &revise::Model::load()?, mode),
    )
}

pub(crate) fn trust(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    let revision = revise::Model::load()?;
    trial(
        out,
        seed,
        streams,
        Trial::Trust(
            &gate::Gate::load()?,
            &revision,
            &trust::Model::load(&revision)?,
        ),
    )
}

pub(crate) fn pivot(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    correction(out, seed, streams, Correction::Pivot)
}

pub(crate) fn review(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    correction(
        out,
        seed,
        streams,
        Correction::Review(&review::Model::load()?),
    )
}

pub(crate) fn revert(out: &mut impl Write, seed: u32, streams: u32, balanced: bool) -> Result<()> {
    let model = if balanced {
        revert::Model::balanced()?
    } else {
        revert::Model::load()?
    };
    correction(
        out,
        seed,
        streams,
        Correction::Revert(&review::Model::load()?, &model),
    )
}

pub(crate) fn joint(out: &mut impl Write, seed: u32, streams: u32, cost: bool) -> Result<()> {
    experiment(
        out,
        seed,
        streams,
        if cost {
            Experiment::Cost
        } else {
            Experiment::Joint
        },
    )
}

pub(crate) fn scarcity(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    experiment(
        out,
        seed,
        streams,
        Experiment::Scarcity(&scarcity::Model::load()?),
    )
}

pub(crate) fn outlook(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    experiment(
        out,
        seed,
        streams,
        Experiment::Outlook(&outlook::Model::load()?, &scarcity::Model::load()?),
    )
}

pub(crate) fn regret(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    experiment(
        out,
        seed,
        streams,
        Experiment::Regret(&regret_trial::Models::load()?),
    )
}

pub(crate) fn realize(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    experiment(
        out,
        seed,
        streams,
        Experiment::Realize(&realize_trial::Models::load()?),
    )
}

pub(crate) fn sequence(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    experiment(
        out,
        seed,
        streams,
        Experiment::Sequence(&sequence_trial::Models::load()?),
    )
}

pub(crate) fn pathway(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    experiment(
        out,
        seed,
        streams,
        Experiment::Pathway(&pathway_trial::Models::load()?),
    )
}

pub(crate) fn launch(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    experiment(
        out,
        seed,
        streams,
        Experiment::Launch(&launch_trial::Models::load()?),
    )
}

pub(crate) fn orient(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    experiment(
        out,
        seed,
        streams,
        Experiment::Orient(&orient_trial::Models::load()?),
    )
}

fn experiment(out: &mut impl Write, seed: u32, streams: u32, design: Experiment<'_>) -> Result<()> {
    correction(
        out,
        seed,
        streams,
        Correction::Joint(
            &review::Model::load()?,
            &revert::Model::balanced()?,
            &joint::Model::load()?,
            design,
        ),
    )
}

fn correction(out: &mut impl Write, seed: u32, streams: u32, mode: Correction<'_>) -> Result<()> {
    let revision = revise::Model::load()?;
    trial(
        out,
        seed,
        streams,
        Trial::Pivot(
            &gate::Gate::load()?,
            &revision,
            &trust::Model::load(&revision)?,
            &pivot::Model::load()?,
            mode,
        ),
    )
}

fn trial(out: &mut impl Write, seed: u32, streams: u32, trial: Trial<'_>) -> Result<()> {
    study(
        out,
        seed,
        streams,
        Design::Tempo(
            &Calibration::load()?,
            &Opportunity::load()?,
            Some((&Reserve::load()?, trial)),
        ),
    )
}

fn study(out: &mut impl Write, seed: u32, streams: u32, design: Design<'_>) -> Result<()> {
    let study = Study::load()?;
    let filter = &study.old.net.observer;
    let trial = match design {
        Design::Tempo(_, _, Some((_, trial))) => Some(trial),
        _ => None,
    };
    let (recheck, gate, revision, trust_model) = match trial {
        Some(Trial::Recheck(s)) => (Some(s), None, None, None),
        Some(Trial::Switch(g)) => (None, Some(g), None, None),
        Some(Trial::Revise(g, m, mode)) => (None, Some(g), Some((m, mode)), None),
        Some(Trial::Trust(g, m, t) | Trial::Pivot(g, m, t, ..)) => {
            (None, Some(g), Some((m, revise_trial::Mode::Main)), Some(t))
        }
        _ => (None, None, None, None),
    };
    let (pivot_model, review_model, revert_model, joint_model) = match trial {
        Some(Trial::Pivot(_, _, _, m, mode)) => match mode {
            Correction::Pivot => (Some(m), None, None, None),
            Correction::Review(r) => (Some(m), Some(r), None, None),
            Correction::Revert(r, v) => (Some(m), Some(r), Some(v), None),
            Correction::Joint(r, v, j, design) => (Some(m), Some(r), Some(v), Some((j, design))),
        },
        _ => (None, None, None, None),
    };
    for stream in 0..streams {
        let mut history = History::default();
        let mut previous = Drift::new(filter);
        let mut switching = gate.map(|g| (g, g.initial()));
        let mut revising = revision.map(|(m, mode)| (m, m.initial(), mode));
        let mut trusting = trust_model.map(|m| (m, m.initial()));
        let mut pivoting = pivot_model.map(|m| (m, m.initial()));
        let mut reverting = revert_model.map(|m| (m, m.initial()));
        let mut failures = 0;
        let (rule, mut tracker, mut motion, mut lead) = match design {
            Design::Original => (None, None, None, None),
            Design::Repeat(r) => (Some(r), None, None, None),
            Design::Balance(r, c) => (Some(r), Some((c, c.plastic.initial())), None, None),
            Design::Tempo(c, o, trial) => (
                None,
                Some((c, c.plastic.initial())),
                Some((o, o.speed.initial())),
                trial.map(|(r, _)| (r, r.lead.initial())),
            ),
        };
        let mut accounts = vec![Accounts::new(PRICES[2], 600)];
        if recheck.is_none() {
            accounts.push(Accounts::new(PRICES[2], 1200));
            accounts.push(Accounts::new(PRICES[0], 600));
        }
        for tick in 0..180 {
            let snapshot = history.snapshot(&study.net.observer.context);
            let drift = previous.snapshot(filter).features();
            let balanced = tracker
                .as_ref()
                .map(|(c, state)| (*c, c.plastic.predict(state)));
            let tempo = motion
                .as_ref()
                .map(|(o, state)| (*o, o.speed.predict(state)));
            let horizon = lead
                .as_ref()
                .zip(tempo)
                .map(|((r, state), (_, prior))| (*r, r.lead.predict(state, prior)));
            let (switch, revise) = match (&switching, tempo, horizon) {
                (Some((g, state)), Some((_, prior)), Some((_, forecast))) => {
                    let belief = g.predict(state, prior, forecast);
                    let revised =
                        revising
                            .as_ref()
                            .map(|(m, state, mode)| revise_trial::Prediction {
                                model: m,
                                mode: *mode,
                                prior: belief,
                                adjusted: m.predict(state, prior, forecast, belief),
                            });
                    (Some(belief), revised)
                }
                _ => (None, None),
            };
            let trust = match (&trusting, revise, horizon) {
                (Some((m, state)), Some(prediction), Some((_, forecast))) => Some((
                    *m,
                    m.predict(state, prediction.adjusted, prediction.prior, forecast),
                )),
                _ => None,
            };
            let (pivot, revert, joint) = match (&pivoting, trust, revise, horizon) {
                (Some((m, state)), Some((_, baseline)), Some(prediction), Some((_, forecast))) => {
                    let revised = prediction.adjusted;
                    let prior = prediction.prior;
                    let corrected = m.predict(state, baseline, revised, prior, forecast);
                    let x = state.inputs(baseline, revised, prior, forecast);
                    let review = review_model.map(|r| r.predict(&x, baseline.p, corrected.p));
                    let revert = reverting.as_mut().zip(review).map(|((v, memory), choice)| {
                        revert_trial::Prediction {
                            policy: &m.policy,
                            cutoffs: &v.cutoffs,
                            original: baseline.p,
                            review: choice.p,
                            forecast: v.predict(memory, &x, corrected.p),
                        }
                    });
                    let joint = joint_model.zip(revert).map(|((model, design), earlier)| {
                        (
                            design,
                            joint_trial::Prediction {
                                model,
                                earlier,
                                forecast: model.predict(&x, earlier.forecast.p),
                            },
                        )
                    });
                    (
                        Some(pivot_trial::Prediction {
                            model: m,
                            corrected,
                            review,
                        }),
                        revert,
                        joint,
                    )
                }
                _ => (None, None, None),
            };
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
                let runs = accounts
                    .iter_mut()
                    .map(|a| match (balanced, tempo, horizon, rule) {
                        (_, Some((opportunity, prior)), Some((reserve, forecast)), _) => {
                            let f = horizon::Frame {
                                opportunity,
                                prior,
                                reserve,
                                forecast,
                            };
                            if let Some((design, next)) = joint {
                                match design {
                                    Experiment::Cost => {
                                        Comparison::Cost(f.cost(&study, a, &failure, next))
                                    }
                                    Experiment::Joint => Comparison::Joint(
                                        f.joint(&study, a, &failure, next, failures),
                                    ),
                                    Experiment::Scarcity(model) => Comparison::Scarcity(
                                        f.scarcity(&study, a, &failure, next, model, failures),
                                    ),
                                    Experiment::Outlook(model, base) => Comparison::Outlook(
                                        f.outlook(&study, a, &failure, next, model, base),
                                    ),
                                    Experiment::Regret(models) => Comparison::Regret(
                                        f.regret(&study, a, &failure, next, models),
                                    ),
                                    Experiment::Realize(models) => Comparison::Realize(
                                        f.realize(&study, a, &failure, next, models),
                                    ),
                                    Experiment::Sequence(models) => Comparison::Sequence(
                                        f.sequence(&study, a, &failure, next, models),
                                    ),
                                    Experiment::Pathway(models) => Comparison::Pathway(
                                        f.pathway(&study, a, &failure, next, models),
                                    ),
                                    Experiment::Launch(models) => Comparison::Launch(
                                        f.launch(&study, a, &failure, next, models),
                                    ),

                                    Experiment::Orient(models) => Comparison::Orient(
                                        f.orient(&study, a, &failure, next, models),
                                    ),
                                }
                            } else if let Some(next) = revert {
                                Comparison::Revert(f.revert(&study, a, &failure, next, failures))
                            } else if let Some((prediction, baseline)) = revise.zip(trust) {
                                if let Some(next) = pivot {
                                    Comparison::Pivot(
                                        f.pivot(&study, a, &failure, prediction, baseline, next),
                                    )
                                } else {
                                    Comparison::Trust(f.trust(
                                        &study, a, &failure, prediction, baseline.0, baseline.1,
                                    ))
                                }
                            } else if let Some(prediction) = revise {
                                f.revise(&study, a, &failure, prediction)
                            } else if let Some(belief) = switch {
                                Comparison::Switch(f.switch(&study, a, &failure, belief))
                            } else if let Some(schedule) = recheck {
                                Comparison::Recheck(f.recheck(&study, a, &failure, schedule))
                            } else {
                                Comparison::Horizon(f.run(&study, a, &failure))
                            }
                        }
                        (Some((calibration, prior)), Some((opportunity, forecast)), None, _) => {
                            let f = tempo::Frame {
                                calibration,
                                prior,
                                opportunity,
                                forecast,
                            };
                            Comparison::Tempo(f.run(&study, a, &failure))
                        }
                        (Some((calibration, prior)), None, None, Some(rule)) => {
                            let f = balance::Frame {
                                calibration,
                                rule,
                                prior,
                            };
                            Comparison::Balanced(f.run(&study, a, &failure))
                        }
                        _ => Comparison::Earlier(study.run(a, &failure, rule)),
                    })
                    .collect();
                failures += 1;
                (Some(runs), Some(record(&w, &study.controller, &e, c)))
            };
            // A continuation must finish before any of its signals can be used.
            let completed = tempo.map(|_| echo(&w, passed));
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
                        echo: completed,
                        record,
                    },
                    snapshot: Forecast {
                        original: snapshot,
                        balanced: balanced.map(|(_, prior)| prior),
                        tempo: tempo.map(|(_, forecast)| forecast),
                        horizon: horizon.map(|(_, forecast)| forecast),
                        switch,
                        revise: revise.map(|p| p.adjusted),
                        trust: trust.map(|(_, forecast)| forecast),
                        pivot: pivot.map(|p| p.corrected),
                        review: pivot.and_then(|p| p.review),
                        revert: revert.map(|p| p.forecast),
                        joint: joint.map(|(_, p)| p.forecast),
                    },
                    runs,
                },
            )?;
            writeln!(out)?;
            let symbol = 2 * usize::from(expected != emitted) + usize::from(passed);
            history.advance(symbol);
            if let Some((c, state)) = &mut tracker {
                c.plastic.advance(state, symbol);
            }
            if let Some((o, state)) = &mut motion {
                let changed = usize::from(expected != emitted);
                let input = match completed.flatten() {
                    None => changed,
                    Some(n) => 2 + 5 * changed + usize::from(n),
                };
                // The update sees this receipt and the forecast made before it.
                if let (Some((r, memory)), Some((_, prior))) = (&mut lead, tempo) {
                    r.lead.advance(memory, prior, input);
                }
                if let (Some((g, state)), Some(belief)) = (&mut switching, switch) {
                    g.advance(state, belief, input);
                }
                if let (Some((m, state, _)), Some(prediction)) = (&mut revising, revise) {
                    m.advance(state, prediction.adjusted, input);
                }
                if let (Some((m, state)), Some((_, estimate))) = (&mut trusting, trust) {
                    m.advance(state, estimate, input);
                }
                if let (Some((m, state)), Some((revision, _))) = (&mut pivoting, revision) {
                    m.advance(state, revision, input);
                }
                o.speed.advance(state, input);
            }
            previous.advance(filter, passed, expected != emitted);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
