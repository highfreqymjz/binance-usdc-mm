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

fn two_root_job() -> (HiddenModel, Belief, Budget, Request) {
    let value: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/structural-hawkes.json")).unwrap();
    let job = &value["solve_connected"];
    let model: HiddenModel = serde_json::from_value(job["model"].clone()).unwrap();
    let belief: Belief = serde_json::from_value(job["belief"].clone()).unwrap();
    let budget: Budget = serde_json::from_value(job["budget"].clone()).unwrap();
    let mut request: Request = serde_json::from_value(job["request"].clone()).unwrap();
    // A passive bid far behind 1000 resting lots, listed BEFORE the
    // status-quo root.
    let post: mm_core::joint::connected::Candidate = serde_json::from_value(serde_json::json!({
        "id": "post",
        "plan": {"commands": [{
            "id": 1,
            "after_ack": [],
            "action": {"Post": {"key": {"id": 1, "generation": 1}, "side": 1, "price": 98, "lots": 1}}
        }]}
    }))
    .unwrap();
    request.actions[0].insert(0, post);
    // Bucket the delivered source age so holdout observations fall inside
    // the frozen policy's support.
    request.observation_grid = Some(mm_core::joint::connected::ObservationGrid {
        reference_tick: 1.0,
        source_age_seconds: 1.0,
    });
    (model, belief, budget, request)
}
fn limits() -> mm_core::joint::controller::RiskLimits {
    mm_core::joint::controller::RiskLimits {
        path_hit_probability: 1.,
        tail_alpha: 0.95,
        maximum_loss_es: 1000.,
        minimum_margin: 0.,
        maximum_requests: 100,
    }
}
fn identity() -> mm_core::joint::controller::Identity {
    mm_core::joint::controller::Identity {
        venue: "synthetic".into(),
        account: "test".into(),
        instrument: "test".into(),
        settlement_currency: "USDC".into(),
        rules_version: 1,
        model_version: 1,
        mandate_version: 1,
    }
}

/// Review counterexample: one schedule, two root actions, a policy budget of
/// one evaluation. The first listed root consumes it, the status-quo root is
/// never evaluated, and no comparison has happened; a proposal must not be
/// issued from the evaluated subset.
#[test]
fn controller_refuses_a_proposal_when_a_root_was_not_compared() {
    use mm_core::joint::controller;
    let (model, belief, budget, request) = two_root_job();
    let result = controller::solve(
        &identity(),
        &model,
        &belief,
        std::slice::from_ref(&request),
        &limits(),
        1,
        &budget,
    );
    match result {
        Ok(p) => panic!(
            "proposal from an incomplete root comparison: {:?}",
            p.policy.solution.action[0]
        ),
        Err(e) => assert!(e.contains("before every root action"), "{e}"),
    }
    // Two evaluations are enough for one evaluation per root.
    controller::solve(
        &identity(),
        &model,
        &belief,
        std::slice::from_ref(&request),
        &limits(),
        2,
        &budget,
    )
    .unwrap();
}

/// With enough budget every root is compared against the status quo on the
/// paired holdout paths; the proposal reports the baseline holdout and keeps
/// the status quo unless a challenger's improvement has a positive lower bound.
#[test]
fn controller_compares_every_root_with_the_status_quo() {
    use mm_core::joint::{connected, controller};
    let (model, belief, budget, request) = two_root_job();
    let proposal = controller::solve(
        &identity(),
        &model,
        &belief,
        std::slice::from_ref(&request),
        &limits(),
        10,
        &budget,
    )
    .unwrap();
    assert_eq!(proposal.baseline_holdout.unsupported_paths, 0);
    let chosen = proposal.policy.solution.action[0].clone().unwrap();
    match &proposal.improvement {
        None => assert_eq!(chosen, "keep"),
        Some(d) => {
            assert_eq!(d.baseline, "keep");
            assert!(d.lower_bound_usdc > 0.0);
            // The range is the one the simulation enforces (F + U).
            assert_eq!(
                d.range_usdc,
                request
                    .simulation
                    .path_bounds
                    .as_ref()
                    .unwrap()
                    .difference_range()
            );
            let paired = connected::paired_improvement(
                &proposal.holdout,
                &proposal.baseline_holdout,
                d.range_usdc,
                d.tail_excess_usdc,
                connected::SELECTION_FAMILY_ERROR,
            )
            .unwrap()
            .unwrap();
            assert!((paired.0 - d.difference_usdc).abs() < 1e-12);
            assert!((paired.2 - d.lower_bound_usdc).abs() < 1e-12);
        }
    }
    let report = connected::solve(&model, &belief, &request, &budget).unwrap();
    assert_eq!(report.baseline, "keep");
    assert_eq!(report.roots.len(), 2);
    assert_eq!(
        report.solution.action[0].as_deref(),
        Some(chosen.as_str()),
        "controller and connected must apply the same selection rule"
    );
}

