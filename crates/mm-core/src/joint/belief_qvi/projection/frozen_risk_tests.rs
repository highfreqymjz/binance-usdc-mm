use super::*;

fn law() -> FilteredFspEnclosure {
    let cell = cme_fsp::ConditionalCmeState {
        theta: ThetaMeasure::new(vec![1.0]).unwrap(),
        path_risk: None,
        state: qvi::State {
            mode: 0,
            coordinates: vec![],
        },
        pending: vec![],
        order_keys: vec![],
        commands: vec![],
        command_effects: vec![],
        order_priority: vec![],
        next_priority: 0,
        accrued_wealth: 0.0,
        wealth_is_mean: false,
        accrued_wealth_bounds: Interval::point(0.0),
        covariance: None,
        unnotified: vec![],
        mass: Interval::point(0.75),
    };
    FilteredFspEnclosure {
        evidence: FspEvidence::Silence,
        continuation_anchor: None,
        command_support: None,
        normalizer: Interval::point(1.0),
        omitted_abs_wealth: None,
        omitted_delivery_slots: None,
        omitted_slot_moment: None,
        retained: vec![cell],
        omitted_weight: Interval {
            lower: 0.0,
            upper: 0.25,
        },
    }
}

#[test]
fn omitted_paths_can_all_hit_or_all_survive() {
    let p = law()
        .conditional_path_risk_bound(|_| Ok(Some(Interval::point(0.5))))
        .unwrap()
        .unwrap();
    assert!(p.lower <= 0.375 && p.upper >= 0.625);
    assert!(p.lower > 0.374999 && p.upper < 0.625001);
}

#[test]
fn unknown_or_invalid_retained_risk_never_becomes_zero() {
    assert!(
        law()
            .conditional_path_risk_bound(|_| Ok(None))
            .unwrap()
            .is_none()
    );
    assert!(
        law()
            .conditional_path_risk_bound(|_| Ok(Some(Interval::point(1.1))))
            .is_err()
    );
}
