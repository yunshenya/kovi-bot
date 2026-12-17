// SPDX-License-Identifier: GPL-3.0-only
use super::*;

#[test]
fn option_changes_first_probe_and_only_purchased_evidence_resolves_the_cause() {
    let model = Model::load().unwrap();
    let p = Policy::load().unwrap();
    let w = World::practice(2);
    let c = Incident::begin(&w, &model).context(w.original());
    let stop = p.decide(&c, [20, 65, 50], Strategy::Planned, |_| {
        panic!("unpaid read")
    });
    assert!(stop.path.is_empty() && stop.cause.is_none());
    assert_eq!(stop.evidence, [None; 3]);

    // A probe with a negative standalone gain can enable a useful second test.
    let run = |strategy| {
        let mut trace = Vec::new();
        let mut evidence = [None; 3];
        let d = p.decide(&c, [4, 12, 10], strategy, |i| {
            let value = c.read(&w, i);
            assert!(evidence[i].replace(value).is_none());
            trace.push(i as u8);
            value
        });
        assert_eq!(trace, d.path);
        assert_eq!(evidence, d.evidence);
        d
    };
    let planned = run(Strategy::Planned);
    let myopic = run(Strategy::Myopic);
    assert_eq!(planned.path.len(), 2);
    assert_eq!(myopic.path, planned.path[1..]);
    assert!(p.planner.gain(&c.features([None; 3]))[planned.path[0] as usize] < 0.);
    assert!(planned.cause.is_some());
}

#[test]
fn second_purchase_depends_on_the_observed_result() {
    let model = Model::load().unwrap();
    let p = Policy::load().unwrap();
    let w = World::practice(6);
    let c = Incident::begin(&w, &model).context(w.original());
    // Hold the failure and prices fixed, varying just the first reading.
    let paths = [0, 1, 2, 3].map(|value| {
        let mut reads = Vec::new();
        let d = p.decide(&c, [4, 12, 10], Strategy::Planned, |i| {
            assert!(!reads.contains(&(i as u8)));
            reads.push(i as u8);
            if reads.len() == 1 {
                value
            } else {
                c.read(&w, i)
            }
        });
        assert_eq!(d.path, reads);
        d.path
    });
    assert!(paths.iter().all(|path| path.first() == paths[0].first()));
    assert!(paths.iter().any(|path| path.len() == 1));
    assert!(paths.iter().any(|path| path.len() == 2));
}

#[test]
fn replay_matches_live_execution_and_each_control() {
    let model = Model::load().unwrap();
    let p = Policy::load().unwrap();
    let mut seen = [false; 7];
    let mut differs = [false; 4];
    for id in [2, 6, 9, 11, 13, 23, 27] {
        let w = World::practice(id);
        let event = Incident::begin(&w, &model);
        let c = event.context(w.original());
        let runs: Vec<_> = PRICES
            .into_iter()
            .chain([[3, 55, 24]])
            .map(|prices| execute(&w, &event, &c, &p, &model, prices))
            .collect();
        let r = record(&w, &model, &event, c);
        let initial = p.planner.gain(&r.x[0]);
        let (_, prior) = p.frozen.infer(&r.x[0]);
        let margin = p.planner.reserve() * (1. - p.planner.trust(&r.x[0], prior));
        for run in runs {
            let prices = run.prices;
            assert_eq!(run.option, p.planner.option(&r.x[0], prices));
            let replay = |option: [f64; 3], reserve: f64, frozen: bool| {
                let gains = std::array::from_fn(|i| initial[i] - reserve + option[i].max(0.));
                let Some(i) = p.frozen.decide(gains, prices, 0) else {
                    return vec![];
                };
                let next = if frozen {
                    initial
                } else {
                    p.planner.gain(&r.x[1 << i])
                };
                let mut path = vec![i];
                path.extend(p.frozen.decide(next, prices, 1 << i));
                path
            };
            let d = run.decision;
            assert_eq!(d.path, replay(run.option, margin, false));
            assert_eq!(run.myopic, replay([0.; 3], margin, false));
            assert_eq!(run.unguarded, replay(run.option, 0., false));
            assert_eq!(run.frozen, replay(run.option, margin, true));
            assert_eq!(
                run.legacy,
                choose(&p.frozen, &r.context, prices, Mode::Adaptive, |i| r
                    .readings[i])
                .path
            );
            for (flag, path) in
                differs
                    .iter_mut()
                    .zip([run.myopic, run.unguarded, run.frozen, run.legacy])
            {
                *flag |= path != d.path;
            }

            let mask = d.path.iter().fold(0usize, |m, i| m | (1 << i));
            seen[mask] = true;
            assert_eq!(
                d.evidence,
                std::array::from_fn(|i| (mask & (1 << i) != 0).then_some(r.readings[i]))
            );
            assert_eq!(run.actions, r.branches[mask].actions);
            let x = &r.x[mask];
            let (_, posterior) = p.frozen.infer(x);
            let peak = posterior.into_iter().fold(0., f64::max);
            let winner = posterior.iter().position(|&v| v == peak).unwrap() as u8 + 1;
            let trusted = p.planner.trust(x, posterior) >= p.planner.threshold();
            assert_eq!(d.cause, trusted.then_some(winner));
        }
    }
    assert_eq!(seen, [true; 7]);
    assert_eq!(differs, [true; 4]);
}

