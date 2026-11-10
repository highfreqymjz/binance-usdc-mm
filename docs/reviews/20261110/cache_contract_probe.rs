use mm_core::joint::{
    controller::fingerprint,
    qvi::{Choice, Domain, State},
    value_cache::{CacheEntry, ValueCache},
};
fn domain() -> Domain {
    Domain {
        axes: vec![vec![0., 1.]],
        modes: 2,
        simplex_prefix: 0,
        maximum_nodes: 4,
    }
}
fn entry() -> CacheEntry {
    CacheEntry {
        time: 0.,
        coordinates: vec![],
        choice: Choice::Wait("keep".into()),
        value: 1.,
        continuation_value: 1.,
        operator_error_money: 0.,
        next_review: 0.1,
    }
}
#[test]
fn different_modes_must_not_alias() {
    let mut c = ValueCache::new(4).unwrap();
    let d = domain();
    c.insert(
        "v",
        0.,
        &d,
        &State {
            mode: 0,
            coordinates: vec![0.2],
        },
        entry(),
    )
    .unwrap();
    assert!(
        c.lookup(
            "v",
            0.,
            &d,
            &State {
                mode: 1,
                coordinates: vec![0.2]
            }
        )
        .unwrap()
        .is_none(),
        "different execution modes returned same cached decision"
    );
}
#[test]
fn different_states_require_error_bound_or_recompute() {
    let mut c = ValueCache::new(4).unwrap();
    let d = domain();
    c.insert(
        "v",
        0.,
        &d,
        &State {
            mode: 0,
            coordinates: vec![0.1],
        },
        entry(),
    )
    .unwrap();
    assert!(
        c.lookup(
            "v",
            0.,
            &d,
            &State {
                mode: 0,
                coordinates: vec![0.4]
            }
        )
        .unwrap()
        .is_none(),
        "different continuous states reused decision without distance error"
    );
}
#[test]
fn operational_lookup_must_not_change_semantic_identity() {
    let mut c = ValueCache::new(4).unwrap();
    let before = fingerprint(&c).unwrap();
    c.lookup(
        "v",
        0.,
        &domain(),
        &State {
            mode: 0,
            coordinates: vec![0.2],
        },
    )
    .unwrap();
    assert_eq!(
        before,
        fingerprint(&c).unwrap(),
        "cache miss counter changes serialized identity"
    );
}
