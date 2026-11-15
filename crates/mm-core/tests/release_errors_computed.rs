//! Independent review test: the numerical error terms of a release are
//! computed from the solve, not copied. On the synthetic catalog release
//! (invented rates and rewards, not fitted to any market), recomputing the
//! interpolation term by hand gives the released number, and a different
//! time step gives a different time-discretization term. Nothing here is
//! evidence about a market.
mod support;
use mm_core::joint::{compile::ASSUMED_CONVERGENCE_ORDER, qvi};

#[test]
fn numerical_error_terms_are_recomputable_and_follow_the_step() {
    let config = support::config();
    let program = support::program(&config);
    let release = support::build(program.clone()).unwrap();
    let error = &release.artifact.value.error;
    let interpolation = error.interpolation.as_ref().unwrap().money;
    let time = error.time_discretization.as_ref().unwrap().money;
    // The catalog model is linear in its feature axes, so its
    // interpolation error is rounding noise; its time error is not.
    assert!(time > 1e-3, "{time}");
    // By hand: solve on the midpoint-refined mesh, compare at its nodes,
    // apply the Richardson factor of the assumed order.
    let artifact = &release.artifact;
    let mut refined = artifact.value.domain.clone();
    for axis in &mut refined.axes {
        *axis = qvi::refine_axis(axis).unwrap();
    }
    refined.maximum_nodes = 1_000_000;
    let fine = qvi::solve(&artifact.model, &refined, &program.numerical, None).unwrap();
    let (change, compared) =
        qvi::largest_value_change(&artifact.value, &fine, &refined.nodes().unwrap())
            .unwrap()
            .unwrap();
    assert!(compared > 0);
    let richardson = 1.0 / (1.0 - 2_f64.powf(-ASSUMED_CONVERGENCE_ORDER));
    assert!(
        (interpolation - richardson * change).abs() <= 1e-12 + 1e-9 * interpolation,
        "released {interpolation}, recomputed {}",
        richardson * change
    );
    // Same for the time term: step and CFL number halved, compared at the
    // released nodes.
    let mut halved = program.numerical.clone();
    halved.time_step /= 2.0;
    halved.cfl /= 2.0;
    halved.maximum_steps *= 2;
    let finer = qvi::solve(&artifact.model, &artifact.value.domain, &halved, None).unwrap();
    let (change, _) = qvi::largest_value_change(
        &artifact.value,
        &finer,
        &artifact.value.domain.nodes().unwrap(),
    )
    .unwrap()
    .unwrap();
    assert!(
        (time - richardson * change).abs() <= 1e-9 * time,
        "released {time}, recomputed {}",
        richardson * change
    );
    // Another time step, another time-discretization term (the step here is
    // CFL-limited, so the CFL number is halved with it).
    let mut shorter = program;
    shorter.numerical.time_step /= 2.0;
    shorter.numerical.cfl /= 2.0;
    shorter.numerical.maximum_steps *= 2;
    let other = support::build(shorter).unwrap();
    let other_time = other
        .artifact
        .value
        .error
        .time_discretization
        .as_ref()
        .unwrap()
        .money;
    assert!(
        (other_time - time).abs() > 1e-9 * time,
        "time term {time} did not move with the step ({other_time})"
    );
    eprintln!("interpolation {interpolation}; time {time} -> {other_time} at half the step");
}

/// Independent review test: a computed term may not claim less money than
/// its factor times the change it measured.
#[test]
fn a_computed_term_that_under_reports_its_measured_change_is_refused() {
    use mm_core::joint::qvi::{ErrorSource, ErrorTerm};
    let term = |money| ErrorTerm {
        money,
        claim: mm_core::joint::qvi::ErrorClaim::Empirical,
        source: ErrorSource::GridRefinement {
            nodes: 2,
            refined_nodes: 3,
            compared_points: 3,
            observed_change: 1.0,
            factor: 3.0,
        },
    };
    assert!(term(3.0).validate().is_ok());
    assert!(term(2.9).validate().is_err());
    assert!(term(1.0).validate().is_err());
    let truncation = |money| ErrorTerm {
        money,
        claim: mm_core::joint::qvi::ErrorClaim::Empirical,
        source: ErrorSource::TruncationExtension {
            extended_axes: vec![0],
            compared_points: 4,
            observed_change: 0.5,
            factor: 2.0,
            exit: None,
        },
    };
    assert!(truncation(1.0).validate().is_ok());
    assert!(truncation(0.5).validate().is_err());
}
