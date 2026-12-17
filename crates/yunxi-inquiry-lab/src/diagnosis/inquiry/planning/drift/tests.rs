// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use serde_json::Value;

#[test]
fn every_stream_starts_clean_and_only_completed_receipts_update_the_prior() {
    let p = Policies::load().unwrap();
    let model = Model::load().unwrap();
    let filter = &p.net.observer;
    let mut output = vec![];
    evaluate(&mut output, 37, 2).unwrap();
    let mut rows = output
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty());
    let mut after_success = false;
    for stream in 0..2 {
        let mut history = History::new(filter);
        let mut previous_passed = false;
        for tick in 0..96 {
            let row: Value = serde_json::from_slice(rows.next().unwrap()).unwrap();
            let prior = history.snapshot(filter);
            let serialized: Value =
                serde_json::from_slice(&serde_json::to_vec(&prior).unwrap()).unwrap();
            assert_eq!(row["prior"], serialized);
            let (id, phase, w) = World::sequence(37, stream, tick, true);
            let event = Incident::begin(&w, &model);
            let (expected, emitted) = event.receipt();
            assert_eq!(row["world"], id);
            assert_eq!(row["phase"], phase);
            assert_eq!(row["passed"], event.passed());
            assert_eq!(row["expected"], expected);
            assert_eq!(row["emitted"], emitted);
            if event.passed() {
                assert!(row.get("runs").is_none() && row.get("x").is_none());
            } else {
                let c = event.context(w.original());
                let (d, k, _) = p.decide(&c, PRICES[0], prior, |i| c.read(&w, i));
                let executed = &row["runs"][0]["dynamic"];
                assert_eq!(executed["path"], serde_json::json!(d.path));
                assert_eq!(executed["prediction"], k);
                after_success |= previous_passed;
            }
            previous_passed = event.passed();
            history.advance(filter, previous_passed, expected != emitted);
        }
    }
    assert!(after_success);
    assert!(rows.next().is_none());
}

#[test]
fn each_probe_uses_only_the_receipts_already_paid_for() {
    let model = Model::load().unwrap();
    let p = Policies::load().unwrap();
    let state = History::new(&p.net.observer).snapshot(&p.net.observer);
    let mut lengths = [false; 3];
    for tick in 30..62 {
        let (_, _, w) = World::sequence(37, 2, tick, true);
        let event = Incident::begin(&w, &model);
        if event.passed() {
            continue;
        }
        let c = event.context(w.original());
        for prices in [PRICES[0], PRICES[2], [u16::MAX; 3]] {
            let mut evidence = [None; 3];
            let mut trace = vec![];
            let mut mask = 0;
            let (d, k, confidence) = p.decide(&c, prices, state, |i| {
                let x = c.features(evidence);
                let quote = trace.is_empty().then_some(prices);
                let gains = p.net.values(&x, &state.features(), quote);
                assert_eq!(p.previous.frozen.decide(gains, prices, mask), Some(i as u8));
                let reading = c.read(&w, i);
                assert!(evidence[i].replace(reading).is_none());
                mask |= 1 << i;
                trace.push(i as u8);
                reading
            });
            assert_eq!(d.path, trace);
            assert_eq!(d.evidence, evidence);
            let x = c.features(evidence);
            let quote = trace.is_empty().then_some(prices);
            let gains = p.net.values(&x, &state.features(), quote);
            assert_eq!(p.previous.frozen.decide(gains, prices, mask), None);
            assert_eq!((k, confidence), p.net.diagnosis(&x, &state.features()));
            assert_eq!(d.cause, (confidence >= p.net.threshold).then_some(k));
            lengths[trace.len()] = true;
        }
    }
    assert_eq!(lengths, [true; 3]);
}