fn fitted_guard() -> Guard {
    Guard::decode(
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/planning/guard.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/planning/guard.sha256"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/planning/model.sha256"
        )),
    )
    .unwrap()
}

#[test]
fn guard_checks_net_surplus_and_channel_before_any_read() {
    let model = Model::load().unwrap();
    let p = Policy::load().unwrap();
    let guard = fitted_guard();
    // The first two cases cross the approval boundary when the price or
    // the reserve is omitted. The third catches the wrong source's table.
    for (id, prices) in [(2, [4, 12, 10]), (27, [4, 12, 10]), (47, [2, 45, 20])] {
        let w = World::practice(id);
        let c = Incident::begin(&w, &model).context(w.original());
        let planned = p.decide(&c, prices, Strategy::Planned, |i| c.read(&w, i));
        let first = planned.path[0];
        let i = usize::from(first);
        let x = c.features([None; 3]);
        let s = p.estimate(&x);
        let reserve = p.planner.reserve() * (1. - s.trust);
        let price = f64::from(prices[i]) / 100.;
        let net = s.gain[i] + p.planner.option(&x, prices)[i].max(0.) - reserve - price;
        assert!(net > 0. && !guard.allows(first, net));
        match id {
            2 => assert!(guard.allows(first, net + price)),
            27 => assert!(guard.allows(first, net + reserve)),
            _ => assert!(guard.allows(1, net)),
        }
        let denied = p.decide_with_guard(&c, prices, Strategy::Planned, Some(&guard), |_| {
            panic!("blocked probe read")
        });
        assert!(denied.path.is_empty());
        assert_eq!(denied.evidence, [None; 3]);
    }
}

#[test]
fn attribution_uses_original_wiring_conflict_and_final_trust() {
    let model = Model::load().unwrap();
    let p = Policy::load().unwrap();
    let guard = fitted_guard();
    for (id, prices, buys, accepts) in [
        (2, [1, 3, 2], true, true),
        (9, [1, 3, 2], true, false),
        (14, [2, 45, 20], false, true),
        (23, [4, 12, 10], true, false),
    ] {
        let w = World::practice(id);
        let c = Incident::begin(&w, &model).context(w.original());
        let d = p.decide_with_guard(&c, prices, Strategy::Planned, Some(&guard), |i| {
            c.read(&w, i)
        });
        let mismatch = c.original[c.initial as usize] != c.emitted;
        let after = p.estimate(&c.features(d.evidence));
        assert_eq!(!d.path.is_empty(), buys);
        assert_eq!(guard.accepts(mismatch, after.trust), accepts);
        assert_eq!(d.cause.is_some(), accepts);
    }
}

#[test]
fn guarded_report_replays_its_own_evidence_set() {
    let mut raw = Vec::new();
    evaluate(&mut raw, 0, 1, true, true).unwrap();
    let mut diverged = false;
    for line in raw.split(|&b| b == b'\n').filter(|s| !s.is_empty()) {
        let r: serde_json::Value = serde_json::from_slice(line).unwrap();
        if r["passed"] == true {
            assert!(r.get("runs").is_none());
            continue;
        }
        for run in r["runs"].as_array().unwrap() {
            let live = &run["cautious"];
            let path = live["decision"]["path"].as_array().unwrap();
            let mask = path
                .iter()
                .fold(0usize, |bits, a| bits | (1 << a.as_u64().unwrap()));
            assert_eq!(live["actions"], r["branches"][mask]["actions"]);
            diverged |= live["actions"] != run["actions"];
        }
    }
    assert!(diverged);
}