/// A candidate that fails on every scenario (a post beyond the inventory
/// limit) is rejected at its node only. The report is still a feasible
/// policy of the declared domain, so root_plan returns it; its value is a
/// lower bound (no optimality gap, no randomized upper bound), as in
/// `anytime`.
#[test]
fn rejected_candidate_leaves_a_feasible_lower_bound_plan() {
    let (model, belief, budget, mut request) = two_root_job();
    let oversize: mm_core::joint::connected::Candidate =
        serde_json::from_value(serde_json::json!({
            "id": "oversize",
            "plan": {"commands": [{
                "id": 7,
                "after_ack": [],
                "action": {"Post": {"key": {"id": 7, "generation": 1}, "side": 1, "price": 98, "lots": 1000}}
            }]}
        }))
        .unwrap();
    request.actions[0].push(oversize);
    let report = mm_core::joint::connected::solve(&model, &belief, &request, &budget).unwrap();
    assert_eq!(report.rejected.len(), 1);
    assert_eq!(report.rejected[0].action, "oversize");
    assert_eq!(report.optimality_gap, None);
    assert_eq!(report.randomized_upper_bound, None);
    assert!(report.roots.iter().all(|r| r.action != "oversize"));
    let plan = report
        .root_plan(&model, &belief, &request, belief.available_at)
        .unwrap();
    let chosen = report.solution.action[0].clone().unwrap();
    let expected = request.actions[0].iter().find(|c| c.id == chosen).unwrap();
    assert_eq!(
        serde_json::to_value(&plan).unwrap(),
        serde_json::to_value(&expected.plan).unwrap()
    );
    // Without rejections the finite tree is solved exactly.
    let (model, belief, budget, request) = two_root_job();
    let report = mm_core::joint::connected::solve(&model, &belief, &request, &budget).unwrap();
    assert!(report.rejected.is_empty());
    assert_eq!(report.optimality_gap, Some(0.0));
}

/// The structural fixture with its single channel turned into sell takes
/// whose sizes (geometric tail, mean about 1e4 lots) sweep both modelled bid
/// levels (2000 lots), and one lot of initial inventory.
fn sweeping_job() -> (HiddenModel, Belief, Budget, Request) {
    let value: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/structural-hawkes.json")).unwrap();
    let job = &value["solve_connected"];
    let mut model = job["model"].clone();
    let channel = &mut model["parameters"][0]["channels"][0];
    channel["kind"] = serde_json::json!("ConsumeBid");
    channel["cap"] = serde_json::json!(50.0);
    channel["marks"] = serde_json::json!({
        "bins": [{"lower": 1, "upper": 1, "offset": 0, "probability": 1e-9}],
        "tail_start": 2,
        "tail_probability": 1.0 - 1e-9,
        "tail_success": 1e-4,
        "tail_offset": 0
    });
    let model: HiddenModel = serde_json::from_value(model).unwrap();
    let budget: Budget = serde_json::from_value(job["budget"].clone()).unwrap();
    let fixture: Belief = serde_json::from_value(job["belief"].clone()).unwrap();
    let belief = Belief::new(&model, fixture.hypotheses[0].market.clone(), &budget).unwrap();
    let mut request: Request = serde_json::from_value(job["request"].clone()).unwrap();
    request.simulation.initial_inventory = 1;
    request.simulation.initial_delivered.inventory = 1;
    (model, belief, budget, request)
}

