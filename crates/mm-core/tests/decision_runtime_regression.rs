//! Engine decision and WAL regressions for deterministic admission.
use mm_core::joint::certificate::{Basis, Bound, Contract};

#[test]
fn nonzero_tail_error_is_included_in_rigorous_certificate() {
    let hash = "a".repeat(64);
    let bound = |money| {
        Some(Bound {
            money,
            basis: Basis::Analytic {
                argument_hash: hash.clone(),
            },
        })
    };
    let contract = Contract {
        information_hash: hash.clone(),
        model_hash: hash.clone(),
        observation_hash: hash.clone(),
        domain_hash: hash.clone(),
        action_mapping_hash: hash.clone(),
        terminal_hash: hash.clone(),
        risk_hash: hash.clone(),
        expires_ns: 1,
        terminal: bound(2.),
        operators: vec![bound(3.)],
        policy_suboptimality: bound(7.),
        scope_gap: bound(11.),
        event_tail: bound(100.),
        path_error: bound(5.),
        nonexpansive_argument: Some(hash.clone()),
        implementable_policy_argument: Some(hash),
        maximum_stages: Some(1),
    };
    let certificate = contract.certificate().unwrap();
    assert!(certificate.rigorous);
    assert_eq!(certificate.value_error, Some(110.));
    assert_eq!(certificate.lifted_policy_regret, Some(238.));
    let mut unknown = contract;
    unknown.event_tail = None;
    assert!(!unknown.certificate().unwrap().rigorous);
    assert_eq!(unknown.certificate().unwrap().value_error, None);
}
