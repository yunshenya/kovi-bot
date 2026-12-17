// SPDX-License-Identifier: GPL-3.0-only
use super::*;

#[test]
fn minimal_repairs_keep_alternatives_and_joint_causes_even_without_monotonicity() {
    let fixes = |masks: &[u8]| masks.iter().fold(0u16, |bits, &m| bits | (1 << m));
    assert!(minimal(0).is_empty());
    assert!(minimal(fixes(&[0, 4, 6])).is_empty());
    assert_eq!(minimal(fixes(&[1, 8, 9])), [1, 8]);
    assert_eq!(minimal(fixes(&[3, 12])), [3, 12]);
    // No immediate subset of 15 works, but smaller subsets do.
    assert_eq!(minimal(fixes(&[1, 6, 15])), [1, 6]);
}

#[test]
fn plans_score_each_cause_ablation_separately_and_preserve_success() {
    let model = Model::load().unwrap();
    let nets = [Network::load().unwrap(), Network::retry().unwrap()];
    let keys = [
        "without_noise",
        "without_sensor",
        "without_rule",
        "without_self",
    ];
    let mut changed = [false; 4];
    let mut distinct = false;
    let mut preserved = false;
    for (id, shift) in [
        (0, false),
        (9, false),
        (13, false),
        (14, false),
        (17, false),
        (21, false),
        (3, true),
    ] {
        let event = Incident::new(&World::new(id, shift), &model);
        for (i, net) in nets.iter().enumerate() {
            let plan = Plan::decide(net, &event, i == 1);
            if event.passed() {
                assert!(plan.policies.values().all(|&k| k == 0));
                preserved = true;
                continue;
            }
            let (p, direct) = net.infer(&event.features());
            assert_eq!(plan.prediction, net.mask(p));
            assert_eq!(plan.values, net.values(p));
            let chosen = plan.policies["learned"];
            assert_eq!(chosen, best(&net.values(p)) as u8);
            assert_eq!(plan.policies["direct"], best(&direct) as u8);
            distinct |= chosen != plan.policies["direct"];
            for (j, key) in keys.iter().enumerate() {
                let reduced = std::array::from_fn(|k| if j == k { 0. } else { p[k] });
                let choice = plan.policies[*key];
                assert_eq!(choice, best(&net.values(reduced)) as u8);
                changed[j] |= choice != chosen;
            }
        }
    }
    assert!(preserved && distinct && changed == [true; 4]);
}