/// A take beyond the modelled depth used to fail the whole rollout (and
/// so every candidate of the tree). It is now an explicit out-of-support
/// branch: the path ends, is settled adversely within the price support
/// (the long lot closed at bid_floor = 98 against the mark 100, taker fee
/// 0.002) and is flagged and counted.
#[test]
fn rollout_settles_a_sweep_beyond_the_modelled_depth_adversely() {
    use mm_core::joint::control::{self, Decision, Delivered, Plan};
    let (model, belief, budget, request) = sweeping_job();
    let mut keep = |_: &Delivered| {
        Ok(Decision {
            plan: Plan::default(),
            next_review: None,
        })
    };
    let path = control::rollout(
        &model,
        &belief.hypotheses[0],
        Plan::default(),
        &request.simulation,
        &mut keep,
        1,
        &budget,
    )
    .unwrap();
    assert!(path.left_depth_support);
    let expected = 98.0 - 100.0 - 98.0 * 0.002;
    assert!(
        (path.objective - expected).abs() < 1e-9,
        "{} vs {expected}",
        path.objective
    );
    assert!(
        path.maximum_loss
            >= request.simulation.constraints.protected_wealth - (10000.0 + 98.0 - 0.196) - 1e-9
    );
    let report = mm_core::joint::connected::solve(&model, &belief, &request, &budget).unwrap();
    assert!(report.rejected.is_empty());
    assert_eq!(
        report.holdout.depth_support_exits,
        report.holdout.paths.len()
    );
    assert!(report.holdout.depth_support_exits > 0);
}

/// Review gap: the adverse settlement takes the minimum over the four
/// subsets {none, all resting own bids, all resting own asks, both} filling
/// at their limits (maker 0.001), the position closed at the worst
/// supported price (bid_floor 98 long, ask_ceiling 102 short, taker 0.002);
/// keeping only "none" passed every test because no fixture settled with
/// resting orders. One own bid at 99 and one own ask at 101 rest when the
/// first sweep leaves the modelled depth (cash 10 000, mark 100):
///   long 1:  none 98 - 0.196 - 100 = -2.196, bids (long 2)
///            -99.099 + 196 - 0.392 - 100 = -3.491, asks (flat) +0.899,
///            both (long 1) -99.099 + 100.899 + 98 - 0.196 - 100 = -0.396;
///   short 1: none -102 - 0.204 + 100 = -2.204, bids (flat) +0.901,
///            asks (short 2) 100.899 - 204 - 0.408 + 100 = -3.509,
///            both (short 1) -99.099 + 100.899 - 102 - 0.204 + 100 = -0.404,
/// so the settlement is -3.491 (all bids fill) and -3.509 (all asks fill).
#[test]
fn adverse_settlement_fills_the_worst_subset_of_resting_orders() {
    use mm_core::joint::{
        control::{self, Decision, Delivered, Plan},
        market::{OrderKey, Owner, Segment},
    };
    let (model, belief, budget, mut request) = sweeping_job();
    let mut market = belief.hypotheses[0].market.clone();
    let own = |id: u64| Segment {
        owner: Owner::Own(OrderKey { id, generation: 0 }),
        quantity: 1,
    };
    market.bids.get_mut(&99).unwrap().segments.insert(0, own(7));
    market
        .asks
        .get_mut(&101)
        .unwrap()
        .segments
        .insert(0, own(8));
    let belief = Belief::new(&model, market, &budget).unwrap();
    for (inventory, expected) in [(1, -3.491), (-1, -3.509)] {
        request.simulation.initial_inventory = inventory;
        request.simulation.initial_delivered.inventory = inventory;
        let mut keep = |_: &Delivered| {
            Ok(Decision {
                plan: Plan::default(),
                next_review: None,
            })
        };
        let path = control::rollout(
            &model,
            &belief.hypotheses[0],
            Plan::default(),
            &request.simulation,
            &mut keep,
            1,
            &budget,
        )
        .unwrap();
        assert!(path.left_depth_support);
        assert!(path.fills.is_empty(), "{:?}", path.fills);
        assert!(
            (path.objective - expected).abs() < 1e-9,
            "inventory {inventory}: {} vs {expected}",
            path.objective
        );
    }
}

