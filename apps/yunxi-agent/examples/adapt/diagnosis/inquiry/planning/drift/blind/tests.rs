// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use serde_json::Value;

fn serialized<T: Serialize>(v: &T) -> Value {
    serde_json::from_slice(&serde_json::to_vec(v).unwrap()).unwrap()
}

fn decision<O>(
    net: &Adaptive<O>,
    state: [f64; 6],
    record: &Record,
    prices: Prices,
    premium: u16,
    balance: &mut u16,
) -> Paid {
    // Reconstruct purchases from each prefix. The only read allowed is the
    // channel just selected, and the action sequence must match that branch.
    let before = *balance;
    let mut mask = 0;
    let mut path = Vec::new();
    let mut evidence = [None; 3];
    for _ in 0..2 {
        let first = (mask == 0).then_some(prices);
        let gain = net.values(&record.x[mask], &state, first);
        let mut best = 0.;
        let mut buy = None;
        for (i, price) in prices.into_iter().enumerate() {
            let cost = f64::from(price) / 100. * (1. + f64::from(premium) / 100.);
            if mask & (1 << i) == 0 && price <= *balance && gain[i] - cost > best + 1e-12 {
                best = gain[i] - cost;
                buy = Some(i);
            }
        }
        let Some(i) = buy else { break };
        *balance -= prices[i];
        path.push(i as u8);
        mask |= 1 << i;
        evidence[i] = Some(record.readings[i]);
    }
    let (prediction, confidence) = net.diagnosis(&record.x[mask], &state);
    let cause = (net.threshold < 1. && confidence >= net.threshold).then_some(prediction);
    Paid {
        before,
        after: *balance,
        premium,
        choice: Choice {
            decision: Decision {
                path,
                evidence,
                cause,
            },
            prediction,
            confidence,
            actions: record.branches[mask].actions,
        },
    }
}

#[test]
fn every_stream_restarts_history_and_independent_wallets_before_the_first_receipt() {
    let study = Study::load().unwrap();
    let filter = &study.old.net.observer;
    let mut output = vec![];
    evaluate(&mut output, 53, 2).unwrap();
    let mut rows = serde_json::Deserializer::from_slice(&output).into_iter::<Value>();
    let mut distinct = [false; 5];
    for stream in 0..2 {
        let mut wallets = [[600; 6], [1200; 6], [600; 6]];
        let mut history = History::default();
        let mut previous = Drift::new(filter);
        for tick in 0..180 {
            let row = rows.next().unwrap().unwrap();
            let (id, _, _, _, w) = World::hidden(53, stream, tick, true);
            assert_eq!(row["stream"], stream);
            assert_eq!(row["tick"], tick);
            assert_eq!(row["world"], id);
            let s = history.snapshot(&study.net.observer.context);
            assert_eq!(row["snapshot"], serialized(&s));
            let drift = previous.snapshot(filter).features();
            let event = Incident::begin(&w, &study.controller);
            let (expected, emitted) = event.receipt();
            let passed = event.passed();
            assert_eq!(row["passed"], passed);
            history.advance(usize::from(passed) + 2 * usize::from(emitted != expected));
            previous.advance(filter, passed, emitted != expected);
            if passed {
                assert!(row.get("runs").is_none() && row.get("readings").is_none());
                continue;
            }
            let r = record(&w, &study.controller, &event, event.context(w.original()));
            let names = ["adaptive", "local", "slow", "reset", "greedy", "drift"];
            let priors = [s.adaptive, s.local, s.slow, s.reset, s.adaptive];
            let runs = row["runs"].as_array().unwrap();
            assert_eq!(runs.len(), 3);
            for ((run, prices), wallet) in runs
                .iter()
                .zip([PRICES[2], PRICES[2], PRICES[0]])
                .zip(&mut wallets)
            {
                assert_eq!(run["prices"], serialized(&prices));
                for (i, name) in names.into_iter().enumerate() {
                    let balance = &mut wallet[i];
                    let premium = if name == "greedy" {
                        0
                    } else {
                        study
                            .net
                            .observer
                            .budget
                            .premium(prices, 179 - tick, *balance)
                    };
                    let paid = if name == "drift" {
                        decision(&study.old.net, drift, &r, prices, premium, balance)
                    } else {
                        let [a, b, c] = priors[i];
                        let state = [a, b, c, a * a, b * b, c * c];
                        decision(&study.net, state, &r, prices, premium, balance)
                    };
                    assert_eq!(run[name], serialized(&paid), "{stream}/{tick}/{name}");
                    if i > 0 {
                        distinct[i - 1] |= run[name]["path"] != run["adaptive"]["path"];
                    }
                }
            }
        }
    }
    assert!(rows.next().is_none());
    assert_eq!(distinct, [true; 5]);
}
