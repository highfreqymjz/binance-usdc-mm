//! The release path computes or declares every error term with its source.
//! Synthetic example model only; nothing here is evidence about a market.
use mm_core::{
    contracts::ReleaseBuild,
    joint::qvi::{ErrorBudget, ErrorSource},
};

fn example() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../examples/release-build-kraken.json")).unwrap()
}

fn build(json: serde_json::Value) -> mm_core::Result<mm_core::contracts::ModelRelease> {
    serde_json::from_value::<ReleaseBuild>(json)
        .map_err(|e| e.to_string())?
        .build()
}

#[test]
fn the_release_path_gives_every_error_term_a_value_and_a_source() {
    let release = build(example()).unwrap();
    let error: &ErrorBudget = &release.artifact.value.error;
    assert!(
        error.unknown_terms().is_empty(),
        "{:?}",
        error.unknown_terms()
    );
    for (name, term) in error.terms() {
        let term = term.as_ref().unwrap();
        assert!(term.money.is_finite() && term.money >= 0.0, "{name}");
        term.validate().unwrap();
    }
    assert!(matches!(
        error.interpolation.as_ref().unwrap().source,
        ErrorSource::GridRefinement { .. }
    ));
    assert!(matches!(
        error.time_discretization.as_ref().unwrap().source,
        ErrorSource::TimeStepHalving { .. }
    ));
    assert!(matches!(
        error.state_truncation.as_ref().unwrap().source,
        ErrorSource::TruncationExtension { .. }
    ));
    for term in [
        &error.statistical,
        &error.structural,
        &error.action_restriction,
        &error.belief_compression,
        &error.event_tail,
    ] {
        let term = term.as_ref().unwrap();
        assert!(matches!(term.source, ErrorSource::Declared { .. }));
        assert!(term.money > 0.0);
    }
    // The budget is part of the artifact identity.
    let mut changed = release.artifact.clone();
    changed.value.error.statistical.as_mut().unwrap().money += 1.0;
    assert_ne!(
        mm_core::joint::controller::fingerprint(&changed).unwrap(),
        release.artifact_hash
    );
}

#[test]
fn removing_or_zeroing_any_declared_error_evidence_refuses_the_build() {
    for term in [
        "statistical",
        "structural",
        "action_restriction",
        "belief_compression",
        "event_tail",
    ] {
        let mut json = example();
        json["errors"].as_object_mut().unwrap().remove(term);
        assert!(build(json).is_err(), "{term} missing");
        let mut json = example();
        json["errors"][term]["money"] = serde_json::json!(0.0);
        assert!(build(json).is_err(), "{term} declared as zero");
        let mut json = example();
        json["errors"][term]["evidence_sha256"] = serde_json::json!("");
        assert!(build(json).is_err(), "{term} without evidence");
    }
    let mut json = example();
    json.as_object_mut().unwrap().remove("errors");
    assert!(build(json).is_err());
}

#[test]
fn a_mesh_too_large_for_the_estimation_cap_refuses_the_build() {
    let mut json = example();
    json["errors"]["maximum_nodes"] = serde_json::json!(1);
    let refused = build(json).unwrap_err();
    assert!(refused.contains("error estimate"), "{refused}");
}

#[test]
fn a_bare_compile_leaves_every_error_unknown() {
    let program: mm_core::joint::compile::Program =
        serde_json::from_value(example()["program"].clone()).unwrap();
    let artifact = program.compile().unwrap().artifact;
    assert_eq!(artifact.unknown_value_errors().len(), 8);
}
