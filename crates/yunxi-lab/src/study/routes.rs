//! T21. An immutable request and a shared incident tape feed three interventions.
//! Logging has its own random stream. Only the evaluator may read the uncensored result.
use super::{Draw, Sample, Status, Target};

pub(super) const FEATURES: [&str; 24] = [
    "records",
    "work_per_packet",
    "packets",
    "reads_cache",
    "uses_gateway",
    "repairs_cache",
    "dependency_count",
    "network_packets",
    "compute_ticks",
    "deadline",
    "budget",
    "estimated_ticks",
    "quoted_cost",
    "time_slack",
    "cost_slack",
    "cache_age",
    "gateway_queue",
    "worker_queue",
    "heartbeat_age",
    "history_count",
    "history_passes",
    "history_mean_ticks",
    "history_mean_cost",
    "history_deadline_hits",
];

#[derive(Clone, Copy)]
enum Path {
    Cloud,
    Cached,
    Reconcile,
}

#[derive(Clone)]
struct Request {
    family: &'static str,
    weight: u32,
    values: Vec<u32>,
    expected: u32,
    deadline: u32,
    budget: u32,
    cache_age: u32,
    queue: u32,
    workers: u32,
    heartbeat: u32,
}

impl Request {
    fn new(draw: &mut Draw, shift: bool) -> Self {
        let weight = if shift { 4 } else { 1 + draw.index(3) as u32 };
        let family = ["total", "alerts", "energy", "indexed"][weight as usize - 1];
        let n = 10 + draw.index(38);
        let (values, expected) = Self::feed(draw, n, weight);
        Self {
            family,
            weight,
            values,
            expected,
            deadline: 9 + draw.index(13) as u32,
            budget: 8 + draw.index(6) as u32,
            cache_age: draw.index(10) as u32,
            queue: draw.index(6) as u32,
            workers: draw.index(5) as u32,
            heartbeat: draw.index(7) as u32,
        }
    }

    fn feed(draw: &mut Draw, n: usize, weight: u32) -> (Vec<u32>, u32) {
        let mut expected = 0;
        // The ledger seals the reference while ingesting the authoritative feed.
        // Workers later see only bytes delivered over their own chosen path.
        let values = (1..=n)
            .map(|i| {
                let v = 1 + draw.index(64) as u32;
                expected += match weight {
                    1 => v,
                    2 => u32::from(v >= 33),
                    3 => v * v,
                    _ => i as u32 * v,
                };
                v
            })
            .collect();
        (values, expected)
    }

    fn quote(&self, path: Path) -> Quote {
        let packets = (self.values.len() as u32).div_ceil(8);
        let local = !matches!(path, Path::Cloud);
        let network = match path {
            Path::Cloud => packets,
            Path::Cached => 0,
            Path::Reconcile => 1,
        };
        let compute = (packets * self.weight).div_ceil(if local { 2 } else { 4 });
        // Open snapshot → read local prefix and/or gateway → reduce → verify.
        let dependencies = 3 + u32::from(local) + u32::from(network > 0);
        let cpu_queue = if local { self.workers } else { 0 };
        let transit = if network > 0 { network + self.queue } else { 0 };
        let ticks = 2 + u32::from(local) + transit + cpu_queue + compute;
        let cost = 3 + u32::from(local) + network;
        Quote {
            path,
            packets,
            local,
            network,
            compute,
            dependencies,
            ticks,
            cost,
        }
    }

    fn verify(&self, run: &Run) -> bool {
        run.elapsed <= self.deadline
            && run.cost <= self.budget
            && run.output == Some((self.values.len(), self.expected))
    }
}

struct Quote {
    path: Path,
    packets: u32,
    local: bool,
    network: u32,
    compute: u32,
    dependencies: u32,
    ticks: u32,
    cost: u32,
}

// Hidden events are sampled once per world, including a coupled outage for the
// unseen task family. The comparison never consumes a route-dependent RNG.
struct Incident {
    stale: usize,
    gateway_down: bool,
    repeat: u32,
    worker_delay: u32,
}

impl Incident {
    fn draw(req: &Request, rng: &mut Draw) -> Self {
        let brownout = req.weight == 4 && rng.chance(0.25);
        let stale = if rng.chance(0.07 * f64::from(req.cache_age)) {
            1 + rng.index(7)
        } else {
            0
        };
        Self {
            stale,
            gateway_down: brownout || rng.chance(0.025 + f64::from(req.heartbeat) * 0.045),
            repeat: if rng.chance(0.08 * f64::from(req.queue)) {
                1 + rng.index(3) as u32
            } else {
                0
            },
            worker_delay: rng.index(4) as u32 + if brownout { 7 } else { 0 },
        }
    }
}

#[derive(Clone, Copy)]
struct Run {
    elapsed: u32,
    cost: u32,
    output: Option<(usize, u32)>,
}

