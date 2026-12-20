use super::*;

/// Decision notes of this turn into the run log: every record and every
/// refusal, with its review deadline.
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
                let preview = read_only && record.plan.commands.iter().any(|command| matches!(command.action,
                    mm_core::joint::control::Action::Post { .. } | mm_core::joint::control::Action::Amend { .. }));
                let prepared = if preview || note.superseded { &[][..] } else { record.plan.commands.as_slice() };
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
                    "model_sha256": record.decision.model_sha256,
                    "basis_sha256": record.decision.basis_sha256,
                    "choice": record.decision.choice,
                    "target": record.decision.target,
                    "desired_state": record.decision.desired_state,
                    "review_seconds": record.decision.review_ns.saturating_sub(record.decision.now_ns) as f64 / 1e9,
                    "review_ns": record.review_ns,
                    "quote_read_only": read_only,
                    "proposed_commands": record.plan.commands.len(),
                    "prepared_commands": prepared.len(),
                    "prepared_command_ids": prepared.iter().map(|command| command.id).collect::<Vec<_>>(),
                    "certificate": record.certificate,
                });
                // A prepared id is not a send or fill. Join those through the ledger.
                if !prepared.is_empty() && !note.superseded {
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
                    let preparation = json!({
                            "cancel_filter": cancel_filter,
                            "quantity_limits": record.decision.target.as_ref().map(|t| json!({
                                "touch_ticks": t.risk.map(|r| r.touch_ticks),
                                "inventory_width_ticks": t.risk.map(|r| r.inventory_width),
                                "half_width_ticks": t.risk.map(|r| r.half_width),
                                "renewal_lots": t.renewal_lots,
                                "renewal_premium_ticks": t.renewal_premium_ticks,
                                "selected_premium_ticks": t.risk.map(|r| r.selection.premium_ticks),
                                "selected_premium_information": t.risk.map(|r| r.selection.premium_information),
                                "selected_effective_windows": t.risk.map(|r| r.selection.effective_windows),
                                "fair_ticks": t.fair.price,
                                "mid_ticks": t.fair.mid,
                                "class_support": t.fair.class_support,
                                "distinct_time_mass": t.fair.distinct_time_mass,
                                "expected_marks": t.fair.marks,
                                "jump_ticks": t.fair.jump_ticks,
                                "opening_stress_ticks": t.risk.map(|r| r.opening_stress_ticks),
                                "horizon_ns": t.fair.horizon_ns,
                                "inventory_lots": t.inventory_lots,
                                "inventory_horizon_ns": t.fair.inventory_horizon_ns,
                                "observed_hold_seconds": t.risk.map(|r| r.observed_hold_seconds),
                                "price_ticks": t.price_ticks,
                                "risk_limit_lots": t.risk.map(|r| r.risk_limit_lots),
                                "capital_lots": t.risk.map(|r| r.capital_lots),
                                "entry_lots": t.entry_lots,
                                "final_lots": t.size_lots,
                                "eligibility": t.eligibility,
                            })),
                            "cut_ns": note.cut_ns,
                            "certificate": record.certificate,
                            "model_sha256": record.decision.model_sha256,
                            "prepared_command_ids": diagnostic["prepared_command_ids"],
                            "commands": record.plan.commands,
                            "desired_state": record.decision.desired_state,
                            "cut_to_diff_ns": note.cut_to_diff_ns,
                            "cut_to_proposal_ns": note.cut_to_proposal_ns,
                            "tick_atoms": state.config.contract.units().tick,
                            "lot_atoms": state.config.contract.units().lot,
                            "ingress_receive_ns": note.ingress_receive_ns,
                            "elapsed_ns": note.elapsed_ns,
                            "applied_at_ns": note.applied_at_ns,
                    });
                    runlog.emit(Log::new(Category::Operating, Reason::CommandPreparation)
                        .wal_seq(note.wal_sequence).state_sequence(note.sequence)
                        .diagnostic(preparation));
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