#[test]
fn matched_controls_use_their_own_memory_and_actions() {
    let model = Model::load().unwrap();
    let p = Policies::load().unwrap();
    let filter = &p.net.observer;
    let mut h = History::new(filter);
    let reset = h.snapshot(filter);
    let mut distinct = [false; 3];
    for tick in 0..62 {
        let (_, _, w) = World::sequence(37, 1, tick, true);
        let event = Incident::begin(&w, &model);
        let prior = h.snapshot(filter);
        let (expected, emitted) = event.receipt();
        h.advance(filter, event.passed(), expected != emitted);
        if event.passed() || !prior.learning {
            continue;
        }
        let fixed = Snapshot {
            local: reset.local,
            ..prior
        };
        let c = event.context(w.original());
        let runs = p.run(&w, &event, &model, &c, prior);
        let r = record(&w, &model, &event, c);
        let c = &r.context;
        for (run, prices) in runs.into_iter().zip([PRICES[0], PRICES[2], [3, 55, 24]]) {
            assert_eq!(run.prices, prices);
            let read = |i| r.readings[i];
            for (choice, state) in [
                (&run.dynamic, prior),
                (&run.reset, reset),
                (&run.no_local, fixed),
            ] {
                let (d, prediction, confidence) = p.decide(c, prices, state, read);
                assert_eq!(choice.decision.path, d.path);
                assert_eq!(choice.decision.cause, d.cause);
                assert_eq!(choice.prediction, prediction);
                assert_eq!(choice.confidence, confidence);
            }
            for (choice, guard) in [(&run.planned, None), (&run.guarded, Some(&p.guard))] {
                let d = p
                    .previous
                    .decide_with_guard(c, prices, Strategy::Planned, guard, read);
                assert_eq!(choice.decision.path, d.path);
                assert_eq!(choice.decision.cause, d.cause);
                let estimate = p.previous.estimate(&c.features(d.evidence));
                assert_eq!(choice.confidence, estimate.trust);
                let prob = estimate.posterior;
                assert_eq!(
                    prob[usize::from(choice.prediction) - 1],
                    prob.into_iter().fold(0., f64::max)
                );
            }
            for choice in [
                &run.dynamic,
                &run.reset,
                &run.no_local,
                &run.planned,
                &run.guarded,
            ] {
                let mask = choice
                    .decision
                    .path
                    .iter()
                    .fold(0usize, |m, i| m | (1 << i));
                assert_eq!(choice.actions, r.branches[mask].actions);
            }
            distinct[0] |= run.dynamic.confidence != run.reset.confidence;
            distinct[1] |= run.dynamic.confidence != run.no_local.confidence;
            distinct[2] |= run.planned.decision.path != run.guarded.decision.path;
        }
    }
    assert_eq!(distinct, [true; 3]);
}

#[test]
fn review_reuses_the_dynamic_evidence_without_altering_execution() {
    let p = Policies::load().unwrap();
    let table = Review::decode(
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/drift/review.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/drift/review.sha256"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/drift/model.sha256"
        )),
    )
    .unwrap();
    let rows = |produce: fn(&mut Vec<u8>, u32, u32) -> Result<()>| {
        let mut bytes = vec![];
        produce(&mut bytes, 37, 2).unwrap();
        serde_json::Deserializer::from_slice(&bytes)
            .into_iter::<Value>()
            .collect::<serde_json::Result<Vec<_>>>()
            .unwrap()
    };
    let original = rows(evaluate);
    let mut audited = rows(reviewed);
    let (mut kept, mut rejected, mut different) = (false, false, false);
    for row in &mut audited {
        if row["passed"] == true {
            continue;
        }
        let learning = row["prior"]["learning"].as_bool().unwrap();
        let x: [[f64; 32]; 7] = serde_json::from_value(row["x"].clone()).unwrap();
        for run in row["runs"].as_array_mut().unwrap() {
            // Index the independent recorder by the dynamic purchases, even if
            // the old policy would have acquired different evidence here.
            let dynamic = &run["dynamic"];
            let mask = dynamic["path"]
                .as_array()
                .unwrap()
                .iter()
                .fold(0usize, |mask, i| mask | (1 << i.as_u64().unwrap()));
            let (_, prob) = p.previous.frozen.infer(&x[mask]);
            let peak = prob.into_iter().fold(0., f64::max);
            let second = prob.iter().position(|&q| q == peak).unwrap() as u8 + 1;
            different |= run["planned"]["prediction"] != second;
            let confidence = dynamic["confidence"].as_f64().unwrap();
            let cause: Option<u8> = serde_json::from_value(dynamic["cause"].clone()).unwrap();
            let expected = cause.filter(|&k| table.accepts(learning, second == k, confidence));
            kept |= expected.is_some();
            rejected |= cause.is_some() && expected.is_none();
            let fields = run.as_object_mut().unwrap();
            assert_eq!(fields.remove("second_opinion").unwrap(), second);
            assert_eq!(
                fields.remove("reviewed").unwrap(),
                serde_json::json!({"cause":expected})
            );
        }
    }
    assert!(kept && rejected && different);
    assert_eq!(original.len(), 192);
    assert_eq!(audited.len(), original.len());
    for (before, after) in original.iter().zip(&audited) {
        assert_eq!(before, after);
    }
}
