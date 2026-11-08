use binance_mm::request_budget::{
    AttemptState, Costs, CounterSnapshot, Limit, Purpose, RequestBudget, TimeRange,
};
use std::collections::BTreeMap;
fn time(lower: u64, upper: u64) -> TimeRange {
    TimeRange {
        lower_ms: lower,
        upper_ms: upper,
    }
}
fn costs(ip: u64, account: u64) -> Costs {
    [("ip".into(), ip), ("account".into(), account)]
        .into_iter()
        .filter(|(_, v)| *v > 0)
        .collect()
}
fn limits(ip: u64, account: u64) -> BTreeMap<String, Limit> {
    BTreeMap::from([
        (
            "ip".into(),
            Limit {
                window_ms: 1000,
                capacity: ip,
            },
        ),
        (
            "account".into(),
            Limit {
                window_ms: 1000,
                capacity: account,
            },
        ),
    ])
}
fn snapshots(starts: &[u64], count: u64) -> Vec<CounterSnapshot> {
    starts
        .iter()
        .flat_map(|start| {
            ["ip", "account"].map(|dimension| CounterSnapshot {
                dimension: dimension.into(),
                window_start_ms: *start,
                used: count,
            })
        })
        .collect()
}
fn budget() -> RequestBudget {
    let mut b = RequestBudget::new(1, limits(10, 6), 30, 4).unwrap();
    b.reconcile(time(0, 0), &snapshots(&[0], 0)).unwrap();
    b
}
fn bytes(b: &RequestBudget) -> Vec<u8> {
    serde_json::to_vec(b).unwrap()
}
#[test]
fn all_dimensions_reserve_atomically_and_safety_is_not_a_second_quota() {
    let mut b = budget();
    b.protect(costs(2, 1)).unwrap();
    b.reserve("quote", 1, costs(8, 5), time(1, 100), Purpose::IncreaseRisk)
        .unwrap();
    let before = bytes(&b);
    assert!(
        b.reserve(
            "too-much-account",
            1,
            costs(1, 2),
            time(1, 100),
            Purpose::Safety
        )
        .is_err()
    );
    assert_eq!(before, bytes(&b));
    b.reserve("cancel", 1, costs(2, 1), time(1, 100), Purpose::Safety)
        .unwrap();
    assert!(
        b.reserve(
            "duplicate-safety",
            1,
            costs(1, 1),
            time(1, 100),
            Purpose::Safety
        )
        .is_err()
    );
    // That concrete cancellation is now reserved; the remaining plan is empty.
    b.protect(Costs::new()).unwrap();
    b.begin_attempt("quote", 1, b.reservations["quote"].serial, time(2, 2))
        .unwrap();
    b.begin_attempt("cancel", 1, b.reservations["cancel"].serial, time(2, 2))
        .unwrap();
    assert_eq!(b.usage["ip"][&0].upper_bound().unwrap(), 10);
}
#[test]
fn uncertain_boundary_charges_both_windows_and_expires_only_at_proven_lower_bound() {
    let mut b = budget();
    b.reconcile(time(990, 1010), &snapshots(&[0, 1000], 0))
        .unwrap();
    b.reserve("boundary", 1, costs(6, 4), time(990, 1010), Purpose::Safety)
        .unwrap();
    assert_eq!(b.usage["ip"][&0].reserved, 6);
    assert_eq!(b.usage["ip"][&1000].reserved, 6);
    let before = bytes(&b);
    assert!(
        b.reserve("other", 1, costs(5, 1), time(995, 1005), Purpose::Safety)
            .is_err()
    );
    assert_eq!(before, bytes(&b));
    b.begin_attempt(
        "boundary",
        1,
        b.reservations["boundary"].serial,
        time(1000, 1001),
    )
    .unwrap();
    assert!(!b.usage["ip"].contains_key(&0));
    assert_eq!(b.usage["ip"][&1000].attempted, 6);
    b.reconcile(time(2000, 2001), &snapshots(&[2000], 0))
        .unwrap();
    assert!(!b.usage["ip"].contains_key(&1000));
}
#[test]
fn unknown_or_rejected_attempt_never_refunds_and_cannot_be_sent_twice() {
    let mut b = budget();
    b.reserve("sent", 1, costs(7, 4), time(1, 100), Purpose::Safety)
        .unwrap();
    b.begin_attempt("sent", 1, b.reservations["sent"].serial, time(2, 2))
        .unwrap();
    b.mark_unknown("sent", b.reservations["sent"].serial)
        .unwrap();
    b.mark_unknown("sent", b.reservations["sent"].serial)
        .unwrap();
    assert_eq!(b.reservations["sent"].state, AttemptState::Unknown);
    assert!(
        b.abandon_unsent("sent", b.reservations["sent"].serial)
            .is_err()
    );
    assert!(
        b.begin_attempt("sent", 1, b.reservations["sent"].serial, time(3, 3))
            .is_err()
    );
    b.resolve("sent", b.reservations["sent"].serial).unwrap();
    b.resolve("sent", b.reservations["sent"].serial).unwrap();
    assert_eq!(b.usage["ip"][&0].attempted, 7);
    assert!(
        b.reserve(
            "after-rejection",
            1,
            costs(4, 1),
            time(4, 10),
            Purpose::Safety
        )
        .is_err()
    );
    b.reserve("unsent", 1, costs(1, 1), time(4, 10), Purpose::Safety)
        .unwrap();
    b.abandon_unsent("unsent", b.reservations["unsent"].serial)
        .unwrap();
    assert_eq!(b.usage["ip"][&0].reserved, 0);
    assert!(
        b.begin_attempt("unsent", 1, b.reservations["unsent"].serial, time(5, 5))
            .is_err()
    );
}
#[test]
fn external_counters_are_conservative_without_guessing_local_overlap() {
    let mut b = budget();
    b.reserve("sent", 1, costs(3, 2), time(1, 100), Purpose::Safety)
        .unwrap();
    b.begin_attempt("sent", 1, b.reservations["sent"].serial, time(2, 2))
        .unwrap();
    b.reconcile(time(3, 3), &snapshots(&[0], 5)).unwrap();
    assert_eq!(b.usage["ip"][&0].upper_bound().unwrap(), 8);
    b.reconcile(time(4, 4), &snapshots(&[0], 1)).unwrap();
    assert_eq!(b.usage["ip"][&0].upper_bound().unwrap(), 8);
    assert!(
        b.reserve("over-account", 1, costs(1, 1), time(5, 5), Purpose::Safety)
            .is_err()
    );
}
#[test]
fn restart_and_rule_changes_require_new_evidence_and_invalidate_old_permits() {
    let mut b = budget();
    b.reserve("old", 1, costs(4, 3), time(1, 100), Purpose::Safety)
        .unwrap();
    let encoded = bytes(&b);
    let mut restored: RequestBudget = serde_json::from_slice(&encoded).unwrap();
    assert!(!restored.ready);
    assert!(
        restored
            .begin_attempt("old", 1, restored.reservations["old"].serial, time(2, 2))
            .is_err()
    );
    restored.reconcile(time(2, 2), &snapshots(&[0], 0)).unwrap();
    restored.reconfigure(2, limits(3, 2)).unwrap();
    assert!(!restored.ready);
    restored.reconcile(time(3, 3), &snapshots(&[0], 0)).unwrap();
    assert!(
        restored
            .begin_attempt("old", 1, restored.reservations["old"].serial, time(4, 4))
            .is_err()
    );
    assert!(
        restored
            .begin_attempt("old", 2, restored.reservations["old"].serial, time(4, 4))
            .is_err()
    );
    restored
        .abandon_unsent("old", restored.reservations["old"].serial)
        .unwrap();
    restored
        .reserve("new", 2, costs(3, 2), time(4, 10), Purpose::Safety)
        .unwrap();
    restored
        .begin_attempt("new", 2, restored.reservations["new"].serial, time(5, 5))
        .unwrap();
}
#[test]
fn throttle_cooldown_applies_to_safety_too_and_cannot_shrink() {
    let mut b = budget();
    b.cooldown(100);
    b.cooldown(50);
    assert_eq!(b.blocked_until_ms, 100);
    assert!(
        b.reserve("cancel", 1, costs(1, 1), time(99, 99), Purpose::Safety)
            .is_err()
    );
    b.reserve("cancel", 1, costs(1, 1), time(100, 110), Purpose::Safety)
        .unwrap();
    b.cooldown(200);
    assert!(
        b.begin_attempt("cancel", 1, b.reservations["cancel"].serial, time(101, 101))
            .is_err()
    );
    assert!(
        b.begin_attempt("cancel", 1, b.reservations["cancel"].serial, time(200, 200))
            .is_err()
    ); // expired signing/send domain
    b.abandon_unsent("cancel", b.reservations["cancel"].serial)
        .unwrap();
    b.reserve("later", 1, costs(1, 1), time(200, 201), Purpose::Safety)
        .unwrap();
}
#[test]
fn protected_demand_changes_are_rechecked_before_send() {
    let mut b = budget();
    b.reserve("quote", 1, costs(8, 4), time(1, 100), Purpose::IncreaseRisk)
        .unwrap();
    b.protect(costs(3, 2)).unwrap();
    let before = bytes(&b);
    assert!(
        b.begin_attempt("quote", 1, b.reservations["quote"].serial, time(2, 2))
            .is_err()
    );
    assert_eq!(before, bytes(&b));
    b.abandon_unsent("quote", b.reservations["quote"].serial)
        .unwrap();
    b.reserve("cancel", 1, costs(3, 2), time(2, 10), Purpose::Safety)
        .unwrap();
}
#[test]
fn malformed_intervals_limits_overflow_and_capacity_fail_closed() {
    let mut b = budget();
    let before = bytes(&b);
    for interval in [time(10, 9), time(0, 5000)] {
        assert!(
            b.reserve("bad", 1, costs(1, 1), interval, Purpose::Safety)
                .is_err()
        );
        assert_eq!(before, bytes(&b));
    }
    assert!(b.reconcile(time(1000, 1001), &snapshots(&[0], 0)).is_err());
    assert_eq!(before, bytes(&b));
    b.reconcile(time(20, 20), &snapshots(&[0], 0)).unwrap();
    assert!(b.reconcile(time(19, 19), &snapshots(&[0], 0)).is_err());
    let mut b = RequestBudget::new(1, limits(u64::MAX, u64::MAX), 1, 2).unwrap();
    b.reconcile(time(0, 0), &snapshots(&[0], u64::MAX)).unwrap();
    let before = bytes(&b);
    assert!(
        b.reserve("overflow", 1, costs(1, 1), time(0, 1), Purpose::Safety)
            .is_err()
    );
    assert_eq!(before, bytes(&b));
    let mut b = RequestBudget::new(1, limits(10, 10), 1, 2).unwrap();
    b.reconcile(time(0, 0), &snapshots(&[0], 0)).unwrap();
    b.reserve("only", 1, costs(1, 1), time(0, 1), Purpose::Safety)
        .unwrap();
    assert!(
        b.reserve("capacity", 1, costs(1, 1), time(0, 1), Purpose::Safety)
            .is_err()
    );
}