impl Run {
    fn step(&mut self, r: &Request, ticks: u32, fee: u32) -> bool {
        if self.cost + fee > r.budget {
            return false;
        }
        self.cost += fee;
        if self.elapsed + ticks > r.deadline {
            self.elapsed = r.deadline;
            return false;
        }
        self.elapsed += ticks;
        true
    }

    fn finish(mut self, r: &Request, q: &Quote, tape: &Incident) -> Self {
        let mut available = 0;
        if q.local {
            if !self.step(r, 1, 1) {
                return self;
            }
            available = r.values.len() - tape.stale;
        }
        if q.network > 0 {
            // A gateway timeout can hurt both the cloud and repair route.
            // Repair transfers only a suffix (at most one packet).
            let extra = if tape.gateway_down { 3 } else { tape.repeat };
            if !self.step(r, r.queue + q.network + extra * 2, q.network + extra)
                || tape.gateway_down
            {
                return self;
            }
            available = r.values.len();
        }
        let delay = if q.local {
            r.workers + tape.worker_delay
        } else {
            0
        };
        if !self.step(r, q.compute + delay, 1) {
            return self;
        }
        let rows = &r.values[..available];
        let value = match r.weight {
            1 => rows.iter().sum(),
            2 => rows.iter().filter(|&&n| n > 32).count() as u32,
            3 => rows.iter().map(|v| v.pow(2)).sum(),
            _ => rows.iter().zip(1..).map(|(v, i)| v * i).sum(),
        };
        if self.step(r, 1, 1) {
            self.output = Some((available, value));
        }
        self
    }
}

fn branch(
    req: &Request,
    q: Quote,
    tape: &Incident,
    past: &[(Request, Incident)],
    log: &mut Draw,
) -> Sample {
    // All branches first acquire a local read-only snapshot handle.
    let opened = Run {
        elapsed: 1,
        cost: 1,
        output: None,
    };
    let mut passes = 0;
    let mut ticks = 0;
    let mut spent = 0;
    let mut late = 0;
    for (job, earlier) in past {
        let run = opened.finish(job, &q, earlier);
        passes += u32::from(job.verify(&run));
        ticks += run.elapsed;
        spent += run.cost;
        late += u32::from(run.elapsed == req.deadline);
    }
    let n = past.len() as f64;
    let gateway = q.network > 0;
    let slack = f64::from(req.deadline) - f64::from(q.ticks);
    let spare = f64::from(req.budget) - f64::from(q.cost);
    let features = [
        Some(req.values.len() as f64),
        Some(req.weight.into()),
        Some(q.packets.into()),
        Some(q.local.into()),
        Some(gateway.into()),
        Some(matches!(q.path, Path::Reconcile).into()),
        Some(q.dependencies.into()),
        Some(q.network.into()),
        Some(q.compute.into()),
        Some(req.deadline.into()),
        Some(req.budget.into()),
        Some(q.ticks.into()),
        Some(q.cost.into()),
        Some(slack),
        Some(spare),
        q.local.then_some(req.cache_age.into()),
        gateway.then_some(req.queue.into()),
        q.local.then_some(req.workers.into()),
        gateway.then_some(req.heartbeat.into()),
        Some(n),
        (!past.is_empty()).then_some(passes.into()),
        (!past.is_empty()).then(|| f64::from(ticks) / n),
        (!past.is_empty()).then(|| f64::from(spent) / n),
        (!past.is_empty()).then_some(late.into()),
    ];
    let mut x = features.map(Option::unwrap_or_default).to_vec();
    x.extend(features.map(|v| f64::from(v.is_some())));
    // Two pseudo-observations from a time/cost feasibility rule, then smooth
    // with independently adjudicated prior jobs under this workload profile.
    let prior = if spare < 0.0 || slack < 0.0 {
        0.04
    } else if slack < 2.0 {
        0.45
    } else {
        0.8
    };
    let rule = (f64::from(passes) + 2.0 * prior) / (n + 2.0);

    // Synthetic missing-at-random design: the inclusion probability depends
    // only on the frozen prefix. A replan seals the old revision permanently.
    let propensity = (0.45 + 0.5 * rule).clamp(0.45, 0.95);
    let observed = log.chance(propensity);
    let completed = opened.finish(req, &q, tape);
    let oracle = req.verify(&completed);
    let (status, run) = if observed {
        (if oracle { Status::Pass } else { Status::Fail }, completed)
    } else {
        match log.index(4) {
            0 => (Status::Switched, opened),
            1 => (Status::Aborted, opened),
            // Billing and resource use are visible even if the verdict channel
            // disappears. They only lower-bound time to verified completion.
            2 => (Status::Unknown, completed),
            _ => (Status::Fault, completed),
        }
    };
    Sample {
        family: req.family,
        x,
        rule,
        target: Target::Route {
            status,
            elapsed: run.elapsed,
            cost: run.cost,
            oracle,
            propensity,
        },
    }
}

