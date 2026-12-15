//! Read-only reconciliation of an operating period between two committed
//! reconciliation cuts of the Core WAL (SYSTEM_INVARIANTS §4 执行、恢复与持久化): the
//! exact ledger trading cash change recomputed from booked fills, fees,
//! Funding and other trading cash; each cut's position valued at its
//! Official Mark, so the trading wealth change is that cash change plus the
//! change of position value; each cut's ledger against the venue account
//! read at that cut; venue-flagged Maker notional, the realized rates per
//! elapsed second, and what cannot be attributed.
mod volume;
use crate::Result;
use mm_core::joint::controller::Identity;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Serialize)]
pub struct Report {
    pub execution_volume: volume::Volume,
    /// WAL deltas in recording order, including late changes to pre-period fills.
    pub execution_changes: Vec<ExecutionChange>,
    pub venue_net_equity_change_18: Option<i128>,
    pub venue_minus_ledger_pnl_18: Option<i128>,
    pub booked_notional_rate: f64,
    pub identity: Identity,
    pub environment: crate::Environment,
    pub deployment: String,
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
    pub booked_notional_atoms: i128,
    /// Maker notional of fills the venue flagged Maker, money atoms.
    pub maker_notional_atoms: i128,
    /// Margin occupied by the position and the resting orders, averaged
    /// over the elapsed period (money units), and the net profit per unit
    /// of occupied capital per elapsed second.
    pub capital_mean_money: f64,
    pub capital_return_rate: Option<f64>,
    /// Exact ledger trading cash change between the cuts, 10^-18 units, and
    /// its recomputation from the booked components.
    pub exact_trading_cash_change_18: i128,
    pub recomputed_trading_cash_change_18: i128,
    /// Position at each cut (quantity atoms), its Official Mark (None when
    /// flat) and value, and the trading wealth change between the cuts:
    /// the cash change plus the change of position value. The rates below
    /// are of this wealth change.
    pub opening_position_atoms: i64,
    pub closing_position_atoms: i64,
    pub opening_mark: Option<mm_core::engine::OperatingMark>,
    pub closing_mark: Option<mm_core::engine::OperatingMark>,
    pub opening_marked_position_18: i128,
    pub closing_marked_position_18: i128,
    pub trading_wealth_change_18: i128,
    /// Observed log growth on a fully settled period, chain-linked across
    /// independently valued capital flows. Absent if any segment is unresolved
    /// or any required wealth is nonpositive.
    pub settled_log_wealth_growth: Option<mm_core::control::interval::Interval>,
    /// Each cut's ledger against the venue account read at it, item by
    /// item (cash; position value and equity once the account health of
    /// that read is committed), with the residuals as they are.
    pub opening_venue: mm_core::engine::VenueReconciliation,
    pub closing_venue: mm_core::engine::VenueReconciliation,
    /// Peak-to-trough change over qualified Core cuts using the official Mark.
    pub observed_marked_drawdown_18: Option<i128>,
    pub observed_marked_drawdown_skipped_cuts: Option<u64>,
    pub booked_funding_receipts: usize,
    pub funding_receipts_without_reported_income_time: usize,
    pub booked_funding_18: i128,
    pub booked_other_trading_cash_receipts: usize,
    pub booked_other_trading_cash_18: i128,
    pub booked_capital_receipts: usize,
    pub booked_external_capital_18: i128,
    /// Realized rates per elapsed second (final design §6.3 报告), money units.
    pub maker_notional_rate: f64,
    pub net_profit_rate: f64,
    /// Net trading cash change per unit of recorded turnover, including exits.
    pub net_profit_per_booked_notional: Option<f64>,
    /// Net trading cash change per unit of venue-flagged Maker notional.
    pub net_edge_per_notional: Option<f64>,
    pub decisions: usize,
    pub decisions_with_plan: usize,
    pub commands_attempted: usize,
    pub unresolved_evidence: Vec<&'static str>,
    /// The service identity of the run that wrote the closing cut.
    pub service_identity: Option<mm_core::engine::ServiceIdentity>,
    /// Every command created in the period, one row each (IMPLEMENTATION_STATUS 第二阶段：授权内真实经营研究
    /// 「实际普通经营」): decision → Prepared → durable Attempt → send →
    /// receipt → fills → exit or residual obligation → fees and cash.
    pub commands: Vec<CommandRow>,
    pub command_totals: CommandTotals,
}

/// One command, keyed by its id, from its decision to its cash.
#[derive(Serialize)]
pub struct CommandRow {
    pub command_id: u64,
    pub action: mm_core::joint::control::Action,
    /// The managed order it acts on (a Post or Reduce creates it).
    pub order_id: u64,
    /// The economic decision that certified it; None for protection and
    /// exits, which no economic decision certifies.
    pub certificate: Option<mm_core::engine::DecisionCertificate>,
    pub exit_or_protection: bool,
    pub status: mm_core::engine::CommandStatus,
    pub created_ns: u64,
    pub attempted_ns: Option<u64>,
    pub sent_ns: Option<u64>,
    pub receipt: Option<mm_core::engine::Receipt>,
    /// The order's executions, for the command that created the order.
    /// Executions after an amendment stay with the order, so they are
    /// listed under its Post (or Reduce), not under the Amend.
    pub fills: Vec<CommandFill>,
    pub gross_execution_cash_18: i128,
    pub fees_18: i128,
    pub net_cash_18: i128,
    /// The order at the closing cut: its total and filled quantity, whether
    /// it is terminal, a command still pending on it, and what of it can
    /// still execute (the residual obligation).
    pub order_total: Option<i64>,
    pub order_filled: Option<i64>,
    pub order_terminal: Option<bool>,
    pub order_pending: Option<mm_core::orders::Pending>,
    pub residual_quantity: i64,
}

