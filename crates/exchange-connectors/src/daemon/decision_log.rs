use super::*;

/// Decision notes of this turn into the run log: every record and every
/// refusal, with the chosen candidate's score and the review it is held to.
pub(super) fn emit_decision_notes(
    runlog: &crate::runlog::RunLog,
    session: &mut Session,
    state: &mm_core::engine::State,
    operating: &mut crate::operating_metrics::OperatingMetrics,
    latency: &mut crate::runlog::Latency,
) {
    let review_due = session.decision_due_since().is_some();
    record_decisions(runlog, session.take_decision_notes(), state, operating, latency, review_due);
}

pub(super) fn record_decisions(
    runlog: &crate::runlog::RunLog,
    notes: impl Iterator<Item = crate::session::DecisionNote>,
    state: &mm_core::engine::State,
    operating: &mut crate::operating_metrics::OperatingMetrics,
    latency: &mut crate::runlog::Latency,
    review_due: bool,
) {
    use crate::runlog::{Category, Event as Log, Reason};
    use serde_json::json;
    for (index,note) in notes.enumerate() {
        if index == 0 {
            operating.observe(state, note.now_ns, review_due, None, latency);
        }
        operating.note_decision(&note, latency);
        if !runlog.enabled() { continue; }
        let log = |reason| Log::new(Category::Model, reason).wal_seq(note.wal_sequence).state_sequence(note.sequence);
        match &note.record {
            Some(record) => {
                let read_only = crate::session::quote_read_only();
                let prepared = if read_only { &[][..] } else { record.plan.commands.as_slice() };
                let chosen = record.decision.chosen();
                let baseline = &record.decision.evaluated[record.decision.baseline];
                let diagnostic = json!({
                    "engine_sequence": note.sequence,
                    "now_ns": note.now_ns,
                    "trigger": note.trigger,
                    "elapsed_ns": note.elapsed_ns,
                    "cut_ns": note.cut_ns,
                    "ingress_receive_ns": note.ingress_receive_ns,
                    "applied_at_ns": note.applied_at_ns,
                    "due_ns": note.due_ns,
                    "hawkes": note.evaluated_hawkes,
                    "live_scan": record.decision.live_scan,
                    "model_sha256": record.decision.model_sha256,
                    "basis_sha256": record.decision.basis_sha256,
                    "choice": record.decision.choice,
                    "chosen": chosen.map(|c| json!({
                        "label": c.candidate.label(),
                        "action": c.candidate.kind,
                        "score": c.score,
                        "elapsed_seconds": c.elapsed_seconds,
                    })),
                    "baseline_score": baseline.score,
                    "candidates": record.decision.candidate_count(),
                    "omissions": record.decision.omitted_count(),
                    // Why candidates were left out, bounded: the reason a
                    // decision sends nothing is otherwise unrecorded.
                    "omission_reasons": record.decision.omissions.iter().take(4)
                        .map(|omission| json!([
                            omission.label(),
                            omission.reason().chars().take(200).collect::<String>()
                        ]))
                        .collect::<Vec<_>>(),
                    "horizon_seconds": record.decision.review_ns.saturating_sub(record.decision.now_ns) as f64 / 1e9,
                    "review_ns": record.review_ns,
                    "quote_read_only": read_only,
                    "proposed_commands": record.plan.commands.len(),
                    "prepared_commands": prepared.len(),
                    "prepared_command_ids": prepared.iter().map(|command| command.id).collect::<Vec<_>>(),
                    "certificate": record.certificate,
                });
                // Command evidence survives rotation of the much larger candidate trace.
                // A prepared id is not a send or fill. Join those through the ledger.
                if !prepared.is_empty() && !note.superseded {
                    let scan = record.decision.live_scan.as_ref();
                    // Keep generation-specific counts with the preparation.
                    // A prior refusal is not proof of the final loss cause.
                    let cancel_filter = record.plan.commands.iter().filter_map(|cmd| {
                        let mm_core::joint::control::Action::Cancel { key } = &cmd.action else { return None };
                        let order = state.execution.orders.get(key)?;
                        Some(json!({
                            "command": cmd.id,
                            "evaluations": order.filter_evaluations.0,
                            "refusals": order.filter_refusals.0,
                            "first_loss": order.filter_loss.0,
                            "denied_expansion": order.filter_loss.1,
                            "posterior_present": order.queue_ahead.is_some(),
                            "entry_pending": order.queue_entering,
                            "track_present": order.queue_track.is_some(),
                        }))
                    }).collect::<Vec<_>>();
                    let mut forecast = json!({
                            "qualification": record.decision.economic_qualification,
                            "cancel_filter": cancel_filter,
                            "cut_ns": note.cut_ns,
                            "certificate": record.certificate,
                            "model_sha256": record.decision.model_sha256,
                            "prepared_command_ids": diagnostic["prepared_command_ids"],
                            "chosen": diagnostic["chosen"],
                            "commands": record.plan.commands,
                            "desired_state": record.decision.desired_state,
                            "economic_quotes": scan.and_then(|x| x.evidence.economic_quotes),
                            "economic_gain_pico": scan.and_then(|x| x.evidence.economic_gain_pico),
                            "queue_window": scan.map(|x| x.evidence.queue_window),
                            "pending_dependency": scan.map(|x| x.evidence.pending_dependency),
                            "locked_side": scan.map(|x| x.evidence.locked_side),
                            "robust_fifo": scan.map(|x| x.evidence.robust_fifo),
                            "cut_to_diff_ns": note.cut_to_diff_ns,
                            "cut_to_proposal_ns": note.cut_to_proposal_ns,
                            "tick_atoms": state.config.contract.units().tick,
                            "lot_atoms": state.config.contract.units().lot,
                            "quote_diagnostics": record.decision.quote_diagnostics,
                            "ingress_receive_ns": note.ingress_receive_ns,
                            "elapsed_ns": note.elapsed_ns,
                            "applied_at_ns": note.applied_at_ns,
                            "depth_receive_ns": scan.map(|x| x.evidence.depth_receive_ns),
                            "ticker_receive_ns": scan.and_then(|x| x.evidence.ticker_receive_ns),
                            "touch_ticks": scan.and_then(|x| x.evidence.quote_ticks),
                            "clocks_ns": scan.and_then(|x| x.evidence.clocks_ns),
                            "paths": scan.map(|x| x.evidence.weighted_paths),
                            "effective_milli": scan.map(|x| x.evidence.effective_milli),
                            "sizes": scan.map(|x| x.evidence.sizes),
                            "funding": scan.and_then(|x| x.evidence.funding).map(|f| json!({
                                "reachable_atoms": f.reachable_atoms,
                                "gross_atoms": f.gross_atoms,
                                "reserved_atoms": f.reserved_atoms,
                                "margin_price_atoms": f.margin_price_atoms,
                                "margin_atoms": f.margin_atoms.to_string(),
                                "added_margin_atoms": f.added_margin_atoms.to_string(),
                                "prepaid_order_margin_atoms": f.prepaid_order_margin_atoms.to_string(),
                                "additional_funding_atoms": f.additional_funding_atoms.to_string()
                            })),
                            "winner": scan.and_then(|x| x.winner.as_ref())
                    });
                    forecast["pricing"] = scan.map(|x| json!({
                        "fair_microticks": x.evidence.fair_microticks,
                        "variance_ticks2_x1e6": x.evidence.variance_microticks_squared,
                        "reservation_microticks": x.evidence.reservation_microticks,
                        "economic_valued": x.evidence.economic_valued
                    })).unwrap_or_default();
                    runlog.emit(Log::new(Category::Operating, Reason::CommandForecast)
                        .wal_seq(note.wal_sequence).state_sequence(note.sequence)
                        .diagnostic(forecast));
                }
                runlog.emit(
                    log(Reason::DecisionTaken)
                        .hash(&record.decision.basis_sha256)
                        .detail(&format!("{:?}", record.decision.choice))
                        .diagnostic(diagnostic),
                );
            }
            None => {
                runlog.emit(
                    log(Reason::DecisionRefused)
                        .detail(note.refusal.as_deref().unwrap_or("unknown"))
                        .diagnostic(json!({
                            "engine_sequence": note.sequence,
                            "now_ns": note.now_ns,
                            "trigger": note.trigger,
                            "cut_ns": note.cut_ns,
                            "ingress_receive_ns": note.ingress_receive_ns,
                            "evaluated_hawkes": note.evaluated_hawkes,
                            "superseded": note.superseded,
                            "elapsed_ns": note.elapsed_ns,
                            "refusal": note.refusal,
                        })),
                );
            }
        }
    }
}