#[test]
fn finite_reference_matches_shared_admission_for_all_two_request_costs() {
    for ip1 in 1..=8 {
        for account1 in 1..=5 {
            let mut first = budget();
            first.protect(costs(2, 1)).unwrap();
            first
                .reserve(
                    "first",
                    1,
                    costs(ip1, account1),
                    time(1, 100),
                    Purpose::IncreaseRisk,
                )
                .unwrap();
            for ip2 in 1..=10 {
                for account2 in 1..=6 {
                    for attempted in [false, true] {
                        let mut b = first.clone();
                        if attempted {
                            b.begin_attempt("first", 1, b.reservations["first"].serial, time(2, 2))
                                .unwrap();
                            b.mark_unknown("first", b.reservations["first"].serial)
                                .unwrap();
                        }
                        let expected = ip1 + ip2 + 2 <= 10 && account1 + account2 < 6;
                        let before = bytes(&b);
                        let result = b.reserve(
                            "second",
                            1,
                            costs(ip2, account2),
                            time(2, 100),
                            Purpose::IncreaseRisk,
                        );
                        assert_eq!(
                            result.is_ok(),
                            expected,
                            "costs={ip1},{account1},{ip2},{account2}"
                        );
                        if result.is_err() {
                            assert_eq!(before, bytes(&b));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn dimensions_with_different_windows_and_missing_baselines_do_not_share_resets() {
    let mut ls = limits(10, 6);
    ls.get_mut("ip").unwrap().window_ms = 10000;
    let mut b = RequestBudget::new(1, ls, 20, 4).unwrap();
    b.reconcile(time(0, 0), &snapshots(&[0], 0)).unwrap();
    b.reserve("first", 1, costs(7, 4), time(1, 100), Purpose::Safety)
        .unwrap();
    b.begin_attempt("first", 1, b.reservations["first"].serial, time(2, 2))
        .unwrap();
    assert!(
        b.reserve(
            "no-baseline",
            1,
            costs(1, 1),
            time(1000, 1001),
            Purpose::Safety
        )
        .is_err()
    );
    b.reconcile(
        time(1000, 1001),
        &[
            CounterSnapshot {
                dimension: "ip".into(),
                window_start_ms: 0,
                used: 0,
            },
            CounterSnapshot {
                dimension: "account".into(),
                window_start_ms: 1000,
                used: 0,
            },
        ],
    )
    .unwrap();
    assert_eq!(b.usage["ip"][&0].attempted, 7);
    assert!(!b.usage["account"].contains_key(&0));
    assert!(
        b.reserve(
            "ip-still-full",
            1,
            costs(4, 1),
            time(1001, 1010),
            Purpose::Safety
        )
        .is_err()
    );
    b.reserve(
        "remaining",
        1,
        costs(3, 6),
        time(1001, 1010),
        Purpose::Safety,
    )
    .unwrap();
}

#[test]
fn retirement_is_window_safe_and_old_serial_cannot_target_reused_name() {
    let mut b = RequestBudget::new(1, limits(10, 6), 1, 4).unwrap();
    b.reconcile(time(0, 0), &snapshots(&[0], 0)).unwrap();
    let old = b
        .reserve("reused-name", 1, costs(1, 1), time(1, 100), Purpose::Safety)
        .unwrap();
    b.begin_attempt("reused-name", 1, old, time(2, 2)).unwrap();
    b.resolve("reused-name", old).unwrap();
    assert_eq!(b.retire_completed(time(999, 999)).unwrap(), 0);
    assert_eq!(b.retire_completed(time(1000, 1000)).unwrap(), 1);
    b.reconcile(time(1000, 1000), &snapshots(&[1000], 0))
        .unwrap();
    let new = b
        .reserve(
            "reused-name",
            1,
            costs(1, 1),
            time(1000, 1100),
            Purpose::Safety,
        )
        .unwrap();
    assert!(new > old);
    assert!(
        b.begin_attempt("reused-name", 1, old, time(1001, 1001))
            .is_err()
    );
    assert!(b.resolve("reused-name", old).is_err());
    assert!(b.abandon_unsent("reused-name", old).is_err());
    b.begin_attempt("reused-name", 1, new, time(1001, 1001))
        .unwrap();
    assert!(b.mark_unknown("reused-name", old).is_err());
    b.mark_unknown("reused-name", new).unwrap();
    assert_eq!(b.retire_completed(time(2000, 2000)).unwrap(), 0);
    assert_eq!(b.reservations["reused-name"].state, AttemptState::Unknown);
    let mut restored: RequestBudget = serde_json::from_slice(&bytes(&b)).unwrap();
    assert_eq!(restored.last_serial, new);
    assert!(!restored.ready);
    restored.resolve("reused-name", new).unwrap();
    assert_eq!(restored.retire_completed(time(2000, 2000)).unwrap(), 1);
}