/// Hard stop of `Simulation::path_bounds`: with one long lot the executable
/// value is 99 - 100 - 0.198 = -1.198 at the first check. With R = 1 the
/// path stops there, before the sweep that the unbounded path is settled
/// on (-2.196); a floor F below the stopped value flags the path; gains
/// above the cap U count as zero.
#[test]
fn hard_stop_keeps_rollouts_inside_the_declared_range() {
    use mm_core::joint::control::{self, Decision, Delivered, PathBounds, Plan};
    let mut keep = |_: &Delivered| {
        Ok(Decision {
            plan: Plan::default(),
            next_review: None,
        })
    };
    let (model, belief, budget, mut request) = sweeping_job();
    let mut run = |simulation: &control::Simulation, belief: &Belief, model: &HiddenModel| {
        control::rollout(
            model,
            &belief.hypotheses[0],
            Plan::default(),
            simulation,
            &mut keep,
            1,
            &budget,
        )
        .unwrap()
    };
    request.simulation.path_bounds = None;
    let unbounded = run(&request.simulation, &belief, &model);
    assert!(unbounded.left_depth_support && !unbounded.stopped);
    assert!((unbounded.objective - (-2.0 - 98.0 * 0.002)).abs() < 1e-9);
    let bounds = |floor: f64| PathBounds {
        stop_loss_usdc: 1.0,
        loss_floor_usdc: floor,
        gain_cap_usdc: 1.0,
    };
    // The settled sweep lies inside the population bound -L_max that the
    // comparisons charge for undrawn paths (Q = 100: L_max = 1 + 3702).
    let worst = bounds(3.0)
        .worst_path_loss(&request.simulation, [&belief.hypotheses[0].market])
        .unwrap();
    assert!((worst - 3703.0).abs() < 1e-9, "{worst}");
    assert!(unbounded.objective >= -worst);
    request.simulation.path_bounds = Some(bounds(3.0));
    let stopped = run(&request.simulation, &belief, &model);
    assert!(stopped.stopped && !stopped.left_depth_support && !stopped.outside_bounds);
    let expected = -1.0 - 99.0 * 0.002;
    assert!(
        (stopped.objective - expected).abs() < 1e-9,
        "{}",
        stopped.objective
    );
    request.simulation.path_bounds = Some(bounds(1.1));
    assert!(run(&request.simulation, &belief, &model).outside_bounds);
    // Gain cap: the fixture without events, the lot marked at 90 and closed
    // at 99 gains 8.802; the objective counts 1.
    let value: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/structural-hawkes.json")).unwrap();
    let job = &value["solve_connected"];
    let quiet: HiddenModel = serde_json::from_value(job["model"].clone()).unwrap();
    let mut market = belief.hypotheses[0].market.clone();
    market.mark_price = 90.0;
    let cheap = Belief::new(&quiet, market, &budget).unwrap();
    request.simulation.path_bounds = Some(bounds(3.0));
    let capped = run(&request.simulation, &cheap, &quiet);
    assert_eq!(capped.objective, 1.0);
    assert!((capped.truncated_gain_usdc - (9.0 - 99.0 * 0.002 - 1.0)).abs() < 1e-9);
}

