//! The release path computes or declares every error term with its source.
//! Synthetic example model only; nothing here is evidence about a market.
use mm_core::{
    contracts::ReleaseBuild,
    joint::qvi::{ErrorBudget, ErrorSource},
};

fn example() -> serde_json::Value {
    serde_json::from_str(include_str!("fixtures/synthetic-release-build.json")).unwrap()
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
    assert_eq!(
        error.unknown_terms(),
        [
            "action_restriction",
            "belief_compression",
            "statistical",
            "structural",
            "event_tail"
        ]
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
    assert_eq!(artifact.unknown_value_errors().len(), 9);
}

/// Review9 problem A: a computed numerical term rewritten as declared,
/// with the artifact hash recomputed, used to validate. The source of a
/// numerical term now follows from the release's own domain and time
/// step: the forged release is refused by `validate` (no solve needed).
#[test]
fn a_computed_term_rewritten_as_declared_is_refused() {
    use mm_core::joint::qvi::ErrorTerm;
    let release = build(example()).unwrap();
    for term in ["interpolation", "time_discretization", "state_truncation"] {
        let mut forged = release.clone();
        let declared = Some(ErrorTerm {
            money: 1e-12,
            claim: mm_core::joint::qvi::ErrorClaim::Unknown,
            source: ErrorSource::Declared {
                evidence_sha256: "e".repeat(64),
                description: "forged".into(),
            },
        });
        let error = &mut forged.artifact.value.error;
        match term {
            "interpolation" => error.interpolation = declared,
            "time_discretization" => error.time_discretization = declared,
            _ => error.state_truncation = declared,
        }
        forged.artifact_hash = mm_core::joint::controller::fingerprint(&forged.artifact).unwrap();
        let refused = forged.validate().unwrap_err();
        assert!(
            refused.contains("numerical error terms") || refused.contains("source cannot certify"),
            "{term}: {refused}"
        );
    }
}

/// A forged measured change that keeps the right source type passes the
/// structural check, and the rebuild (`verify-release`) refuses it.
#[test]
fn a_forged_measured_change_fails_the_rebuild() {
    let release = build(example()).unwrap();
    release.verify_rebuild().unwrap();
    let mut forged = release.clone();
    let term = forged.artifact.value.error.interpolation.as_mut().unwrap();
    if let ErrorSource::GridRefinement {
        observed_change, ..
    } = &mut term.source
    {
        *observed_change = 0.0;
    }
    term.money = 0.0;
    forged.artifact_hash = mm_core::joint::controller::fingerprint(&forged.artifact).unwrap();
    forged.validate().unwrap();
    let refused = forged.verify_rebuild().unwrap_err();
    assert!(refused.contains("rebuild"), "{refused}");
    // A declared term rewritten (another amount) is refused structurally.
    let mut declared = release.clone();
    declared
        .artifact
        .value
        .error
        .structural
        .as_mut()
        .unwrap()
        .money *= 0.5;
    declared.artifact_hash = mm_core::joint::controller::fingerprint(&declared.artifact).unwrap();
    assert!(declared.validate().unwrap_err().contains("structural"));
}

/// Review9 problem G: a term without evidence stays unknown. The release
/// builds, and its gate has no bound, so it admits no new risk.
#[test]
fn an_unknown_error_input_builds_a_release_that_adds_no_risk() {
    let mut json = example();
    json["errors"]["structural"] = serde_json::json!({"unknown": "no own fills (audit D2)"});
    let release = build(json).unwrap();
    assert_eq!(
        release.artifact.unknown_value_errors(),
        [
            "action_restriction",
            "belief_compression",
            "statistical",
            "structural",
            "event_tail"
        ]
    );
    assert!(release.artifact.value.error.total().is_none());
    release.validate().unwrap();
    let mut json = example();
    json["errors"]["structural"] = serde_json::json!({"unknown": " "});
    assert!(build(json).is_err(), "an unknown needs its reason");
}
