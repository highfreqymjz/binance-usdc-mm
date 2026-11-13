use mm_core::joint::{
    Budget,
    connected::{Request, compile_interruptible},
    inference::{Belief, HiddenModel},
};
#[test]
fn connected_fixtures_have_current_parameter_hashes_and_cancel_before_work() {
    for bytes in [
        include_str!("fixtures/structural-hawkes.json"),
        include_str!("fixtures/structural-pending.json"),
    ] {
        let value: serde_json::Value = serde_json::from_str(bytes).unwrap();
        let job = &value["solve_connected"];
        let model: HiddenModel = serde_json::from_value(job["model"].clone()).unwrap();
        let belief: Belief = serde_json::from_value(job["belief"].clone()).unwrap();
        let budget: Budget = serde_json::from_value(job["budget"].clone()).unwrap();
        let request: Request = serde_json::from_value(job["request"].clone()).unwrap();
        assert_eq!(belief.kernel_sha256, model.fingerprint().unwrap());
        model.validate(&budget).unwrap();
        belief.validate(&model, &budget).unwrap();
        assert_eq!(
            compile_interruptible(&model, &belief, &request, &budget, || true).unwrap_err(),
            "connected compilation cancelled"
        );
        let mut old = job["model"].clone();
        old["change_rates"] = serde_json::json!([0.1]);
        assert!(serde_json::from_value::<HiddenModel>(old).is_err());
    }
}

#[test]
fn controller_validates_unsearched_schedule_economics() {
    use mm_core::joint::controller::{self, Identity, RiskLimits};
    let value: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/structural-hawkes.json")).unwrap();
    let job = &value["solve_connected"];
    let model: HiddenModel = serde_json::from_value(job["model"].clone()).unwrap();
    let belief: Belief = serde_json::from_value(job["belief"].clone()).unwrap();
    let budget: Budget = serde_json::from_value(job["budget"].clone()).unwrap();
    let request: Request = serde_json::from_value(job["request"].clone()).unwrap();
    let mut changed = request.clone();
    changed.simulation.initial_cash += 1.;
    let identity = Identity {
        venue: "synthetic".into(),
        account: "test".into(),
        instrument: "test".into(),
        settlement_currency: "USDC".into(),
        rules_version: 1,
        model_version: 1,
        mandate_version: 1,
    };
    let limits = RiskLimits {
        path_hit_probability: 1.,
        tail_alpha: 0.95,
        maximum_loss_es: 1000.,
        minimum_margin: 0.,
        maximum_requests: 100,
    };
    assert!(
        controller::solve(
            &identity,
            &model,
            &belief,
            &[request, changed],
            &limits,
            1,
            &budget
        )
        .is_err()
    );
}

/// Schedules and root actions are compared on the frozen policy's value on
/// the disjoint holdout seeds, and connected::solve reports every root with
/// its in-sample (optimistic) and holdout values.
#[test]
fn controller_and_connected_select_on_holdout_values() {
    use mm_core::joint::controller::{self, Identity, RiskLimits};
    let value: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/structural-hawkes.json")).unwrap();
    let job = &value["solve_connected"];
    let model: HiddenModel = serde_json::from_value(job["model"].clone()).unwrap();
    let belief: Belief = serde_json::from_value(job["belief"].clone()).unwrap();
    let budget: Budget = serde_json::from_value(job["budget"].clone()).unwrap();
    let request: Request = serde_json::from_value(job["request"].clone()).unwrap();
    let report = mm_core::joint::connected::solve(&model, &belief, &request, &budget).unwrap();
    assert_eq!(report.roots.len(), request.actions[0].len());
    let selected = report
        .roots
        .iter()
        .find(|r| report.solution.action[0].as_ref() == Some(&r.action))
        .unwrap();
    assert_eq!(
        report.holdout.objective_usdc,
        selected.holdout.objective_usdc
    );
    assert_eq!(report.holdout.unsupported_paths, 0);
    let identity = Identity {
        venue: "synthetic".into(),
        account: "test".into(),
        instrument: "test".into(),
        settlement_currency: "USDC".into(),
        rules_version: 1,
        model_version: 1,
        mandate_version: 1,
    };
    let limits = RiskLimits {
        path_hit_probability: 1.,
        tail_alpha: 0.95,
        maximum_loss_es: 1000.,
        minimum_margin: 0.,
        maximum_requests: 100,
    };
    let proposal =
        controller::solve(&identity, &model, &belief, &[request], &limits, 10, &budget).unwrap();
    assert_eq!(proposal.holdout.unsupported_paths, 0);
    assert_eq!(
        proposal.holdout.objective_usdc,
        selected.holdout.objective_usdc
    );
}
