// SPDX-License-Identifier: GPL-3.0-only
use super::*;

#[test]
fn initial_answer_ages_the_prior_and_expires_only_the_attention_window() {
    let model = Model::load().unwrap();
    let mut gaps = [false; 2];
    for id in 0..16 {
        let w = World::new(id, false);
        let event = Incident::new(&w, &model);
        let expired = w.gap() == 12;
        gaps[usize::from(expired)] = true;
        assert_eq!(event.prior_log.len(), PAST);
        assert_eq!(event.prior.history.len(), if expired { 0 } else { PAST });
        if !event.passed() {
            assert_eq!(event.features()[18], f64::from(expired));
        }

        let mut c = Controller::new(w.original());
        for t in 0..PAST {
            c.step(&w, t, &model, Strategy::Keep);
        }
        if expired {
            for _ in 0..12 {
                c.belief.advance();
            }
        }
        let signal = w.observe(PAST, 0);
        c.belief.observe(signal);
        if !expired {
            c.belief
                .set_state(model.estimate(c.belief.state(), signal, &c.history, 0));
        }
        let action = best(&c.belief.actions());
        assert_eq!(event.proposal.initial, action as u8);
        assert_eq!(event.proposal.review, 0);
        assert_eq!(event.proposal.state, c.belief.state());
        assert_eq!(event.outcome, w.execute(PAST, action as u8, 0));
        assert_eq!(event.repeats, (!event.passed()).then(|| w.repeats()));
    }
    assert_eq!(gaps, [true; 2]);
}

#[test]
fn incident_repairs_recompute_the_action_without_changing_the_world() {
    let model = Model::load().unwrap();
    let mut effective = 0;
    for id in 0..64 {
        let w = World::new(id, id % 2 == 1);
        let event = Incident::new(&w, &model);
        let fixes = event.fixes(&w, &model);
        let (target, current) = w.truth(PAST);
        for mask in 0..16 {
            let s = w.observe(PAST, mask & 3);
            let mut b = event.prior.belief.clone();
            if mask & 8 != 0 {
                // Discard the prior on the target, keeping the existing wiring beliefs.
                let mut fresh = Belief::new(&[]);
                fresh.observe(s);
                b.set_state(fresh.state());
            } else {
                b.observe(s);
                b.set_state(model.estimate(b.state(), s, &event.prior.history, 0));
            }
            let map = if mask & 4 == 0 { current } else { w.original() };
            assert_eq!(fixes & (1 << mask) != 0, map[best(&b.actions())] == target);
            if mask.is_power_of_two() && (fixes & (1 << mask) != 0) != event.passed() {
                effective |= mask;
            }
        }
    }
    assert_eq!(effective, 15);
}

#[test]
fn reread_conditions_twice_but_backup_replaces_the_original_channel() {
    let model = Model::load().unwrap();
    for id in 0..16 {
        let w = World::new(id, true);
        let event = Incident::new(&w, &model);
        for (k, mode) in [(1, Strategy::Reread), (2, Strategy::Backup)] {
            let mut c = event.prior.clone();
            c.finish(event.signal, None, event.proposal.initial, event.outcome);
            let branch = event.follow(&w, &model, k);
            assert_eq!(branch.cost, 8 * FUTURE as u8);
            for (i, action) in branch.actions.into_iter().enumerate() {
                let t = PAST + 1 + i;
                let s = w.observe(t, 0);
                let mut b = c.estimate(&model, s, false);
                let mut next = c.belief.clone();
                let used = if k == 1 {
                    let repeat = Signal {
                        value: w.reread(t),
                        ..s
                    };
                    b.observe(repeat);
                    next.observe(repeat);
                    s
                } else {
                    let backup = Signal {
                        value: w.secondary(t),
                        quality: 0.94,
                    };
                    b.set_state(sensor(backup));
                    backup
                };
                assert_eq!(action, best(&b.actions()) as u8);
                next.observe(used);
                next.feedback(action, w.execute(t, action, 0));
                next.advance();
                c.step(&w, t, &model, mode);
                assert_eq!(c.belief.state(), next.state());
                assert_eq!(c.history.last().unwrap().signal, used);
            }
        }
    }
}

#[test]
fn wiring_audit_and_rethinking_change_follow_up_decisions() {
    let model = Model::load().unwrap();
    let mut changed = [false; 2];
    let mut tested = false;
    for id in 0..32 {
        let w = World::new(id, true);
        let event = Incident::new(&w, &model);
        let keep = event.follow(&w, &model, 0);
        for k in [3, 4] {
            let branch = event.follow(&w, &model, k);
            changed[k - 3] |= branch.actions != keep.actions;
            let mut c = event.prior.clone();
            if k == 3 {
                let mut reset = Belief::new(&[]);
                reset.set_state(c.belief.state());
                c.belief = reset;
            }
            c.finish(event.signal, None, event.proposal.initial, event.outcome);
            let mut cost = 0;
            let mut hits = 0;
            for (i, a) in branch.actions.into_iter().enumerate() {
                let t = PAST + 1 + i;
                let s = w.observe(t, 0);
                let mut b = c.estimate(&model, s, false);
                if k == 4 {
                    let raw = sensor(s);
                    b.set_state(std::array::from_fn(|j| (raw[j] + b.state()[j]) / 2.));
                }
                let extra = Initial::commit(&b, Review::Value).probe().map(|p| {
                    let value = match p {
                        Probe::Sense => w.secondary(t),
                        Probe::Test(key) => {
                            tested |= k == 3;
                            w.test(t, key)
                        }
                    };
                    cost += 8;
                    b.review(p, value);
                    (p, value)
                });
                assert_eq!(usize::from(a), best(&b.actions()));
                let out = w.execute(t, a, 0);
                hits += u8::from(out.passed);
                c.finish(s, extra, a, out);
            }
            assert_eq!((branch.cost, branch.hits), (cost, hits));
        }
    }
    assert!(tested && changed == [true; 2]);
}
