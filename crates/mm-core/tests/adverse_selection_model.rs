//! Adverse selection in the released model (audit C3): the conservative
//! post-fill displacement of an own fill enters the mark the fill's
//! self-financing wealth is valued against; a release that can send commands must
//! book it for every maker fill; the artifact names the estimate, and the
//! kernel refuses a model whose estimate is not the fee gate's.
//!
//! Synthetic catalog release (`support`): invented rates, not fitted, not
//! verified against any venue.
mod support;

use mm_core::{
    engine::{Engine, Event},
    joint::compile::{AdverseSelection, AdverseSelectionReset, Program},
};

const ESTIMATE: &str = "5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e";

fn with_displacement(program: &mut Program, displacement_bp: f64) {
    program.adverse_selection = Some(AdverseSelection {
        estimate_sha256: ESTIMATE.into(),
        resets: program
            .joint_wealth
            .iter()
            .map(|a| AdverseSelectionReset {
                mode: a.mode,
                flow: a.flow.clone(),
                label: a.label.clone(),
                side: 1,
                displacement_bp,
            })
            .collect(),
    });
}

#[test]
fn a_release_that_can_post_must_book_adverse_selection_for_its_maker_fills() {
    let config = support::config();
    let mut program = support::program(&config);
    program.adverse_selection = None;
    let refused = support::build(program.clone()).unwrap_err();
    assert!(refused.contains("adverse selection"), "{refused}");
    // One fill label left out is refused too.
    with_displacement(&mut program, -2.43);
    program
        .adverse_selection
        .as_mut()
        .unwrap()
        .resets
        .truncate(1);
    if program.joint_wealth.len() > 1 {
        let refused = support::build(program.clone()).unwrap_err();
        assert!(refused.contains("adverse selection"), "{refused}");
    }
    // The side must be the fill's.
    let mut program = support::program(&config);
    with_displacement(&mut program, -2.43);
    program.adverse_selection.as_mut().unwrap().resets[0].side = -1;
    assert!(support::build(program).is_err());
}

#[test]
fn the_fill_displacement_enters_the_fill_wealth_and_lowers_the_value() {
    let config = support::config();
    // The mark axis is widened so that a 1 % drop from its lower edge
    // stays on the value support.
    let widened = || {
        let mut p = support::program(&config);
        p.domain.axes[support::MARK] = vec![170.0, 220.0];
        p
    };
    let mut neutral = widened();
    with_displacement(&mut neutral, 0.0);
    let mut adverse = widened();
    with_displacement(&mut adverse, -100.0);
    let n = support::build(neutral.clone()).unwrap();
    let a = support::build(adverse.clone()).unwrap();
    // The fill is valued against a mark 1 % lower (its wealth changes, see
    // the value below); the mark coordinate itself is not jumped.
    let attachment = &adverse.joint_wealth[0];
    let mark = |release: &mm_core::contracts::ModelRelease| {
        let o = release.artifact.model.modes[attachment.mode]
            .flows
            .iter()
            .find(|f| f.id == attachment.flow)
            .unwrap()
            .observations
            .iter()
            .find(|o| o.label == attachment.label)
            .unwrap()
            .clone();
        (o.reset.scale[support::MARK], o.wealth[0][0].clone())
    };
    let (nr, nw) = mark(&n);
    let (ar, aw) = mark(&a);
    assert_eq!((nr, ar), (1.0, 1.0));
    assert_ne!(format!("{nw:?}"), format!("{aw:?}"));
    // The estimate is part of the artifact identity.
    assert_eq!(
        a.artifact.adverse_selection_sha256.as_deref(),
        Some(ESTIMATE)
    );
    assert_ne!(n.artifact_hash, a.artifact_hash);
    // A resting bid is worth less when its fill is followed by an adverse
    // move: compare the value of the mode it rests in at the release state.
    let modes = support::catalog().modes(1).unwrap();
    let rest = attachment.mode;
    let mut state = n.initial.clone();
    state.mode = rest;
    let value = |r: &mm_core::contracts::ModelRelease| {
        r.artifact
            .value
            .value(0.0, &state, &r.artifact.value.model_version)
            .unwrap()
    };
    assert!(
        value(&a) < value(&n),
        "{} !< {} in {}",
        value(&a),
        value(&n),
        modes[rest].name
    );
    // A displacement that would flip the mark's sign is refused.
    let mut broken = support::program(&config);
    with_displacement(&mut broken, -10_000.0);
    assert!(support::build(broken).is_err());
}

#[test]
fn the_kernel_refuses_a_model_whose_estimate_is_not_the_fee_gates() {
    let mut config = support::config();
    let release = support::build(support::program(&config)).unwrap();
    let mut other = config.fee_gate.adverse_selection.clone().unwrap();
    other.estimate_sha256 = "7".repeat(64);
    config.fee_gate.adverse_selection = Some(other);
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("wal"), config, 1 << 24).unwrap();
    let refused = engine
        .apply(Event::InstallContinuous {
            artifact: Box::new((*release.artifact).clone()),
            risk_resources: release.risk_resources.clone(),
        })
        .unwrap_err();
    assert!(refused.contains("adverse selection"), "{refused}");
    // The matching table installs.
    let config = support::config();
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("wal"), config, 1 << 24).unwrap();
    engine
        .apply(Event::InstallContinuous {
            artifact: Box::new((*release.artifact).clone()),
            risk_resources: release.risk_resources.clone(),
        })
        .unwrap();
}