#[derive(Serialize)]
pub struct CommandFill {
    pub trade_id: u64,
    pub side: i64,
    pub quantity: i64,
    pub price: i64,
    pub maker: Option<bool>,
    pub execution_ms: Option<u64>,
    /// The execution cash and the fees the ledger booked for this trade in
    /// the period; no fee while the venue has not reported it.
    pub gross_cash_18: i128,
    pub fee_18: Option<i128>,
}

/// The rows summed, and how they meet the booked period: their net cash
/// against the booked fills less their fees, Funding and other trading cash
/// outside every row, and what remains open at the closing cut.
#[derive(Serialize)]
pub struct CommandTotals {
    pub rows: usize,
    pub economic: usize,
    pub exit_or_protection: usize,
    pub fills: usize,
    pub net_cash_18: i128,
    /// Booked fills less booked fees minus the rows' net cash: fills of
    /// orders created before the period or never attributed to an order.
    pub unattributed_fill_cash_18: i128,
    pub booked_funding_18: i128,
    pub booked_other_trading_cash_18: i128,
    pub exact_trading_cash_change_18: i128,
    pub residual_quantity: i64,
    pub unresolved_commands: usize,
}

#[derive(Serialize)]
pub struct ExecutionChange {
    pub sequence: u64,
    pub receive_ns: u64,
    pub trade_id: u64,
    pub native_trade_id: Option<u64>,
    pub order_id: Option<u64>,
    pub generation: Option<u64>,
    pub side: i64,
    pub price: i64,
    pub quantity: i64,
    pub newly_booked: bool,
    pub notional_delta_atoms: i128,
    pub execution_ms_at_booking: Option<u64>,
    pub maker_at_booking: Option<bool>,
    pub fee_delta_18: i128,
    pub fee_known_at_close: bool,
    pub execution_ms_at_close: Option<u64>,
    pub maker_at_close: Option<bool>,
    /// Index in execution_volume.evidence.fx, using the corrected execution time.
    pub fx_index: Option<usize>,
}

/// Offline command reconciliation needs one entry per ID, including
/// late fee-only updates. Only initial bookings contribute notional.
#[derive(Default)]
struct TradeBooking {
    gross_cash_18: i128,
    fee_18: i128,
    initial: Option<(i128, Option<bool>)>,
}

fn log_growth_between(opening: i128, closing: i128) -> Result<mm_core::control::interval::Interval> {
    use mm_core::control::reward::{booked_money, log_wealth_transition};
    let change = closing.checked_sub(opening).ok_or("log wealth change overflow")?;
    log_wealth_transition(booked_money(opening)?, booked_money(change)?).map(|(_, growth)| growth)
}

/// Read the fixed operating period from a verified Core checkpoint.
pub fn run(checkpoint: &Path, binding: &crate::execution::Binding) -> Result<Report> {
    run_with_evidence(checkpoint, binding, None)
}

