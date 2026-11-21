//! Contract counterexamples only. Never publish these test rows as observations.
use super::*;
use serde_json::json;

fn dataset() -> Dataset {
    let hash = "a".repeat(64);
    let other = "b".repeat(64);
    let command = |id, seq, outcome, forecast| {
        json!({
            "proposal_sha256":hash,"artifact_sha256":hash,"command":{"id":id,"after_ack":[],"action":{"Post":{"key":{"id":id,"generation":1},"side":1,"price":100,"lots":5}}},
            "decision":{"wal_sequence":seq,"core_sequence":seq,"clock_ns":seq},
            "prepared":{"wal_sequence":seq,"core_sequence":seq,"clock_ns":seq},"expires_ns":200,
            "endpoint":{"wal_sequence":seq+1,"core_sequence":seq+1,"clock_ns":seq+1},"outcome":outcome,"forecast":forecast
        })
    };
    let row = json!({
        "source_artifact_sha256":hash,"contract_sha256":hash,"mode":0,"action_id":"post","template_sha256":hash,
        "candidate_sha256":hash,"support_sha256":hash,"decision_state_sha256":hash,"frozen_proposal_sha256":hash,"pre_action_predictor":null,
        "attempts":[{"command_id":10,"wal_sequence":2,"core_sequence":2,"attempt_ns":2}],"proposal_wal_sequence":1,"proposal_sequence":1,
        "decision_ns":1,"expires_ns":200,"command_ids":[10],"command_outcomes":[],"order_ids":[10],"prepare_ns":1,"first_attempt_ns":2,
        "commands_resolved":false,"attempted_commands":1,"filled_quantity":2,"fills":[{"trade":{"symbol":"TEST","id":30,"side":1,"quantity":2,"price":100,"fee":null,"fee_residual":0},
        "booking":{"post_command_id":10,"order_id":10,"wal_sequence":3,"original_exposure_known":true},"receive_ns":3,"source":"private/TRADE_LITE","evidence_hash":hash}],"partial_fill":true,"cancel_pending":true,"unknown_interval":true,
        "fee_atoms":0,"fee_residual":0,"missing_fee_fills":1,"mature_ns":12,"mature_mark_atoms":100,"censoring":"closed","identified":false
    });
    let mut d: Dataset = serde_json::from_value(json!({"format":FORMAT,"wal_path":"contract-test","wal_sha256":hash,"maturity_ns":10,
        "observations":[row],"dispatch":[command(10,1,"durable_attempt",json!({"Unavailable":{"reason":"outside support"}})),
        command(11,20,"withdrawn_unsent",json!(null)),command(12,40,"censored_at_wal_cut",json!(null))],"refused":{},"last_wal_sequence":41,"last_sequence":41,"last_clock_ns":41,"caveats":[]})).unwrap();
    let mut scope = DecisionScope::from_mature(&d.observations[0]);
    let mut unsent = scope.clone();
    unsent.command_ids = vec![11];
    unsent.key.support_sha256 = other;
    let mut cut = unsent.clone();
    cut.command_ids = vec![12];
    scope.first_active_censor = Some(Intervention {
        order: OrderKey {
            id: 10,
            generation: 1,
        },
        post_command_id: 10,
        command_id: 13,
        wal_sequence: 4,
        attempt_ns: 4,
    });
    d.decision_scopes = Some(BTreeMap::from([(1, scope), (20, unsent), (40, cut)]));
    d.p2_evidence = Some(derive(&d).unwrap());
    d
}

#[test]
fn frozen_release_join_preserves_distinct_units_and_overlap() {
    let d: Dataset = serde_json::from_slice(&serde_json::to_vec(&dataset()).unwrap()).unwrap();
    let report = from_frozen(&d).unwrap();
    let plan = QualificationPlan {
        minimum_train_samples: 1,
        minimum_holdout_samples: 1,
        maximum_tail_loss_atoms: 0,
        valid_from_ns: 42,
        valid_until_ns: 43,
        maximum_evidence_age_ns: 42,
    };
    let (scores, release_report) = score_with_coverage(&d, 0.5, &plan).unwrap();
    assert_eq!(release_report, report);
    assert!(scores[0].evidence_summary.is_none());
    let c = &report.groups[0].counts;
    assert_eq!(
        (
            c.attempted_commands,
            c.mature_partial_fill_decisions,
            c.booked_fill_quantity_atoms_at_maturity,
            c.actively_censored_decisions
        ),
        (1, 1, 2, Some(1))
    );
    assert_eq!(report.groups[0].mature_fill_support, FillSupport::OwnSample);
    let unattempted = &report.groups[1];
    assert_eq!(
        (
            unattempted.counts.confirmed_unsent_commands,
            unattempted.counts.dispatch_censored_commands,
            unattempted.counts.mature_decisions
        ),
        (1, 1, 0)
    );
    assert_eq!(
        unattempted.mature_fill_support,
        FillSupport::ExtrapolationRequired
    );
    let mut unseen = unattempted.key.clone();
    unseen.support_sha256 = "c".repeat(64);
    assert_eq!(
        report.mature_fill_support(&unseen, 10),
        FillSupport::ExtrapolationRequired
    );
    assert_eq!(
        report.mature_fill_support(&unseen, 20),
        FillSupport::Unidentified
    );
    unseen.contract_sha256 = "d".repeat(64);
    assert_eq!(
        report.mature_fill_support(&unseen, 10),
        FillSupport::Unidentified
    );
}

#[test]
fn intervened_or_reconciled_fills_remain_booked_without_direct_support() {
    for history in [true, false] {
        let mut d = dataset();
        let fill = &mut d.observations[0].fills[0];
        if history {
            fill.source = Some("private/history".into());
        } else {
            let b = fill.booking.as_mut().unwrap();
            b.original_exposure_known = false;
            b.wal_sequence = 5;
            fill.receive_ns = Some(5);
        }
        d.p2_evidence = Some(derive(&d).unwrap());
        let r = from_frozen(&d).unwrap();
        assert_eq!(r.groups[0].counts.mature_fill_decisions, 1);
        assert_eq!(r.groups[0].mature_fill_support, FillSupport::Unidentified);
    }
}

#[test]
fn tampered_summary_and_crossed_boundaries_refused() {
    let mut d = dataset();
    d.p2_evidence.as_mut().unwrap().groups[0]
        .counts
        .attempted_commands = 9;
    assert!(from_frozen(&d).is_err());
    let mut d = dataset();
    d.observations[0].fills[0]
        .booking
        .as_mut()
        .unwrap()
        .wal_sequence = 4;
    assert!(from_frozen(&d).is_err());
    let mut d = dataset();
    d.dispatch.remove(1);
    assert!(from_frozen(&d).is_err());
}

#[test]
fn legacy_freeze_exposes_unknown_intervention_and_unscoped_dispatch() {
    let mut d = dataset();
    d.format = LEGACY.into();
    d.p2_evidence = None;
    d.decision_scopes = None;
    d.observations[0].fills[0].booking = None;
    let r = from_frozen(&d).unwrap();
    assert_eq!(r.unscoped_dispatch_commands, 2);
    assert_eq!(r.groups[0].counts.actively_censored_decisions, None);
    assert_eq!(r.groups[0].mature_fill_support, FillSupport::Unidentified);
}
