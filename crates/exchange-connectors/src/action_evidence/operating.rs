//! Read-only reconciliation of an explicitly selected operating period.
use super::{
    Engine, Event, Result, State, controller,
    settled_cycle::{FillTime, booked_maker_notional, flat_and_settled, record_fill_times},
};
use mm_core::{
    engine::Config,
    input::Fact,
    joint::{control::Action, controller::Identity},
    recovery::Snapshot,
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

#[derive(Serialize)]
pub struct Report {
    pub identity: Identity,
    pub closing_rules_version: u64,
    pub mandate_sha256: String,
    pub opening_wal_sequence: u64,
    pub opening_chain_sha256: String,
    pub closing_wal_sequence: u64,
    pub closing_chain_sha256: String,
    pub opening_reconciliation_sha256: String,
    pub closing_reconciliation_sha256: String,
    pub authorized_opening: bool,
    pub opened_ns: u64,
    pub trading_ends_ns: u64,
    pub approved_exit_policy_sha256: Option<String>,
    pub approved_disposal_deadline_ns: Option<u64>,
    pub closing_reconciliation_ns: u64,
    pub continuous_clock_coverage: bool,
    pub money_decimals: u8,
    pub distinct_booked_fills: usize,
    /// Trades booked between the cuts without a proved execution time
    /// between the opening and closing reconciliation.
    pub fills_without_proved_operating_time: usize,
    /// Fees on these fills in 10^-18 settlement units, net of rebates.
    pub booked_trade_fees_18: i128,
    pub booked_gross_execution_cash_18: i128,
    pub observed_maker_notional_atoms: i128,
    pub possible_external_maker_notional_atoms: i128,
    pub identification_orders: IdentificationOrders,
    pub exact_booked_trading_profit_18: i128,
    pub booked_trading_profit_floor_atoms: i128,
    pub booked_trading_profit_ceiling_atoms: i128,
    pub authorized_minimum_net_profit_atoms: Option<i128>,
    /// Booked trading profit less the authorized floor, before off-ledger
    /// adjustments, in 10^-18 settlement units.
    pub booked_profit_margin_18: Option<i128>,
    pub authorized_off_ledger_cash: Option<mm_core::risk::OffLedgerCash>,
    /// Booked profit margin adjusted by the authorized off-ledger interval.
    /// These endpoints retain the evidence limits of the booked profit.
    pub adjusted_booked_profit_margin_18: Option<[i128; 2]>,
    pub authorized_maximum_loss_touch_probability: Option<f64>,
    pub authorized_maximum_loss_atoms: i128,
    /// Core's observed loss ratchet at each cut. It can include earlier loss.
    pub opening_consumed_loss_atoms: i128,
    pub closing_consumed_loss_atoms: i128,
    /// Funding booked between the two WAL cuts, including late bookings.
    pub booked_funding_receipts: usize,
    pub funding_receipts_without_reported_income_time: usize,
    pub booked_funding_atoms: i128,
    pub booked_funding_residual_18: i128,
    pub booked_other_trading_cash_receipts: usize,
    pub booked_other_trading_cash_18: i128,
    pub booked_capital_receipts: usize,
    pub unresolved_evidence: Vec<&'static str>,
}

#[derive(Default, Serialize)]
pub struct IdentificationOrders {
    pub distinct_booked_fills: usize,
    pub observed_maker_notional_atoms: i128,
    pub possible_external_maker_notional_atoms: i128,
    /// Fills on an identification-origin order with an amendment attempt.
    /// The trade record does not bind an execution generation.
    pub fills_with_unresolved_generation: usize,
}

fn identification_orders(
    state: &State,
    fills: &BTreeMap<u64, FillTime>,
    window: Option<(u64, u64)>,
) -> Result<IdentificationOrders> {
    let filled_orders: BTreeSet<_> = fills.values().filter_map(|fill| fill.order_id).collect();
    if filled_orders.is_empty() {
        return Ok(IdentificationOrders::default());
    }
    let mut identification = BTreeSet::new();
    let mut amended = BTreeSet::new();
    for intent in state.commands.values().filter(|intent| intent.attempted_ns.is_some()) {
        match &intent.command.action {
            Action::Post { key, .. }
                if filled_orders.contains(&key.id)
                    && intent.decision_certificate.as_ref()
                        .is_some_and(|certificate| certificate.identification) =>
            {
                identification.insert(key.id);
            }
            Action::Amend { key, .. } if filled_orders.contains(&key.id) => {
                amended.insert(key.id);
            }
            _ => {}
        }
    }
    let mut result = IdentificationOrders::default();
    let attributed = fills.iter().filter(|(_, fill)| {
        let Some(order_id) = fill.order_id.filter(|id| identification.contains(id)) else {
            return false;
        };
        if amended.contains(&order_id) {
            result.fills_with_unresolved_generation += 1;
            return false;
        }
        result.distinct_booked_fills += 1;
        true
    });
    let (observed, possible) = booked_maker_notional(state, attributed, window)?;
    result.observed_maker_notional_atoms = observed;
    result.possible_external_maker_notional_atoms = possible;
    Ok(result)
}

struct Opening {
    chain_hash: [u8; 32],
    snapshot_hash: String,
    mandate_hash: String,
    identity: Identity,
    config: Arc<Config>,
    adapter_binding: String,
    start: u64,
    end: u64,
    authorized: bool,
    decimals: u8,
    cash_18: i128,
    units_per_atom: i128,
    booked_trade_count: usize,
    booked_cash_count: usize,
    consumed_loss_atoms: i128,
    exit: Option<(String, u64)>,
}

fn disposal_boundary(state: &State, end: u64) -> Option<(String, u64)> {
    let artifact = state.continuous.as_ref()?;
    let policy = artifact.approved_exit_policy_identity().ok()?;
    if artifact.expires_ns != end
        || state.config.mandate.exit_policy.as_deref() != Some(policy.as_str())
    {
        return None;
    }
    let deadline = artifact.model_deadline_ns(artifact.joint.exit.as_ref()?.dispose_until).ok()?;
    (deadline >= end).then_some((policy, deadline))
}

fn settled_snapshot(state: &State, event: &Event) -> Result<Snapshot> {
    let Event::Reconciliation(snapshot) = event else {
        return Err("operating report boundary must be a reconciliation record".into());
    };
    if !snapshot.complete_orders
        || !snapshot.complete_fills
        || !snapshot.complete_cash
        || snapshot.position != 0
        || !snapshot.orders.iter().all(|order| order.terminal)
        || !state.recovery.as_ref().is_some_and(|report| report.issues.is_empty())
        || !state.venue_sweep.algo_checked_ns.is_some_and(|time| {
            snapshot.started_ns <= time && time <= snapshot.completed_ns
        })
        || !flat_and_settled(state)
    {
        return Err("operating report boundary lacks a complete flat reconciliation".into());
    }
    Ok((**snapshot).clone())
}

/// Use two committed flat reconciliation cuts. Each trade and cash identity
/// is taken once from the authoritative ledger, over the entire selected span.
pub fn run(
    wal: &Path,
    maximum_record_bytes: usize,
    opening_sequence: u64,
    closing_sequence: u64,
    expected_identity: &str,
    audit_archive: Option<&Path>,
) -> Result<Report> {
    if opening_sequence < 2 || opening_sequence >= closing_sequence {
        return Err("operating report requires ordered opening and closing reconciliation cuts".into());
    }
    let mut opening = None;
    let mut closing = None;
    let mut fills = BTreeMap::<u64, FillTime>::new();
    let mut booked_funding_receipts = 0usize;
    let mut funding_receipts_without_reported_income_time = 0usize;
    let mut funding_atoms = 0i128;
    let mut funding_residual = 0i128;
    let mut other_trading_cash_receipts = 0usize;
    let mut other_trading_cash_18 = 0i128;
    let mut capital_receipts = 0usize;
    let mut live_binding = None;
    let mut continuous_clock_coverage = true;
    let mut disposal_scope_changed = false;
    let final_state = Engine::inspect_retained_history(
        wal,
        maximum_record_bytes,
        opening_sequence,
        closing_sequence,
        audit_archive,
        |sequence, chain_hash, _, before, event, after| {
            let frame = super::evidence_frame(event).filter(|frame| {
                before.source_sequences.get(&frame.source) != after.source_sequences.get(&frame.source)
            });
            if let Some(frame) = frame
                && super::private_fill_source(&frame.source).is_some()
                && super::live_frame_binding(after, frame)?
            {
                live_binding.clone_from(&after.adapter_binding);
            }
            if sequence == opening_sequence {
                let snap = settled_snapshot(after, event)?;
                if snap.identity.instrument != expected_identity {
                    return Err("operating report instrument mismatch".into());
                }
                let end = after.config.mandate.expires_ns.ok_or("missing operating expiry")?;
                if snap.completed_ns >= end {
                    return Err("opening reconciliation must precede operating expiry".into());
                }
                let snapshot_hash = controller::fingerprint(&snap)?;
                let (cash_18, units_per_atom) = after.ledger.exact_trading_cash_ratio(snap.money_decimals)?;
                let authorized = before.operating_opening.is_none()
                    && after.operating_opening.as_ref().is_some_and(|cut| {
                        cut.reconciliation_sha256 == snapshot_hash
                            && cut.completed_ns == snap.completed_ns
                            && cut.trading_cash_18 == cash_18
                            && cut.wal_anchor.as_ref().is_some_and(|anchor| {
                                anchor.sequence == sequence
                                    && mm_core::journal::parse_hex(&anchor.chain_sha256)
                                        == Some(chain_hash)
                            })
                    });
                opening = Some(Opening {
                    chain_hash,
                    snapshot_hash,
                    mandate_hash: controller::fingerprint(&after.config.mandate)?,
                    identity: snap.identity,
                    config: Arc::clone(&after.config),
                    adapter_binding: after.adapter_binding.clone().ok_or("missing adapter binding")?,
                    start: snap.completed_ns,
                    end,
                    authorized,
                    decimals: snap.money_decimals,
                    cash_18,
                    units_per_atom,
                    booked_trade_count: after.ledger.trade_count(),
                    booked_cash_count: after.ledger.cash_event_count(),
                    consumed_loss_atoms: after.safety.consumed_loss,
                    exit: disposal_boundary(after, end),
                });
                return Ok(());
            }
            if sequence < opening_sequence {
                return Ok(());
            }
            let open = opening.as_mut().ok_or("opening operating cut is not retained")?;
            if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
                continuous_clock_coverage = false;
            }
            if after.adapter_binding.as_deref() != Some(open.adapter_binding.as_str())
                || (!Arc::ptr_eq(&before.config, &after.config)
                    && (!open.config.contract.same_accounting_basis(&after.config.contract)?
                        || after.config.contract.identity.mandate_version != open.identity.mandate_version
                        || controller::fingerprint(&after.config.mandate)? != open.mandate_hash))
            {
                return Err("operating period crosses a change to account, mandate, or money units".into());
            }
            let model_changed = match (&before.continuous, &after.continuous) {
                (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                (None, None) => false,
                _ => true,
            };
            if model_changed {
                let next = disposal_boundary(after, open.end);
                if open.exit.is_none() && after.clock_ns < open.end && continuous_clock_coverage {
                    open.exit = next;
                } else if open.exit.is_some() && next != open.exit {
                    disposal_scope_changed = true;
                }
            }

            record_fill_times(&mut fills, before, event, after)?;
            let mut record_cash = |id: &str, reported_income_ms: Option<u64>| -> Result<()> {
                if before.ledger.recorded_cash(id).is_some() {
                    return Ok(());
                }
                let Some((atoms, residual, capital)) = after.ledger.recorded_cash(id) else {
                    return Ok(());
                };
                if capital {
                    capital_receipts += 1;
                    return Ok(());
                }
                if !mm_core::input::is_funding_cash_identity(id) {
                    other_trading_cash_18 = atoms.checked_mul(open.units_per_atom)
                        .and_then(|amount| amount.checked_add(residual))
                        .and_then(|amount| other_trading_cash_18.checked_add(amount))
                        .ok_or("other trading cash overflow")?;
                    other_trading_cash_receipts += 1;
                    return Ok(());
                }
                booked_funding_receipts += 1;
                funding_receipts_without_reported_income_time += usize::from(reported_income_ms.is_none());
                funding_atoms = funding_atoms.checked_add(atoms).ok_or("funding atoms overflow")?;
                funding_residual = funding_residual.checked_add(residual).ok_or("funding residual overflow")?;
                Ok(())
            };
            if let Some(frame) = frame {
                let mut seen = std::collections::BTreeSet::new();
                for fact in &frame.facts {
                    if let Fact::Cash { id, reported_income_ms, .. } = fact && seen.insert(id) {
                        record_cash(id, *reported_income_ms)?;
                    }
                }
            } else if let Event::Cash { id, .. } = event {
                record_cash(id, None)?;
            }

            if sequence == closing_sequence {
                let snap = settled_snapshot(after, event)?;
                if snap.started_ns < open.end {
                    return Err("closing reconciliation must start at or after operating expiry".into());
                }
                closing = Some((chain_hash, snap));
            }
            Ok(())
        },
    )?;
    let open = opening.ok_or("missing opening reconciliation")?;
    let (closing_hash, close) = closing.ok_or("missing closing reconciliation")?;
    if live_binding.as_deref() != Some(open.adapter_binding.as_str()) {
        return Err("operating period lacks a WAL-bound live private account observation".into());
    }
    if final_state.ledger.trade_count().checked_sub(open.booked_trade_count) != Some(fills.len()) {
        return Err("operating period fill evidence does not cover the ledger trade count".into());
    }
    let cash_receipts = booked_funding_receipts + other_trading_cash_receipts + capital_receipts;
    if final_state.ledger.cash_event_count().checked_sub(open.booked_cash_count) != Some(cash_receipts) {
        return Err("operating period cash evidence does not cover the ledger cash count".into());
    }
    let closing_reconciliation_sha256 = controller::fingerprint(&close)?;
    let verified_window = continuous_clock_coverage.then_some((open.start, open.end));
    let (observed, possible) = booked_maker_notional(&final_state, &fills, verified_window)?;
    let identification_orders = identification_orders(&final_state, &fills, verified_window)?;
    let fills_without_proved_operating_time = fills.values().filter(|time| {
        !continuous_clock_coverage || !time.inside(open.start, close.completed_ns)
    }).count();
    let (cash_18, units_per_atom) = final_state.ledger.exact_trading_cash_ratio(open.decimals)?;
    let mut booked_trade_fees_18: i128 = 0;
    let mut execution_cash_atoms = 0i128;
    let mut signed_execution_quantity = 0i128;
    for id in fills.keys() {
        let trade = final_state.ledger.recorded_trade(*id).ok_or("period fill missing from ledger")?;
        let side = i128::from(trade.side);
        signed_execution_quantity = signed_execution_quantity
            .checked_add(side * i128::from(trade.quantity))
            .ok_or("signed execution quantity overflow")?;
        let notional = final_state.config.contract.notional(trade.price, trade.quantity)?;
        execution_cash_atoms = notional.checked_mul(side)
            .and_then(|signed| execution_cash_atoms.checked_sub(signed))
            .ok_or("gross execution cash overflow")?;
        let fee = trade.fee.ok_or("settled operating period contains a missing fee")?;
        booked_trade_fees_18 = fee.checked_mul(units_per_atom)
            .and_then(|atoms| atoms.checked_add(trade.fee_residual))
            .and_then(|amount| booked_trade_fees_18.checked_add(amount))
            .ok_or("booked trade fees overflow")?;
    }
    if signed_execution_quantity != 0 {
        return Err("operating fills do not reconcile the two flat positions".into());
    }
    let booked = cash_18.checked_sub(open.cash_18).ok_or("booked trading profit overflow")?;
    let booked_gross_execution_cash_18 = execution_cash_atoms.checked_mul(units_per_atom)
        .ok_or("gross execution cash outside exact range")?;
    let funding_cash_18 = funding_atoms.checked_mul(units_per_atom)
        .and_then(|amount| amount.checked_add(funding_residual))
        .ok_or("funding cash outside exact range")?;
    let reconstructed = booked_gross_execution_cash_18.checked_sub(booked_trade_fees_18)
        .and_then(|amount| amount.checked_add(funding_cash_18))
        .and_then(|amount| amount.checked_add(other_trading_cash_18))
        .ok_or("reconstructed trading cash outside exact range")?;
    if reconstructed != booked {
        return Err("reconstructed operating cash differs from the committed ledger".into());
    }
    let floor = booked.div_euclid(units_per_atom);
    let ceiling = floor + i128::from(booked.rem_euclid(units_per_atom) != 0);
    let mut unresolved_evidence = vec!["external_counterparty_qualification"];
    if identification_orders.fills_with_unresolved_generation != 0 {
        unresolved_evidence.push("identification_order_generation_attribution");
    }
    if !open.authorized {
        unresolved_evidence.push("authorization_start_binding");
    }
    if !continuous_clock_coverage {
        unresolved_evidence.push("continuous_operating_clock");
    }
    if fills_without_proved_operating_time != 0 {
        unresolved_evidence.push("execution_time_attribution_for_booked_profit");
    }
    if booked_funding_receipts != 0 {
        unresolved_evidence.push("funding_settlement_time_attribution_for_booked_profit");
    }
    if other_trading_cash_receipts != 0 {
        unresolved_evidence.push("other_trading_cash_attribution_for_booked_profit");
    }
    if disposal_scope_changed {
        unresolved_evidence.push("operating_disposal_scope_changed");
    }
    if !continuous_clock_coverage || disposal_scope_changed
        || open.exit.as_ref().is_none_or(|(_, deadline)| close.completed_ns > *deadline)
    {
        unresolved_evidence.push("flat_reconciliation_by_approved_disposal_deadline");
    }
    let mandate = &final_state.config.mandate;
    let authorized_minimum_net_profit_atoms = mandate.economic_limits
        .map(|limits| limits.minimum_net_profit_atoms);
    let booked_profit_margin_18 = authorized_minimum_net_profit_atoms
        .filter(|_| open.authorized)
        .and_then(|floor| floor.checked_mul(units_per_atom))
        .and_then(|floor| booked.checked_sub(floor));
    if open.authorized
        && authorized_minimum_net_profit_atoms.is_some()
        && booked_profit_margin_18.is_none()
    {
        unresolved_evidence.push("booked_profit_margin_outside_exact_range");
    }
    let authorized_off_ledger_cash = mandate.economic_limits
        .and_then(|limits| limits.off_ledger_cash);
    let adjusted_booked_profit_margin_18 = booked_profit_margin_18
        .zip(authorized_off_ledger_cash)
        .and_then(|(margin, cash)| {
            Some([
                margin.checked_add(cash.lower_atoms.checked_mul(units_per_atom)?)?,
                margin.checked_add(cash.upper_atoms.checked_mul(units_per_atom)?)?,
            ])
        });
    if authorized_off_ledger_cash.is_none() {
        unresolved_evidence.push("unbooked_operating_costs_and_rewards");
    } else if booked_profit_margin_18.is_some() && adjusted_booked_profit_margin_18.is_none() {
        unresolved_evidence.push("adjusted_booked_profit_margin_outside_exact_range");
    }
    Ok(Report {
        identity: open.identity,
        closing_rules_version: final_state.config.contract.identity.rules_version,
        mandate_sha256: open.mandate_hash,
        opening_wal_sequence: opening_sequence,
        opening_chain_sha256: mm_core::journal::hex(&open.chain_hash),
        closing_wal_sequence: closing_sequence,
        closing_chain_sha256: mm_core::journal::hex(&closing_hash),
        opening_reconciliation_sha256: open.snapshot_hash,
        closing_reconciliation_sha256,
        authorized_opening: open.authorized,
        opened_ns: open.start,
        trading_ends_ns: open.end,
        approved_exit_policy_sha256: open.exit.as_ref().map(|(policy, _)| policy.clone()),
        approved_disposal_deadline_ns: open.exit.map(|(_, deadline)| deadline),
        closing_reconciliation_ns: close.completed_ns,
        continuous_clock_coverage,
        money_decimals: open.decimals,
        distinct_booked_fills: fills.len(),
        fills_without_proved_operating_time,
        booked_trade_fees_18,
        booked_gross_execution_cash_18,
        observed_maker_notional_atoms: observed,
        possible_external_maker_notional_atoms: possible,
        identification_orders,
        exact_booked_trading_profit_18: booked,
        booked_trading_profit_floor_atoms: floor,
        booked_trading_profit_ceiling_atoms: ceiling,
        authorized_minimum_net_profit_atoms,
        booked_profit_margin_18,
        authorized_off_ledger_cash,
        adjusted_booked_profit_margin_18,
        authorized_maximum_loss_touch_probability: mandate.economic_limits.map(|limits| limits.maximum_loss_touch_probability),
        authorized_maximum_loss_atoms: mandate.maximum_loss_product_atoms,
        opening_consumed_loss_atoms: open.consumed_loss_atoms,
        closing_consumed_loss_atoms: final_state.safety.consumed_loss,
        booked_funding_receipts,
        funding_receipts_without_reported_income_time,
        booked_funding_atoms: funding_atoms,
        booked_funding_residual_18: funding_residual,
        booked_other_trading_cash_receipts: other_trading_cash_receipts,
        booked_other_trading_cash_18: other_trading_cash_18,
        booked_capital_receipts: capital_receipts,
        unresolved_evidence,
    })
}