pub fn run_with_evidence(checkpoint: &Path, binding: &crate::execution::Binding, evidence: Option<&[u8]>) -> Result<Report> {
    let checkpoint = mm_core::checkpoint::load(checkpoint)?;
    let closing_state = &checkpoint.state;
    let contract = &closing_state.config.contract;
    binding.validate()?;
    let expected_binding = binding.adapter_fingerprint()?;
    if closing_state.adapter_binding.as_ref() != Some(&expected_binding) {
        return Err("checkpoint does not match the requested deployment and account scope".into());
    }
    let projection = &closing_state.operating_ledger;
    let opening = closing_state
        .operating_opening
        .as_ref()
        .ok_or("operating opening is missing")?;
    let closing = projection
        .closing
        .as_ref()
        .ok_or("operating close is missing")?;
    let opening_anchor = opening
        .wal_anchor
        .as_ref()
        .ok_or("opening WAL anchor is missing")?;
    let closing_anchor = closing
        .wal_anchor
        .as_ref()
        .ok_or("closing WAL anchor is missing")?;
    let opening_sequence = opening_anchor.sequence;
    let closing_sequence = closing_anchor.sequence;
    if opening_sequence >= closing_sequence || opening.completed_ns >= closing.completed_ns {
        return Err("operating boundaries are out of order".into());
    }
    let period = projection.reconcile(opening)?;
    let (exact, recomputed) = (period.exact_cash_change_18, period.recomputed_cash_change_18);
    if exact != recomputed {
        return Err("exact trading cash change differs from the retained bookings".into());
    }
    let decimals = contract.money_decimals;
    let money_scale = 10_f64.powi(i32::from(mm_core::RESIDUAL_DECIMALS));
    let mut maker_fills = 0usize;
    let mut taker_fills = 0usize;
    let mut unflagged = 0usize;
    let mut booked_fills = 0;
    let mut fees_18 = 0i128;
    let mut gross_18 = 0i128;
    let mut booked_notional = 0i128;
    let mut maker_notional = 0i128;
    let mut funding_receipts = 0usize;
    let mut funding_without_time = 0usize;
    let mut funding_18 = 0i128;
    let mut other_receipts = 0usize;
    let mut other_18 = 0i128;
    let mut capital_receipts = 0usize;
    let mut external_capital_18 = 0i128;
    let mut unresolved = Vec::new();
    let equity_at = |cut: &mm_core::engine::OperatingOpening| {
        cut.venue.equity.as_ref()?;
        cut.venue.ledger_cash_18.checked_add(cut.marked_position_18)
    };
    let mut growth = equity_at(opening).map(|equity| (equity, mm_core::control::interval::Interval::point(0.0)));
    let origin = projection.first_opening_ns().unwrap_or(opening.completed_ns);
    let execution_volume = volume::build(closing_state, origin, closing.completed_ns,
        &closing_anchor.chain_sha256, evidence)?;
    let mut execution_changes = Vec::new();
    let mut bookings = BTreeMap::<u64, TradeBooking>::new();
    projection.visit_bookings(|sequence, batch| {
        if sequence <= opening_sequence || sequence > closing_sequence {
            return Err("operating booking is outside the closing reconciliation range".into());
        }
        for trade in &batch.trades {
            let fill = closing_state.ledger.lookup_trade(trade.trade_id)?
                .ok_or("period booking is missing its execution")?;
            if trade.notional_atoms != contract.notional(fill.price, fill.quantity)? {
                return Err("execution amount disagrees with period booking".into());
            }
            execution_changes.push(ExecutionChange {
                sequence, receive_ns: batch.receive_ns, trade_id: trade.trade_id,
                native_trade_id: fill.native_trade_id, order_id: fill.managed_order_id.or(trade.order_id),
                generation: fill.managed_order_generation, side: fill.side, price: fill.price, quantity: fill.quantity,
                newly_booked: trade.newly_booked,
                notional_delta_atoms: if trade.newly_booked { trade.notional_atoms } else { 0 },
                execution_ms_at_booking: trade.execution_ms, maker_at_booking: trade.maker,
                fee_delta_18: trade.fee_delta_18, fee_known_at_close: fill.fee.is_some(),
                execution_ms_at_close: fill.execution_ms, maker_at_close: fill.maker,
                fx_index: execution_volume.fx_index(fill.execution_ms),
            });
            fees_18 = fees_18
                .checked_add(trade.fee_delta_18)
                .ok_or("period fee overflow")?;
            let cash = bookings.entry(trade.trade_id).or_default();
            cash.fee_18 = cash.fee_18.checked_add(trade.fee_delta_18).ok_or("trade fee overflow")?;
            if !trade.newly_booked {
                if let Some((_, maker)) = cash.initial.as_mut() {
                    *maker = (*maker).or(trade.maker);
                }
                continue;
            }
            booked_fills += 1;
            cash.gross_cash_18 = trade.gross_cash_18;
            gross_18 = gross_18
                .checked_add(trade.gross_cash_18)
                .ok_or("period gross cash overflow")?;
            booked_notional = booked_notional.checked_add(trade.notional_atoms)
                .ok_or("period notional overflow")?;
            if cash.initial.replace((trade.notional_atoms, trade.maker)).is_some() {
                return Err("operating ledger contains a duplicate initial trade booking".into());
            }
        }
        if batch.cash.iter().any(|booking| booking.capital) {
            growth = growth.zip(batch.capital_boundary).and_then(|((base, accumulated), boundary)| {
                if boundary.after_18 <= 0 {
                    return None;
                }
                let segment = log_growth_between(base, boundary.before_18).ok()?;
                Some((boundary.after_18, accumulated.add(segment).ok()?))
            });
        }
        for booking in &batch.cash {
            if booking.capital {
                capital_receipts += 1;
                external_capital_18 = external_capital_18.checked_add(booking.amount_18)
                    .ok_or("external capital total overflow")?;
            } else if mm_core::input::is_funding_cash_identity(&booking.identity) {
                funding_receipts += 1;
                funding_18 = funding_18
                    .checked_add(booking.amount_18)
                    .ok_or("funding total overflow")?;
                funding_without_time += usize::from(booking.reported_income_ms.is_none());
            } else {
                other_receipts += 1;
                other_18 = other_18
                    .checked_add(booking.amount_18)
                    .ok_or("other cash total overflow")?;
            }
        }
        Ok(())
    })?;
    for (notional, maker) in bookings.values().filter_map(|booking| booking.initial) {
        match maker {
            Some(true) => {
                maker_fills += 1;
                maker_notional = maker_notional.checked_add(notional).ok_or("Maker notional overflow")?;
            }
            Some(false) => taker_fills += 1,
            None => unflagged += 1,
        }
    }
    if unflagged > 0 {
        unresolved.push("fills without a venue liquidity flag are not qualified Maker notional");
    }
    if booked_fills > 0 {
        unresolved.push(
            "the ledger keys by venue trade ID and cannot establish both own legs of a self-trade",
        );
    }
    if funding_without_time > 0 {
        unresolved.push(
            "funding receipts without a reported income time: settlement attribution unproved",
        );
    }
    let opened_ns = opening.completed_ns;
    let closed_ns = closing.completed_ns;
    let elapsed = (closed_ns - opened_ns) as f64 / 1e9;
    let atoms_scale = 10_f64.powi(i32::from(decimals));
    let maker_money = maker_notional as f64 / atoms_scale;
    let profit_money = period.trading_wealth_change_18 as f64 / money_scale;
    let capital_mean_money = projection.capital_atom_ns as f64 / (atoms_scale * 1e9 * elapsed);
    let venue_net_equity_change_18 = opening.venue.equity.as_ref().zip(closing.venue.equity.as_ref())
        .map(|(a,b)| b.margin_balance_18.checked_sub(a.margin_balance_18)
            .and_then(|change| change.checked_sub(external_capital_18))
            .ok_or("venue equity change overflow")).transpose()?;
    let venue_minus_ledger_pnl_18 = venue_net_equity_change_18
        .map(|net| net.checked_sub(period.trading_wealth_change_18)
            .ok_or("venue reconciliation residual overflow")).transpose()?;
    if venue_net_equity_change_18.is_none() {
        unresolved.push("missing venue equity at an operating boundary");
    }
    let settled_log_wealth_growth = if closing.position == 0 {
        growth.zip(equity_at(closing)).and_then(|((base, accumulated), final_equity)| {
            accumulated.add(log_growth_between(base, final_equity).ok()?).ok()
        })
    } else {
        None
    };
    let (commands, command_totals) = command_rows(
        closing_state,
        opened_ns,
        closed_ns,
        &bookings,
        gross_18.checked_sub(fees_18).ok_or("period net fill cash overflow")?,
        (funding_18, other_18, exact),
    )?;
    Ok(Report {
        execution_volume, execution_changes, venue_net_equity_change_18, venue_minus_ledger_pnl_18,
        booked_notional_rate: booked_notional as f64 / atoms_scale / elapsed,
        identity: closing_state.config.contract.identity.clone(),
        environment: binding.environment,
        deployment: binding.deployment.clone(),
        mandate_sha256: mm_core::joint::controller::fingerprint(&closing_state.config.mandate)?,
        opening_wal_sequence: opening_sequence,
        opening_chain_sha256: opening_anchor.chain_sha256.clone(),
        closing_wal_sequence: closing_sequence,
        closing_chain_sha256: closing_anchor.chain_sha256.clone(),
        opening_reconciliation_sha256: opening.reconciliation_sha256.clone(),
        closing_reconciliation_sha256: closing.reconciliation_sha256.clone(),
        opened_ns,
        closed_ns,
        elapsed_seconds: elapsed,
        money_decimals: decimals,
        booked_fills,
        maker_fills,
        taker_fills,
        fills_without_liquidity_flag: unflagged,
        booked_trade_fees_18: fees_18,
        booked_gross_execution_cash_18: gross_18,
        booked_notional_atoms: booked_notional,
        maker_notional_atoms: maker_notional,
        capital_mean_money,
        capital_return_rate: (capital_mean_money > 0.0)
            .then(|| profit_money / capital_mean_money / elapsed),
        exact_trading_cash_change_18: exact,
        recomputed_trading_cash_change_18: recomputed,
        opening_position_atoms: opening.position,
        closing_position_atoms: closing.position,
        opening_mark: opening.mark.clone(),
        closing_mark: closing.mark.clone(),
        opening_marked_position_18: opening.marked_position_18,
        closing_marked_position_18: closing.marked_position_18,
        trading_wealth_change_18: period.trading_wealth_change_18,
        settled_log_wealth_growth,
        opening_venue: opening.venue.clone(),
        closing_venue: closing.venue.clone(),
        observed_marked_drawdown_18: projection.observed_drawdown.as_ref()
            .map(|drawdown| drawdown.maximum_drawdown_18),
        observed_marked_drawdown_skipped_cuts: projection.observed_drawdown.as_ref()
            .map(|drawdown| drawdown.skipped_cuts),
        booked_funding_receipts: funding_receipts,
        funding_receipts_without_reported_income_time: funding_without_time,
        booked_funding_18: funding_18,
        booked_other_trading_cash_receipts: other_receipts,
        booked_other_trading_cash_18: other_18,
        booked_capital_receipts: capital_receipts,
        booked_external_capital_18: external_capital_18,
        maker_notional_rate: maker_money / elapsed,
        net_profit_rate: profit_money / elapsed,
        net_profit_per_booked_notional: (booked_notional > 0)
            .then(|| profit_money / (booked_notional as f64 / atoms_scale)),
        net_edge_per_notional: (maker_money > 0.0).then(|| profit_money / maker_money),
        decisions: projection.decisions,
        decisions_with_plan: projection.decisions_with_plan,
        commands_attempted: projection.attempted_count(),
        unresolved_evidence: unresolved,
        service_identity: closing_state.service_identity.clone(),
        commands,
        command_totals,
    })
}