pub(super) fn generate(group: u64, shift: bool) -> Vec<Sample> {
    let mut seeds = Draw(group);
    let req = Request::new(&mut Draw(seeds.next()), shift);
    let mut old = Draw(seeds.next());
    let past: Vec<_> = (0..old.index(9))
        .map(|_| {
            let mut job = req.clone();
            (job.values, job.expected) = Request::feed(&mut old, req.values.len(), req.weight);
            (job, Incident::draw(&req, &mut old))
        })
        .collect();
    let tape = Incident::draw(&req, &mut Draw(seeds.next()));
    let mut log = Draw(seeds.next());
    [Path::Cloud, Path::Cached, Path::Reconcile]
        .into_iter()
        .map(|path| branch(&req, req.quote(path), &tape, &past, &mut log))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Request, Incident) {
        let mut req = Request::new(&mut Draw(17), false);
        req.budget = 50;
        req.deadline = 50;
        let tape = Incident {
            stale: 1,
            gateway_down: false,
            repeat: 0,
            worker_delay: 0,
        };
        (req, tape)
    }

    #[test]
    fn stale_cache_needs_a_working_gateway_and_an_independent_check() {
        let (mut req, mut tape) = fixture();
        let opened = Run {
            elapsed: 1,
            cost: 1,
            output: None,
        };
        let blocked = opened.finish(&req, &req.quote(Path::Cached), &tape);
        assert!(blocked.output.is_some() && !req.verify(&blocked));
        let repaired = opened.finish(&req, &req.quote(Path::Reconcile), &tape);
        assert!(req.verify(&repaired));
        assert!(!req.verify(&Run {
            output: Some((req.values.len(), req.expected + 1)),
            ..repaired
        }));
        tape.gateway_down = true;
        for path in [Path::Cloud, Path::Reconcile] {
            assert!(!req.verify(&opened.finish(&req, &req.quote(path), &tape)));
        }
        tape.gateway_down = false;
        req.budget = repaired.cost - 1;
        assert!(!req.verify(&opened.finish(&req, &req.quote(Path::Reconcile), &tape)));
        req.budget = repaired.cost;
        req.deadline = repaired.elapsed - 1;
        assert!(!req.verify(&opened.finish(&req, &req.quote(Path::Reconcile), &tape)));
    }

    #[test]
    fn censoring_cannot_see_future_incidents_or_bill_abandoned_steps() {
        let (req, online) = fixture();
        let offline = Incident {
            gateway_down: true,
            ..online
        };
        let mut seen = [false; 5];
        for seed in 0..256 {
            let sample = |tape| branch(&req, req.quote(Path::Cloud), tape, &[], &mut Draw(seed));
            let a = sample(&online);
            let b = sample(&offline);
            assert_eq!(a.x, b.x);
            assert_eq!(a.rule, b.rule);
            let Target::Route {
                oracle: true,
                propensity,
                status,
                elapsed,
                cost,
            } = a.target
            else {
                panic!()
            };
            let Target::Route {
                oracle: false,
                propensity: p,
                status: other,
                ..
            } = b.target
            else {
                panic!()
            };
            assert_eq!(propensity, p);
            assert!((0.45..=0.95).contains(&p));
            if status == Status::Pass {
                assert_eq!(other, Status::Fail);
                seen[0] = true;
            } else {
                assert_eq!(status, other);
                if matches!(status, Status::Switched | Status::Aborted) {
                    assert_eq!((elapsed, cost), (1, 1));
                }
                seen[match status {
                    Status::Switched => 1,
                    Status::Aborted => 2,
                    Status::Unknown => 3,
                    Status::Fault => 4,
                    _ => panic!(),
                }] = true;
            }
        }
        assert!(seen.into_iter().all(|hit| hit));
    }

    #[test]
    fn paired_features_are_masked_and_weighting_corrects_selection_bias() {
        let mut full = 0.;
        let mut observed = 0.;
        let mut hits = 0.;
        let mut weights = 0.;
        let mut weighted = 0.;
        for group in 0..2048 {
            let samples = generate(group, false);
            assert_eq!(samples.len(), 3);
            for s in &samples {
                assert_eq!(s.x.len(), 2 * FEATURES.len());
                assert_eq!(&s.x[..3], &samples[0].x[..3]);
                assert_eq!(s.x[24 + 15], s.x[3]);
                assert_eq!(s.x[24 + 16], s.x[4]);
                assert!(
                    s.x[..24]
                        .iter()
                        .zip(&s.x[24..])
                        .all(|(&x, &m)| m == 1. || (m == 0. && x == 0.))
                );
                let Target::Route {
                    status,
                    oracle,
                    propensity,
                    ..
                } = s.target
                else {
                    panic!()
                };
                full += f64::from(oracle);
                if matches!(status, Status::Pass | Status::Fail) {
                    let pass = f64::from(status == Status::Pass);
                    observed += 1.;
                    hits += pass;
                    weights += 1. / propensity;
                    weighted += pass / propensity;
                }
            }
        }
        let truth = full / (2048. * 3.);
        assert!(hits / observed - truth > 0.04);
        assert!((weighted / weights - truth).abs() < 0.025);
        assert!(generate(17, true).iter().all(|s| s.family == "indexed"));
    }
}