/// One long lot in a quiet book (bids 98/99, asks 101/102) with buy takes
/// of one lot at about 20/s. Roots: keep (the lot is sold at the end into
/// the 99 bid: 99 - 100 - 0.198 = -1.198) or offer it inside the spread at
/// 100 (filled by the first take: -0.1 maker fee; otherwise canceled and
/// sold at 99).
fn offer_job() -> (HiddenModel, Belief, Budget, Request) {
    let value: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/structural-hawkes.json")).unwrap();
    let job = &value["solve_connected"];
    let mut model = job["model"].clone();
    let channel = &mut model["parameters"][0]["channels"][0];
    channel["kind"] = serde_json::json!("ConsumeAsk");
    channel["cap"] = serde_json::json!(40.0);
    channel["marks"] = serde_json::json!({
        "bins": [{"lower": 1, "upper": 1, "offset": 0, "probability": 1.0 - 1e-9}],
        "tail_start": 2,
        "tail_probability": 1e-9,
        "tail_success": 0.5,
        "tail_offset": 0
    });
    model["parameters"][0]["excitation"] = serde_json::json!([[[0.0]]]);
    let model: HiddenModel = serde_json::from_value(model).unwrap();
    let budget: Budget = serde_json::from_value(job["budget"].clone()).unwrap();
    let fixture: Belief = serde_json::from_value(job["belief"].clone()).unwrap();
    let belief = Belief::new(&model, fixture.hypotheses[0].market.clone(), &budget).unwrap();
    let mut request: Request = serde_json::from_value(job["request"].clone()).unwrap();
    request.simulation.initial_inventory = 1;
    request.simulation.initial_delivered.inventory = 1;
    let offer: mm_core::joint::connected::Candidate = serde_json::from_value(serde_json::json!({
        "id": "offer",
        "plan": {"commands": [{
            "id": 1,
            "after_ack": [],
            "action": {"Post": {"key": {"id": 1, "generation": 1}, "side": -1, "price": 100, "lots": 1}}
        }]}
    }))
    .unwrap();
    request.actions[0].insert(0, offer);
    // One decision at the belief time: every path resolves in the root's
    // leaf, so in-sample and holdout values are complete (no observation
    // can fall outside a frozen continuation).
    request.review_times.truncate(1);
    request.actions.truncate(1);
    request.simulation.horizon = request.simulation.continuation_end;
    (model, belief, budget, request)
}

/// End-to-end root selection with nonzero, different root values. The
/// offer is better on every in-sample path (in-sample -0.1 against -1.198),
/// but two holdout paths per hypothesis certify nothing (fewer than
/// MINIMUM_HOLDOUT_PATHS, and the Clopper-Pearson hit bound on two paths
/// exceeds the 0.05 hit limit), so both connected::solve and the
/// controller keep the status quo. Selecting on the in-sample value would
/// propose the offer.
#[test]
fn controller_and_connected_do_not_select_on_in_sample_values() {
    use mm_core::joint::{connected, controller};
    let (model, belief, budget, request) = offer_job();
    let report = connected::solve(&model, &belief, &request, &budget).unwrap();
    let value = |action: &str| {
        report
            .roots
            .iter()
            .find(|r| r.action == action)
            .unwrap()
            .clone()
    };
    let (offer, keep) = (value("offer"), value("keep"));
    assert!((keep.in_sample_usdc - (-1.0 - 99.0 * 0.002)).abs() < 1e-9);
    assert!(offer.in_sample_usdc > keep.in_sample_usdc + 1.0);
    assert!(offer.holdout.objective_usdc.unwrap() != 0.0);
    assert!(keep.holdout.objective_usdc.unwrap() != 0.0);
    assert_eq!(keep.holdout.unsupported_paths, 0);
    assert_eq!(report.solution.action[0].as_deref(), Some("keep"));
    assert!(report.improvement.is_none());
    let proposal = controller::solve(
        &identity(),
        &model,
        &belief,
        std::slice::from_ref(&request),
        &limits(),
        10,
        &budget,
    )
    .unwrap();
    assert_eq!(proposal.policy.solution.action[0].as_deref(), Some("keep"));
    assert!(proposal.improvement.is_none());
    assert_eq!(
        proposal.baseline_holdout.objective_usdc,
        keep.holdout.objective_usdc
    );
}

