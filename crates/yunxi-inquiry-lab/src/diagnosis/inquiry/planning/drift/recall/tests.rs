// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use serde_json::Value;

fn serialized<T: Serialize>(value: &T) -> Value {
    serde_json::from_slice(&serde_json::to_vec(value).unwrap()).unwrap()
}

#[test]
fn stream_resets_and_archive_writes_follow_completed_receipts() {
    let mut output = vec![];
    evaluate(&mut output, 47, 2, false).unwrap();
    let mut rows = serde_json::Deserializer::from_slice(&output).into_iter::<Value>();
    let study = Study::load().unwrap();
    let observer = &study.old.net.observer;
    for stream in 0..2 {
        let mut archive = Bank::default();
        let mut previous = History::new(observer);
        let mut seen_return = false;
        for tick in 0..180 {
            let row = rows.next().unwrap().unwrap();
            let (id, site, phase, _, _, _, w) = World::revisit(47, stream, tick, true);
            let memory = archive.before(site, &study.net.observer);
            let prior = previous.snapshot(observer);
            assert_eq!(row["world"], id);
            assert_eq!(row["site"], site);
            assert_eq!(row["memory"], serialized(&memory));
            assert_eq!(row["prior"], serialized(&prior));
            assert_eq!(memory.old.is_none(), phase == "first");
            let event = Incident::begin(&w, &study.controller);
            let (expected, emitted) = event.receipt();
            if event.passed() {
                assert!(row.get("runs").is_none() && row.get("x").is_none());
            } else if memory.old.is_some() {
                let c = event.context(w.original());
                let runs = study.run(&w, &event, &c, memory, None, prior);
                assert_eq!(row["runs"], serialized(&runs));
                seen_return = true;
            }
            archive.observe(u8::from(event.passed()) + 2 * u8::from(expected != emitted));
            previous.advance(observer, event.passed(), expected != emitted);
        }
        assert!(seen_return);
    }
    assert!(rows.next().is_none());
}

fn check_choice<O>(
    study: &Study,
    net: &Adaptive<O>,
    state: [f64; 6],
    prices: Prices,
    r: &Record,
    choice: &Choice,
) {
    let mut evidence = [None; 3];
    let mut mask = 0;
    let decision = &choice.decision;
    // Recompute each marginal value before revealing the paid reading.
    for &channel in &decision.path {
        let quote = (mask == 0).then_some(prices);
        let gains = net.values(&r.x[mask as usize], &state, quote);
        assert_eq!(
            study.old.previous.frozen.decide(gains, prices, mask),
            Some(channel)
        );
        let i = usize::from(channel);
        assert!(evidence[i].replace(r.readings[i]).is_none());
        mask |= 1 << channel;
    }
    let x = &r.x[mask as usize];
    let gains = net.values(x, &state, (mask == 0).then_some(prices));
    assert_eq!(study.old.previous.frozen.decide(gains, prices, mask), None);
    assert_eq!(decision.evidence, evidence);
    let (k, confidence) = net.diagnosis(x, &state);
    assert_eq!(choice.prediction, k);
    assert_eq!(choice.confidence, confidence);
    assert_eq!(
        decision.cause,
        (net.threshold < 1. && confidence >= net.threshold).then_some(k)
    );
    assert_eq!(choice.actions, r.branches[mask as usize].actions);
}

#[test]
fn matched_controls_consume_distinct_memories_and_only_their_paid_evidence() {
    let study = Study::load().unwrap();
    let observer = &study.old.net.observer;
    let mut lengths = [false; 3];
    let mut differences = [false; 4];
    for stream in 0..2 {
        let mut archive = Bank::default();
        let mut previous = History::new(observer);
        for tick in 0..180 {
            let (_, site, _, _, _, _, w) = World::revisit(47, stream, tick, true);
            let memory = archive.before(site, &study.net.observer);
            let prior = previous.snapshot(observer);
            let event = Incident::begin(&w, &study.controller);
            let (expected, emitted) = event.receipt();
            archive.observe(u8::from(event.passed()) + 2 * u8::from(expected != emitted));
            previous.advance(observer, event.passed(), expected != emitted);
            if event.passed() || memory.old.is_none() {
                continue;
            }
            let c = event.context(w.original());
            let runs = study.run(&w, &event, &c, memory, None, prior);
            let r = record(&w, &study.controller, &event, c);
            for (run, prices) in runs.into_iter().zip([PRICES[0], PRICES[2], [3, 55, 24]]) {
                assert_eq!(run.prices, prices);
                let x = memory.x;
                for (choice, [a, b, c]) in [
                    (&run.selected, memory.selected),
                    (&run.fresh, memory.fresh),
                    (&run.fixed, memory.fixed),
                    (&run.soft, memory.soft),
                ] {
                    let features = [a, b, c, x[8] + x[10], x[10] + x[11], x[12]];
                    check_choice(&study, &study.net, features, prices, &r, choice);
                }
                check_choice(
                    &study,
                    &study.old.net,
                    prior.features(),
                    prices,
                    &r,
                    &run.drift,
                );
                let path = &run.selected.decision.path;
                lengths[path.len()] = true;
                for (flag, other) in differences
                    .iter_mut()
                    .zip([run.fresh, run.fixed, run.soft, run.drift])
                {
                    *flag |= path != &other.decision.path;
                }
            }
        }
    }
    assert_eq!(lengths, [true; 3]);
    assert_eq!(differences, [true; 4]);
}