/// The commands created in `[opened_ns, closed_ns]`, in id order, each
/// chained to its order's fills, fees and residual obligation.
fn command_rows(
    state: &mm_core::engine::State,
    opened_ns: u64,
    closed_ns: u64,
    bookings: &BTreeMap<u64, TradeBooking>,
    booked_net_fill_cash_18: i128,
    (funding_18, other_18, exact_18): (i128, i128, i128),
) -> Result<(Vec<CommandRow>, CommandTotals)> {
    use mm_core::joint::control::Action;
    let mut rows = Vec::new();
    let mut totals = CommandTotals {
        rows: 0,
        economic: 0,
        exit_or_protection: 0,
        fills: 0,
        net_cash_18: 0,
        unattributed_fill_cash_18: 0,
        booked_funding_18: funding_18,
        booked_other_trading_cash_18: other_18,
        exact_trading_cash_change_18: exact_18,
        residual_quantity: 0,
        unresolved_commands: 0,
    };
    for (&command_id, intent) in &state.commands {
        if !(opened_ns..=closed_ns).contains(&intent.created_ns) {
            continue;
        }
        let action = &intent.command.action;
        let (order_id, creates) = match action {
            Action::Post { key, .. } => (key.id, true),
            Action::Reduce { .. } => (command_id, true),
            Action::Cancel { key } | Action::Amend { key, .. } => (key.id, false),
        };
        let order = state.orders.get(&order_id);
        let mut fills = Vec::new();
        let (mut gross, mut fees) = (0i128, 0i128);
        if creates && let Some(order) = order {
            for (trade_id, _) in order.order.trades_in(0, u64::MAX) {
                let trade = state.ledger.lookup_trade(trade_id)?.ok_or("order execution missing from the ledger")?;
                let &TradeBooking { gross_cash_18, fee_18, .. } = bookings
                    .get(&trade_id)
                    .ok_or("order execution not booked in the operating period")?;
                gross = gross.checked_add(gross_cash_18).ok_or("command execution cash overflow")?;
                fees = fees.checked_add(fee_18).ok_or("command fee overflow")?;
                fills.push(CommandFill {
                    trade_id,
                    side: trade.side,
                    quantity: trade.quantity,
                    price: trade.price,
                    maker: trade.maker,
                    execution_ms: trade.execution_ms,
                    gross_cash_18,
                    fee_18: trade.fee.map(|_| fee_18),
                });
            }
        }
        let net = gross.checked_sub(fees).ok_or("command net cash overflow")?;
        let residual = if creates { order.map_or(0, |order| order.order.remaining_bound()) } else { 0 };
        let exit = intent.decision_certificate.is_none();
        totals.rows += 1;
        totals.economic += usize::from(!exit);
        totals.exit_or_protection += usize::from(exit);
        totals.fills += fills.len();
        totals.net_cash_18 = totals.net_cash_18.checked_add(net).ok_or("command net cash overflow")?;
        totals.residual_quantity = totals.residual_quantity.saturating_add(residual);
        totals.unresolved_commands += usize::from(matches!(
            intent.status,
            mm_core::engine::CommandStatus::Waiting
                | mm_core::engine::CommandStatus::Prepared
                | mm_core::engine::CommandStatus::Attempted
                | mm_core::engine::CommandStatus::Unknown
        ));
        rows.push(CommandRow {
            command_id,
            action: action.clone(),
            order_id,
            certificate: intent.decision_certificate.clone(),
            exit_or_protection: exit,
            status: intent.status,
            created_ns: intent.created_ns,
            attempted_ns: intent.attempted_ns,
            sent_ns: intent.sent_ns,
            receipt: intent.receipt.clone(),
            fills,
            gross_execution_cash_18: gross,
            fees_18: fees,
            net_cash_18: net,
            order_total: order.map(|order| order.order.total),
            order_filled: order.map(|order| order.order.filled),
            order_terminal: order.map(|order| order.order.terminal),
            order_pending: order.map(|order| order.order.pending),
            residual_quantity: residual,
        });
    }
    totals.unattributed_fill_cash_18 = booked_net_fill_cash_18
        .checked_sub(totals.net_cash_18)
        .ok_or("unattributed cash overflow")?;
    Ok((rows, totals))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::{
        checkpoint,
        engine::{
            CheckpointPolicy, Config, DecodedWalEvents, Engine, Event, OperatingOpening, VenueReconciliation,
            OperatingWalAnchor, State,
        },
        journal::TailPolicy,
        operating_ledger::{BookingBatch, CashBooking},
        request_budget::{Limit, ManagedRequests, RequestBudget},
    };
    use serde_json::json;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn test_config() -> std::result::Result<Config, Box<dyn std::error::Error>> {
        let requests = ManagedRequests {
            budget: RequestBudget::new(
                1, [("requests".into(), Limit { window_ms: 1_000, capacity: 10 })].into(),
            )?,
            command_costs: Default::default(),
        };
        Ok(serde_json::from_value(json!({
            "contract": {
                "identity": {
                    "venue": "binance", "account": "report-test", "instrument": "TESTUSDC",
                    "settlement_currency": "USDC", "rules_version": 1, "model_version": 1,
                    "mandate_version": 1
                },
                "limits": {
                    "symbol": "TESTUSDC", "version": 1,
                    "units": { "price_decimals": 0, "quantity_decimals": 0, "tick": 1, "lot": 1 },
                    "min_price": 1, "max_price": 100, "min_quantity": 1, "max_quantity": 10,
                    "min_notional_product_atoms": 0
                },
                "multiplier_numerator": 1, "multiplier_denominator": 1, "money_decimals": 0,
                "capabilities": {
                    "post_only": false, "cancel": false, "amend_loses_priority": false,
                    "reduce_only_limit": false, "reduce_only_market": false
                },
                "account_policy": {
                    "leverage": 1, "margin_mode": "isolated", "position_mode": "one_way",
                    "auto_add_margin": false
                },
                "maintenance": []
            },
            "mandate": {
                "provenance": "report test",
                "operating": null, "quote_sides": null, "exit_policy": null
            },
            "requests": requests,
            "safety_policy": {
                "provenance": "report test", "health_ttl_ms": 100, "countdown_ms": 1_000,
                "delivery_budget_ms": 10
            }
        }))?)
    }

    #[test]
    fn rolling_progress_counts_each_execution_once_and_expires_old_flow() -> TestResult {
        const DAY: u64 = 86_400_000_000_000;
        let mut state = State::new(test_config()?)?;
        let end = 40 * DAY;
        let start = end - 30 * DAY;
        let chain = "11".repeat(32);
        let mut evidence = json!({
            "closing_chain_sha256": chain, "account": "report-test", "instrument": "TESTUSDC",
            "currency": "USDC", "source": "fixture", "as_of_ns": end, "history_from_ns": start,
            "target_ns": end + DAY, "week_start_ns": 39 * DAY,
            "fx": [{"from_ns": start, "until_ns": end + DAY,
                    "usd_nanos_per_unit": 1_000_000_000, "source": "fixture"}]
        });
        for (id, side, quantity, price, time) in [
            (1, 1, 2, 99, start), (2, -1, 1, 100, end - 3_000_000), (3, -1, 1, 98, end - 2_000_000),
        ] {
            let mut trade = mm_core::ledger::Trade {
                symbol: "TESTUSDC".into(), id, native_trade_id: Some(id), managed_order_id: Some(id),
                managed_order_generation: Some(1), forced_close_reason: None, side, quantity, price,
                maker: Some(id != 3), execution_ms: Some(time / 1_000_000), fee: None, fee_residual: 0,
            };
            state.ledger.trade(trade.clone())?;
            trade.fee = Some(if id == 3 { 1 } else { -1 });
            assert_eq!(state.ledger.trade(trade)?, 0);
        }
        let report = |e: &serde_json::Value| -> std::result::Result<_, Box<dyn std::error::Error>> {
            let raw = serde_json::to_vec(e)?;
            Ok(serde_json::to_value(super::volume::build(&state, start, end, &chain, Some(&raw))?)?)
        };
        let volume = report(&evidence)?;
        assert_eq!(volume["rolling"]["fills"], 3);
        assert_eq!(volume["rolling"]["maker_atoms"], 298);
        assert_eq!(volume["rolling"]["taker_atoms"], 98);
        assert_eq!(volume["rolling_out_by_target"]["raw_atoms"], 198);
        assert_eq!(volume["volume_progress"]["gross_execution_atoms"], 396);
        assert_eq!(volume["volume_progress"]["retained_atom_usd_nanos"], 198_000_000_000_u64);
        let mut checkpoint = evidence.clone();
        checkpoint["remaining_effective_seconds"] = json!(0);
        assert_eq!(report(&checkpoint)?["target_status"], "no_effective_time");
        checkpoint["target_ns"] = json!(end - DAY);
        assert_eq!(report(&checkpoint)?["target_status"], "unknown");
        checkpoint["history_from_ns"] = json!(start - DAY);
        let late = report(&checkpoint)?;
        assert_eq!(late["target_status"], "missed");
        assert_eq!(late["retained_at_target"]["fills"], 1);
        assert!(late["gap_usd"].is_number());
        assert!(late["required_usd_per_calendar_second"].is_null());
        assert!(late["volume_progress"].is_null());
        let receipt = json!({"trade_id": 1, "native_trade_id": 1, "source": "statement",
            "quote_qty": "198.000000000000000001", "commission": "-1", "commission_asset": "USDC"});
        evidence["receipts"] = json!([receipt]);
        let compared = report(&evidence)?;
        assert_eq!(compared["receipt_checks"][0]["quote_minus_booked_18"], 1);
        assert_eq!(compared["receipt_checks"][0]["commission_minus_booked_18"], 0);
        assert_eq!(compared["rolling"], volume["rolling"]);
        assert!(volume["application_estimate_usd"].is_number());
        assert!(compared["application_estimate_usd"].is_null());
        assert!(compared["official_minus_estimate_usd"].is_null());
        assert_eq!(compared["volume_progress"], volume["volume_progress"]);
        evidence["receipts"][0]["native_trade_id"] = json!(2);
        assert!(report(&evidence).is_err());
        evidence["receipts"] = json!([receipt, receipt]);
        assert!(report(&evidence).is_err());
        evidence["receipts"] = json!([{"trade_id": 2, "source": "statement", "quote_qty": "100.01"}]);
        let disputed = report(&evidence)?;
        assert!(disputed["volume_progress"].is_null());
        assert!(disputed["gap_usd"].is_null());
        evidence["receipts"] = json!([]);
        evidence["history_from_ns"] = json!(start + 1);
        assert!(report(&evidence)?["volume_progress"].is_null());
        evidence["history_from_ns"] = json!(start);
        evidence["fx"] = json!([]);
        assert!(report(&evidence)?["volume_progress"].is_null());
        Ok(())
    }

    #[test]
    fn closed_checkpoint_reports_without_wal_and_rejects_incomplete_bookings() -> TestResult {
        let mut state = State::new(test_config()?)?;
        state.sequence = 6;
        let binding = crate::execution::Binding {
            venue: crate::Venue::Binance,
            environment: crate::Environment::Live,
            contract: state.config.contract.clone(),
            deployment: "report-test".into(),
        };
        state.adapter_binding = Some(binding.adapter_fingerprint()?);
        let cut = |sequence, completed_ns, trading_cash_18, hash| OperatingOpening {
            reconciliation_sha256: "22".repeat(32),
            completed_ns,
            trading_cash_18,
            position: 0,
            mark: None,
            marked_position_18: 0,
            venue: VenueReconciliation {
                ledger_cash_18: trading_cash_18, venue_cash_18: trading_cash_18, cash_tolerance_18: 0, equity: None,
            },
            wal_anchor: Some(OperatingWalAnchor {
                sequence,
                chain_sha256: mm_core::journal::hex(&[hash; 32]),
            }),
        };
        state.operating_opening = Some(cut(2, 1_000_000_000, 100, 2));
        state.operating_ledger.closing = Some(cut(6, 2_000_000_000, 112, 6));
        let progress = mm_core::operating_ledger::VolumeProgress {
            venue: "binance".into(), account: "report-test".into(), instrument: "TESTUSDC".into(),
            currency: "USDC".into(), closing_chain_sha256: "06".repeat(32),
            as_of_ns: 2_000_000_000, target_ns: 5_000_000_000, fx_until_ns: 4_000_000_000,
            usd_nanos_per_unit: 1_000_000_000, gross_execution_atoms: 0,
            retained_atom_usd_nanos: 0, money_decimals: 0,
        };
        assert!(progress.matches_close(&state));
        for invalid in [
            mm_core::operating_ledger::VolumeProgress { account: "other".into(), ..progress.clone() },
            mm_core::operating_ledger::VolumeProgress { closing_chain_sha256: "05".repeat(32), ..progress.clone() },
            mm_core::operating_ledger::VolumeProgress { gross_execution_atoms: 1, ..progress.clone() },
            mm_core::operating_ledger::VolumeProgress { fx_until_ns: progress.as_of_ns, ..progress.clone() },
        ] {
            assert!(!invalid.matches_close(&state));
        }
        let mut fresh = test_config()?;
        fresh.volume_progress = Some(progress);
        assert!(State::new(fresh)?.config.volume_progress.is_none());
        state.operating_ledger.bookings.insert(3, BookingBatch {
            receive_ns: 1_500_000_000,
            capital_boundary: None,
            trades: Vec::new(),
            cash: vec![CashBooking {
                identity: "test-cash".into(), amount_18: 12, capital: false, reported_income_ms: None,
            }],
        });
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let directory = std::env::temp_dir()
            .join(format!("mm-report-{}-{}", std::process::id(), nonce.as_nanos()));
        std::fs::create_dir(&directory)?;
        let result = (|| -> TestResult {
            let wal = directory.join("core.wal");
            let file = checkpoint::path(&wal, 6);
            let write = |state: &State| -> TestResult {
                std::fs::write(&file, checkpoint::encode(state, 6, [6; 32], None)?)?;
                Ok(())
            };
            write(&state)?;
            assert!(!wal.exists());
            let report = run(&file, &binding)?;
            assert_eq!(report.exact_trading_cash_change_18, 12);
            assert_eq!(report.recomputed_trading_cash_change_18, 12);
            assert_eq!((report.opening_wal_sequence, report.closing_wal_sequence), (2, 6));
            use mm_core::engine::VenueEquity;
            use mm_core::operating_ledger::CapitalBoundary;
            let receipt = |observed_ns, margin_balance_18| VenueEquity {
                observed_ns, margin_balance_18, venue_mark_price: 101,
                position_value_residual_18: 0, equity_residual_18: 0,
            };
            state.operating_opening.as_mut().unwrap().venue.equity = Some(receipt(1_000_000_000, 100));
            let closing = state.operating_ledger.closing.as_mut().unwrap();
            closing.venue.ledger_cash_18 = 212;
            closing.venue.venue_cash_18 = 212;
            closing.venue.equity = Some(receipt(2_000_000_000, 212));
            for (sequence, identity, amount_18, capital, capital_boundary) in [
                (3, "before-capital", 10, false, None),
                (4, "deposit", 100, true, Some(CapitalBoundary { before_18: 110, after_18: 210 })),
                (5, "after-capital", 2, false, None),
            ] {
                state.operating_ledger.bookings.insert(sequence, BookingBatch {
                    receive_ns: 1_500_000_000,
                    trades: Vec::new(),
                    cash: vec![CashBooking { identity: identity.into(), amount_18, capital, reported_income_ms: None }],
                    capital_boundary,
                });
            }
            write(&state)?;
            let report = run(&file, &binding)?;
            assert_eq!(report.booked_external_capital_18, 100);
            let growth = 0.1_f64.ln_1p() + (2.0_f64 / 210.0).ln_1p();
            assert!(report.settled_log_wealth_growth.unwrap().contains(growth));
            let mut other = binding.clone();
            other.contract.identity.instrument = "OTHERUSDC".into();
            assert!(run(&file, &other).is_err());

            let mut later_state = state.clone();
            later_state.sequence = 7;
            let later_file = checkpoint::path(&wal, later_state.sequence);
            std::fs::write(
                &later_file,
                checkpoint::encode(&later_state, later_state.sequence, [7; 32], None)?,
            )?;
            std::fs::remove_file(&file)?;
            assert_eq!(
                serde_json::to_value(run(&later_file, &binding)?)?,
                serde_json::to_value(&report)?,
            );

            let mut unflat = state.clone();
            unflat.operating_ledger.closing.as_mut().unwrap().position = 1;
            assert!(checkpoint::encode(&unflat, 6, [6; 32], None).err().unwrap().to_string()
                .contains("checkpoint operating close is not flat"));

            let batch = state.operating_ledger.bookings.get_mut(&3).unwrap();
            batch.cash[0].amount_18 = 11;
            write(&state)?;
            assert_eq!(
                run(&file, &binding).err().unwrap().to_string(),
                "exact trading cash change differs from the retained bookings",
            );

            state.operating_ledger.first_unprojected_sequence = Some(3);
            write(&state)?;
            assert_eq!(
                run(&file, &binding).err().unwrap().to_string(),
                "operating ledger has a projection gap",
            );
            Ok(())
        })();
        let cleanup = std::fs::remove_dir_all(&directory);
        result.and(cleanup.map_err(Into::into))
    }

    #[test]
    fn trader_watchdog_and_learner_recover_after_segment_removal() -> TestResult {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let directory = std::env::temp_dir()
            .join(format!("mm-watchdog-{}-{}", std::process::id(), nonce.as_nanos()));
        std::fs::create_dir(&directory)?;
        let result = (|| -> TestResult {
            let source = directory.join("core.wal");
            let destination = directory.join("emergency.wal");
            let maximum_bytes = 64 * 1024;
            let policy = TailPolicy::Strict;
            let mut writer = Engine::create(&source, test_config()?, maximum_bytes)?;
            writer.set_journal_segment_bytes(Some(128))?;
            writer.set_checkpoint_policy(Some(CheckpointPolicy {
                every_records: 1,
                every_bytes: 1,
                retained: 1,
                maximum_bytes: 1024 * 1024,
            }))?;
            writer.apply(Event::Trip { reason: "covered-before".into() })?;
            writer.apply(Event::Trip { reason: "covered-at-checkpoint".into() })?;
            let (next, anchor_hash) = writer.chain_head();
            let anchor_sequence = next - 1;
            let mut learner_bookmark = None;
            let decoded = DecodedWalEvents::default();
            let learner_state = Engine::inspect_history_through_bookmarks(
                &source, maximum_bytes, anchor_sequence, Some(anchor_hash), &mut learner_bookmark,
                Some(&decoded), |_| true, |_, _, _, _, _, _| Ok(()),
            )?;
            let checkpoint = writer.checkpoint_begin()?.write()?;
            writer.apply(Event::Trip { reason: "retained-successor".into() })?;
            let (next, successor_hash) = writer.chain_head();
            let successor = next - 1;
            let retired = writer.checkpoint_finish_through(checkpoint, u64::MAX)?.reclaimed;
            assert!(!retired.is_empty());
            for segment in retired {
                assert!(!segment.exists());
            }
            assert!(!directory.join("archive").exists());
            drop(writer);

            assert!(Engine::inspect_history_after_bookmarks(
                &source, maximum_bytes, learner_state.clone(), (anchor_sequence, anchor_hash),
                anchor_sequence, &mut None, &decoded, |_| true, |_, _, _, _, _, _| Ok(()),
            ).is_err());
            let mut bad_bookmark = learner_bookmark;
            assert!(Engine::inspect_history_after_bookmarks(
                &source, maximum_bytes, learner_state.clone(), (anchor_sequence, [0; 32]),
                anchor_sequence, &mut bad_bookmark, &decoded, |_| true, |_, _, _, _, _, _| Ok(()),
            ).is_err());
            let mut consumed = Vec::new();
            let (learner, learned_hash) = Engine::inspect_history_after_bookmarks(
                &source, maximum_bytes, learner_state, (anchor_sequence, anchor_hash), successor,
                &mut learner_bookmark, &decoded, |_| true, |sequence, _, _, _, _, _| {
                    consumed.push(sequence);
                    Ok(())
                },
            )?;
            assert_eq!(learned_hash, successor_hash);
            assert_eq!(consumed, [successor]);
            assert!(learner.halted.contains("retained-successor"));

            Engine::verify_recovery_bound(&source, maximum_bytes, policy, 1)?;
            assert!(Engine::verify_recovery_bound(&source, maximum_bytes, policy, 0).is_err());
            let state = Engine::inspect_state(&source, maximum_bytes, policy)?;
            assert!(state.halted.contains("covered-before"));
            assert!(state.halted.contains("retained-successor"));
            let mut read = 0;
            let (fork, torn) = Engine::fork_recovery_with_policy(
                &source, &destination, maximum_bytes, 1, policy, || {
                    read += 1;
                    Ok(())
                },
            )?;
            assert!(torn.is_none());
            assert_eq!(read, 2);
            assert!(fork.state().halted.contains("covered-before"));
            assert!(fork.state().halted.contains("retained-successor"));
            drop(fork);
            let emergency = Engine::resume_report(&destination, maximum_bytes, policy)?;
            assert!(emergency.engine.state().halted.contains("retained-successor"));
            let primary = Engine::resume_report(&source, maximum_bytes, policy)?;
            assert!(primary.engine.state().halted.contains("covered-before"));
            assert!(primary.engine.state().halted.contains("retained-successor"));
            Ok(())
        })();
        let cleanup = std::fs::remove_dir_all(&directory);
        result.and(cleanup.map_err(Into::into))
    }
}