/// Review supplement: the positive side of the root selection, end to end.
/// offer_job with takes at 6/s, 400 holdout paths, inventory limit Q = 1 and
/// tight bounds (stop R = 1.5, floor F = 2, cap U = 0.5). keep is -1.198 on
/// every path; the offer is -0.1 when a take fills it (295 of the 400 paths)
/// and -1.198 otherwise, so the paired difference is 1.098 or 0 with mean
/// 0.809775 and sample variance 1.098^2 * (295 * 105 / 400^2) * 400 / 399 =
/// 0.233982. Undrawn paths can end below -F: `PathBounds::worst_path_loss`
/// with Q = 1, u = 1, [b, a] = [98, 102], maker 0.001, taker 0.002 gives
///   D1 = 12 + 0.004 * 102 = 12.408,  D2 = 12 + 0.002 * 102 = 12.204,
///   J = D1 + D2 + 12.408 = 37.02,  L_max = R + J = 38.52,
/// an excess L_max - F = 36.52. The bound at delta = 0.025 is then
/// (independent arithmetic) the empirical Bernstein bound at delta/2 on the
/// enforced range F + U = 2.5 minus the Clopper-Pearson bound of 0 of 400
/// at delta/2 times the excess:
///   0.809775 - sqrt(2 * 0.233982 * ln 160 / 400) - 7 * 5 * ln 160 / (3 * 399)
///     - (1 - 0.0125^(1/400)) * 36.52 = 0.58432 - 0.010895 * 36.52 = 0.18643 > 0,
/// and the Clopper-Pearson hit bound of 0 hits in 400 is
/// 1 - 0.025^(1/400) = 0.00918 <= 0.05, so both entry points replace the
/// status quo and report the range F + U and the excess. A hit limit below
/// the hit bound (0.005) keeps the status quo, and a request whose hard stop
/// is not its risk loss limit is refused.
#[test]
fn controller_and_connected_replace_the_status_quo_on_the_enforced_range() {
    use mm_core::joint::{connected, control::PathBounds, controller};
    let (mut model, belief, budget, mut request) = offer_job();
    // Takes at 6/s: the offer stays unfilled on about 30% of paths.
    model.parameters[0].channels[0].cap = 12.0;
    let belief = Belief::new(&model, belief.hypotheses[0].market.clone(), &budget).unwrap();
    request.holdout_seeds = (1000..1400).collect();
    request.maximum_rollouts = 10_000;
    request.simulation.constraints.max_absolute_inventory = 1;
    request.risk_loss_usdc = 1.5;
    request.simulation.path_bounds = Some(PathBounds {
        stop_loss_usdc: 1.5,
        loss_floor_usdc: 2.0,
        gain_cap_usdc: 0.5,
    });
    let report = connected::solve(&model, &belief, &request, &budget).unwrap();
    assert_eq!(report.solution.action[0].as_deref(), Some("offer"));
    let improvement = report.improvement.as_ref().unwrap();
    assert_eq!(improvement.range_usdc, 2.5);
    assert!((improvement.tail_excess_usdc - 36.52).abs() < 1e-9);
    assert!(
        (improvement.lower_bound_usdc - 0.18643).abs() < 1e-4,
        "{}",
        improvement.lower_bound_usdc
    );
    assert!((improvement.difference_usdc - 0.809775).abs() < 1e-6);
    assert!((improvement.risk_upper_bound - 0.00918).abs() < 1e-4);
    let solve = |request: &connected::Request| {
        controller::solve(
            &identity(),
            &model,
            &belief,
            std::slice::from_ref(request),
            &limits(),
            10,
            &budget,
        )
    };
    let proposal = solve(&request).unwrap();
    assert_eq!(proposal.policy.solution.action[0].as_deref(), Some("offer"));
    let improvement = proposal.improvement.as_ref().unwrap();
    assert_eq!(improvement.range_usdc, 2.5);
    assert!((improvement.tail_excess_usdc - 36.52).abs() < 1e-9);

    // The request's own hit limit binds in both entry points.
    let mut strict = request.clone();
    strict.path_hit_probability = 0.005;
    let report = connected::solve(&model, &belief, &strict, &budget).unwrap();
    assert_eq!(report.solution.action[0].as_deref(), Some("keep"));
    assert!(report.improvement.is_none());
    let proposal = solve(&strict).unwrap();
    assert_eq!(proposal.policy.solution.action[0].as_deref(), Some("keep"));
    assert!(proposal.improvement.is_none());

    // The hard stop must be the declared risk loss limit.
    let mut loose = request.clone();
    loose.risk_loss_usdc = 1.4;
    assert!(connected::solve(&model, &belief, &loose, &budget).is_err());
}
