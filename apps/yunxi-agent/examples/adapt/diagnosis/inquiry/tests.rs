// SPDX-License-Identifier: GPL-3.0-only
use super::super::PAST;
use super::*;
use std::collections::BTreeSet;

#[test]
fn stops_without_sampling_or_reconsiders_after_the_first_reading() {
    let model = Model::load().unwrap();
    let net = load().unwrap();
    let w = World::new(6, false);
    let c = Incident::begin(&w, &model).context(w.original());
    let stop = choose(&net, &c, [20, 65, 50], Mode::Adaptive, |_| {
        panic!("unexpected read")
    });
    assert!(stop.path.is_empty() && stop.cause.is_none());
    assert_eq!(stop.evidence, [None; 3]);

    // Intervene on the first reading *only*. The same initial evidence and
    // prices should permit stopping or switching to either remaining source.
    let w = World::new(10, false);
    let c = Incident::begin(&w, &model).context(w.original());
    let mut seen = BTreeSet::new();
    for answer in 0..4 {
        let mut trace = Vec::new();
        let mut acquired = [None; 3];
        let d = choose(&net, &c, [4, 12, 10], Mode::Adaptive, |i| {
            let value = if trace.is_empty() {
                answer
            } else {
                c.read(&w, i)
            };
            assert!(acquired[i].replace(value).is_none());
            trace.push(i as u8);
            value
        });
        assert_eq!(trace.first(), Some(&1));
        assert_eq!(d.path, trace);
        assert_eq!(d.evidence, acquired);
        assert_eq!(d.cause, net.cause(net.infer(&c.features(acquired)).1));
        seen.insert(trace.get(1).copied());
    }
    assert_eq!(seen, BTreeSet::from([None, Some(0), Some(2)]));
}

#[test]
fn actual_decisions_match_branches_with_only_the_paid_evidence() {
    let model = Model::load().unwrap();
    let net = load().unwrap();
    let mut used = [false; 3];
    let mut distinct_probe = false;
    let mut differs_from_blind = false;
    let mut differs_from_frozen = false;
    // Case 6725 separates the old owner of the emitted lamp from the
    // unassisted retry. In most failed worlds the two commands coincide.
    for id in [3, 5, 6, 9, 10, 13, 15, 29, 6725] {
        let w = World::new(id, id % 2 == 1);
        let e = Incident::begin(&w, &model);
        assert!(!e.passed());
        let c = e.context(w.original());
        let runs = PRICES.map(|prices| execute(&w, &e, &c, &net, &model, prices));
        let r = record(&w, &model, &e, c);
        let emitted = w.execute(PAST, e.initial(), 0).relay;
        let old_owner = w.original().iter().position(|&v| v == emitted).unwrap() as u8;
        let retry = e.continuation(&w, &model, None, None, None)[0];
        let probe = if old_owner == e.initial() {
            retry
        } else {
            old_owner
        };
        distinct_probe |= probe != retry;
        assert_eq!(r.context.test, probe);
        let values = [w.reread(PAST), w.secondary(PAST), w.test(PAST, probe)];
        assert_eq!(r.readings, values);
        for (mask, branch) in r.branches.iter().enumerate() {
            let obs = (mask & 1 != 0).then_some(values[0]);
            let cross = (mask & 2 != 0).then_some(values[1]);
            let test = (mask & 4 != 0).then_some(values[2]);
            let x = r.x[mask];
            assert_eq!(x, r.context.features([obs, cross, test]));
            assert_eq!(x[16], f64::from(mask == 3 && values[0] == values[1]));
            assert_eq!(x[30], f64::from(mask == 5 && values[0] == values[2]));
            assert_eq!(x[31], f64::from(mask == 6 && values[1] == values[2]));
            let actions = e.continuation(&w, &model, obs, cross, test.map(|v| (probe, v)));
            assert_eq!(branch.actions, actions);
            let hits = actions
                .iter()
                .zip(r.targets)
                .filter(|&(a, t)| r.wiring[*a as usize] == t)
                .count();
            assert_eq!(branch.hits as usize, hits);
        }
        for run in runs {
            let d = run.decision;
            let mut mask = 0;
            for &i in &d.path {
                used[i as usize] = true;
                assert_eq!(
                    net.decide(net.infer(&r.x[mask]).0, run.prices, mask as u8),
                    Some(i)
                );
                mask |= 1 << i;
            }
            let (gain, posterior) = net.infer(&r.x[mask]);
            assert_eq!(net.decide(gain, run.prices, mask as u8), None);
            assert_eq!(net.cause(posterior), d.cause);
            assert_eq!(
                d.evidence,
                std::array::from_fn(|i| (mask & (1 << i) != 0).then_some(values[i]))
            );
            assert_eq!(run.actions, r.branches[mask].actions);
            differs_from_blind |= run.blind != d.path;
            differs_from_frozen |= run.frozen != d.path;
        }
    }
    assert_eq!(used, [true; 3]);
    assert!(distinct_probe && differs_from_blind && differs_from_frozen);
}
