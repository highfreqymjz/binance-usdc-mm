//! Read-only reconciliation of an operating period between two committed
//! flat reconciliation cuts of the Core WAL (final design §7.1, §14.1): the
//! exact ledger trading cash change recomputed from booked fills, fees,
//! Funding and other trading cash, the qualified Maker notional, the
//! realized rates per elapsed second, and what cannot be attributed.
use crate::Result;
use mm_core::{
    engine::{Engine, Event, State},
    input::Fact,
    joint::controller::Identity,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::{collections::BTreeSet, path::Path};

#[derive(Serialize)]
pub struct Report {
    pub identity: Identity,
    pub mandate_sha256: String,
    pub opening_wal_sequence: u64,
    pub opening_chain_sha256: String,
    pub closing_wal_sequence: u64,
    pub closing_chain_sha256: String,
    pub opening_reconciliation_sha256: String,
    pub closing_reconciliation_sha256: String,
    pub opened_ns: u64,
    pub closed_ns: u64,
    pub elapsed_seconds: f64,
    pub money_decimals: u8,
    /// Fills booked between the cuts, each trade identity once.
    pub booked_fills: usize,
    pub maker_fills: usize,
    pub taker_fills: usize,
    pub fills_without_liquidity_flag: usize,
    /// Fees on these fills in 10^-18 settlement units, net of rebates.
    pub booked_trade_fees_18: i128,
    pub booked_gross_execution_cash_18: i128,
    /// Maker notional of fills the venue flagged Maker, money atoms.
    pub maker_notional_atoms: i128,
    pub identification_maker_notional_atoms: i128,
    pub operating_maker_notional_atoms: i128,
    /// Fills whose trade identity appears on both own sides: self-trades,
    /// excluded from qualified Maker notional (final design §14.1).
    pub self_trade_fills: usize,
    pub self_trade_notional_atoms: i128,
    /// Margin occupied by the position and the resting orders, averaged
    /// over the elapsed period (money units), and the net profit per unit
    /// of occupied capital per elapsed second.
    pub capital_mean_money: f64,
    pub capital_return_rate: Option<f64>,
    /// Exact ledger trading cash change between the cuts, 10^-18 units, and
    /// its recomputation from the booked components.
    pub exact_trading_cash_change_18: i128,
    pub recomputed_trading_cash_change_18: i128,
    pub booked_funding_receipts: usize,
    pub funding_receipts_without_reported_income_time: usize,
    pub booked_funding_18: i128,
    pub booked_other_trading_cash_receipts: usize,
    pub booked_other_trading_cash_18: i128,
    pub booked_capital_receipts: usize,
    /// Realized rates per elapsed second (final design §14.1), money units.
    pub maker_notional_rate: f64,
    pub net_profit_rate: f64,
    pub net_edge_per_notional: Option<f64>,
    pub decisions: usize,
    pub decisions_with_plan: usize,
    pub commands_attempted: usize,
    pub unresolved_evidence: Vec<&'static str>,
}

fn settled(state: &State, event: &Event) -> Result<String> {
    let Event::Reconciliation(snapshot) = event else {
        return Err("operating report boundary must be a reconciliation record".into());
    };
    if !snapshot.complete_orders
        || !snapshot.complete_fills
        || !snapshot.complete_cash
        || snapshot.position != 0
        || !snapshot.orders.iter().all(|order| order.terminal)
        || !state.recovery.as_ref().is_some_and(|report| report.issues.is_empty())
        || state.ledger.position != 0
        || state.active_orders().len() != 0
        || state.pending_commands().count() != 0
    {
        return Err("operating report boundary lacks a complete flat reconciliation".into());
    }
    state
        .recovery
        .as_ref()
        .map(|report| report.snapshot_hash.clone())
        .ok_or_else(|| "reconciliation report missing".into())
}

/// Use two committed flat reconciliation cuts. Each trade and cash identity
/// is taken once from the authoritative ledger, over the entire selected span.
pub fn run(
    wal: &Path,
    maximum_record_bytes: usize,
    opening_sequence: u64,
    closing_sequence: u64,
    expected_instrument: &str,
    audit_archive: Option<&Path>,
) -> Result<Report> {
    if opening_sequence < 2 || opening_sequence >= closing_sequence {
        return Err("operating report requires ordered opening and closing reconciliation cuts".into());
    }
    let _ = audit_archive;
    let mut opening: Option<(State, [u8; 32], String)> = None;
    let mut closing: Option<(State, [u8; 32], String)> = None;
    let mut maker_fills = 0usize;
    let mut taker_fills = 0usize;
    let mut unflagged = 0usize;
    let mut booked_fills = BTreeSet::new();
    let mut fees_18 = 0i128;
    let mut gross_18 = 0i128;
    let mut maker_notional = 0i128;
    let mut identification_notional = 0i128;
    let mut identification_orders = BTreeSet::new();
    let mut funding_receipts = 0usize;
    let mut funding_without_time = 0usize;
    let mut funding_18 = 0i128;
    let mut other_receipts = 0usize;
    let mut other_18 = 0i128;
    let mut capital_receipts = 0usize;
    let mut cash_ids = BTreeSet::new();
    let mut decisions = 0usize;
    let mut decisions_with_plan = 0usize;
    let mut attempted = BTreeSet::new();
    let mut unresolved = Vec::new();
    let mut position = None;
    // Own side(s) each booked trade identity was seen on, with its notional:
    // both sides make it a self-trade.
    let mut trade_sides: BTreeMap<u64, (i8, i128)> = BTreeMap::new();
    let mut self_trades: BTreeSet<u64> = BTreeSet::new();
    let mut self_trade_notional = 0i128;
    let mut capital_seconds = 0.0f64;
    let mut last_capital_clock: Option<u64> = None;
    Engine::inspect_history_through_bookmarks(
        wal,
        maximum_record_bytes,
        closing_sequence,
        None,
        &mut position,
        &mut |sequence, chain_hash, _, before: &State, event: &Event, after: &State| {
            if sequence == opening_sequence {
                let hash = settled(after, event)?;
                opening = Some((after.clone(), chain_hash, hash));
                return Ok(());
            }
            if sequence == closing_sequence {
                let hash = settled(after, event)?;
                closing = Some((after.clone(), chain_hash, hash));
            }
            if sequence <= opening_sequence {
                return Ok(());
            }
            let decimals = after.config.contract.money_decimals;
            let units_18 = 10_i128.pow(u32::from(mm_core::RESIDUAL_DECIMALS - decimals));
            // Capital occupancy: the margin the position and the resting
            // orders held, integrated over the committed clock.
            if let Some(mark) = before.official_mark.as_ref() {
                let now = after.clock_ns;
                if let Some(last) = last_capital_clock
                    && now > last
                {
                    let mut quantity = before.ledger.position.checked_abs().ok_or("position overflow")?;
                    for (_, managed) in before.active_orders() {
                        quantity = quantity
                            .checked_add(managed.order.remaining_bound())
                            .ok_or("exposure overflow")?;
                    }
                    let margin = before
                        .config
                        .contract
                        .required_margin(before.config.contract.notional(mark.price_atoms, quantity)?)?;
                    capital_seconds += margin as f64 / 10_f64.powi(i32::from(decimals)) * ((now - last) as f64 / 1e9);
                }
                last_capital_clock = Some(now);
            }
            match event {
                Event::Decision { record, .. } => {
                    decisions += 1;
                    if !record.plan.commands.is_empty() {
                        decisions_with_plan += 1;
                    }
                    if record.certificate.as_ref().is_some_and(|c| c.identification) {
                        for command in &record.plan.commands {
                            if let mm_core::joint::control::Action::Post { key, .. } = &command.action {
                                identification_orders.insert(key.id);
                            }
                        }
                    }
                }
                Event::Attempt { command_id, .. } => {
                    attempted.insert(*command_id);
                }
                _ => {}
            }
            let facts: Vec<&Fact> = match event {
                Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => frame.facts.iter().collect(),
                _ => Vec::new(),
            };
            for fact in facts {
                match fact {
                    Fact::Fill { order_id, trade, .. } => {
                        let Some(confirmed) = after.ledger.recorded_trade(trade.id) else { continue };
                        if before.ledger.recorded_trade(trade.id).is_some() || !booked_fills.insert(trade.id) {
                            // A late fee completes the fill: count the fee difference once.
                            if let (Some(prior), Some(now)) = (before.ledger.recorded_trade(trade.id), Some(confirmed))
                                && prior.fee != now.fee
                            {
                                fees_18 += now.fee.unwrap_or(0) * units_18 + now.fee_residual
                                    - (prior.fee.unwrap_or(0) * units_18 + prior.fee_residual);
                            }
                            continue;
                        }
                        let notional = after.config.contract.notional(confirmed.price, confirmed.quantity)?;
                        gross_18 -= confirmed.side as i128 * notional * units_18;
                        fees_18 += confirmed.fee.unwrap_or(0) * units_18 + confirmed.fee_residual;
                        match trade_sides.get(&trade.id) {
                            Some((side, other)) if *side != confirmed.side as i8 => {
                                // The other leg of this trade is also ours.
                                if self_trades.insert(trade.id) {
                                    self_trade_notional += other + notional;
                                }
                            }
                            Some(_) => {}
                            None => {
                                trade_sides.insert(trade.id, (confirmed.side as i8, notional));
                            }
                        }
                        match confirmed.maker {
                            Some(true) => {
                                maker_fills += 1;
                                maker_notional += notional;
                                if identification_orders.contains(order_id) {
                                    identification_notional += notional;
                                }
                            }
                            Some(false) => taker_fills += 1,
                            None => unflagged += 1,
                        }
                    }
                    Fact::Cash { id, capital, reported_income_ms, .. } => {
                        let Some((delta, residual, is_capital)) = after.ledger.recorded_cash(id) else { continue };
                        if before.ledger.recorded_cash(id).is_some() || !cash_ids.insert(id.clone()) {
                            continue;
                        }
                        let amount_18 = delta * units_18 + residual;
                        if *capital || is_capital {
                            capital_receipts += 1;
                        } else if mm_core::input::is_funding_cash_identity(id) {
                            funding_receipts += 1;
                            funding_18 += amount_18;
                            if reported_income_ms.is_none() {
                                funding_without_time += 1;
                            }
                        } else {
                            other_receipts += 1;
                            other_18 += amount_18;
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        },
    )?;
    let (opening_state, opening_hash, opening_snapshot) = opening.ok_or("opening cut is not a committed reconciliation")?;
    let (closing_state, closing_hash, closing_snapshot) = closing.ok_or("closing cut is not a committed reconciliation")?;
    // Self-trades leave the qualified Maker notional (both legs), whatever
    // their liquidity flags: no external counterparty was served.
    let self_trade_fills = 2 * self_trades.len();
    if !self_trades.is_empty() {
        unresolved.push("self-trades booked: excluded from qualified Maker notional; check the venue's self-trade prevention mode");
    }
    let maker_notional = maker_notional - self_trade_notional;
    if opening_state.config.contract.identity.instrument != expected_instrument {
        return Err("WAL identity differs from the requested instrument".into());
    }
    let decimals = closing_state.config.contract.money_decimals;
    let money_scale = 10_f64.powi(i32::from(mm_core::RESIDUAL_DECIMALS));
    let opening_cash = opening_state.ledger.exact_trading_cash_ratio(decimals)?.0;
    let closing_cash = closing_state.ledger.exact_trading_cash_ratio(decimals)?.0;
    let exact = closing_cash - opening_cash;
    let recomputed = gross_18 - fees_18 + funding_18 + other_18;
    if exact != recomputed {
        unresolved.push("exact trading cash change differs from the booked components");
    }
    if unflagged > 0 {
        unresolved.push("fills without a venue liquidity flag are not qualified Maker notional");
    }
    if funding_without_time > 0 {
        unresolved.push("funding receipts without a reported income time: settlement attribution unproved");
    }
    if closing_state.config.contract.identity.rules_version != opening_state.config.contract.identity.rules_version {
        unresolved.push("rules version changed inside the period");
    }
    let opened_ns = opening_state.clock_ns;
    let closed_ns = closing_state.clock_ns;
    let elapsed = closed_ns.saturating_sub(opened_ns) as f64 / 1e9;
    let atoms_scale = 10_f64.powi(i32::from(decimals));
    let maker_money = maker_notional as f64 / atoms_scale;
    let profit_money = exact as f64 / money_scale;
    let capital_mean_money = if elapsed > 0.0 { capital_seconds / elapsed } else { 0.0 };
    Ok(Report {
        identity: closing_state.config.contract.identity.clone(),
        mandate_sha256: mm_core::joint::controller::fingerprint(&closing_state.config.mandate)?,
        opening_wal_sequence: opening_sequence,
        opening_chain_sha256: mm_core::journal::hex(&opening_hash),
        closing_wal_sequence: closing_sequence,
        closing_chain_sha256: mm_core::journal::hex(&closing_hash),
        opening_reconciliation_sha256: opening_snapshot,
        closing_reconciliation_sha256: closing_snapshot,
        opened_ns,
        closed_ns,
        elapsed_seconds: elapsed,
        money_decimals: decimals,
        booked_fills: booked_fills.len(),
        maker_fills,
        taker_fills,
        fills_without_liquidity_flag: unflagged,
        booked_trade_fees_18: fees_18,
        booked_gross_execution_cash_18: gross_18,
        maker_notional_atoms: maker_notional,
        identification_maker_notional_atoms: identification_notional,
        operating_maker_notional_atoms: maker_notional - identification_notional,
        self_trade_fills,
        self_trade_notional_atoms: self_trade_notional,
        capital_mean_money,
        capital_return_rate: (capital_mean_money > 0.0 && elapsed > 0.0)
            .then(|| profit_money / capital_mean_money / elapsed),
        exact_trading_cash_change_18: exact,
        recomputed_trading_cash_change_18: recomputed,
        booked_funding_receipts: funding_receipts,
        funding_receipts_without_reported_income_time: funding_without_time,
        booked_funding_18: funding_18,
        booked_other_trading_cash_receipts: other_receipts,
        booked_other_trading_cash_18: other_18,
        booked_capital_receipts: capital_receipts,
        maker_notional_rate: if elapsed > 0.0 { maker_money / elapsed } else { 0.0 },
        net_profit_rate: if elapsed > 0.0 { profit_money / elapsed } else { 0.0 },
        net_edge_per_notional: (maker_money > 0.0).then(|| profit_money / maker_money),
        decisions,
        decisions_with_plan,
        commands_attempted: attempted.len(),
        unresolved_evidence: unresolved,
    })
}
